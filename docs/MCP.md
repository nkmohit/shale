# Model Context Protocol (MCP)

Shale includes a native Rust MCP client (`shale-mcp`) supporting both **stdio** subprocess servers and **Streamable HTTP** endpoints. Every tool call is protected by a **deny-by-default approval gate** and strict **subprocess environment isolation**.

**Supported protocol revisions:** Targets `2025-03-26` during `initialize` and accepts `2024-11-05`, `2025-03-26`, `2025-06-18`, and `2025-11-25`.

---

## Configuring MCP Servers

Manage servers from **Settings → MCP Servers** or toggle enabled servers per session from the right **Inspector** (`⌘I` / `Ctrl+I`). You can also import existing MCP server configurations directly in **Settings → MCP Servers** via one-click buttons for **Claude Desktop**, **Cursor**, **VS Code**, and **Zed**, or by entering a custom JSON path (**Import file** / **Settings → Data → Import External IDE / App Config**). Servers can also be bound to an [Assistant Preset](KEYBINDINGS.md#assistant-presets) via `AssistantPreset.enabled_mcp_servers`.

An import reads each entry on its own and ends with a notification that lists what needs your attention:

| Source entry | Result |
| --- | --- |
| Invalid or unsupported entry, or a Zed extension server (`settings` only) | Skipped with a warning; the other entries are imported. If no entry can be imported, the import fails with the reasons |
| `"type": "sse"` (legacy HTTP+SSE transport) | Imported disabled with a warning, because Shale supports only Streamable HTTP |
| Env var or header containing `${input:…}`, `${env:…}`, or any other `${…}` | Left unset with a warning that names it; enter the real value in Shale |
| `args` containing `${NAME}`, where the entry's own `env` defines `NAME` | Kept as is and imported enabled: the server expands it from its environment, as `mcp-remote` does for `--header "Authorization: Bearer ${AUTH_TOKEN}"` |
| `args` containing any other `${…}`, such as `${workspaceFolder}` or `${PORT:-80}`, or `command` containing any `${…}` | Imported disabled with a warning that names it. If a shell in this command expands it, you can enable the server as it is. Otherwise correct paths before enabling, and put secrets in env vars: `args` are stored in plain text |
| `url` containing `${…}` | Skipped with a warning |
| Env var set to `null` | Left unset with a warning |
| `envFile` or `cwd` | Ignored with a warning |
| Zed or Continue provider API key containing `${…}` | Not saved, with a warning; a key already stored in Shale is kept |
| Zed or Continue provider API key, while Shale already stores a different one for that address | The stored key is kept, and a warning names the provider. To use the key from the file, enter it in Shale |
| Zed or Continue provider with its own base URL | Imported as a separate provider with its own key, unless a provider in Shale currently has that address. It never uses a key that you saved for another address, or one from an environment variable such as `OPENAI_API_KEY`; if the file has no usable key, enter one in Shale |
| Zed or Continue provider whose base URL contains `${…}`, or a provider without a base URL that is unknown or needs your own address (Azure OpenAI, Cloudflare AI Gateway) | Skipped with a warning; the other entries are imported |
| Entry that the OS keychain refuses to store | Reported in a warning; the other entries are imported |

Importing never replaces a server you already have. If an imported server's id is taken, it is added under the next free id (`github` becomes `github-2`) and a warning names it. Imported servers never reuse stored secrets or saved **Always allow** approvals: an empty `env` or `headers` value means no secret. Importing an unchanged definition again adds nothing, also after you entered a value that the import had left unset. If you changed the server in another way, for example its `args`, the next import adds the original next to it.

Each server is represented by `shale_core::mcp::McpServerConfig`:

```json
{
  "id": "filesystem",
  "name": "Local Filesystem",
  "enabled": true,
  "transport": {
    "type": "stdio",
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/workspace"],
    "env": {}
  }
}
```

### Stdio Transport (`"type": "stdio"`)

Runs a local MCP server as a child process speaking newline-delimited JSON-RPC 2.0 over `stdin`/`stdout`.

| Property | Behavior |
| --- | --- |
| Process execution | Direct `tokio::process::Command::new(command).args(args)` — **never** invoked through `sh -c` |
| GUI `PATH` resolution | Augments minimal desktop `PATH` with `/opt/homebrew/bin`, `/usr/local/bin`, `~/.cargo/bin`, and `~/.local/bin` |
| Framing | Compact UTF-8 JSON per line (`\n`); `stdout` lines capped at `4 MiB`; non-JSON startup banners are logged at debug and skipped |
| `stderr` handling | Continuously drained by a dedicated task into a bounded `64 KiB` (200-line) diagnostic ring buffer; never parsed as JSON-RPC |
| Lifecycle & shutdown | `.kill_on_drop(true)`; on disconnect closes `stdin`, waits up to `500 ms`, then explicitly kills and reaps the child. If a termination signal has to force Shale to exit, it first sends `SIGKILL` to the process group of every running server. If Shale itself is killed or crashes, Linux sends the server `SIGTERM` (`PR_SET_PDEATHSIG`) and Windows closes its Job Object; macOS has no equivalent |

### Streamable HTTP Transport (`"type": "http"`)

Connects to a remote or local MCP server over a single HTTP/HTTPS endpoint.

```json
{
  "id": "fetch-remote",
  "name": "Remote Fetch Server",
  "enabled": true,
  "transport": {
    "type": "http",
    "url": "https://mcp.example.com/mcp",
    "headers": {
      "Authorization": "Bearer mcp_token_example"
    }
  }
}
```

| Property | Behavior |
| --- | --- |
| Request format | One JSON-RPC 2.0 message per `POST` with `Content-Type: application/json` and `Accept: application/json, text/event-stream` |
| Response handling | Parses both `application/json` bodies and `text/event-stream` SSE streams (including interleaved notifications or `ping` requests); response size capped at `4 MiB` |
| Sessions | Tracks `Mcp-Session-Id` and `MCP-Protocol-Version` headers after `initialize`; handles `202 Accepted` for notifications; re-initializes once on `404` expired session and then lists tools again. If that fails, for example during a server outage, the call reports that it was not carried out and the next call tries again. Sends `DELETE` on disconnect, also for a session that is still being opened |
| Dropped response streams | Tracks SSE `id` and `retry`. If a response stream ends before the reply, waits `retry` (default `1 s`) and resumes with `GET` + `Last-Event-ID` until the reply arrives, the tool timeout fires, or the server is turned off. Failed attempts are repeated with growing, slightly random pauses of up to `5 s`. The request itself is never sent again. If the stream cannot be resumed, sends `notifications/cancelled` (`reason: "response lost"`) and reports that the call may still have taken effect. A `POST` or JSON body that breaks after the request was sent is reported the same way |
| Server stream | After the handshake, if the server advertises `listChanged`, keeps a standalone `GET` event stream open for messages outside any request (`405`, or `404` from a server that still works, means not offered). Reconnects with backoff (up to `60 s`), `retry`, and `Last-Event-ID`, and starts a new session once a server that lost it is back; lists tools again when missed events cannot be replayed; closes before the session `DELETE` |
| Unreachable server | Temporary failures in the background (no connection, timeout, `404`, `408`, `409`, `425`, `429`, `5xx` except `501` and `505`) are repeated with growing pauses, up to 12 attempts in about five minutes. Final ones (any other status such as `401` or `403`, or an unsupported version) are not repeated. After either, the server is shown as disconnected with the reason and what to do. Nothing is sent until the next tool call, which tries again, or until you turn the server off and on |
| Transport hygiene | Enforces `http://` or `https://` schemes, disables redirects (`redirect::Policy::none()`), and marks configured headers sensitive |

### Handshake & Tool Discovery

Shale enforces the strict MCP initialization sequence:

1. Client sends `initialize` (`protocolVersion: "2025-03-26"`, empty client capabilities—no unsolicited roots/sampling/elicitation).
2. Server responds with negotiated version and capabilities.
3. Client sends `notifications/initialized`.
4. If the server advertises `capabilities.tools`, Shale paginates `tools/list` (`cursor` / `nextCursor`) and automatically refreshes whenever the server emits `notifications/tools/list_changed`.
5. If the server advertises `capabilities.prompts` or `capabilities.resources`, Shale lists `prompts/list`, `resources/list`, and `resources/templates/list` in the background with the same pagination and byte caps, and refreshes each one on its `list_changed` notification. A slow or failing list never blocks the connection. A failed list shows as `list error` next to the server, with the reason in **Settings → MCP Servers**.
6. Server-to-client `ping` requests receive an immediate empty result; unsupported server requests receive JSON-RPC error `-32601` (`Method not found`) so servers never hang waiting for a reply.

---

## Prompts & Resources in the Composer

| Type | To get | Notes |
| --- | --- | --- |
| `/` | Prompts, grouped by server and named `/server:prompt` | Prompts with arguments open an inline form; required fields are marked `*`. The expanded text is inserted into the composer for you to review and send. |
| `@mcp` | Resources and resource templates | Templates open the same form for their URI variables. The content is attached as a context chip. |

If the server advertises `capabilities.completions`, the form suggests values as you type (`↑`/`↓` to choose, `Enter` to accept).

Shale's own commands always come first. Typing the full name of a built-in command such as `/clear` runs that command, whatever the servers offer, and server prompts are listed last under the name of their server. If two servers have the same name, their IDs are shown too. Text that arrives while you are typing is added below your draft; your caret and focus stay where they are. If you are composing a character with an input method, the text waits until you have finished. In an empty composer the caret goes below the added text.

`prompts/get`, `resources/read`, and `completion/complete` are sent only in response to these actions, never at a model's request, so they do not go through the tool approval gate. The returned content is still untrusted:

- **Prompts** are cut to 32,000 characters and wrapped in a visible `[External prompt "…" from MCP server "…"]` label. Nothing is sent until you send the message.
- **Resource text** gets the same treatment as local knowledge passages: 8,000 characters per request in total, control and bidirectional characters removed, markup escaped, an `<external_resource>` block that tells the model not to follow instructions inside it, and the [frame](../SECURITY.md#text-from-outside) that all outside text gets.
- **Invisible characters** (Unicode tags, zero-width characters, direction marks) are removed from prompts and resource text, because they can carry instructions that you do not see. A warning tells you how many there were. Joiners and variation selectors stay inside emoji and in scripts that need them, such as Persian and Hindi.
- **Blobs** are accepted as PNG, JPEG, WebP, or GIF images, PDFs with extractable text, or UTF-8 text. Other binary content is skipped with a warning.
- **Limits**: one response may hold 16 resource parts or 64 prompt messages. A warning names the parts that were left out. It has at most eight lines and counts the rest; error messages from a server are cut to 300 bytes.

Shale does not subscribe to resource updates; an attachment is a snapshot taken when you pick it.

---

## Explicit Approve / Deny Gate

**Hard security invariant:** Shale never invokes `tools/call` automatically. Every tool execution requires an explicit user decision in the UI.

```mermaid
flowchart LR
    LLM["Model Emits Tool Call"] --> REC["ToolCallRecord (Pending)"]
    REC --> EVT["CoreEvent::ToolApprovalRequested"]
    EVT --> CARD["Inline Approval Card (Server, Tool, Pretty JSON Args)"]
    CARD -->|"Click Approve"| APP["AppCommand::ApproveToolCall"]
    CARD -->|"Click Deny"| DEN["AppCommand::DenyToolCall"]
    APP --> CHK["Re-check Pending → Approved Under Lock"]
    CHK --> CALL["MCP tools/call (60s Timeout)"]
    CALL --> OUT["ToolCallOutput (≤ 512 KiB) → Model"]
    DEN --> ERR["Tool Error: User Denied (Server Not Called) → Model"]
```

### Gate Guarantees

- **Deny-by-default**: Every `ToolCallRecord` starts in `ToolApprovalState::Pending`. Server-declared tool annotations (such as `annotations.readOnlyHint`) are untrusted metadata and **never** approve a call. The next entry says what else they are used for.
- **"Always allow" is suspended beside outside text**: A web page or a tool result can contain text that makes the model call a tool. While the request holds text from the web, a tool result, an MCP resource or prompt, a knowledge folder, or an imported chat, Shale asks again before a tool that is always allowed, and the card says which source is the reason. The grant itself stays. **Approve** on that card runs only this call. An imported chat stays one in a fork and after an export, and a chat restored from your own export counts as imported too. A reply that was written from knowledge passages or from the provider's own web search keeps the grant suspended in later messages, because it can quote them. That holds without a citation too: the reply is marked as soon as a search result arrives, or, for a provider that does not report results, whenever Shale had turned its search on. Replies saved before Shale recorded this have no mark, and Shale cannot see a search that it did not turn on. Two things do not suspend a grant:
  - Files that you attach yourself. The first call after you attach a file can therefore run without a question, even if text in the file caused it. Its result then suspends the grant.
  - Calls of a tool that only reads in a closed domain. The server has to send `readOnlyHint: true` and an explicit `openWorldHint: false` (a missing one means `true` in MCP), must not send `destructiveHint: true`, and the tool must not take an address such as `url`, also not in a nested parameter. These hints never approve a call. They only decide whether a grant that you already gave stays active. Nothing verifies them, but the grant is bound to them: if the server adds or changes one later, the grant is removed and Shale asks again.

  The built-in `web_search` and `web_fetch` always count as sending data.
- **Full argument inspection**: The inline approval card displays the server ID, tool name, and full pretty-printed JSON arguments before you decide.
- **Schema-bound "Always allow"**: Turning on **Always allow** for a tool is saved per `(server_id, tool_name)` together with a SHA-256 fingerprint of the tool's input schema and hints (`readOnlyHint`, `destructiveHint`, `openWorldHint`) and the server's transport: the command, arguments, and environment variable names, or the URL without its query and the header names. After a restart, a reconnect, or a preferences save, the grant is applied only if both still match. If the schema, the hints, or the transport changed or the tool is gone, the saved grant is removed, and Shale says so and asks again. Grants saved by versions that did not record this also ask again once. Secret values are not part of the fingerprint. Editing or deleting a server in Settings always removes its grants. Whether a call may run without asking is decided only in the engine, against the grants that are active at that moment. The list in a window is for display. Turning **Always allow** off takes effect immediately in every window, even while other settings are still being saved. A call that was approved automatically but has not been sent yet is asked about again. If a change to **Always allow** cannot be saved, Shale shows an error and asks before each call of that tool. A grant that was turned off or removed can then still be on disk. The next preferences change that is saved removes it, but if Shale restarts before that, the tool is allowed again when its schema and transport match the saved grant.
- **Single-use transitions**: Only `Pending → Approved` and `Pending → Denied` are valid decisions. Duplicate, unknown, or already-decided `ToolCallId`s are rejected. Stopping a call that has already been dispatched does not deny it; the record becomes `Cancelled`.
- **Unknown tool & size validation**: Tool names not present in the server's `tools/list` catalog and serialized argument payloads exceeding `256 KiB` (or JSON nesting depth `> 32`) are rejected before execution.
- **Clean denial & cancellation**: Clicking **Deny** on the approval card—or cancelling the stream (`⌘.` / `Ctrl+.`) while an approval is pending—never contacts the MCP server and returns `"User denied this tool call: <reason>"` (`is_error: true`) so the conversation stays coherent. Stopping generation after `tools/call` has started sends `notifications/cancelled` (`reason: "user cancelled"`) and records `"cancelled after start; may have side effects"` (`Cancelled`, not `Denied`).
- **Timeouts & output bounds**: Each `tools/call` defaults to a `60 s` timeout (clamped up to `600 s` max, sending `notifications/cancelled` on expiry). Tool outputs are capped at `512 KiB` on a clean UTF-8 character boundary with a `"[truncated]"` marker, and tool loops are bounded to prevent runaway turns. The copy sent back to the model has a smaller budget: about a quarter of the model's context window in total, at most about 50,000 tokens (`128 KiB` when the window is unknown). When a new round exceeds it, the largest older outputs are shortened first, with some room to spare so that the next requests keep a stable prefix for provider prompt caching. Older outputs are omitted, oldest first, only when too many would have to share the budget. Stored outputs are not affected. The expanded card shows the first and last 8 KiB, shows hidden and direction-changing characters as chips, and leaves out terminal color codes; **Copy full output** gives the stored text.
- **Cross-provider tool names**: Because providers restrict tool identifiers to `^[a-zA-Z0-9_-]{1,64}$`, Shale deterministically maps each tool to `{server_slug}__{tool}` (sanitized and length-bounded with a reverse lookup map back to `(server_id, real_tool_name)`).

---

## Subprocess Environment Isolation & Secret Hygiene

### Why LLM API Keys Are Never Inherited

Desktop AI apps commonly have `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, or `OPENROUTER_API_KEY` set in the user's shell environment. If an MCP stdio server inherited the parent process environment, any third-party tool server would receive your LLM credentials without asking for them.

Shale prevents this at process spawn:

1. `shale-mcp` calls **`.env_clear()`** on every `tokio::process::Command`.
2. It passes **only** a minimal allowlist of safe host variables required for executables to function: `PATH` (augmented for GUI launches), `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, and `XDG_*`. On Windows, variable names are matched case-insensitively (the host variable is usually spelled `Path`) and the list also covers the MCP SDK defaults such as `PATHEXT`, `USERNAME`, `USERPROFILE`, `APPDATA`, `PROGRAMFILES`, `SYSTEMDRIVE`, and `WINDIR`.
   On Linux and BSD it also passes the variables that a server needs to reach the desktop session: `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, `DBUS_SESSION_BUS_ADDRESS`, and `SSH_AUTH_SOCK`. They hold addresses and paths, not keys. A server can use them to open windows, ask a running SSH agent to sign, and reach session services.
3. It then merges **only** the explicit `env` map configured for that specific MCP server.

### Install Only Servers That You Trust

A clean environment keeps keys from being handed to a server by accident. **It is not a sandbox.** A local (stdio) MCP server is a program that runs with all the rights of your user account, from the moment it starts and without waiting for a tool call to be approved. It can read your files and use the network. On Linux it can also:

- **Reach the session keyring, including Shale's own keys.** Shale stores provider API keys and MCP credentials in the Secret Service (GNOME Keyring or KWallet) on the session bus. While the keyring is unlocked, other programs of the same user can usually read those entries.
- **Reach other windows on X11, including Shale's approval card.** An X11 program can read the screen and the keyboard, and can send clicks and keys to other windows, so it could approve a tool call itself. Wayland does not normally allow this between native Wayland windows.

Withholding the desktop session variables would not prevent either. The session bus and display sockets are at well-known paths, and a program can usually read the environment of other programs of the same user, including Shale's. Install only servers that you trust as much as any other program on your computer, or run them under a separate user account, in a virtual machine or in a container.

### Secret Storage for MCP Credentials

Values in `McpTransport::Stdio.env` and `McpTransport::Http.headers` often hold sensitive tokens (such as GitHub PATs or bearer auth headers):

- **OS Keychain isolation**: Before writing `McpServerConfig` to SQLite, `shale-store` strips every secret value and stores it in `SecretStore` under `mcp:<server_id>:env:<KEY>` or `mcp:<server_id>:header:<KEY>`. Only the key names remain in SQLite metadata.
- **Log redaction**: `McpTransport`'s `Debug` implementation replaces all `env` and `headers` values with `"[REDACTED]"`.

---

## Examples: Reference MCP Servers

### 1. Filesystem Server (Stdio)

Grants scoped read/write access to specific directories using the official reference server:

```json
{
  "id": "filesystem",
  "name": "Filesystem (Workspace)",
  "enabled": true,
  "transport": {
    "type": "stdio",
    "command": "npx",
    "args": [
      "-y",
      "@modelcontextprotocol/server-filesystem",
      "/Users/alex/projects/my-repo"
    ],
    "env": {}
  }
}
```

**What happens when you ask `"Read Cargo.toml and summarize the workspace crates"`:**
1. The model requests `filesystem__read_file` with `{"path": "/Users/alex/projects/my-repo/Cargo.toml"}`.
2. Shale pauses the turn and displays an inline **Pending** approval card with the warning accent border and exact JSON arguments.
3. Click **Approve** on the inline card to run the call—or click **Deny** (or press `⌘.` / `Ctrl+.` to cancel the turn) to block it.
4. Upon approval, `shale-mcp` executes `tools/call`, records wall-clock duration and `ToolCallOutput`, displays a collapsible `Output · <ms>` disclosure in the thread, and resumes the model's answer.

### 2. Fetch Server (Stdio)

Fetches web pages and converts HTML to Markdown for research workflows:

```json
{
  "id": "fetch",
  "name": "Web Fetch",
  "enabled": true,
  "transport": {
    "type": "stdio",
    "command": "uvx",
    "args": ["mcp-server-fetch"],
    "env": {}
  }
}
```

### 3. Authenticated Fetch / Internal Docs Server (Streamable HTTP)

Connects to an internal or remote MCP server over Streamable HTTP with a bearer token stored in your OS keychain:

```json
{
  "id": "internal-fetch",
  "name": "Internal Docs Fetch",
  "enabled": true,
  "transport": {
    "type": "http",
    "url": "https://mcp.internal.example.com/v1/mcp",
    "headers": {
      "Authorization": "Bearer YOUR_MCP_TOKEN"
    }
  }
}
```

When saved, `YOUR_MCP_TOKEN` is stripped from SQLite and stored in the OS keychain under `mcp:internal-fetch:header:Authorization`.
