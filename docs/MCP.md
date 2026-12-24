# Model Context Protocol (MCP)

Shale includes a native Rust MCP client (`shale-mcp`) supporting both **stdio** subprocess servers and **Streamable HTTP** endpoints. Every tool call is protected by a **deny-by-default approval gate** and strict **subprocess environment isolation**.

**Supported protocol revisions:** Shale speaks both protocol eras and detects which one a server implements.

| Era | Versions |
| --- | --- |
| Modern (stateless, no handshake) | `2026-07-28` |
| Legacy (`initialize` handshake) | requests `2025-11-25`; accepts `2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25` |

---

## Configuring MCP Servers

Manage servers from **Settings → MCP Servers** or toggle enabled servers per session from the right **Inspector** (`⌘I` / `Ctrl+I`). You can also import existing MCP server configurations directly in **Settings → MCP Servers** via one-click buttons for **Claude Desktop**, **Cursor**, **VS Code**, and **Zed**, or by entering a custom JSON path (**Import file** / **Settings → Data → Import External IDE / App Config**). Servers can also be bound to an [Assistant Preset](KEYBINDINGS.md#assistant-presets) via `AssistantPreset.enabled_mcp_servers`.

Importing never replaces a server you already have. If an imported server's id is taken, it is added under the next free id (`github` becomes `github-2`) and a warning names it. Imported servers never reuse stored secrets or saved **Always allow** approvals: an empty `env` or `headers` value means no secret. Importing an unchanged definition again adds nothing.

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
| Sessions (legacy) | Tracks `Mcp-Session-Id` and `MCP-Protocol-Version` headers after `initialize`; handles `202 Accepted` for notifications; re-initializes once on `404` expired session and then lists tools again. If that fails, for example during a server outage, the call reports that it was not carried out and the next call tries again. Sends `DELETE` on disconnect, also for a session that is still being opened |
| Dropped response streams (legacy) | Tracks SSE `id` and `retry`. If a response stream ends before the reply, waits `retry` (default `1 s`) and resumes with `GET` + `Last-Event-ID` until the reply arrives, the tool timeout fires, or the server is turned off. Failed attempts are repeated with growing, slightly random pauses of up to `5 s`. The request itself is never sent again. If the stream cannot be resumed, sends `notifications/cancelled` (`reason: "response lost"`) and reports that the call may still have taken effect. A `POST` or JSON body that breaks after the request was sent is reported the same way |
| Server stream (legacy) | After the handshake, if the server advertises `listChanged`, keeps a standalone `GET` event stream open for messages outside any request (`405`, or `404` from a server that still works, means not offered). Reconnects with backoff (up to `60 s`), `retry`, and `Last-Event-ID`, and starts a new session once a server that lost it is back; lists tools again when missed events cannot be replayed; closes before the session `DELETE` |
| Modern requests | Stateless: no session, `DELETE` or `notifications/cancelled` (closing the response cancels the request). Sends `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name` and, for tool parameters annotated with `x-mcp-header`, `Mcp-Param-*`; tools with an invalid annotation are hidden. These header names cannot be configured by hand. A broken response stream cannot be resumed. The specification then asks clients to send the request again with a new id. Shale does so for requests without side effects such as `tools/list`, but not for `tools/call`: you approved one call, and the lost one may have run. That call is reported as "may still have taken effect" |
| Unreachable server | Temporary failures in the background (no connection, timeout, `404`, `408`, `409`, `425`, `429`, `5xx` except `501` and `505`) are repeated with growing pauses, up to 12 attempts in about five minutes. Final ones (any other status such as `401` or `403`, or an unsupported version) are not repeated. After either, the server is shown as disconnected with the reason and what to do. Nothing is sent until the next tool call, which tries again, or until you turn the server off and on |
| Transport hygiene | Enforces `http://` or `https://` schemes, disables redirects (`redirect::Policy::none()`), and marks configured headers sensitive |

### Handshake & Tool Discovery

Shale first sends `server/discover` with its preferred modern version in `_meta`:

- **Modern server** (it returns its supported versions, or a recognized modern error): Shale picks the newest shared version and adds the version, client info and empty client capabilities to `_meta` on every request. There is no handshake.
- **Legacy server** (any other error, or no answer within 3 seconds): Shale falls back to the `initialize` handshake below. A stdio server that exits on the unknown request is restarted once and sent `initialize` first. A modern server that was only slow to start is recognized when it refuses `initialize`.
- **No shared version**: the connection fails with `server only supports protocol X`.

The result is remembered while the app runs, so a legacy server is probed only on its first connection. It is checked again if the server starts refusing `initialize` or the negotiated version. Over HTTP it is also checked when a request is refused in a way that a server of the other era could answer (`400`, or a JSON-RPC error from a modern server). If the server did change, Shale reconnects. A tool call that met the change is then reported as failed and not repeated, unless the server said that it refused the version (`-32022`).

The legacy handshake is:

1. Client sends `initialize` (`protocolVersion: "2025-11-25"`) and empty client capabilities (no unsolicited roots/sampling/elicitation).
2. Server responds with negotiated version and capabilities. If it instead refuses the version with an error, Shale tries once more with the newest shared version that the error lists in `data.supported`, or with `2025-03-26` if it lists none. Other errors are not retried.
3. Client sends `notifications/initialized`.
4. Server-to-client `ping` requests receive an immediate empty result; unsupported server requests receive JSON-RPC error `-32601` (`Method not found`) so servers never hang waiting for a reply.

In both eras, if the server advertises `capabilities.tools`, Shale paginates `tools/list` (`cursor` / `nextCursor`) and refreshes whenever the server emits `notifications/tools/list_changed`. Legacy servers send that notification unprompted. Modern servers send it only to subscribers, so if one advertises `tools.listChanged`, Shale keeps a `subscriptions/listen` request open. When the subscription ends, Shale opens a new one after 1 second (up to 60 seconds after repeated failures) and lists the tools again, because changes may have been missed. If it cannot be opened, the limits under "Unreachable server" apply, and the next successful request opens it again. Disconnecting closes it.

A modern server may answer `tools/call` with `input_required`. Shale resends the approved call, up to 3 times, if the server only wants its own `requestState` back. Requests for user input are not supported and are reported as a tool error.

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

- **Deny-by-default**: Every `ToolCallRecord` starts in `ToolApprovalState::Pending`. Server-declared tool annotations (such as `annotations.readOnlyHint`) are untrusted metadata and **never** auto-approve execution.
- **Full argument inspection**: The inline approval card displays the server ID, tool name, and full pretty-printed JSON arguments before you decide.
- **Single-use transitions**: Only `Pending → Approved` and `Pending → Denied` are valid decisions. Duplicate, unknown, or already-decided `ToolCallId`s are rejected. Stopping a call that has already been dispatched does not deny it; the record becomes `Cancelled`.
- **Unknown tool & size validation**: Tool names not present in the server's `tools/list` catalog and serialized argument payloads exceeding `256 KiB` (or JSON nesting depth `> 32`) are rejected before execution.
- **Clean denial & cancellation**: Clicking **Deny** on the approval card—or cancelling the stream (`⌘.` / `Ctrl+.`) while an approval is pending—never contacts the MCP server and returns `"User denied this tool call: <reason>"` (`is_error: true`) so the conversation stays coherent. Stopping generation after `tools/call` has started sends `notifications/cancelled` (`reason: "user cancelled"`) and records `"cancelled after start; may have side effects"` (`Cancelled`, not `Denied`).
- **Timeouts & output bounds**: Each `tools/call` defaults to a `60 s` timeout (clamped up to `600 s` max, sending `notifications/cancelled` on expiry). Tool outputs are capped at `512 KiB` on a clean UTF-8 character boundary with a `"[truncated]"` marker, and tool loops are bounded to prevent runaway turns. The copy sent back to the model has a smaller budget: about a quarter of the model's context window in total, at most about 50,000 tokens (`128 KiB` when the window is unknown). When a new round exceeds it, the largest older outputs are shortened first, with some room to spare so that the next requests keep a stable prefix for provider prompt caching. Older outputs are omitted, oldest first, only when too many would have to share the budget. Stored and displayed outputs are not affected.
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
