# Model Context Protocol (MCP)

Shale includes a native Rust MCP client (`shale-mcp`) supporting both **stdio** subprocess servers and **Streamable HTTP** endpoints. Every tool call is protected by a **deny-by-default approval gate** and strict **subprocess environment isolation**.

**Supported protocol revisions:** Requests `2025-11-25` during `initialize` and accepts `2024-11-05`, `2025-03-26`, `2025-06-18`, and `2025-11-25`.

---

## Configuring MCP Servers

Manage servers from **Settings → MCP Servers** or toggle enabled servers per session from the right **Inspector** (`⌘I` / `Ctrl+I`). You can also import existing MCP server configurations directly in **Settings → MCP Servers** via one-click buttons for **Claude Desktop**, **Cursor**, **VS Code**, and **Zed**, or by entering a custom JSON path (**Import file** / **Settings → Data → Import External IDE / App Config**). Servers can also be bound to an [Assistant Preset](KEYBINDINGS.md#assistant-presets) via `AssistantPreset.enabled_mcp_servers`.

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
| Lifecycle & shutdown | `.kill_on_drop(true)`; on disconnect closes `stdin`, waits up to `500 ms`, then explicitly kills and reaps the child |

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

1. Client sends `initialize` (`protocolVersion: "2025-11-25"`, `capabilities: {"elicitation": {"form": {}, "url": {}}}`). Roots and sampling are deprecated in the protocol and not offered.
2. Server responds with negotiated version and capabilities.
3. Client sends `notifications/initialized`.
4. If the server advertises `capabilities.tools`, Shale paginates `tools/list` (`cursor` / `nextCursor`) and automatically refreshes whenever the server emits `notifications/tools/list_changed`.
5. Server-to-client `ping` requests receive an immediate empty result; `elicitation/create` is shown to the user (see [Requests for User Input](#requests-for-user-input-elicitation)); unsupported server requests receive JSON-RPC error `-32601` (`Method not found`) so servers never hang waiting for a reply.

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
- **Timeouts & output bounds**: Each `tools/call` defaults to a `60 s` timeout (clamped up to `600 s` max, paused while a server waits for your input, sending `notifications/cancelled` on expiry). Tool outputs are capped at `512 KiB` on a clean UTF-8 character boundary with a `"[truncated]"` marker, and tool loops are bounded to prevent runaway turns.
- **Cross-provider tool names**: Because providers restrict tool identifiers to `^[a-zA-Z0-9_-]{1,64}$`, Shale deterministically maps each tool to `{server_slug}__{tool}` (sanitized and length-bounded with a reverse lookup map back to `(server_id, real_tool_name)`).

---

## Requests for User Input (Elicitation)

While an approved tool call runs, its server can ask you something: a confirmation, a missing parameter, or a sign-in on its website. Shale shows a card above the composer that names the server (by the name you gave it), the tool, and the conversation.

| Request | Card | Your options |
| --- | --- | --- |
| Form (`mode: "form"`) | The server's message and its fields: text, number, checkbox, single choice, or multiple choice. No fields means a plain confirmation. | **Submit** / **Accept**, **Decline**, **Cancel** |
| Link (`mode: "url"`) | The domain and the complete address, with a warning for Punycode domains, unencrypted pages, and numeric addresses. | **Open in browser**, **Decline**, **Cancel** |

- **Links never open by themselves.** Shale does not fetch or preview them. Only `http://` and `https://` links without embedded user names or passwords are accepted.
- **No secrets in forms.** Forms that ask you to type a password, API key, token, or card number are refused before you see them, as the protocol requires servers to use a link for those. The check looks at names and descriptions and can miss some wording, so forms with typed fields also show a warning.
- **Nothing is filled in from Shale.** Only defaults sent by the server itself appear in a form. Answers are not logged and are not stored by Shale, but the server may repeat them in its tool result.
- **Only during a tool call.** Requests at any other time are refused. A card disappears when its tool call ends, when you stop generation, or when the server withdraws it. A request without an answer is cancelled after 10 minutes.
- **Timeouts wait for you.** The tool call timeout is paused while a card is open.
- **Limits.** A server can ask up to 10 times per minute, and a form can have up to 32 fields.

Shale handles the three ways the protocol defines to ask: `elicitation/create` requests during a call, the `-32042` error that lists pages to visit first (`2025-11-25`), and `resultType: "input_required"` results (`2026-07-28`). For the last two, Shale calls the tool again with the same arguments once you are done, at most 10 times. The call you approved is repeated unchanged, so it does not ask for approval again.

---

## Subprocess Environment Isolation & Secret Hygiene

### Why LLM API Keys Are Never Inherited

Desktop AI apps commonly have `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, or `OPENROUTER_API_KEY` set in the user's shell environment. If an MCP stdio server inherited the parent process environment, any third-party tool server could silently read your LLM credentials.

Shale prevents this at process spawn:

1. `shale-mcp` calls **`.env_clear()`** on every `tokio::process::Command`.
2. It passes **only** a minimal allowlist of safe host variables required for executables to function: `PATH` (augmented for GUI launches), `HOME`, `USER`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, and `XDG_*`.
3. It then merges **only** the explicit `env` map configured for that specific MCP server.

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
