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
- **Subprocess Environment Isolation (`stdio`) — Not OS Sandboxing:** Local MCP servers are spawned directly via `tokio::process::Command::new` with argument arrays — never through a shell (`sh -c` or `cmd /C`). Child processes are configured with `kill_on_drop(true)` and `env_clear()`, passing only a minimal safe host allowlist (`PATH`, `HOME`, `USER`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`) plus server-specific configured environment variables so Shale's LLM provider API keys cannot leak into untrusted MCP servers. **Note:** `env_clear()` isolates environment variables only — it is **not** an OS sandbox (`seccomp`, AppArmor, or macOS Sandbox); local MCP servers execute with the current user's OS filesystem and network permissions.
- **Bounded Framing & Timeouts:** JSON-RPC line frames, tool argument payloads, and tool output contents enforce hard size limits, `stderr` is drained separately into a bounded debug buffer, and `initialize`, `tools/list`, and `tools/call` requests enforce cancellable timeouts.
- **HTTP MCP Restrictions:** Streamable HTTP MCP transports enforce `http://`/`https://` schemes, disable automatic redirects, and bound response sizes and request timeouts.

### 3. Local-First Data Handling, Backups & Retention

- **Data-at-Rest Posture (Plaintext SQLite + OS Full-Disk Encryption):** Conversations, message trees, preferences, and Local Knowledge Base indexes live in a single local SQLite database (`shale.db`, WAL mode, `foreign_keys = ON`) inside the user's private data directory (`0o700` directory, `0o600` database and `-wal`/`-shm` sidecar permissions on Unix, with symlink targets rejected). While API keys and MCP credentials are kept strictly out of SQLite, conversation transcripts and indexed document content are stored as **plaintext SQLite pages** on disk. Use OS full-disk encryption (**FileVault** on macOS, **BitLocker** on Windows, or **LUKS/dm-crypt** on Linux) to protect local data at rest against physical theft and cold disk imaging. See [docs/ENCRYPTION_AT_REST_RFC.md](docs/ENCRYPTION_AT_REST_RFC.md) for the full threat-model comparison and v0.2+ evaluation of opt-in SQLite at-rest encryption (`bundled-sqlcipher` vs. OS FDE and encrypted portable backup archives).
- **Quiescent SQLite Backups & Verified Restore (`VACUUM INTO`):**
  - Never copy a live WAL-mode `shale.db` file directly with `cp` while Shale is running; partial copies without synchronized `-wal` frames can produce corrupt snapshots.
  - Use `shale --backup-db <PATH>` (or `Store::backup_to_path`) to create a quiescent, compacted, standalone SQLite backup via `VACUUM INTO`. Backups are staged inside a private sibling directory (`0o700` on Unix), written with `0o600` owner-only permissions, verified with `PRAGMA quick_check(1)` and Shale schema checks, and atomically renamed into place while refusing symlink destinations.
  - Use `shale --restore-db <PATH>` (or `restore_database_from_backup`) while Shale is closed to verify a backup (`PRAGMA quick_check(1)`, SQLite 3 header, Shale schema version, non-symlink regular file), move any existing database and its `-wal`/`-shm`/`-journal` sidecars to a timestamped `.pre-restore.<UTC>` safety backup, clean stale sidecars so old WAL frames cannot replay, and atomically install the verified backup.
  - **Backup confidentiality note:** Backups never contain OS keychain credentials (API keys or MCP secrets), but they contain the same plaintext conversation and knowledge content as `shale.db`. Store backups on encrypted drives or encrypt them before uploading to untrusted cloud storage.
- **Data Retention & Deletion Guarantees:** Deleting a conversation or knowledge folder removes its rows from SQLite (including FTS5 and chunk entries); note that SQLite retains freed pages inside the database file until overwritten or compacted (e.g., via `VACUUM` or creating a fresh `VACUUM INTO` snapshot). Deleting `shale.db` together with its `-wal`/`-shm` sidecars, any `.pre-restore.*` / `.corrupt.*` safety files, and any user-created backups removes all local workspace history.
- **Off-Device Network Flows:** Shale includes no third-party analytics or background telemetry. Data leaves your machine only when you explicitly invoke a configured remote LLM provider, a remote Streamable HTTP MCP server, or an optional non-loopback `/v1/embeddings` endpoint for semantic RAG. Local models (Ollama, LM Studio, llama.cpp, etc.) and the default lexical RAG engine run 100% offline.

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
