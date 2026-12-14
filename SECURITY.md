# Security Policy

Shale is designed as a **local-first** AI desktop client with strict credential isolation and explicit approval boundaries around tool execution.

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.1.x` / `main` | Yes |

## Security Architecture & Guarantees

### 1. API Key & Credential Storage Posture

- **OS keychain with a volatile fallback:** Provider API keys and MCP server credentials are stored in the operating system's secret store via `shale_core::SecretStore` (`keyring` v3: macOS Keychain, Windows Credential Manager, and the Linux D-Bus Secret Service used by GNOME Keyring and KWallet). Linux requires a Secret Service daemon on the session bus. When that daemon is unavailable (headless, minimal, or window-manager-only setups), Shale falls back to a volatile in-memory `MemorySecretStore`. Those keys last only for the current process, are discarded on exit, and are never written to SQLite or a plaintext file. Headless tests and CI use that same in-memory store.
- **In-Memory Redaction & Zeroization:** Credentials are held in `shale_core::provider::SecretKey`, which renders as `"[REDACTED]"` in both `Debug` and `Display`, intentionally does not implement `serde::Serialize` or `serde::Deserialize`, and zeroes its memory buffer on `Drop`.
- **Zero Plaintext Persistence or Logging:** API keys and MCP secret env/header values are never written to SQLite tables, FTS5 search indexes, JSON configuration files, conversation exports, or `tracing` logs.
- **Transport Hardening:**
  - Google Gemini authentication uses the `x-goog-api-key` HTTP header — never URL query parameters (`?key=...`).
  - Automatic HTTP redirects are disabled on authenticated provider requests so credentials cannot be forwarded across origins.
  - Custom OpenAI-compatible endpoints require `https://` for non-loopback hosts and reject malformed URLs before issuing requests.
  - HTTP transport errors are sanitized (URLs/query strings stripped) before surfacing to UI events or logs.

### 2. MCP Tool Execution & Approval Boundary

- **Deny-by-Default Approval Gate:** Every Model Context Protocol (MCP) tool call enters `ToolApprovalState::Pending`. Shale executes a tool **only** after an explicit user approval (`AppCommand::ApproveToolCall`) matching an active `Pending` call for a tool advertised by an enabled MCP server. Replays on already-approved or denied tool call IDs and invocations of unknown tools are rejected.
- **In-flight Stop:** Pressing Stop after `tools/call` has been dispatched sends `notifications/cancelled` and records the call as cancelled-after-start (`"cancelled after start; may have side effects"`). It is not stored as `Denied`, so a later turn cannot treat a side-effecting call as if it never ran.
- **Subprocess Environment Isolation (`stdio`):** Local MCP servers are spawned directly via `tokio::process::Command::new` with argument arrays — never through a shell (`sh -c` or `cmd /C`). Child processes are configured with `kill_on_drop(true)` and `env_clear()`, passing only a minimal safe host allowlist (`PATH`, `HOME`, `USER`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`) plus server-specific configured environment variables so Shale's LLM provider API keys cannot leak into untrusted MCP servers.
- **Bounded Framing & Timeouts:** JSON-RPC line frames, tool argument payloads, and tool output contents enforce hard size limits, `stderr` is drained separately into a bounded debug buffer, and `initialize`, `tools/list`, and `tools/call` requests enforce cancellable timeouts.
- **HTTP MCP Restrictions:** Streamable HTTP MCP transports enforce `http://`/`https://` schemes, disable automatic redirects, and bound response sizes and request timeouts.

### 3. Local-First Data Handling

- Conversations, message trees, and full-text indexes live in a single local SQLite database (WAL mode, `foreign_keys = ON`) on the user's machine.
- Shale communicates directly with the LLM providers and MCP servers you configure and does not include third-party analytics or background telemetry.

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues, pull requests, or discussions.**

Instead, report vulnerabilities privately using **GitHub Security Advisories**:

- Submit a private report at: <https://github.com/nkmohit/shale/security/advisories/new>

When reporting, please include:

1. Affected version or commit SHA and operating system.
2. Clear description of the vulnerability and its security impact (e.g., credential disclosure, MCP approval bypass, command injection, or cross-origin leak).
3. Minimal steps to reproduce or a proof-of-concept.
4. Any suggested remediation, if known.

### Response Process

- **Acknowledgment:** We aim to acknowledge receipt of private security reports within **72 hours**.
- **Triage & Fix:** We will investigate, confirm severity, and work on a fix while coordinating disclosure timing with the reporter.
- **Disclosure:** Once a patch is released, we will publish a GitHub Security Advisory crediting the reporter (unless anonymity is requested).
