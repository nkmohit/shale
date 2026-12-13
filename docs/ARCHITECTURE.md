# Shale Architecture

Shale is a GPU-native, local-first AI desktop client written in Rust on [`gpui-kit`](https://github.com/longbridge/gpui-kit) (backed by `gpui = "=0.3.0"`). Its architecture enforces a strict boundary between pure domain state, GPU rendering, and asynchronous I/O so the UI thread never blocks on network streams, SQLite queries, OS keychain calls, or MCP child processes.

---

## Workspace & Crate Boundaries

The Cargo workspace is partitioned into seven crates with explicit dependency boundaries:

| Crate | Responsibility | Allowed I/O & Dependencies | Isolation Invariant |
| --- | --- | --- | --- |
| `shale-core` | Domain models (`ConversationTree`, `Message`, `ProviderConfig`, `SecretKey`, `McpServerConfig`, `ToolCallRecord`, `ArenaSession`, `AssistantPreset`, `ShaleThemeTokens`, `AppCommand`, `CoreEvent`, pricing, Zed theme importer) | Pure Rust (`chrono`, `serde`, `serde_json`, `thiserror`, `uuid`) | Zero UI, HTTP, SQLite, filesystem, or process dependencies |
| `shale-store` | Single-file SQLite WAL + FTS5 database, schema migrations, full-text search, cost aggregation, Markdown/JSON export, streaming ChatGPT `conversations.json` importer, `SecretStore` (`KeyringSecretStore` & `MemorySecretStore`) | Local disk (SQLite), OS keychain (`keyring` behind `system-keyring` feature) | Never stores raw API keys or MCP secret env/headers in SQLite, FTS5, or exports |
| `shale-providers` | Streaming SSE clients for OpenAI, Anthropic, Google Gemini, OpenRouter, Ollama, LM Studio, and custom OpenAI-compatible endpoints; byte-safe SSE & `<think>` parser; 8 ms frame coalescer; local server auto-detection | Outbound HTTP/HTTPS (`reqwest` with `rustls-tls`, no response compression) | Reads credentials via `SecretKey::expose()` only at header build time; zero UI/SQLite deps |
| `shale-mcp` | Model Context Protocol (JSON-RPC 2.0) client over stdio and Streamable HTTP, server lifecycle manager, explicit deny-by-default tool approval gate | Local child processes (`tokio::process`), HTTP/HTTPS (`reqwest`) | Never executes `tools/call` without an explicit `Pending` → `Approved` transition; clears child env |
| `shale-ui` | GPUI views: title bar, virtualized sidebar, `MessageScroller` chat timeline, Markdown/code renderer, composer, 4-column Arena, Quick Ask overlay, Command Palette, Inspector & branch map, Settings | `gpui-kit` + `shale-core` only | Zero network, SQLite, or disk I/O; communicates exclusively via `AppCommand` / `CoreEvent` |
| `shale-app` | Desktop application binary wiring the GPUI event loop to the Tokio runtime, background engine, store, providers, and MCP manager | Integrates all library crates | Bridges GPUI main thread and Tokio tasks via non-blocking channels |
| `shale-bench` | Deterministic seed generator (1k–100k messages), mock OpenAI-compatible SSE server (`axum`), CI performance gate runner, and cross-app process-tree RSS/startup comparison harness | Local SQLite, loopback HTTP (`127.0.0.1`), OS process metrics | Reproducible offline benchmarks with zero external network dependency |

### Dependency Rules

1. **`shale-core` stays pure**: All domain types and invariants can be tested without a window server, database, or network stack.
2. **`shale-ui` stays side-effect free**: Views emit `AppCommand` values and update exclusively in response to `CoreEvent` values.
3. **Single GPUI graph**: Workspace crates depend on `gpui-kit` (re-exporting `gpui = "=0.3.0"`) rather than `gpui` directly, ensuring one unified `gpui` crate in `Cargo.lock`.
4. **Typed errors in libraries**: Library crates expose `thiserror` error enums; `anyhow` is restricted to binaries (`shale-app`, `shale-bench`) and tests.

---

## System Data Flow

```mermaid
flowchart LR
    UI["shale-ui (GPUI Main Thread)"]
    CMD["AppCommand Channel"]
    EVT["CoreEvent Channel"]
    ENG["shale-app Engine (Tokio Runtime)"]
    PROV["shale-providers (SSE Streaming + 8ms Coalescer)"]
    STORE["shale-store (SQLite WAL + FTS5)"]
    KEY["SecretStore (OS Keychain)"]
    MCP["shale-mcp (Approval Gate + Stdio / HTTP)"]

    UI -->|"SendMessage, RunArena, ApproveToolCall, SearchConversations"| CMD
    CMD --> ENG
    ENG --> EVT
    EVT -->|"StreamDelta, ArenaDelta, ToolApprovalRequested, SearchResults"| UI

    ENG <-->|"ChatRequest / StreamPart"| PROV
    ENG <-->|"CRUD, FTS5, CostSummary"| STORE
    ENG <-->|"spawn_blocking get / set / delete"| KEY
    ENG <-->|"Pending → Approved → tools/call"| MCP
```

### Command & Event Lifecycle

- **Chat streaming**: `AppCommand::SendMessage` persists the user turn in `shale-store`, emits `CoreEvent::MessageAdded`, opens a provider stream on Tokio, coalesces token deltas into `CoreEvent::StreamDelta`, periodically checkpoints assistant content, and finishes with `CoreEvent::StreamFinished` (carrying `TokenUsage`, `ResponseLatency`, and final `MessageStatus`) or `CoreEvent::StreamError`.
- **Multi-model Arena**: `AppCommand::RunArena` fans out up to `MAX_ARENA_COLUMNS` (4) concurrent provider streams under one `ArenaSession`, streaming independent `CoreEvent::ArenaDelta` and `CoreEvent::ArenaColumnFinished` events per column until the user records a winner (`AppCommand::PickArenaWinner`).
- **Tool execution**: When a model stream concludes with tool calls, the engine creates `ToolCallRecord` entries in `ToolApprovalState::Pending`, emits `CoreEvent::ToolApprovalRequested`, and suspends the tool turn on a oneshot channel until the UI sends `AppCommand::ApproveToolCall` or `AppCommand::DenyToolCall`.

---

## Achieving 120 FPS Streaming & 10,000-Message Scrolling

Shale targets a strict **8.3 ms frame budget (120 Hz)** during both active multi-model streaming and rapid scrolling through deep histories. Four architectural choices make this deterministic:

### 1. Zero I/O on the GPUI UI Thread

The GPUI main thread performs only state updates, layout, and GPU command encoding. SQLite queries, synchronous OS keychain APIs (wrapped in `tokio::task::spawn_blocking`), HTTP streaming, local server probing (`300 ms` timeout on `127.0.0.1`), and MCP subprocess I/O all execute off-thread on the Tokio runtime.

### 2. `MessageScroller` SumTree Virtualization

Chat transcripts render through `gpui-kit`'s `MessageScroller`, which sits directly on GPUI's `SumTree`-backed variable-height `list`:

- **O(log N) height indexing**: The `SumTree` tracks cumulative heights across variable-height Markdown, table, and syntax-highlighted code rows without laying out offscreen messages.
- **Instant scrollbar sizing**: Initializing `MessageScrollerState` with `.with_uniform_item_height(...)` estimates total scroll extent for 10,000 rows immediately, while rendering only the viewport plus a `400 px` overdraw buffer.
- **Targeted streaming remeasurement**: While a response streams, `TextViewState::push_str` appends text incrementally and only the active streaming row invokes `remeasure_items(range, cx)`. Code block headers reserve their fixed 30 px chrome height as soon as an opening fence arrives, and all live metrics (`TTFT`, `tok/s`, tokens, USD) use tabular monospace typography to eliminate horizontal jitter and layout jumps.
- **Tail-following & sidebar virtualization**: `FollowMode::Tail` pins the viewport to the newest tokens until the user scrolls up (displaying a jump-to-latest control). Fixed-height 30 px sidebar thread rows use `v_virtual_list` with `O(log N)` prefix-sum offsets.

### 3. 8 ms Frame-Coalesced Stream Flushing

Raw SSE streams from fast models—or 4 concurrent Arena columns running at `80 tok/s` each (`320 tok/s` aggregate)—can emit hundreds of tiny token frames per second. Updating GPUI entities on every network packet wastes layout cycles between display refreshes.

`shale-providers` passes incoming `StreamPart::Text` and `StreamPart::Reasoning` chunks through an **8 ms frame-coalescing batcher** aligned to 120 Hz vsync:

- Text and reasoning deltas arriving within an 8 ms window are concatenated into a single `CoreEvent::StreamDelta` (or `CoreEvent::ArenaDelta`).
- Control boundaries (`StreamPart::ToolCall`, `StreamPart::Usage`, `StreamPart::Finish`, or any error) flush immediately with zero added latency.
- Result: zero dropped characters, bounded UI invalidations (`<= total_ms / 8`), and `< 2.0 ms` per-flush CPU overhead.

### 4. `O(depth)` `ConversationTree` Branch Switching

Every conversation is stored as a rooted tree (`shale_core::tree::ConversationTree`) rather than a flat list:

- **Indexed structure**: Messages live in `HashMap<MessageId, Message>`, paired with chronologically ordered `children: HashMap<Option<MessageId>, Vec<MessageId>>` and `preferred_child: HashMap<MessageId, MessageId>` for remembering the last visited leaf under every fork.
- **`O(N)` load validation**: `ConversationTree::from_messages` validates every `parent_id`, rejects duplicate `MessageId`s, and checks for cycles in linear time using 3-state (`Unvisited` / `Visiting` / `Verified`) memoized traversal—loading 10,000 messages in `< 10 ms`.
- **Sub-millisecond branch navigation**: `active_path`, `siblings`, `switch_sibling`, `switch_to_branch`, and non-destructive `edit_and_branch` walk only the active root-to-leaf path in `O(depth)` (`< 1 ms` even at depth 1,000). `subtree_map` projects the tree cleanly for the Inspector's Branch Map.

---

## Security & Local-First Storage Architecture

### Single SQLite WAL + FTS5 Database

All user data—conversations, full branch histories, folders, presets, provider metadata, MCP server definitions, Arena sessions, and settings—is persisted in a single local SQLite file (bundled `rusqlite`):

- Every connection executes:
  ```sql
  PRAGMA foreign_keys = ON;
  PRAGMA journal_mode = WAL;
  PRAGMA synchronous = NORMAL;
  PRAGMA busy_timeout = 5000;
  ```
- Versioned migrations are tracked in `schema_migrations`.
- Full-text search uses an FTS5 virtual table (`messages_fts` with `tokenize='porter unicode61'`) kept consistent automatically via `INSERT`, `UPDATE`, and `DELETE` triggers.
- User search input is sanitized and quoted before reaching FTS5 so punctuation or operators (`"`, `*`, `-`, `:`, `OR`, `NEAR(`) never trigger `fts5: syntax error`.
- Base64 attachment payloads (`Attachment.data_base64`) are excluded from `messages_fts` and from sidebar `ConversationSummary` queries to keep search indexes compact and startup memory low.

### OS Keychain Secret Isolation

Credentials never touch SQLite, FTS5, JSON exports, config files, or log output:

- **Storage**: `shale_core::SecretStore` is implemented by `KeyringSecretStore` (service name `"shale"`, backed by macOS Keychain, Windows Credential Manager, or Linux Secret Service) and `MemorySecretStore` (for tests and headless CI).
- **In-memory protection**: `SecretKey` prints `"[REDACTED]"` for both `Debug` and `Display`, intentionally omits `Serialize` and `Deserialize`, and overwrites its full backing allocation using `std::ptr::write_volatile` + `compiler_fence(Ordering::SeqCst)` in `Drop`.
- **MCP secret stripping**: Before persisting `McpServerConfig` to SQLite, `shale-store` strips every value in `McpTransport::Stdio.env` and `McpTransport::Http.headers` and stores them in `SecretStore` under `mcp:<id>:env:<KEY>` and `mcp:<id>:header:<KEY>`.
- **Transport hygiene**: Auth headers are marked sensitive (`HeaderValue::set_sensitive(true)`), cross-origin redirects are disabled (`reqwest::redirect::Policy::none()`), Google Gemini authenticates exclusively via `x-goog-api-key` (never `?key=`), and `reqwest::Error` URLs are stripped before entering `ProviderError` or `CoreEvent::StreamError`.

### Deny-by-Default MCP Safety Boundary

- Every model-requested tool call enters `ToolApprovalState::Pending` and is blocked until the user explicitly approves it (`AppCommand::ApproveToolCall`). Server-supplied annotations (such as `readOnlyHint`) are treated as untrusted and never bypass approval.
- Stdio MCP servers are spawned directly via `tokio::process::Command::new(cmd).args(args)` with **no shell interpolation**, `.kill_on_drop(true)`, and `.env_clear()` followed by only minimal safe host variables plus the server's configured `env` map—preventing Shale's LLM API keys from leaking into third-party MCP subprocesses. See [MCP Guide](MCP.md) for full details.

---

## Performance Budgets

| Metric | Scope | Budget |
| --- | --- | --- |
| Cold start to first frame | Desktop hardware | `< 150 ms` (p50) |
| Idle memory footprint (full process tree) | Desktop hardware | `< 50 MB` RSS (p50) |
| 10,000-message timeline scroll | Desktop hardware | `120 FPS` (`< 8.3 ms`/frame p50) |
| Streaming token render overhead | CI & Desktop | `< 2.0 ms`/flush (8 ms coalescing) |
| `ConversationTree::from_messages` (10,000 nodes) | CI Gate (`shale-bench ci`) | `< 10 ms` (p50) |
| `ConversationTree::switch_sibling` (depth 1,000) | CI Gate (`shale-bench ci`) | `< 1 ms` (p50) |
| SQLite FTS5 search (100,000 messages) | CI Gate (`shale-bench ci`) | `< 50 ms` (p50) |
| Loaded working-set RSS (50 chats × 500 messages) | CI Gate (`shale-bench ci`) | `< 250 MB` |
| Stripped release binary (`target/release/shale`) | CI Gate (`shale-bench ci`) | `< 30 MB` |
