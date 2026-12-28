# Shale Architecture

Shale is a GPU-native, local-first AI desktop client written in Rust on [`gpui-kit`](https://github.com/longbridge/gpui-kit) (backed by `gpui = "=0.3.0"`). Its architecture enforces a strict boundary between pure domain state, GPU rendering, and asynchronous I/O so the UI thread never blocks on network streams, SQLite queries, OS keychain calls, local RAG indexing, or MCP child processes.

---

## Workspace & Crate Boundaries

The Cargo workspace is partitioned into eight crates with explicit dependency boundaries:

| Crate | Responsibility | Allowed I/O & Dependencies | Isolation Invariant |
| --- | --- | --- | --- |
| `shale-core` | Domain models (`ConversationTree`, `Message`, `ProviderConfig`, `SecretKey`, `McpServerConfig`, `ToolCallRecord`, `ArenaSession`, `AssistantPreset`, `ShaleThemeTokens` + 8 built-in palettes, `AppCommand`, `CoreEvent`, pricing, Zed theme importer) | Pure Rust (`chrono`, `serde`, `serde_json`, `thiserror`, `uuid`) | Zero UI, HTTP, SQLite, filesystem, or process dependencies |
| `shale-net` | URL hygiene (control characters, embedded credentials), metadata/link-local/CGNAT/transition IP and host blocklist, `DnsPolicy`, `ValidatingDnsResolver`, `DnsProxyGuard` proxy preflight, proxy selection (environment, then OS settings), TLS trust roots | DNS lookups (`reqwest`, `tokio`), URI types (`http`), OS certificate store (`rustls-native-certs`) | Only implementation of these checks; used by `shale-providers` and `shale-mcp`; `shale-app` supplies the reader for the OS proxy settings |
| `shale-store` | Single-file SQLite WAL + FTS5 database (Schema V1–V25), Local Folder Knowledge Base (`crates/shale-store/src/knowledge/`: incremental indexing, `.gitignore`/`.shaleignore`, secret redaction, built-in lexical BM25 + 256-dim `i8` feature-hashed vectors with optional neural semantic embeddings via `KnowledgeEmbedder`, RRF search, `[1]` citations), full-text conversation search, cost aggregation, Markdown/JSON export, 8-format Universal Migration Suite (`crates/shale-store/src/importers/` + streaming ChatGPT `conversations.json` importer), `SecretStore` (`KeyringSecretStore` & `MemorySecretStore`) | Local disk (SQLite, read-only knowledge folder traversal), OS keychain (`keyring` behind `system-keyring` feature) | Never stores raw API keys or MCP secret env/headers in SQLite, FTS5, or exports |
| `shale-providers` | Streaming SSE clients for OpenAI, Anthropic, Google Gemini, OpenRouter, Ollama, LM Studio, and custom OpenAI-compatible endpoints; 29 curated `ProviderPreset` entries and 8 local runtime auto-discovery; 5 external IDE/app config importers (`config_import.rs`); byte-safe SSE & `<think>` parser; 8 ms frame coalescer; opt-in `UpdateChecker` with pure-Rust FIPS 180-4 SHA-256 verification | Outbound HTTP/HTTPS (`reqwest` with `rustls-tls`, no response compression) | Reads credentials via `SecretKey::expose()` only at header build time; zero UI/SQLite deps |
| `shale-mcp` | Model Context Protocol (JSON-RPC 2.0) client over stdio and Streamable HTTP, server lifecycle manager, explicit deny-by-default tool approval gate | Local child processes (`tokio::process`), HTTP/HTTPS (`reqwest`) | Never executes `tools/call` on a record that is not `Approved`, by the user's decision or a saved `Always allow` grant; clears child env |
| `shale-ui` | GPUI views: title bar, virtualized sidebar, `MessageScroller` chat timeline, Markdown/code renderer, composer, 4-column Arena, Quick Ask overlay, Command Palette, Inspector & branch map, Settings | `gpui-kit` + `shale-core` only | Zero network, SQLite, or disk I/O; communicates exclusively via `AppCommand` / `CoreEvent` |
| `shale-app` | Desktop application binary wiring the GPUI event loop to the Tokio runtime, background engine, CLI flag parser (`cli.rs`), store, providers, MCP manager, and audio devices (`voice/`, behind the `AudioBackend` trait) | Integrates all library crates; microphone, speaker and OS speech | Bridges GPUI main thread and Tokio tasks via non-blocking channels |
| `shale-bench` | Deterministic seed generator (1k–100k messages), mock OpenAI-compatible SSE server (`axum`), CI performance gate runner, and cross-app process-tree RSS/startup comparison harness | Local SQLite, loopback HTTP (`127.0.0.1`), OS process metrics | Reproducible offline benchmarks with zero external network dependency |

### Dependency Rules

1. **`shale-core` stays pure**: All domain types and invariants can be tested without a window server, database, or network stack.
2. **`shale-ui` stays side-effect free**: Views emit `AppCommand` values and update exclusively in response to `CoreEvent` values.
3. **Single GPUI graph**: Workspace crates depend on `gpui-kit` (re-exporting `gpui = "=0.3.0"`) rather than `gpui` directly, ensuring one unified `gpui` crate in `Cargo.lock`.
4. **Typed errors in libraries**: Library crates expose `thiserror` error enums; `anyhow` is restricted to binaries (`shale-app`, `shale-bench`) and tests.

Clippy and `crates/shale-app/tests/workspace_boundaries.rs` enforce these rules; see [`CONTRIBUTING.md`](../CONTRIBUTING.md#architectural-invariants).

---

## CLI Interface (`shale-app/src/cli.rs`)

The `shale` desktop binary includes a zero-dependency command-line parser (`shale_app::cli::parse_args`) supporting scripting, isolated profiles, and standalone launcher workflows:

| Flag | Syntax | Behavior |
| --- | --- | --- |
| Custom database | `--db <PATH>` or `--db=<PATH>` | Opens a custom SQLite database file (or `:memory:` for ephemeral sessions). Defaults to `<data_local_dir>/shale/shale.db` on most systems via `default_db_path()` (see [Database Location](#database-location)). |
| Database backup | `--backup-db <PATH>` [`--overwrite`] | Writes a checked copy of the database to a new file and exits. An existing file is kept unless `--overwrite` is given. The copy holds all chats unencrypted, but no API keys. Works while Shale runs. |
| Database restore | `--restore-db <PATH>` | Replaces the database with a checked copy of a backup and exits. Refuses while any program has the database open. The previous database is kept as `<database>.pre-restore.<UTC time>`. |
| Quick Ask window | `--quick-ask` | Launches directly into the borderless, centered 680 px Quick Ask floating window, or shows Quick Ask in the instance that is already running. |
| Showcase seeding | `--demo-seed` | Seeds showcase conversations on startup when the database is empty. |
| Usage help | `-h`, `--help` | Prints CLI usage text and exits cleanly (`CliAction::PrintHelp`). |
| Version info | `-V`, `--version` | Prints `shale <CARGO_PKG_VERSION>` and exits (`CliAction::PrintVersion`). |

### One Instance per Database (`shale-app/src/single_instance.rs`)

Each on-disk database has at most one running Shale process. The owner holds an advisory OS lock (`flock` / `LockFileEx`) on `<db>.lock` and listens for later launches on `<db>.sock` (or a socket in the per-user runtime or temporary directory when that path cannot hold one). On Windows it listens on a named pipe with a random name, which it writes to `<db>.pipe`.

- **Order at startup:** choose the database path, take the lock, start listening, and only then open the keychain, repair, recover or migrate the database. The lock is held until the engine has stopped and the WAL is checkpointed, and also while the question about a damaged database is open.
- **A second launch** on the same database sends one short line (`open-window` or `quick-ask`, optionally with a Wayland activation token) and exits before it opens the log file, SQLite, the keychain, or the global hotkey. The owner accepts nothing else, and only from the same user. Use a different `--db` path for an independent instance.
- **The second launch exits quietly only after a window was shown.** While the owner is still starting, it tries again. If it gets no window within about 10 seconds, or if the owner waits for an answer about a damaged database, it opens the startup error window, which says what to do.
- **Which window answers:** plain `shale` always opens another workspace window. `shale --quick-ask` uses the focused Shale window. If none is focused, macOS and Windows bring the last used window to the front. Linux compositors do not let an application do that, so Shale opens a new standalone Quick Ask window there, and closes an older one that is still empty. On Wayland the new window is activated with the token of the second launch (`shale-app/src/wayland_activation.rs`). Without a token, the compositor decides whether the new window gets the keyboard focus.
- The kernel releases the lock when the owner exits or crashes. A leftover `.lock`, `.sock` or `.pipe` file is harmless and never prevents startup.
- Recovery of interrupted replies runs only while the engine holds the lock, so it never touches rows of a live instance. If the filesystem does not support locks, Shale starts without the guard and skips that recovery.

### Diagnostics and Fatal Startup Errors (`shale-app/src/diagnostics/`, `shale-app/src/startup.rs`)

Launches from Finder, the Start menu, or a `.desktop` file have no visible terminal output, so Shale also writes to `<data_local_dir>/shale/logs/` (`%LOCALAPPDATA%` on Windows). If that folder is not writable it uses `<cache_dir>/shale/logs/`, and `SHALE_LOG_DIR` overrides both.

- `shale.log` receives `INFO` and above from Shale's own crates and rotates at 2 MiB (two older files are kept). The console log goes to stdout instead: it covers every crate, follows `RUST_LOG` (default `info`), and is not redacted. `RUST_LOG` does not affect the file.
- `crash-<UTC time>-<pid>-<n>.log` is written for each panic (at most 5 per process and 10 in total) with the thread, source location, and backtrace.
- Text fields are withheld unless `diagnostics/log_file.rs` lists them, errors are reduced to their leading description, and panic messages formatted at runtime are dropped, because any of these can quote conversation text or a credential.

All build profiles use `panic = "unwind"`. A panic in an engine task ends only that task: the engine shows a notification naming the crash report, an interrupted response keeps its text and ends with `CoreEvent::StreamError`, and `Store` rolls back an open transaction. A panic on the UI thread still ends the app, after the crash report is written.

When the database, demo data, or Tokio runtime cannot be set up, `prepare_startup` writes the error to stderr and `shale.log` and passes it to a `StartupErrorPresenter`, which opens a small window with an **Open data folder** button. The process then exits with status 1.

On Windows, release builds are GUI-subsystem executables, so launching Shale opens no console window. `--help`, `--version`, `--backup-db`, `--restore-db`, argument errors and startup failures attach to the launching terminal just before they print. The shell does not wait for a GUI program, so this text can appear after the next prompt. Scripts that need the result of a backup or restore can wait for it with `start /wait shale.exe --backup-db <PATH>`. A running app stays detached from the terminal, so that closing it cannot skip the clean shutdown. To read the logs of a release build, open `shale.log` in the folder described above. Debug builds keep the console.

### Database Location

| Platform | Default path |
| --- | --- |
| Windows | `%LOCALAPPDATA%\shale\shale.db` |
| Windows, roaming, mandatory or temporary profile | `%APPDATA%\shale\shale.db` |
| macOS | `~/Library/Application Support/shale/shale.db` |
| Linux | `$XDG_DATA_HOME/shale/shale.db`, or `~/.local/share/shale/shale.db` |

Windows can delete `%LOCALAPPDATA%` at sign-out when the profile is roaming, mandatory or temporary, so the only copy of the history must not be there. `shale-store/src/profile.rs` asks Windows for the profile type (`GetProfileType`) at every start. If the type changes, the database moves to the default for the new type.

**Moving an existing database.** Earlier Windows builds always used `%APPDATA%\shale\shale.db`. On startup without `--db`, `shale-store/src/relocate.rs` looks at the default location and at the other one:

- **Only the other one has a database:** Shale checkpoints it, closes it, and renames it to the default location. If it is on another volume or a network share, Shale copies it, compares the copy, and keeps the original as `shale.db.before-move`. That file is never updated and can be deleted by hand. If a computer later has no database at all, Shale copies this file back and says so.
- **Both have one:** Shale uses the default location, leaves the other untouched, and shows a notice with its path at every start until the notice is dismissed. If the one at the default location has no chats, Shale renames it to `shale.db.set-aside.<id>` and moves the other one in.
- **The other location cannot be read,** for example because a server is offline: Shale opens a default database that has chats, and shows a notice if it has never been able to check the other location. If there are no chats at the default location, Shale does not start and does not create a database. It explains the problem and offers to try again.
- **The move fails,** for example because an older Shale has the file open: Shale uses the database where it is and tries again at the next launch.

Shale never deletes a database in this process. A lock on `shale.db.move-lock` makes a second start wait until the first has opened the database.

**Going back to an older version.** Versions that only know `%APPDATA%` would open a new, empty database there. Start them with the current file instead: `shale.exe --db "%LOCALAPPDATA%\shale\shale.db"`. This works only if the newer version has not upgraded the database schema, because older versions refuse a newer schema. Make a copy of the file before you update if you may want to go back. Chats that an older version wrote to `%APPDATA%` stay in that file. After the next update Shale shows its path, and `--db` with that path opens it.

SQLite's WAL mode is unsafe on network filesystems, so Shale warns when the database is on a UNC path. Mapped network drives are not detected.

---

## System Data Flow

```mermaid
flowchart LR
    UI["shale-ui (GPUI Main Thread)"]
    CMD["AppCommand Channel"]
    EVT["CoreEvent Channel"]
    ENG["shale-app Engine (Tokio Runtime)"]
    PROV["shale-providers (SSE + Presets + UpdateChecker)"]
    STORE["shale-store (SQLite WAL + FTS5 + Local RAG)"]
    KEY["SecretStore (OS Keychain)"]
    MCP["shale-mcp (Approval Gate + Stdio / HTTP)"]

    UI -->|"SendMessage, RunArena, ApproveToolCall, SearchConversations"| CMD
    CMD --> ENG
    ENG --> EVT
    EVT -->|"StreamDelta, ArenaDelta, ToolApprovalRequested, SearchResults"| UI

    ENG <-->|"ChatRequest / StreamPart"| PROV
    ENG <-->|"CRUD, FTS5, Knowledge RAG, CostSummary"| STORE
    ENG <-->|"spawn_blocking get / set / delete"| KEY
    ENG <-->|"Pending → Approved → tools/call"| MCP
```

### Command & Event Lifecycle

- **Bounded channels**: The engine never waits for a window, and the UI thread never waits for the engine. `CoreEvent`s for the primary window wait in the queue of `event_channel.rs`: text of the same reply is joined, newer snapshots replace older ones, and only events that a window can load again are dropped when 2,048 events wait. The window then sends `AppCommand::SyncWindowState` and reloads its conversation, as secondary windows do when their broadcast receiver lags. `AppCommand`s wait in one ordered queue of 1,024, whose last 64 slots are kept for urgent commands such as Stop and tool approvals. A refused command is reported to the user, and the windows load their state again. A window that waits for the result of an export or import of the library gets a failure as the answer.
- **Chat streaming**: `AppCommand::SendMessage` persists the user turn in `shale-store`, emits `CoreEvent::MessageAdded`, opens a provider stream on Tokio, coalesces token deltas into `CoreEvent::StreamDelta`, moves text that turns out to be reasoning with `CoreEvent::StreamTextWasReasoning`, periodically checkpoints assistant content, and finishes with `CoreEvent::StreamFinished` (carrying `TokenUsage`, `ResponseLatency`, and final `MessageStatus`) or `CoreEvent::StreamError`. If SQLite refuses the final write (full disk, read-only volume), the engine keeps the reply in memory, reports `CoreEvent::ReplySaveStateChanged`, and tries again with growing pauses and once more at shutdown.
- **Unsent drafts**: Each chat has its own composer draft (text and attachments). After a 500 ms pause in typing, when the window shows another chat, and when it closes, the UI sends `AppCommand::SaveComposerDraft`; `LoadComposerDraft` is answered with `CoreEvent::ComposerDraftLoaded`. The engine (`crates/shale-app/src/engine/drafts.rs`) keeps a sent message in the draft until it is saved, so a failed save (`CoreEvent::SendRejected`) or quitting early loses nothing. A file that is read after the window moved on to another chat goes into the draft of the chat it was chosen for (`AddDraftAttachment`). Drafts are stored in `app_settings` under `composer_draft:<chat id>` and `composer_draft_attachments:<chat id>`, deleted with their chat, and never exported. A message opened with Edit & Branch is not a draft.
- **Incomplete replies**: A reply that reaches the output token limit is stored as `MessageStatus::EndedEarly(StopReason::OutputLimit)` and marked in the timeline. **Continue** (`AppCommand::ContinueReply`) appends to that same message, or to one the user stopped, as long as nothing follows it. The request carries the partial reply plus an instruction that is never stored or shown, because several providers refuse a request that ends with an assistant message. It uses the model recorded on the message. A full context window is marked too, but cannot be continued. Arena and Quick Ask still count an answer cut off by a token limit as complete. If the continuation fails, the earlier status is restored.
- **Safety and early stops**: When the provider's finish reason is a safety filter, a refusal, or anything else that is not a natural end, the reply keeps its partial text and is stored as `MessageStatus::EndedEarly(StopReason)` with the provider's own reason string. The timeline and Arena columns name that reason and a notification is sent. Quick Ask shows it inline.
- **Throughput**: `shale_core::throughput::GenerationMeter` times text, reasoning, and tool-call arrivals on each provider stream. `ResponseLatency::tokens_per_sec` counts visible output from the first text delta when the provider reports reasoning tokens, and all output from the first delta otherwise. A reply stopped before its usage arrived is measured with tokens estimated from all text and reasoning received. `TokenUsage::output_tokens` always includes reasoning: the provider clients add it when a provider reports it separately (Gemini, xAI), so cost, token counts, and throughput share one rule. Tool turns add up their rounds, without tool execution and approval waits. Replies that arrive as one chunk or within `MIN_GENERATION_WINDOW_MS` (50 ms) have no rate, so the UI hides it and Arena leaves them out of the `Highest tok/s` badge.
- **Multi-model Arena**: `AppCommand::RunArena` fans out up to `MAX_ARENA_COLUMNS` (4) concurrent provider streams under one `ArenaSession`, streaming independent `CoreEvent::ArenaDelta` and `CoreEvent::ArenaColumnFinished` events per column until the user records a winner (`AppCommand::PickArenaWinner`). Each column inherits the active preset's parameters and system prompt unless it has its own override. A run belongs to the window that started it: `RunArena` replaces only that window's earlier run, and other windows keep their columns. It goes on when that window closes, so the run list of every window shows it with a Stop button (`AppCommand::StopArena`) until `CoreEvent::ArenaRunEnded`. Finished runs stay in SQLite and are listed, reopened, and deleted through `AppCommand::ListArenaSessions`, `OpenArenaSession`, and `DeleteArenaSession`.
- **Image generation**: Providers return a validated image as `StreamPart::Image`. The engine attaches it to the assistant message or Arena column and emits `CoreEvent::MessageAttachmentAdded` or `CoreEvent::ArenaAttachmentAdded`. The UI decodes it on the background executor, and `AppCommand::SaveImage` writes a copy to the export folder.
- **Tool execution**: When a model stream concludes with tool calls, the engine creates `ToolCallRecord` entries in `ToolApprovalState::Pending`, emits `CoreEvent::ToolApprovalRequested`, and suspends the tool turn on a oneshot channel until the UI sends `AppCommand::ApproveToolCall` or `AppCommand::DenyToolCall`. A call to a tool with an active `Always allow` grant is recorded as `Approved` and runs without that wait, unless text from outside suspends the grant.
- **Several windows**: All windows share one engine, and events reach every window unless they carry another window's `WindowId`. Model, parameters and active preset belong to the window. The stored values are only what a new window starts with, and a choice in any window updates them. Toasts do not follow the broadcast: the engine sends each `Notice` on a channel of its own, and `NoticeRouter` (`shale-app`) shows it in the window or conversation it is about, or else in exactly one window. If that window closes while the toast is still visible, another one shows it.

---

## Achieving 120 FPS Streaming & 10,000-Message Scrolling

Shale targets a strict **8.3 ms frame budget (120 Hz)** during both active multi-model streaming and rapid scrolling through deep histories. Four architectural choices make this deterministic:

### 1. Zero I/O on the GPUI UI Thread

The GPUI main thread performs only state updates, layout, and GPU command encoding. SQLite queries, local knowledge indexing, synchronous OS keychain APIs (wrapped in `tokio::task::spawn_blocking`), HTTP streaming, local server probing (`300 ms` timeout on `127.0.0.1`), and MCP subprocess I/O all execute off-thread on the Tokio runtime.

### 2. `MessageScroller` SumTree Virtualization

Chat transcripts render through `gpui-kit`'s `MessageScroller`, which sits directly on GPUI's `SumTree`-backed variable-height `list`:

- **O(log N) height indexing**: The `SumTree` tracks cumulative heights across variable-height Markdown, table, and syntax-highlighted code rows without laying out offscreen messages.
- **Instant scrollbar sizing**: Initializing `MessageScrollerState` with `.with_uniform_item_height(...)` estimates total scroll extent for 10,000 rows immediately, while rendering only the viewport plus a `400 px` overdraw buffer.
- **Targeted streaming remeasurement**: While a response streams, `TextViewState::push_str` appends text incrementally and only the active streaming row invokes `remeasure_items(range, cx)`. Code block headers reserve their fixed 30 px chrome height as soon as an opening fence arrives, and all live metrics (`TTFT`, `tok/s`, tokens, USD) use tabular monospace typography to eliminate horizontal jitter and layout jumps.
- **Tail-following & sidebar virtualization**: `FollowMode::Tail` pins the viewport to the newest tokens until the user scrolls up (displaying a jump-to-latest control). Fixed-height 30 px sidebar thread rows use `v_virtual_list` with `O(log N)` prefix-sum offsets.

### 3. 8 ms Frame-Coalesced Stream Flushing

Raw SSE streams from fast models—or 4 concurrent Arena columns running at `80 tok/s` each (`320 tok/s` aggregate)—can emit hundreds of tiny token frames per second. Updating GPUI entities on every network packet wastes layout cycles between display refreshes.

`shale-providers` passes incoming `StreamPart::Text`, `StreamPart::Refusal` (shown as text) and `StreamPart::Reasoning` chunks through an **8 ms frame-coalescing batcher** (`DEFAULT_COALESCE_WINDOW`) aligned to 120 Hz vsync:

- Text and reasoning deltas arriving within an 8 ms window are concatenated into a single `CoreEvent::StreamDelta` (or `CoreEvent::ArenaDelta`).
- Control boundaries (`StreamPart::TextWasReasoning`, `StreamPart::ToolCall`, `StreamPart::Image`, `StreamPart::Usage`, `StreamPart::Finish`, or any error) flush immediately with zero added latency.
- Result: zero dropped characters, bounded UI invalidations (`<= total_ms / 8`), and `< 2.0 ms` per-flush CPU overhead.

### 4. `O(depth)` `ConversationTree` Branch Switching

Every conversation is stored as a rooted tree (`shale_core::tree::ConversationTree`) rather than a flat list:

- **Indexed structure**: Messages live in `HashMap<MessageId, Message>`, paired with chronologically ordered `children: HashMap<Option<MessageId>, Vec<MessageId>>` and `preferred_child: HashMap<MessageId, MessageId>` for remembering the child last viewed at every fork. `shale-store` persists those choices, so they survive restarts and tree-cache eviction.
- **Order survives clock changes**: Siblings sort by `created_at`. `insert_new_message` stamps each new message later than every message already in the conversation, even if the system clock moved backwards, and imports clamp future timestamps to the import time. `Conversation::updated_at` is the wall-clock time of the last write. Only if the clock moved back can it be later: writing to a conversation never moves it below one that it was above in the sidebar. Usage dated in the future is priced at today's rates.
- **`O(N)` load validation**: `ConversationTree::from_messages` validates every `parent_id`, rejects duplicate `MessageId`s, and checks for cycles in linear time using 3-state (`Unvisited` / `Visiting` / `Verified`) memoized traversal—loading 10,000 messages in `< 10 ms`.
- **Sub-millisecond branch navigation**: `active_path`, `siblings`, `switch_sibling`, and `switch_to_branch` walk only the active root-to-leaf path in `O(depth)` (`< 1 ms` even at depth 1,000). Non-destructive `edit_and_branch` is `O(N)`: it reads the timestamp of every message in the conversation to stamp the new one later. `branch_map_rows` projects the whole tree into heap-free rows for the Inspector's Branch Map, which virtualizes them and scrolls to the active leaf.
- **Explicit deletion**: `remove_subtree` drops a message with everything below it, then falls back to the nearest sibling branch or the parent when the active leaf was removed. `Store::delete_message_subtree` mirrors it in one transaction (recursive CTE; triggers maintain FTS5 and sidebar summaries). The engine refuses `AppCommand::DeleteMessage` while a response inside the subtree is streaming, and every window holds back edits and "Continue" in that conversation from `CoreEvent::MessageDeletePending` until the deletion is answered, while ordinary messages queue behind it. If an automatic title was made from a removed message, the same transaction replaces it with one derived from the remaining prompts (or `New Chat`); titles typed by the user are never changed. Every window also drops its Global Search hits for that conversation and repeats the search. Forks, Arena sessions, exports that were requested before the deletion finished and summaries that branch compaction made earlier are separate copies and can still repeat the deleted text.

---

## Security & Local-First Storage Architecture

### Single SQLite WAL + FTS5 Database (Schema Migrations V1–V25)

All user data—conversations, full branch histories, folders, presets, provider metadata, MCP server definitions, Arena sessions, settings, and local knowledge indexes—is persisted in a single local SQLite file (bundled `rusqlite`):

- Every connection executes (`crates/shale-store/src/db.rs`):
  ```sql
  PRAGMA foreign_keys = ON;
  PRAGMA journal_mode = WAL;
  PRAGMA synchronous = NORMAL;
  PRAGMA secure_delete = ON;             -- writer only: overwrite deleted content with zeros
  PRAGMA journal_size_limit = 16777216;  -- writer only: shrink the WAL after large transactions
  PRAGMA busy_timeout = 5000;
  PRAGMA cache_size = -8000; -- -4000 on each read-pool connection
  PRAGMA temp_store = MEMORY;
  PRAGMA mmap_size = 0;
  ```
  Page caches stay small and `mmap` stays off so that switching across many chats does not keep a copy of the database file in process memory for every connection.
- Forward-only, transactional migrations are tracked in `schema_migrations` (`crates/shale-store/src/migrations.rs`):
  - **V1 (`initial_schema`)**: Core tables (`folders`, `presets`, `conversations`, `messages`, `provider_configs`, `mcp_servers`, `arena_sessions`, `app_settings`) plus FTS5 virtual table `messages_fts` (`tokenize = 'porter unicode61'`) kept consistent via `INSERT`, `UPDATE`, and `DELETE` triggers. Base64 attachment payloads (`Attachment.data_base64`) are excluded from `messages_fts` and sidebar `ConversationSummary` queries to keep indexes compact and startup memory low.
  - **V2 (`local_knowledge_base`)**: Local folder RAG tables:
    - `knowledge_folders` — Registered canonical directory roots, `enabled` flag, cached `doc_count` / `chunk_count`, and `last_indexed_at`.
    - `knowledge_documents` — Per-file metadata with deterministic 128-bit `content_hash`, `byte_size`, `modified_unix`, and `line_count` (`UNIQUE(folder_id, relative_path)`).
    - `knowledge_chunks` — Overlapping line-accurate chunks (`start_line`, `end_line`, `content`) paired with compact 256-byte quantized `i8` lexical feature-hashed `vector_blob`s (zero-dependency lexical fallback, not neural embeddings) plus optional Schema V7 `semantic_vector_blob` (`f32` LE) and `semantic_model` columns for configured `/v1/embeddings` semantic retrieval.
    - `knowledge_chunks_fts` — External-content FTS5 virtual table (`content='knowledge_chunks'`, `content_rowid='seq'`, `tokenize='porter unicode61'`) indexing both `content` and `relative_path`, synchronized automatically by `INSERT`, `UPDATE`, and `DELETE` triggers. See [Local Knowledge Base Guide](KNOWLEDGE.md) for the full indexing, optional semantic embedding, and lexical fallback RRF retrieval design.
  - **V3 (`mcp_tool_timeout`)**: Optional per-server `mcp_servers.tool_timeout_secs` override.
  - **V4 (`knowledge_folders_unique_root_path`)**: Removes duplicate `knowledge_folders` rows and enforces a unique `root_path`.
  - **V5 (`defer_streaming_fts`)**: Keeps `pending` and `streaming` messages out of `messages_fts` until they are finalized.
  - **V6 (`perf_sidebar_and_cost_indexes`)**: Sidebar summary columns on `conversations`, `status` and token-count columns on `messages`, and partial indexes for startup recovery and cost aggregation.
  - **V7 (`knowledge_semantic_embeddings`)**: The optional `semantic_vector_blob` and `semantic_model` columns on `knowledge_chunks` described above.
  - **V8 (`prompt_templates`)**: The `prompt_templates` table, which stores the `/` slash-command prompt template library.
  - **V9 (`fts_unspaced_scripts`)**: Indexes text in scripts written without spaces (Chinese, Japanese, Thai, …) and Hangul one character per token in `messages_fts`, so a word inside a sentence can be found. The triggers call the application-defined SQL function `shale_fts_text` (`crates/shale-store/src/fts_text.rs`), and `Store::search_messages` splits query phrases the same way. `migrations::run` registers the function, so any other connection (the `sqlite3` shell, or a Shale window of an older version that is still open during the update) can read the database but cannot insert messages or change their content or status. Quit every Shale window before updating.
    - The migration itself only swaps the triggers. Messages stored earlier are re-indexed in the background after startup, newest first, in short transactions (`Store::reindex_unspaced_text_batch`). The `app_settings` key `search.unspaced_reindex_before` records the remaining range, so an interrupted run resumes at the next launch. Until it finishes, searches may miss older messages. The engine sends `CoreEvent::SearchIndexStatusChanged` to every window, so Global Search says that results may be incomplete, shows the progress, and repeats the open search at the end. Rows not converted yet are also searched for the text as written, so words that version 8 found stay findable.
  - **V10 (`usage_ledger`)**: One row per chat reply (including its tool rounds), Arena column, Quick Ask, title or compaction request, holding only source, provider, model, time, token counts, and cost. Cost analytics and the calendar-month (UTC) budget read from it. A row with a recorded cost keeps it; any other row is priced from the built-in table at the rates in effect at its own time. Messages and Arena sessions point at their ledger rows, never the reverse, so deleting a chat or an Arena run keeps its spend without keeping any link to it. Usage in an imported chat stays visible on its messages but never enters the ledger, because the ledger records only what this installation spent. `Store::daily_usage` adds up the same rows by calendar day in the user's time zone (following daylight saving changes), provider, and model in the background. The total of the selected period in **Settings → Usage & Cost**, its chart (`shale_core::usage_by_day`), and the CSV export are all sums of those rows. Entries dated after today (from a clock that was ahead) count in the totals and share one last bar, so they never stretch the axis. Each window selects its own period and requests it when the page has no chart for it; the engine answers every request with `CoreEvent::UsageByDayUpdated` or `CoreEvent::UsageByDayFailed`.
  - **V11 (`message_reasoning_origin`)**: The nullable `messages.reasoning_origin` column, a hash of the provider card and endpoint that wrote the message. Every provider sends saved reasoning (including Claude thinking blocks and Gemini thought signatures) back only when it matches. `NULL` means unknown, so that reasoning is never sent. The value is left out of JSON exports and ignored in imported files.
  - **V12 (`knowledge_index_report`)**: `knowledge_folders.index_report_json`, which records the files that the last index run left out and why.
  - **V13 (`conversation_knowledge_folders`)**: Sparse per-conversation overrides of `knowledge_folders.enabled`, removed with their conversation or folder.
  - **V14 (`message_citations`)**: The `messages.citations_json` column, which keeps the Local Knowledge passages and web pages each reply was based on (`Message::citations`). See [Sources Saved With a Reply](KNOWLEDGE.md#sources-saved-with-a-reply).
  - **V15 (`conversation_title_source`)**: `conversations.title_source`, which records whether a title was typed by the user or which message an automatic title was made from.
  - **V16 (`branch_choices`)**: The child last viewed at each fork, keyed by `(conversation_id, parent_id)`. `Store::set_active_leaf` and the message inserts keep it current by the rule in `crates/shale-core/src/branch_choice.rs`, and `Store::load_tree` restores the choices into `ConversationTree`.
  - **V17 (`arena_context`)**: The optional `arena_sessions.context_json` column, which records the conversation an Arena run continues.
  - **V18 (`fts_purge_queue`)**: Queue table and triggers that record which FTS5 indexes still hold words of deleted or edited rows.
  - **V19 (`message_outside_origins`)**: Adds `messages.outside_origins_json`, the kinds of outside text that a reply or summary was written from (`NULL` for older messages).
  - **V20 (`generated_images`)**: `messages.generated_images` and `usage_ledger.generated_images`, the number of pictures a reply made, because some models are sold per picture. Cost summaries read only the ledger, never stored image data.
  - **V21 (`reply_pricing`)**: The nullable `messages.pricing_json` and `usage_ledger.pricing_json` columns with the price that was decided when the reply was made (`ReplyPricing`): rates, or "unknown" for a server that may forward to a paid API. `NULL` means the usual price of the model at that date.
  - **V22 (`conversation_model_binding`)**: `provider_id`, `provider_kind`, `model_id`, `endpoint_class`, `scanned_url`, `model_chosen` and `params_json` columns on `conversations`. Together with `preset_id` they record what each chat continues with. `provider_id` names the exact provider card, or the nil ID if the user still has to choose one. `endpoint_class` (`local` or `hosted`) and `model_chosen` (whether the user picked the model) stay known after the card is gone. `params_json` is a snapshot that includes the system prompt, so editing or deleting a preset or changing the default never changes an existing chat. Its `local_only` flag marks a chat that uses **Local Private**: the engine refuses to send it to a hosted address, also after the preset was deleted. JSON exports omit all of this, and imports ignore it.
  - **V23 (`folder_instructions`)**: The optional `folders.instructions` and `folders.default_preset_id` columns, and `conversations.folder_context_json`, the copy that each chat keeps of them (see [Folder Instructions](#folder-instructions-and-default-presets)).
  - **V24 (`reply_ratings`)**: The user's thumbs up or down and optional note for a chat reply or an Arena column, at most one row per reply. Provider, model, and time are copied from the reply, so the per-model approval in Usage & Cost comes from one query over a covering index and does not read `messages`. Foreign keys delete a rating together with its reply. Forks do not copy ratings. Ratings are kept outside `Message` and `ArenaColumn`, from which provider requests are built, and leave the database only in a per-chat Shale JSON export (which round-trips them on import with message-ID remapping) or a database backup; portable Library exports (`.shalelibrary`) intentionally omit them.
  - **V25 (`sync`)**: Bookkeeping for opt-in multi-device sync (`sync_profile`, `sync_own_ids`, `sync_files`, `sync_chains`, `sync_missing`, `sync_records`, `sync_deletions`, `sync_incomplete`, `sync_outbox`, `sync_backup`, `sync_history`, `sync_conflicts`) and triggers that remove the conflict values of a deleted conversation or message. The tables stay empty while sync is off. Local changes are found by comparing the data tables with `sync_records`, so ordinary writes do no extra work. See [Multi-Device Sync](SYNC.md).
- Background storage maintenance (`crates/shale-store/src/maintenance.rs`) runs every 30 seconds off the UI thread and does nothing when no work is pending:
  - It merges FTS5 segments that still hold words of deleted rows (tracked in `fts_purge_queue`), returns freed pages with `incremental_vacuum`, and truncates the WAL. Small amounts of free pages, which are already zeroed, are kept for reuse until the first pass after the next launch.
  - Before the file shrinks, memory mapping is switched off on every connection of the `Store` and restored afterwards. Windows cannot shorten a file that is mapped, and SQLite does not report that failure.
  - Each pass ends with a check of the real files. Only a main file of exactly `page_count` pages, with no free pages, an empty WAL and no pending work counts as clean. Otherwise the report and the log (at the default level) say what is left, and the next pass that finds new writes, or the first pass after the next launch, tries again.
  - New databases use `auto_vacuum = INCREMENTAL`. An older database is converted once with a full `VACUUM`, which starts only when the database has at most 256 MiB, there is enough free disk space and nothing was written for two minutes. While SQLite builds the new copy, a waiting user write or quitting the app cancels it, and it is retried later. The second part, which copies the result to the WAL, cannot be cancelled: a write that arrives then waits until it is done, about a second at the size limit on an SSD. The maintenance connection sets `wal_autocheckpoint = 0`, so that copying the WAL to the main file happens after that, without blocking writes.
  - Larger databases from earlier versions are not compacted by themselves, and there is no command for it yet. They keep remnants of old deletes, and the file does not shrink. Newly deleted text is overwritten with zeros and purged from the search indexes all the same, and the freed pages are reused.
- A message must survive quitting while the database is busy. The first message of a new chat therefore goes to the engine together with the request to create the chat (`AppCommand::StartConversation`), and on shutdown the engine still finishes the tasks already queued for a conversation, within the shutdown time limit. A message to an existing chat is one step and has about 4 seconds. The first message of a new chat is saved in a second step after the chat itself, and that step, like a task that waits behind another one, must start within the first 2 seconds (`ENGINE_DRAIN_TIMEOUT`). If the database stays busy for longer, the message is lost.
- User search input is sanitized and quoted before reaching FTS5 so punctuation or operators (`"`, `*`, `-`, `:`, `OR`, `NEAR(`) never trigger `fts5: syntax error`.

### Folder Instructions and Default Presets

A sidebar folder can have instructions and a default preset (hover the folder, then its settings button). The rules are in `crates/shale-core/src/folder_setup.rs`:

- **Order.** `resolve_instructions` picks the prompt from the first of these that has one: the chat itself, the folder's default preset, the preset selected in the workspace, the default (none). The folder's instructions always go in front of it. Send, edit, regenerate and continue use this function. Quick Ask uses it without a chat or folder. Arena columns belong to no chat either and get no folder text, unless the comparison continues a chat.
- **Editing.** The folder dialog stays open until its save is answered by `FolderSaveFinished`. If another window changed the folder since the dialog loaded it, nothing is saved, and the dialog offers to replace or load the other version. After a failed save, the text stays in the dialog.
- **Copy.** A chat keeps its own copy (`FolderContext`), taken when it is created in the folder or moved into it. Editing or deleting the folder does not change existing chats. A preset is copied by ID, so editing the preset itself still applies. The line above the composer and the Inspector name the folder. If the folder was edited since, **Use current** takes a new copy. If it was deleted, **Stop using** drops the copy.
- **Moving.** A move replaces the copy and the preset that came with it, starting with the next reply. A running reply and finished messages stay as they are. If the move changes what the chat is told, Shale shows a notification that says so, names the next model, and says if **Local Private** no longer applies. Moving a chat out of its folder removes the folder's instructions. A preset the user picked for the chat stays unless the new folder has a default preset.
- **Forks** take the copy along. Compaction does not summarize it, and the compacted branch still uses it.
- **Where the text goes.** It is added to the request when a turn starts, so only the provider of that turn receives it. It is not part of the messages, titles or summary requests. The context estimate counts it.
- **Selection.** The folder's preset, with its model and parameters, applies to the folder's chats only. New chats elsewhere, Quick Ask, the default Arena columns and saved preferences use the workspace selection. A preset, a model or a parameter picked by hand in such a chat is saved on that chat. If the chat ran on this computer or the local network and the folder's preset names a hosted model, Shale asks the user to choose the model before anything is sent. What the picked preset leaves open, such as the model, comes from the workspace, not from the folder.
- **Removed presets.** If the preset of a folder chat no longer exists, the chat sends nothing: no message, edit, regeneration, summary or title request. Typed text stays in the composer, and the line above it offers **Choose a preset** and **Use without a preset**. The workspace model never takes over silently, because it can be hosted while the removed preset was local.
- **Export and import.** A Shale JSON export contains the chat's copy, including the text, and the export card says so. An import keeps the copy, also when the folder does not exist, but marks it as `imported`: neither its text nor its preset is used until the user chooses **Use them** in the chat. The file names its preset only by ID, so the line calls it "your preset" and names the provider and model it would switch the chat to. **Use them** sends a fingerprint of what the line showed (`ImportedSetupOffer`). If the text or the preset differs by then, the engine changes nothing and the line shows the current version. The import card lists a warning for each such chat. Markdown exports do not contain the copy.

### Damaged Database Recovery

When `Store::open` finds on-disk corruption at startup (`crates/shale-app/src/recovery.rs`, `crates/shale-store/src/salvage.rs`), Shale keeps as much data as it can and never deletes the damaged files:

- `Store::open` does not checkpoint until it has succeeded, so a failed open neither writes WAL frames into the damaged file nor deletes the `-wal`. The one-time move of the default Windows database is an exception: it folds the `-wal` into the file before anything can notice damage.
- `salvage_database` works on a copy. It reads every table in rowid order without indexes, so a damaged index loses nothing. A rowid out of order does not end the scan, because one damaged rowid makes all later rows look that way. After damage it reads from the other end, tries the remaining rowids in halves with a limit on failed tries, and looks up every rowid that the indexes or the search table still name (`crates/shale-store/src/salvage/reader.rs`). A damaged table page therefore loses only its own rows. Rows on intact pages that can no longer be reached because a page above them is damaged are lost too. I/O errors and lack of memory stop the recovery. Rows that no longer decode are left out.
- The report counts missing conversations and messages. The expected number comes from the unique index and from the message count that each conversation stores, which also finds rows that SQLite skipped without an error. If neither is complete, the report says that more may be missing.
- A database with a newer schema version is not recovered, because this version would drop what it does not know. After copying, the recovery repairs references and rebuilds sidebar summaries and both FTS5 indexes. A damaged knowledge index is cleared, and its folders stay registered for re-indexing.
- The damaged file and its `-wal`, `-journal`, and `-shm` sidecars are renamed together to `<database>.corrupt.<UTC time>`. If one rename fails, the others are undone and startup reports the error. `<kept file>.report.txt` next to them says what was recovered. The rescue needs free space of about three times the size of the database.
- From the first look at the files until the database is open, a start holds an OS lock on `<database>.recovery.lock`. A second start waits up to 10 seconds and then stops with a message, and it looks at the files again once it has the lock. Without the lock a healthy database still opens, but nothing is moved. Directly before the renames, Shale also checks that the damaged files are still the ones it copied.
- `<database>.recovery-pending` names all renames, and the size and modification time of the damaged main file, before the first one happens. If a start finds it, it finishes or undoes them before it opens anything (`crates/shale-app/src/recovery/exchange.rs`). If the files are in any other state, or if the database is missing while a `.corrupt` original exists, Shale changes nothing and tells the user.
- The recovered database stores the notice before it is put in place. The notice is shown at every start until the user closes it.
- The recovered database replaces the damaged one without a question only if every conversation and every message was read. Otherwise nothing is moved. A window says what is missing and where the damaged file is, and asks whether to quit or to continue without the missing part.

### Database Backup and Restore

`crates/shale-store/src/backup.rs` implements both, for the command line and for **Settings → Data → Database Backup**:

- A backup is made with `VACUUM INTO` on a read-only connection, so it includes what is only in the `-wal`, and chats can be saved meanwhile. It gets its name only after `PRAGMA quick_check(1)` and a schema check.
- A restore first copies and checks the backup in a private folder next to the database and writes a marker, `<database>.restore-pending`. It then folds the `-wal` into the old database, gives that file its second name `.pre-restore.<UTC time>`, and renames the new file over the database in one step. A stop at any point leaves a complete database and the old one, and the next start finishes the restore before it opens the database.
- Both commands find the database with `prepare_startup_database`, like the app. On Windows they can therefore move it from the old default location first (see [Database Location](#database-location)). A database with a prepared restore is moved only after that restore is finished.
- Folding needs sole access. SQLite refuses it while another connection is open, which is how a restore notices a running Shale.
- A running app must not replace its own database. Settings only prepares the restore, and the next start finishes it. If another process still uses the database then, the restore keeps waiting.


### Window Session

Shale reopens one window at launch. The `app_settings` key `ui.session.v1` holds a `shale_core::session::SessionState`: the place of that window (screen, normal bounds, and whether it was maximized or full-screen) and the chat it showed. With several windows open, the one that was active last is remembered. The `--quick-ask` window neither saves nor restores a session.

- `crates/shale-app/src/session.rs` records changes in memory at once and writes them after 500 ms without a change. Shutdown writes what is still unsaved before it drains the engine.
- `WindowPlacement::fit` moves and shrinks the saved bounds so that the whole window is on a connected screen. If the screen is gone, the window is centered on the primary one. Wayland screens are reported in another unit than window sizes, so there the size is limited only to sane values and the compositor chooses the place.
- `ReopenedWindow` keeps the saved place and size until the user changes them, so a size that Shale had to reduce is never stored.
- The chat becomes `EngineConfig::initial_conversation`. If it was deleted, the window shows an empty new chat. A chat selected during startup takes precedence. **Settings → General → Reopen last chat at launch** turns this off.
- The engine sets the key `ui.session.opening_chat.v1` before it loads that chat. It is removed once the chat was drawn, or when Shale quits normally. If it is still there at launch, Shale starts with an empty chat and shows a notice, so a chat that crashes Shale is not opened again.
- The session is separate from `AppPreferences` because each window saves a full copy of the preferences and would overwrite the session of another window.

### OS Keychain Secret Isolation

Credentials never touch SQLite, FTS5, JSON exports, config files, or log output:

- **Storage**: `shale_core::SecretStore` is implemented by `KeyringSecretStore` (service name `"shale"`) and `MemorySecretStore`. Platform backends are **macOS Keychain** (`keyring` v3 `apple-native`), **Windows Credential Manager** (`keyring` v3 `windows-native`; `split_secrets.rs` splits secrets longer than its 1,280 UTF-16 unit limit across several credentials), and **Linux D-Bus Secret Service** (`oo7` v0.7, shared with GPUI) — GNOME Keyring or KWallet. A Secret Service daemon must be running on the Linux session bus. If the startup probe cannot reach one, Shale falls back to `MemorySecretStore`, a volatile in-memory store whose entries are lost when the process exits. A probe that only exceeds its 3 second timeout keeps running: `DeferredSecretStore` holds changes in memory meanwhile, and when the probe succeeds it replays them into the keychain, switches to it, and the engine emits `SecretStoreStatusChanged` and reloads provider and MCP credentials. On Linux, storing a new secret when no default keyring exists asks the service to create one. If that prompt is dismissed, `DeferredSecretStore` keeps this one secret in memory and the engine reports it as session-only (`ProvidersUpdated.session_only_provider_ids`). It is written as soon as a later change finds an unlocked default keyring, unless another process has stored an entry for the same account by then: that entry is newer and is kept. Tests and headless CI use `MemorySecretStore` directly.
- **In-memory protection**: `SecretKey` prints `"[REDACTED]"` for both `Debug` and `Display`, intentionally omits `Serialize` and `Deserialize`, and overwrites its full backing allocation using `std::ptr::write_volatile` + `compiler_fence(Ordering::SeqCst)` in `Drop`.
- **MCP secret stripping**: Before persisting `McpServerConfig` to SQLite, `shale-store` strips every value in `McpTransport::Stdio.env` and `McpTransport::Http.headers` and stores them in `SecretStore` under `mcp:<id>:env:<KEY>` and `mcp:<id>:header:<KEY>`. URL query strings (`mcp:<id>:url:query`) and credentials that `shale_core::mcp_credentials` recognizes in arguments (`mcp:<id>:arg:<credential id>`) and URL paths (`mcp:<id>:url:path:<credential id>`) are handled the same way. OAuth tokens for remote servers are written by `shale-mcp` straight to `SecretStore` under `mcp:<id>:oauth:…` and never reach SQLite. `shale-store` keeps only the names of the issuers that have entries (`McpOAuthIndex`).
- **Transport hygiene**: Auth headers are marked sensitive (`HeaderValue::set_sensitive(true)`), cross-origin redirects are disabled (`reqwest::redirect::Policy::none()`), Google Gemini authenticates exclusively via `x-goog-api-key` (never `?key=`), and `reqwest::Error` URLs are stripped before entering `ProviderError` or `CoreEvent::StreamError`.

### Sharing a Conversation

**Settings → Data → Export HTML** writes one web page for people who do not have Shale (`crates/shale-store/src/export_html.rs`):

- **Self-contained and inert**: the file has no script and loads nothing. Its content security policy allows only its own style (by hash) and `data:` pictures. Message text is escaped, and elements are written from the parsed Markdown, so raw HTML in a message shows as text. Links open only `http`, `https`, and `mailto` addresses. A picture that a message links from the web becomes a link.
- **The sender chooses the content**: messages, their times, portable redacted sources (folder and relative path for Local Knowledge, title and origin host for web pages, without private excerpts), and the error text of failed replies are always included. Other branches, tool calls and results, reasoning, the system prompt, attachments, and model and cost (including `fallback_from_model` attribution when a reply used a fallback model) are options, and the file names the kinds that were left out. The system prompt is what the next message of the conversation would send: the instructions of its folder, then its own prompt or, if it has no saved parameters, the current one of its preset. Any system messages follow. Folder instructions count as system prompt in the list of what was left out.
- **Pictures** go through the same cleaning as before a request (`crates/shale-app/src/engine/image_metadata.rs`), so location, camera and capture time are removed also from older and imported ones. A picture that cannot be cleaned is replaced by a sentence.
- **Limits**: a message that the Markdown parser could not handle quickly, or that makes it panic, is written as plain text, and the page says so. Such a panic does not count as a crash.
- **Redaction** (`crates/shale-store/src/redaction.rs`, on by default) replaces keys and tokens in known forms, home folder and Windows drive paths, mail addresses, and web address queries, also in the title and the generated file name, and shows how many it replaced. It cannot find names, passwords, keys in other forms, encoded text, or anything that a picture shows, so read the file before you share it.

### Deny-by-Default MCP Safety Boundary

- Every model-requested tool call enters `ToolApprovalState::Pending` and is blocked until the user explicitly approves it (`AppCommand::ApproveToolCall`), unless the user chose [`Always allow`](MCP.md#always-allow) for that tool. Server-supplied annotations (such as `readOnlyHint`) are treated as untrusted: they add badges and warnings to the approval card and never approve a call. Text from outside (`shale_core::outside_text`) is framed for the model and suspends `Always allow`. The hints only decide whether a grant that the user gave, and that is bound to them, stays active beside such text (`McpToolSpec::keeps_grant_beside_outside_text`). Imported chats are recognized by their identifiers: an import and a fork of one never get a version 7 UUID.
- Input that a server asks for during a call (elicitation) is vetted in `shale-mcp`, shown by `shale-ui` from `CoreEvent::McpElicitationsUpdated`, and answered with `AppCommand::RespondToElicitation`. `AppCommand::ElicitationShown` starts the time a request has to be answered. Links open only on an explicit click, and `views/answer_guard.rs` decides which clicks and key presses count.
- Stdio MCP servers are spawned directly via `tokio::process::Command::new(cmd).args(args)` with **no shell interpolation**, `.kill_on_drop(true)`, and `.env_clear()` followed by only minimal safe host variables plus the server's configured `env` map—preventing Shale's LLM API keys from leaking into third-party MCP subprocesses. See [MCP Guide](MCP.md) for full details.

### Opt-In Release Update Checker

`crates/shale-providers/src/updater/` provides `UpdateChecker` for privacy-first release verification:

- **Strictly manual / opt-in**: Shale never runs automatic background update polling or phone-home telemetry. `UpdateChecker::check_latest_release(current_version)` runs only when explicitly invoked by the user.
- **SemVer 2.0.0 ordering (`SemVer`)**: Parses tags with optional `v`/`V` prefix, pre-release identifiers, and ignored `+build` metadata (`SemVer::parse_tag`). Stable releases always sort higher than pre-releases of the same core version, and GitHub draft releases are skipped (`UpdateStatus::UpToDate`).
- **Platform asset & checksum matching**: Queries `DEFAULT_GITHUB_RELEASE_URL` (`https://api.github.com/repos/nkmohit/shale/releases/latest`), selects the release archive matching the host target triple (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, or `aarch64-pc-windows-msvc`, while ignoring sidecar `.sha256`/`.sig`/`.minisig`/`.asc` files), and fetches `SHA256SUMS.txt`. Installations from the `.deb`, `.rpm`, or Flatpak package are offered the same format, which the checker learns from the `share/shale/package-format` marker in the package. Other Linux installations are offered the AppImage, then the tarball.
- **Signed checksum manifest**: `SHA256SUMS.txt` comes from the same release as the artifacts, so by itself it only detects corruption. The checker also requires `SHA256SUMS.txt.minisig` and verifies it with `minisign-verify` against the public key compiled in from `crates/shale-providers/release-signing.pub`. The signed trusted comment must name the release tag, which stops an old manifest from being replayed. A missing manifest or signature, a foreign key, tampering, or a build without a pinned key fails with `UpdateError::UnverifiedRelease`: the user is told which newer version exists and that it could not be verified, and no download URL or digest is reported.
- **Pure-Rust FIPS 180-4 SHA-256 verification**: Implements streaming `Sha256`, `sha256`, `sha256_hex`, `verify_bytes_sha256`, and `verify_file_sha256` (64 KiB streaming buffer) without an external hashing crate. Digest comparisons run in constant time (`ct_eq`), and `parse_sha256_sums` rejects path traversal (`..`, `/`, `\`), control characters, and malformed digests.
- **Hardened HTTP & SSRF policy**:
  - Remote release endpoints, HTML links, asset downloads, and checksum URLs must use `https://` (`http://` is rejected for remote hosts; loopback `127.0.0.1` / `[::1]` / `localhost` is allowed only for local mock servers and tests).
  - Embedded URL credentials (`user@host`), control characters, RFC 1918 private IPs, link-local / unspecified / multicast / broadcast ranges, `.local` / `.lan` / single-label domains, and cloud metadata endpoints (`169.254.169.254`, `metadata.google.internal`, `metadata.goog`, `metadata.aws.internal`, `instance-data`) are rejected with `UpdateError::InvalidUrl`.
  - Redirects are disabled (`reqwest::redirect::Policy::none()`), requests enforce a strict `10 s` timeout (`UPDATE_CHECK_TIMEOUT`), and response bodies are hard-capped at `2 MiB` (`MAX_UPDATE_RESPONSE_BYTES`).

---

## Performance Budgets

Single source of truth: [`crates/shale-bench/src/budgets.rs`](../crates/shale-bench/src/budgets.rs).

| Metric | Scope | Budget |
| --- | --- | --- |
| Cold start to first frame | Desktop hardware / CI (`--app-gates`) | `< 150 ms` `p50` hardware (`< 500 ms` Xvfb/Lavapipe CI ceiling) |
| Idle memory footprint (full process tree) | Desktop hardware / CI (`--app-gates`) | `< 50 MiB` RSS `p50` hardware (`< 220 MiB` Xvfb/Lavapipe CI ceiling) |
| Idle CPU (background) | Desktop hardware / CI (`--app-gates`) | `< 1.0%` (~0% hardware; `p50 < 2.0%` & `p95 < 5.0%` CI) |
| 10,000-message timeline scroll | Desktop hardware & Headless GPUI CI | `120 FPS` (`p50 < 8.3 ms`, `p95 < 12.0 ms` hardware; `p50 < 12.0 ms`, `p95 < 25.0 ms` release headless CI proxy) |
| Token arrival to pixels (CI: stream delta apply + CPU paint proxy) | Desktop hardware & Headless GPUI CI | `< 1 frame` (`p95 < 8.3 ms` hardware; `p50 < 8.3 ms`, `p95 < 16.6 ms` release headless CI proxy, enforced for a new reply; 20 KB and 50 KB replies are reported only) |
| Keystroke to glyph (CI: key input + CPU paint proxy) | Desktop hardware & Headless GPUI CI | `p95 < 10.0 ms` hardware (`p50 < 10.0 ms`, `p95 < 16.6 ms` release headless CI proxy) |
| Streaming Arena flush CPU overhead | CI Gate (`shale-bench ci`) | `p95 < 2.0 ms`/flush & 0 dropped (8 ms coalescing) |
| `ConversationTree::from_messages` (10,000 nodes) | CI Gate (`shale-bench ci`) | `p50 < 25.0 ms` CI gate (`< 10 ms` `O(N)` target) |
| `ConversationTree::switch_sibling` (depth 1,000) | CI Gate (`shale-bench ci`) | `p50 < 1.0 ms` |
| SQLite FTS5 search (100,000 messages) | CI Gate (`shale-bench ci`) | `p50 < 50.0 ms` & `p95 < 100.0 ms` |
| Loaded working-set RSS (50 chats × 500 messages) | CI Gate (`shale-bench ci`) | `< 250 MiB` |
| Knowledge base hybrid search (1,000 docs) | CI Gate (`shale-bench ci`) | `p50 < 200.0 ms` & `p95 < 250.0 ms` |
| Knowledge base vector search (10,000 and 50,000 chunks) | CI Gate (`shale-bench knowledge-scale`) | `p50 < 200.0 ms` & `p95 < 500.0 ms` up to 768 dimensions (`p50 < 500.0 ms` & `p95 < 1000.0 ms` above; CI runs 768), all chunks compared, `<= 96 MiB` of vectors |
| Shareable HTML export (1,000 messages) | CI Gate (`shale-bench ci`) | `p50 < 500 ms` goal (`< 1500 ms` CI ceiling), and at most 3 times as long for 2,000 messages |
| Engine soak registry leaks | CI Gate (`shale-bench soak --engine`) | registries drained or within their caps, `<= 4` new live tasks & `<= 15 MiB` / `15%` post-warmup RSS growth |
| Release download size (`target/release/shale`) | CI Gate (`shale-bench ci`) | `< 30 MB` gzip-9 (`< 60 MB` raw) with headroom tracking |
