# Model Context Protocol (MCP)

Shale includes a native Rust MCP client (`shale-mcp`) supporting both **stdio** subprocess servers and **Streamable HTTP** endpoints. Every tool call goes through a **deny-by-default approval gate**, which asks you unless you chose [**Always allow**](#always-allow) for that tool. Local servers run with strict **subprocess environment isolation**.

**Supported protocol revisions:** Shale speaks both protocol eras and detects which one a server implements.

| Era | Versions |
| --- | --- |
| Modern (stateless, no handshake) | `2026-07-28` |
| Legacy (`initialize` handshake) | requests `2025-11-25`; accepts `2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25` |

---

## Configuring MCP Servers

Manage servers from **Settings → MCP Servers** or turn a server on or off from the right **Inspector** (`⌘I` / `Ctrl+I`). Every MCP switch is global: it applies to all conversations and windows and is kept after a restart. This includes the MCP button in the composer. It turns every enabled server off. If you turn the button on again, the servers that it turned off come back, also after a restart or from another window. Servers that you switched, edited or deleted since are left alone. If there is nothing to bring back, the button opens the list of servers. An assistant preset can [limit the tools of a chat to some servers](#binding-servers-to-a-preset). Shale connects to every enabled server when it starts, except in a Quick Ask launch (`--quick-ask`). You can also import existing MCP server configurations directly in **Settings → MCP Servers** via one-click buttons for **Claude Desktop**, **Cursor**, **VS Code**, and **Zed**, or by entering the path of a JSON file or a Continue YAML file (**Import file** / **Settings → Data → Import External IDE / App Config**).

An import reads each entry on its own and ends with a notification that lists what needs your attention:

| Source entry | Result |
| --- | --- |
| Invalid or unsupported entry, or a Zed extension server (`settings` only) | Skipped with a warning; the other entries are imported. If no entry can be imported, the import fails with the reasons |
| `"type": "sse"` (legacy HTTP+SSE transport) | Imported disabled with a warning, because Shale supports only Streamable HTTP |
| Env var or header containing `${input:…}`, `${env:…}`, or any other `${…}` | Left unset with a warning that names it; enter the real value in Shale |
| `args` containing `${NAME}`, where the entry's own `env` defines `NAME` | Kept as is and imported enabled: the server expands it from its environment, as `mcp-remote` does for `--header "Authorization: Bearer ${AUTH_TOKEN}"` |
| `args` containing any other `${…}`, such as `${workspaceFolder}` or `${PORT:-80}`, or `command` containing any `${…}` | Imported disabled with a warning that names it. If a shell in this command expands it, you can enable the server as it is. Otherwise correct paths before enabling, and put secrets in env vars: other processes can read `args` |
| `url` containing `${…}` | Skipped with a warning |
| Any MCP server from a Continue file | Imported turned off. These files can be part of a cloned repository, so check what a server runs before you enable it |
| Continue MCP server with a `${{ … }}` template in `command` or `args` | Skipped with a warning, because only Continue can resolve it |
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

> In the Flatpak, stdio servers that need programs from your system, such as `npx`, `uvx` or `docker`, do not work. See [Limits of the Flatpak](INSTALL_LINUX.md#limits-of-the-flatpak).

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
| Address policy | Blocks metadata, link-local, CGNAT, reserved, and IPv6 transition addresses in the URL and after DNS resolution. `localhost` and `*.localhost` must resolve to loopback; any other hostname must not. Use `localhost` or a loopback IP for a server on this machine. If `HTTPS_PROXY`, `ALL_PROXY`, or the OS settings name a proxy by hostname, only that hostname may also be on loopback; the server's address is still checked before the request is sent to the proxy. Importing a config skips servers whose URL is refused and imports the rest |
| Proxies & certificates | Same rules as providers: environment or OS proxy settings, and OS-trusted CAs. Loopback servers and servers on your own network (private IP addresses, `.local` and `.lan` names, and hostnames without a dot) are always dialed directly. A dotted name that resolves to a private address goes through the proxy unless `NO_PROXY` or the bypass list of the OS covers it. A proxy change applies when the server reconnects. See [Proxies & Certificate Trust](PROVIDERS.md#proxies--certificate-trust) |

### Signing In to Remote Servers (OAuth 2.1)

Many hosted servers only accept tokens issued through the [MCP Authorization](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization) flow. Add such a server with its URL and no `Authorization` header. When it answers `401`, its row in **Settings → MCP Servers** shows **Sign in**. Clicking it opens your browser; when you return, the row shows the account and the server connects.

| Step | Behavior |
| --- | --- |
| Discovery | Reads `resource_metadata` from `WWW-Authenticate`, or else probes `/.well-known/oauth-protected-resource`. Then loads RFC 8414 or OpenID Connect metadata. The `resource` must be the server URL; only a document at the root well-known path may name the whole origin. The `issuer` must match exactly, and PKCE `S256` must be advertised |
| Client identity | Your own **OAuth client ID** if you entered one, else a Client ID Metadata Document, else Dynamic Client Registration with `application_type: native` |
| Authorization | Authorization code with PKCE, a random `state`, the `resource` parameter, and a listener on `http://127.0.0.1:<random port>/callback` that takes one answer and closes after five minutes at most. `iss` is checked before the code is used |
| Refresh | Shortly before expiry and once after a `401`. Only `invalid_grant`, `invalid_client`, or `unauthorized_client` ends the sign-in; after any other error Shale keeps it and tries again on the next request |
| More permission | A `403 insufficient_scope` fails that call and shows **Sign in** again. The new request keeps earlier scopes and adds the requested ones |
| Sign out | Deletes the tokens from the keychain and disconnects. It does not revoke them at the provider |

Shale never opens the browser on its own: a server can only make the button appear. A configured `Authorization` header always wins and turns this flow off.

**Where a server may send Shale.** Every URL in this flow comes from the server. A server on the public internet cannot name a loopback or private address, and one on a private network cannot name loopback. Shale decides which kind a server is by the address that answered with `401`, and checks each address again when it connects. Behind a proxy that address is unknown, so the rule for public servers applies: signing in to a server on your own network then needs `NO_PROXY` or the bypass list of the OS. The proxy itself may be on any network.

**Check where you sign in.** A server can name the sign-in page of another service, for example one where you already have an account. If that service ignores the `resource` parameter, the token it issues also works there, and the MCP server receives it. When the page is on another host, the server's row names both before the browser opens. Cancel the sign-in if you do not trust the server with that account.

**Registering a client yourself.** If a provider needs a pre-registered client, create a public (native) client with the redirect URI `http://127.0.0.1:47391/callback` and enter its ID in the server form. This is the only sign-in that uses a fixed port, because providers want the URI in advance. Shale uses a random free port if it is taken. Client secrets are not supported here. The ID is tied to the first authorization server it works with.

**Client ID Metadata Document.** This method needs a document hosted at a stable HTTPS URL, so it is off unless a build sets `SHALE_OAUTH_CLIENT_METADATA_URL` at compile time. The document must repeat its own URL as `client_id`:

```json
{
  "client_id": "https://example.com/shale/client-metadata.json",
  "client_name": "Shale",
  "client_uri": "https://github.com/nkmohit/shale",
  "redirect_uris": ["http://127.0.0.1/callback"],
  "grant_types": ["authorization_code", "refresh_token"],
  "response_types": ["code"],
  "token_endpoint_auth_method": "none",
  "application_type": "native"
}
```

### Handshake & Tool Discovery

Shale first sends `server/discover` with its preferred modern version in `_meta`:

- **Modern server** (it returns its supported versions, or a recognized modern error): Shale picks the newest shared version and adds the version, client info and client capabilities to `_meta` on every request. There is no handshake.
- **Legacy server** (any other error, or no answer within 3 seconds): Shale falls back to the `initialize` handshake below. A stdio server that exits on the unknown request is restarted once and sent `initialize` first. A modern server that was only slow to start is recognized when it refuses `initialize`.
- **No shared version**: the connection fails with `server only supports protocol X`.

The result is remembered while the app runs, so a legacy server is probed only on its first connection. It is checked again if the server starts refusing `initialize` or the negotiated version. Over HTTP it is also checked when a request is refused in a way that a server of the other era could answer (`400`, or a JSON-RPC error from a modern server). If the server did change, Shale reconnects. A tool call that met the change is then reported as failed and not repeated, unless the server said that it refused the version (`-32022`).

The legacy handshake is:

1. Client sends `initialize` (`protocolVersion: "2025-11-25"`) and its client capabilities.
2. Server responds with negotiated version and capabilities. If it instead refuses the version with an error, Shale tries once more with the newest shared version that the error lists in `data.supported`, or with `2025-03-26` if it lists none. Other errors are not retried.
3. Client sends `notifications/initialized`.
4. Server-to-client `ping` requests receive an immediate empty result; `elicitation/create` is shown to the user (see [Requests for User Input](#requests-for-user-input-elicitation)); unsupported server requests receive JSON-RPC error `-32601` (`Method not found`) so servers never hang waiting for a reply.

In both eras the client capabilities are `{"elicitation": {"form": {}, "url": {}}}`. Roots and sampling are deprecated in the protocol and not offered.

In both eras, if the server advertises `capabilities.tools`, Shale paginates `tools/list` (`cursor` / `nextCursor`) and refreshes whenever the server emits `notifications/tools/list_changed`. Legacy servers send that notification unprompted. Modern servers send it only to subscribers, so if one advertises `listChanged` for tools, prompts or resources, Shale keeps a `subscriptions/listen` request open. When the subscription ends, Shale opens a new one after 1 second (up to 60 seconds after repeated failures) and reads the lists again, because changes may have been missed. If it cannot be opened, the limits under "Unreachable server" apply, and the next successful request opens it again. Disconnecting closes it.

If the server advertises `capabilities.prompts` or `capabilities.resources`, Shale lists `prompts/list`, `resources/list`, and `resources/templates/list` in the background with the same pagination and byte caps, and refreshes each one on its `list_changed` notification. A slow or failing list never blocks the connection. A failed list shows as `list error` next to the server, with the reason in **Settings → MCP Servers**.

A modern server may answer `tools/call` with `input_required`. Shale resends the approved call, up to 3 times, if the server only wants its own `requestState` back. If it asks for input, Shale shows the questions first (see [Requests for User Input](#requests-for-user-input-elicitation)).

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

### Turning Tools Off

Tool definitions are sent with every message and can fill much of a small context window. To leave them out while the servers stay connected, turn off **Send tools to the model** under **MCP Servers** in the Inspector, or set **Tools** to **Off** in an assistant preset. Activating a preset applies its setting. The composer shows how many tools are not sent. The built-in [web search](WEB_SEARCH.md) tools are left out as well, and a notification says so.

Tools are also left out for [models that cannot use them](PROVIDERS.md#model-capabilities-of-local-runtimes).

---

## Binding Servers to a Preset

An [Assistant Preset](KEYBINDINGS.md#assistant-presets) can limit which servers a chat may use. Select them under **Settings → Presets → Bound MCP servers** (`AssistantPreset.enabled_mcp_servers`):

- **No server selected** (every built-in preset): the preset sets no limit, and the model gets the tools of every enabled server.
- **One or more servers selected**: the model gets only the tools of those servers. Shale checks again after a call is approved and before it is sent, so a server that you unbind while a reply is running is not called, even if the tool has an **Always allow** grant.
- **A selected server that you later delete** still counts. The preset does not fall back to the other servers until you unbind the deleted one.

The limit covers tools only: prompts and resources are sent only when you pick them, from any enabled server. The preset that is active when you send the message applies to the whole reply. With no active preset, every enabled server is available, and Shale shows a notice when deleting the active preset ends a limit. **Reset Built-ins** keeps the bound servers and shortcuts of your presets. The built-in web tools are not part of a binding and follow the web search switch. Arena and Quick Ask answers do not use MCP tools. A Quick Ask prompt that continues as a chat follows the active preset.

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
    CALL --> OUT["ToolCallOutput (text ≤ 512 KiB, verified images) → Model"]
    DEN --> ERR["Tool Error: User Denied (Server Not Called) → Model"]
```

### Gate Guarantees

- **Deny-by-default**: Every `ToolCallRecord` starts in `ToolApprovalState::Pending`, unless you chose **Always allow** for that tool. Server-declared tool annotations (such as `annotations.readOnlyHint`) are untrusted metadata and **never** approve a call. The next entry says what else they are used for.
- **"Always allow" is suspended beside outside text**: A web page or a tool result can contain text that makes the model call a tool. While the request holds text from the web, a tool result, an MCP resource or prompt, a knowledge folder, or an imported chat, Shale asks again before a tool that is always allowed, and the card says which source is the reason. The grant itself stays. **Approve** on that card runs only this call. An imported chat stays one in a fork and after an export, and a chat restored from your own export counts as imported too. A reply that was written from knowledge passages or from the provider's own web search keeps the grant suspended in later messages, because it can quote them. That holds without a citation too: the reply is marked as soon as a search result arrives, or, for a provider that does not report results, whenever Shale had turned its search on. Replies saved before Shale recorded this have no mark, and Shale cannot see a search that it did not turn on. Two things do not suspend a grant:
  - Files that you attach yourself. The first call after you attach a file can therefore run without a question, even if text in the file caused it. Its result then suspends the grant.
  - Calls of a tool that only reads in a closed domain. The server has to send `readOnlyHint: true` and an explicit `openWorldHint: false` (a missing one means `true` in MCP), must not send `destructiveHint: true`, and the tool must not take an address such as `url`, also not in a nested parameter. These hints never approve a call. They only decide whether a grant that you already gave stays active. Nothing verifies them, but the grant is bound to them: if the server adds or changes one later, the grant is removed and Shale asks again.

  The built-in `web_search` and `web_fetch` always count as sending data.
- **Server-reported hints**: While a call is pending, the card shows the tool's `title` next to its raw name and badges taken from its annotations: **Destructive** (`destructiveHint: true`, or `readOnlyHint: false` without an explicit `destructiveHint: false`), **Read-only** and **Open-world**. A destructive tool also gets a danger-colored border. If a tool claims to be both read-only and destructive, only the warning is shown. The card marks all of this as reported by the server and not verified. A tool without annotations gets no badge, which does not mean that it is safe.
- **Output schema validation**: If a tool declares an `outputSchema`, Shale checks `structuredContent` against it. A result that does not conform is marked as an error, with a note that the tool did run, and its content is kept. References to other documents are never fetched, and evaluation has a fixed step budget. A result that cannot be fully checked within these limits, or whose `structuredContent` is missing or `null`, is passed on unchanged and logged as unverified. An `outputSchema` over the size or depth limit is ignored, and so is one that no longer fits the total limit for the tool list of a server. The tool itself stays available.
- **Full argument inspection**: The inline approval card displays the server ID, tool name, any server-reported title and hints, and full pretty-printed JSON arguments before you decide.
- **Reviewing and revoking `Always allow`**: You can let one tool of one server run without asking by turning on **Always allow** on its approval card or under **Settings → MCP Servers → Permissions**. That list shows each tool with the title and hints that the server reports, and **Definition** unfolds exactly what the grant is for; a very long one is shortened there, and **Copy** takes the whole text. If the tool changed since the list was drawn, Shale refuses the grant and says so. The same place sets a tool back to **Ask** or revokes all grants of a server, also while the server is off. If a tool asks again but this could not be saved, its row says so, and **Ask** tries to save it again. Calls that ran on a grant carry an **auto-approved** chip with a **Stop auto-approving** button in the thread. The grants of the built-in web tools are in the **Web Search** settings card.
- **Definition-bound "Always allow"**: Turning on **Always allow** for a tool is saved per `(server_id, tool_name)` together with a SHA-256 fingerprint of the tool's definition and the server's transport. The definition is the input schema, title, annotations (the hints `readOnlyHint`, `destructiveHint` and `openWorldHint`) and output schema. The transport is the command, arguments, and environment variable names, or the URL without its query and the header names. If the server changes any part of the definition while it is connected, the grant is revoked and Shale asks again. After a restart, a reconnect, or a preferences save, the grant is applied only if both still match. If the definition or the transport changed or the tool is gone, the saved grant is removed, and Shale says so and asks again. Grants saved by versions that did not record all of this also ask again once. The grant is for the definition that the card showed: if the tool changed just before the click, Shale does not turn **Always allow** on and says so. Secret values are not part of the fingerprint. Editing or deleting a server in Settings always removes its grants. Whether a call may run without asking is decided only in the engine, against the grants that are active at that moment. The list in a window is for display. Turning **Always allow** off takes effect immediately in every window, even while other settings are still being saved. A call that was approved automatically but has not been sent yet is asked about again. If a change to **Always allow** cannot be saved, Shale shows an error and asks before each call of that tool. A grant that was turned off or removed can then still be on disk. The next preferences change that is saved removes it, but if Shale restarts before that, the tool is allowed again when its definition and transport match the saved grant.
- **Visible from anywhere**: A conversation with a waiting tool is marked in the sidebar until you decide. If you are looking at something else, one notice names the conversation, and its **Review** button opens the approval card. The notice never approves a call and shows neither the tool nor its arguments. With **Settings → General → System notifications** on (off by default), Shale also posts a system notification while another app is in front.
- **Single-use transitions**: Only `Pending → Approved` and `Pending → Denied` are valid decisions. Duplicate, unknown, or already-decided `ToolCallId`s are rejected. Stopping a call that has already been dispatched does not deny it; the record becomes `Cancelled`.
- **Unknown tool & size validation**: Tool names not present in the server's `tools/list` catalog and serialized argument payloads exceeding `256 KiB` (or JSON nesting depth `> 32`) are rejected before execution.
- **Clean denial & cancellation**: Clicking **Deny** on the approval card—or cancelling the stream (`⌘.` / `Ctrl+.`) while an approval is pending—never contacts the MCP server and returns `"User denied this tool call: <reason>"` (`is_error: true`) so the conversation stays coherent. Stopping generation after `tools/call` has started sends `notifications/cancelled` (`reason: "user cancelled"`) and records `"cancelled after start; may have side effects"` (`Cancelled`, not `Denied`).
- **Timeouts & output bounds**: Each `tools/call` defaults to a `60 s` timeout (clamped up to `600 s` max, paused while a server waits for your input, sending `notifications/cancelled` on expiry). Tool outputs are capped at `512 KiB` on a clean UTF-8 character boundary with a `"[truncated]"` marker, and tool loops are bounded to prevent runaway turns. The copy sent back to the model has a smaller budget: about a quarter of the model's context window in total, at most about 50,000 tokens (`128 KiB` when the window is unknown). When a new round exceeds it, the largest older outputs are shortened first, with some room to spare so that the next requests keep a stable prefix for provider prompt caching. Older outputs are omitted, oldest first, only when too many would have to share the budget. Tool messages of imported chats, which are sent as quoted text, share this budget, counted with their framing and escaping; those that do not fit are replaced by one notice. Stored outputs are not affected. The expanded card shows the first and last 8 KiB, shows hidden and direction-changing characters as chips, and leaves out terminal color codes; **Copy full output** gives the stored text.
- **Images and audio**: Image results are shown in the tool card and sent to models that accept images. The type is read from the image bytes (PNG, JPEG, WebP, or GIF), never from the server's declared MIME type. Limits: 8 images per call, 20 MiB and 40 megapixels per image, and 20 MiB of images stored per message, where the oldest are removed first. A request carries the newest 16 tool images, up to 12 MiB of base64, or less when attached images already use much of the provider's request limit. Before an image is stored, shown, or sent, it is treated like an attached one: private metadata is removed, damaged images are refused, and images over the limits of the providers are made smaller. Images also count in the tool output budget, with up to 1,600 tokens each. A request that the provider refuses because of tool images is sent once more without them. A notification says when a model did not get an image. The tool card keeps only a small copy of each image in memory and shows up to 32 images per message. The 4 MiB cap on a single MCP message applies before these limits. Models without vision, and any image that is not sent, get a text description such as `[image: image/png, 1280x720, 23456 bytes]`. Audio is described in text only.
- **Cross-provider tool names**: Because providers restrict tool identifiers to `^[a-zA-Z0-9_-]{1,64}$`, Shale deterministically maps each tool to `{server_slug}__{tool}` (sanitized and length-bounded with a reverse lookup map back to `(server_id, real_tool_name)`).

### Always Allow

The approval card has an **Always allow server/tool** switch. While it is on, calls to that tool of that server run without a card, whatever their arguments are, unless the chat holds text from outside (see "suspended beside outside text" under [Gate Guarantees](#gate-guarantees)). Use it only for tools whose every possible call is harmless.

- **The switch saves at once.** The grant does not wait for **Approve**. If you turn the switch on and then click **Deny** or stop the reply, that call does not run, but later calls do ([#608](https://github.com/nkmohit/shale/issues/608)).
- **Grants persist.** They are stored with the preferences and apply to all conversations, also after a restart. Turning a server off and on again keeps them if the tool and the server are still the same.
- **A grant covers one tool name of one server.** A tool with the same name on another server still asks.
- **A changed tool asks again.** If the definition of the tool (input schema, title, annotations or output schema) changes or the tool disappears, Shale removes the grant and tells you. "Definition-bound" under [Gate Guarantees](#gate-guarantees) has the details. Shale does not compare the description of the tool, and it cannot see what the tool does. A tool that changes its behavior behind the same definition still runs without asking, so grant **Always allow** only on servers whose updates you trust.
- **Revoking.** **Settings → MCP Servers → Permissions** lists every tool with its grant and sets one back to **Ask**, or revokes all grants of a server. Editing or deleting a server removes its grants too. To stop the calls right away, turn the server off. The built-in [web tools](WEB_SEARCH.md) have their own **Ask every time** button in the Web Search settings card.

---

## Requests for User Input (Elicitation)

While an approved tool call runs, its server can ask you something: a confirmation, a missing parameter, or a sign-in on its website. Shale shows a card above the composer that names the server (by the name you gave it), the tool, and the conversation.

| Request | Card | Your options |
| --- | --- | --- |
| Form (`mode: "form"`) | The server's message and its fields: text, number, checkbox, single choice, or multiple choice. No fields means a plain confirmation. | **Submit** / **Accept**, **Decline**, **Cancel** |
| Link (`mode: "url"`) | The domain and the complete address, with a warning for Punycode domains, unencrypted pages, numeric addresses, and addresses on your own computer or network. | **Open in browser**, **Decline**, **Cancel** |

- **Nobody answers for you.** A card takes no answer in the first half second after it appears, and only from a press that both began and ended on it. A double click or a held key therefore never answers the next question. The card you are reading stays until it is answered or withdrawn, even if another question arrives.
- **What matters stays in view.** The server's name, the domain, the complete address and every warning stay outside the part that scrolls. **Open in browser** works only while all of them fit on screen. If the window is too small, the card says so.
- **Links never open by themselves.** Shale does not fetch or preview them. Only `http://` and `https://` links without embedded user names or passwords are accepted. A link to your own computer or your own network gets a warning.
- **No secrets in forms.** Forms that ask you to type a password, API key, token, code, or card details are refused before you see them, as the protocol requires servers to use a link for those. Shale tells you when it refuses one. The check looks at names, descriptions, patterns and defaults and can miss some wording, so forms with typed fields also show a warning.
- **Nothing is filled in from Shale.** Only defaults sent by the server itself appear in a form. Shale does not store your answers or write them to its log, but the server may repeat them in its tool result, which is stored in the chat and sent to the model. After you answered a form, Shale also keeps the server's own output and the text of its errors out of the log.
- **Only during a tool call.** Requests at any other time are refused. A card disappears when its tool call ends, when you stop generation, delete the chat, or turn off or remove the server, or when the server withdraws the request. If several calls run on one server at once, a request over stdio, or on the HTTP `GET` stream, does not say which of them it belongs to. Its card then stays until all calls that were running when it arrived have ended, even if you stop only one of them. A request without an answer is cancelled 10 minutes after it was first shown.
- **Timeouts wait for you.** The tool call timeout is paused while a card is open.
- **Limits.** A server can have 3 questions open and ask up to 10 times per minute. Shale declines the rest with an error. A form can have up to 32 fields.
- **Keyboard.** `F6` / `Shift+F6` move the focus to the card. While it is there, `Cmd+Enter` / `Ctrl+Enter` submits the form. From a card, the shortcut never sends the message in the composer, approves a tool call, or opens a link. If the last card ends while the focus is on it, the shortcuts to send, approve and deny do nothing for half a second, and a key that you still hold does nothing at all. They work again when you press them anew after that, or as soon as you move the focus.

Shale handles the three ways the protocol defines to ask: `elicitation/create` requests during a call, the `-32042` error that lists pages to visit first (`2025-11-25`), and `resultType: "input_required"` results (`2026-07-28`). For the last two, Shale calls the tool again with the same arguments once you are done, at most 10 times. The call you approved is repeated unchanged, so it does not ask for approval again.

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

Values in `McpTransport::Stdio.env` and `McpTransport::Http.headers` often hold sensitive tokens (such as GitHub PATs or bearer auth headers). Some servers also take credentials in their arguments or URL:

- **OS Keychain isolation**: Before writing `McpServerConfig` to SQLite, `shale-store` strips every env value, header value, and URL query string and stores it in `SecretStore` under `mcp:<server_id>:env:<KEY>`, `mcp:<server_id>:header:<KEY>`, or `mcp:<server_id>:url:query`. Only the key names remain in SQLite metadata. A header or query entered when the server got a new host is stored under that name followed by `:<id>`, with a random `<id>` that is kept in SQLite.
- **OAuth credentials**: Tokens and client registrations are stored only in `SecretStore`, under `mcp:<server_id>:oauth:tokens:<issuer>` and `mcp:<server_id>:oauth:client:<issuer>`; SQLite only records which of them exist, and your OAuth client ID. So a server can be deleted completely even while the keychain has not answered yet. A sign-in stored there is used as soon as it answers. They are never used with another issuer or server URL, and deleting the server deletes them.
- **Arguments and URL paths**: Shale recognizes connection strings with a user or password (`postgresql://user:pass@host/db`, `host=db password=...`), flags, variables and JSON fields named like a credential (`--api-key VALUE`, `--token=VALUE`, `-e GITHUB_TOKEN=VALUE`, `--header "Authorization: ..."`), common vendor token formats, and token-like URL path segments (`/s/<secret>/mcp`). Package sources such as `git+https://github.com/org/repo@v1.2.0`, and references such as `Bearer ${TOKEN}`, are not credentials. The full argument goes to `mcp:<server_id>:arg:<id>` and the full URL to `mcp:<server_id>:url:path:<id>`. The random `<id>` is kept in SQLite in place of the credential, so a server never gets a credential that was saved for another argument or host. The settings screen shows a placeholder such as `postgresql://[REDACTED:2]@host/db`.
- **Editing**: Leave a placeholder as it is to keep the stored credential. If you change its flag or the text around it, for example the host, enter the full value again.
- **Another server**: Saved credentials are never used for another server, because that would hand them to a different recipient. If you change the scheme, host or port of a URL, Shale saves and sends nothing until you have entered the headers, the URL query and a secret in the URL path again, or removed them. The same applies to env vars and credentials in arguments when the command or an argument of a local server changes. Shale cannot know what each argument means, so it asks too often rather than too rarely. An address in an env var is not compared, see **Limits** below. Only these changes do not count:
    - a whole number of up to 7 digits, `true` or `false` as the value of a named option, except for a port (a name that ends with `port`, or has one letter such as `-p`)
    - the value of `log-level`, `loglevel` or `log-format`, if it consists of letters and digits
    - the switches `-y`, `--yes`, `-v`, `--verbose`, `-q` and `--quiet`
    - a recognized credential itself, with its flag
    - the version of the package that `npx`, `uvx`, `bunx` or `pnpx` starts, such as `@1.2.3`
- **Sessions without the keychain**: Values entered in such a session are lost when Shale exits. A credential in an argument or URL path then has to be entered again. The same goes for headers and URL queries if the server got a new host; otherwise an env var, header or query has its earlier value again. Saved credentials that the session could not read stay in the keychain, but if you replace or delete one there, its old entry can remain unused in the keychain.
- **Existing servers**: Credentials that earlier versions saved in arguments or URL paths move to the keychain at startup. If the keychain is unavailable, they stay in the database, Shale shows a warning, and the next start tries again. Moving a credential overwrites its current row only. If you edited or deleted a server before the update, the earlier text can remain in unused space of the database file, and existing backups or copies of the database keep what they contain. If such a credential matters, replace it at its provider, so that the old one stops working, and delete backups that you no longer need. A saved **Always allow** for a server with such a credential asks again once after the update.
- **Log redaction**: `McpTransport`'s `Debug` implementation masks all of the values above. Configured credentials are also removed from server stderr, error messages, failed tool calls (JSON-RPC errors and results with `isError`), non-JSON stdout previews, and `notifications/message` log entries, which are limited to 1 KiB. The result of a successful tool call is kept as the server sent it, so a server that returns a credential as data puts it into the conversation.

**Limits.** Recognition of credentials in arguments and URL paths is a heuristic, so a secret in an unusual form (for example a bare positional password, `--user name:password`, or one inside a YAML or TOML argument) is stored and shown as entered. The keychain also cannot hide the arguments of a running process: other processes on the computer can read them, for example with `ps`. Shale warns when a server uses such an argument. Prefer `env` or `headers` whenever the server supports them. An address inside an env var or a recognized credential is not compared: if you enter a new `API_BASE_URL` in the env rows and leave `API_KEY` blank, the saved key is kept and goes to the new address. Enter the key again, or remove its row, when you change such an address.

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
4. Upon approval, `shale-mcp` executes `tools/call`, records wall-clock duration and `ToolCallOutput`, displays a collapsible `Output · <ms>` disclosure with any returned images in the thread, and resumes the model's answer.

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
