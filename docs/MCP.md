# Model Context Protocol (MCP)

Shale includes a native Rust MCP client (`shale-mcp`) supporting both **stdio** subprocess servers and **Streamable HTTP** endpoints. Every tool call goes through a **deny-by-default approval gate**, which asks you unless you chose [**Always allow**](#always-allow) for that tool. Local servers run with strict **subprocess environment isolation**.

**Supported protocol revisions:** Targets `2025-03-26` during `initialize` and accepts `2024-11-05`, `2025-03-26`, `2025-06-18`, and `2025-11-25`.

---

## Configuring MCP Servers

Manage servers from **Settings → MCP Servers** or turn a server on or off from the right **Inspector** (`⌘I` / `Ctrl+I`). Every MCP switch, including the MCP button in the composer that switches all servers, is global: it applies to all conversations and windows and is kept after a restart. Shale connects to every enabled server when it starts. You can also import existing MCP server configurations directly in **Settings → MCP Servers** via one-click buttons for **Claude Desktop**, **Cursor**, **VS Code**, and **Zed**, or by entering a custom JSON path (**Import file** / **Settings → Data → Import External IDE / App Config**). An [Assistant Preset](KEYBINDINGS.md#assistant-presets) can store a list of servers (`AssistantPreset.enabled_mcp_servers`), but that list has no effect yet: applying the preset neither enables nor limits any server ([#587](https://github.com/nkmohit/shale/issues/587)).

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
| Sessions | Tracks `Mcp-Session-Id` and `MCP-Protocol-Version` headers after `initialize`; handles `202 Accepted` for notifications; re-initializes once on `404` expired session; sends `DELETE` on disconnect |
| Transport hygiene | Enforces `http://` or `https://` schemes, disables redirects (`redirect::Policy::none()`), and marks configured headers sensitive |

### Handshake & Tool Discovery

Shale enforces the strict MCP initialization sequence:

1. Client sends `initialize` (`protocolVersion: "2025-03-26"`, empty client capabilities—no unsolicited roots/sampling/elicitation).
2. Server responds with negotiated version and capabilities.
3. Client sends `notifications/initialized`.
4. If the server advertises `capabilities.tools`, Shale paginates `tools/list` (`cursor` / `nextCursor`) and automatically refreshes whenever the server emits `notifications/tools/list_changed`.
5. Server-to-client `ping` requests receive an immediate empty result; unsupported server requests receive JSON-RPC error `-32601` (`Method not found`) so servers never hang waiting for a reply.

---

## Explicit Approve / Deny Gate

By default, Shale never invokes `tools/call` without your decision. The one exception is a tool that you marked **Always allow**: its calls run without a prompt (see [Always Allow](#always-allow)). The diagram shows the default path.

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

- **Deny-by-default**: Every `ToolCallRecord` starts in `ToolApprovalState::Pending`, unless you chose **Always allow** for that tool. Server-declared tool annotations (such as `annotations.readOnlyHint`) are untrusted metadata and **never** auto-approve execution.
- **Full argument inspection**: The inline approval card displays the server ID, tool name, and full pretty-printed JSON arguments before you decide.
- **Single-use transitions**: Only `Pending → Approved` and `Pending → Denied` are valid decisions. Duplicate, unknown, or already-decided `ToolCallId`s are rejected. Stopping a call that has already been dispatched does not deny it; the record becomes `Cancelled`.
- **Unknown tool & size validation**: Tool names not present in the server's `tools/list` catalog and serialized argument payloads exceeding `256 KiB` (or JSON nesting depth `> 32`) are rejected before execution.
- **Clean denial & cancellation**: Clicking **Deny** on the approval card—or cancelling the stream (`⌘.` / `Ctrl+.`) while an approval is pending—never contacts the MCP server and returns `"User denied this tool call: <reason>"` (`is_error: true`) so the conversation stays coherent. Stopping generation after `tools/call` has started sends `notifications/cancelled` (`reason: "user cancelled"`) and records `"cancelled after start; may have side effects"` (`Cancelled`, not `Denied`).
- **Timeouts & output bounds**: Each `tools/call` defaults to a `60 s` timeout (clamped up to `600 s` max, sending `notifications/cancelled` on expiry). Tool outputs are capped at `512 KiB` on a clean UTF-8 character boundary with a `"[truncated]"` marker, and tool loops are bounded to prevent runaway turns. The copy sent back to the model has a smaller budget: about a quarter of the model's context window in total, at most about 50,000 tokens (`128 KiB` when the window is unknown). When a new round exceeds it, the largest older outputs are shortened first, with some room to spare so that the next requests keep a stable prefix for provider prompt caching. Older outputs are omitted, oldest first, only when too many would have to share the budget. Stored and displayed outputs are not affected.
- **Cross-provider tool names**: Because providers restrict tool identifiers to `^[a-zA-Z0-9_-]{1,64}$`, Shale deterministically maps each tool to `{server_slug}__{tool}` (sanitized and length-bounded with a reverse lookup map back to `(server_id, real_tool_name)`).

### Always Allow

The approval card has an **Always allow server/tool** switch. While it is on, calls to that tool of that server run without a card, whatever their arguments are. Use it only for tools whose every possible call is harmless.

- **The switch saves at once.** The grant does not wait for **Approve**. If you turn the switch on and then click **Deny** or stop the reply, that call does not run, but later calls do ([#608](https://github.com/nkmohit/shale/issues/608)).
- **Grants persist.** They are stored with the preferences and apply to all conversations, also after a restart. Turning a server off and on again keeps them.
- **A grant covers one tool name of one server.** A tool with the same name on another server still asks.
- **A changed tool may still run without asking.** While Shale is running, the gate drops a grant when the tool disappears or its input schema changes. The saved grant stays, though. An open window still answers the next request from it, and after a restart or reconnect it applies to whatever schema the server then reports ([#609](https://github.com/nkmohit/shale/issues/609), [#430](https://github.com/nkmohit/shale/issues/430)). Grant **Always allow** only on servers whose updates you trust.
- **Revoking.** There is no list of grants in Settings yet ([#468](https://github.com/nkmohit/shale/issues/468)), and the switch is shown only on a card that waits for you. To remove all grants of a server, open it in **Settings → MCP Servers → Edit** and save it, or delete it. Then restart Shale: until the restart, changing the monthly budget can bring removed grants back ([#570](https://github.com/nkmohit/shale/issues/570)). To stop the calls right away, turn the server off.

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
2. Unless you chose **Always allow** for this tool, Shale pauses the turn and displays an inline **Pending** approval card with the warning accent border and exact JSON arguments.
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
