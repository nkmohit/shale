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

- **Deny-by-Default Approval Gate & Schema-Bound `Always Allow`:** Every Model Context Protocol (MCP) tool call enters `ToolApprovalState::Pending`. By default, Shale executes a tool only after an explicit user approval (`AppCommand::ApproveToolCall`) matching an active `Pending` call for a tool advertised by an enabled MCP server. Users may optionally grant server-scoped `Always Allow` for a specific `(server_id, tool_name)` pair; every persistent grant is bound to the tool's live `input_schema` (schemaless grants are rejected) and is automatically revoked if the tool schema changes or the server is reconfigured/removed. Replays on already-approved or denied tool call IDs and invocations of unknown tools are rejected.
- **In-flight Stop:** Pressing Stop after `tools/call` has been dispatched sends `notifications/cancelled` and records the call as cancelled-after-start (`"cancelled after start; may have side effects"`). It is not stored as `Denied`, so a later turn cannot treat a side-effecting call as if it never ran.
- **Subprocess Environment Isolation (`stdio`) — Not OS Sandboxing:** Local MCP servers are spawned directly via `tokio::process::Command::new` with argument arrays — never as a shell command line (`sh -c` or `cmd /C`). On Windows, batch files such as `npx.cmd` can only run under `cmd.exe`; the Rust standard library starts it with escaped arguments and rejects arguments it cannot escape safely. Child processes are configured with `kill_on_drop(true)` and `env_clear()`, passing only a minimal safe host allowlist (`PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, and on Windows the MCP SDK defaults such as `USERNAME`, `PROGRAMFILES`, and `SYSTEMDRIVE`) plus server-specific configured environment variables so Shale's LLM provider API keys cannot leak into untrusted MCP servers. **Note:** `env_clear()` isolates environment variables only — it is **not** an OS sandbox (`seccomp`, AppArmor, or macOS Sandbox); local MCP servers execute with the current user's OS filesystem and network permissions.
- **Bounded Framing & Timeouts:** JSON-RPC line frames, tool argument payloads, and tool output contents enforce hard size limits, `stderr` is drained separately into a bounded debug buffer, and `initialize`, `tools/list`, and `tools/call` requests enforce cancellable timeouts.
- **HTTP MCP Restrictions:** Streamable HTTP MCP transports enforce `http://`/`https://` schemes, disable automatic redirects, and bound response sizes and request timeouts.

### 3. Local-First Data Handling & Retention

- **Plaintext Local SQLite Storage (Not Encrypted-at-Rest):** Conversations, message trees, preferences, and Local Knowledge Base indexes live in a single local SQLite database (WAL mode, `foreign_keys = ON`) on the user's machine. While API keys and MCP credentials are kept out of SQLite, conversation and indexed document content is stored plaintext on disk; use OS full-disk encryption (FileVault, BitLocker, or LUKS) to protect local data at rest.
- **Data Retention & Deletion:** Deleting a conversation or knowledge folder removes its rows from SQLite (including FTS5/chunk entries); removing the SQLite database file (and its `-wal`/`-shm` sidecars) deletes all local workspace history.
- **Off-Device Network Flows:** Shale includes no third-party analytics or background telemetry. Data leaves your machine only when you explicitly invoke a configured remote LLM provider, a remote Streamable HTTP MCP server, or an optional non-loopback `/v1/embeddings` endpoint for semantic RAG. Local models (Ollama, LM Studio, llama.cpp, etc.) and the default lexical RAG engine run 100% offline.

- **Links in Rendered Text:** Clicking a link in a message, artifact preview, Arena column, or Quick Ask answer opens only `http`, `https`, and `mailto` URLs. Every other scheme, relative path, and UNC path is refused, and the dialog shows where the link points. Hovering over a text link shows its real destination. Shale asks before opening a link whose text names a different host, whose URL contains user info (`https://github.com@evil.example/`), or whose text it cannot check (linked images and raw HTML links).
- **Saved Artifacts:** The model picks an artifact's file name, so saving keeps only extensions of known text and source formats and appends `.txt` to all others, such as `.bat`, `.ps1`, `.hta`, `.url`, `.desktop`, and `.command`. Script and web extensions such as `.js`, `.py`, and `.html` also get `.txt` when they follow a document extension (`Invoice.pdf.js`). Windows device names are changed. Saved files are marked as downloaded content with `Zone.Identifier` on Windows and `com.apple.quarantine` on macOS, where the file system supports it. Linux has no equivalent mark.

### 4. Untrusted Input Hardening & Continuous Fuzzing

All nine parsers that process untrusted bytes (provider SSE streams, Markdown blocks, LaTeX math, Mermaid diagrams, PDF text streams, chat history importers, external IDE/app config importers, Zed theme JSON, and MCP JSON-RPC framing) enforce strict input size, nesting depth, and allocation bounds and are paired with both `proptest` property suites and coverage-guided `cargo-fuzz` / `libFuzzer` harnesses under `fuzz/` with committed seed corpora (`fuzz/corpus/<target>/`).

- **Stable corpus replay:** `cargo test --manifest-path fuzz/Cargo.toml --no-default-features`
- **Coverage-guided fuzzing (nightly):** `cargo +nightly fuzz build` and `cargo +nightly fuzz run <target> -- -max_total_time=60 -rss_limit_mb=2048`
- **Automated smoke runs:** `.github/workflows/fuzz.yml` runs both the stable corpus replay check and time-bounded nightly `libFuzzer` smoke runs on schedule and on demand. Any crasher discovered by fuzzing is fixed with a dedicated regression test and added to the seed corpus.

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
