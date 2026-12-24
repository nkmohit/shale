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
- **Log Files & Crash Reports:** `shale.log` and `crash-*.log` stay on the user's machine with owner-only permissions on Unix. They withhold error details, runtime-formatted panic messages, and any text field that is not explicitly allowed, so they hold neither credentials nor conversation text. They can contain the database path.
- **Attachment Sources:** Attaching a local file stores its name and content, not its path. `@url` attachments store the page's text and only the scheme and host of its URL, because the rest of a link can be a secret. Exports apply the same rule to conversations saved by older versions, and imports apply it to files those versions exported. Existing rows in the local database are not rewritten, and links typed into a message are kept as message text.
- **Transport Hardening:**
  - Google Gemini authentication uses the `x-goog-api-key` HTTP header — never URL query parameters (`?key=...`).
  - Automatic HTTP redirects are disabled on authenticated provider requests so credentials cannot be forwarded across origins.
  - Custom OpenAI-compatible endpoints require `https://` for non-loopback hosts and reject malformed URLs before issuing requests.
  - HTTP transport errors are sanitized (URLs/query strings stripped) before surfacing to UI events or logs.

### 2. MCP Tool Execution & Approval Boundary

- **Deny-by-Default Approval Gate & Schema-Bound `Always Allow`:** Every Model Context Protocol (MCP) tool call enters `ToolApprovalState::Pending`. By default, Shale executes a tool only after an explicit user approval (`AppCommand::ApproveToolCall`) matching an active `Pending` call for a tool advertised by an enabled MCP server. Users may optionally grant server-scoped `Always Allow` for a specific `(server_id, tool_name)` pair; every persistent grant is bound to the tool's live `input_schema` (schemaless grants are rejected) and is automatically revoked if the tool schema changes or the server is reconfigured/removed. A saved grant is restored only while the tool schema and the server's transport (command and arguments, or URL, without secret values) still match a stored fingerprint. Replays on already-approved or denied tool call IDs and invocations of unknown tools are rejected.
- <a id="text-from-outside"></a>**Text From Outside:** Attached files, `@url` pages, web results, tool results, MCP resources, and knowledge passages are sent to every provider inside the same `<untrusted_text source="...">` frame, which tells the model that the text is data. Such text cannot close or imitate the frame, except with look-alike letters of other scripts. Characters without a visible form, direction marks, and terminal codes are removed first; joiners that emoji and scripts such as Persian and Hindi need stay. MCP prompts carry a visible label instead, because you choose them to be followed, and tool descriptions name their server. `Always allow` is suspended while such text is in the chat, and Shale asks about each call. There are two exceptions. Files that you attach yourself do not suspend it, so a downloaded file that you have not read can cause one call of an always allowed tool without a question; the result of that call then suspends the grant. And a grant stays active for a tool whose server says both `readOnlyHint: true` and `openWorldHint: false`, does not call it destructive, and lists no parameter for an address. These hints never approve a call: they only decide whether a grant that you gave stays active, and the grant is bound to them, so a server that changes them loses it (see [`docs/MCP.md`](docs/MCP.md#gate-guarantees)). A reply keeps a record of the knowledge passages and provider web results it was written from, whether or not it cites them, so the suspension lasts for the rest of the chat. Web results are recorded when they arrive. If a provider whose own search Shale turned on does not report results, every reply to such a request is recorded as written from the web. **None of this stops every prompt injection.** A model can still follow instructions in a page or file, and a server that marks a tool wrongly as read-only and closed, or that passes its arguments on, keeps its grant. Read the arguments before you approve a call. Every imported chat counts as text from outside, whatever its file says, also after you fork it or export and import it again. This includes exports of Shale, because anyone can write such a file, so a chat that you restore from your own export asks again too. Limits: imported chats keep their roles. A chat that an earlier version imported from a Shale export, or forked from an imported chat, cannot be told apart from your own. Replies saved before Shale kept the record of passages and web results have none, so what they quote does not suspend a grant. Shale also does not see a search that a model or gateway runs without Shale having turned it on.
- **In-flight Stop:** Pressing Stop after `tools/call` has been dispatched sends `notifications/cancelled` and records the call as cancelled-after-start (`"cancelled after start; may have side effects"`). It is not stored as `Denied`, so a later turn cannot treat a side-effecting call as if it never ran.
- **Subprocess Environment Isolation (`stdio`) — Not OS Sandboxing:** Local MCP servers are spawned directly via `tokio::process::Command::new` with argument arrays — never as a shell command line (`sh -c` or `cmd /C`). On Windows, batch files such as `npx.cmd` can only run under `cmd.exe`; the Rust standard library starts it with escaped arguments and rejects arguments it cannot escape safely. Child processes are configured with `kill_on_drop(true)` and `env_clear()`, passing only a minimal safe host allowlist (`PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, on Linux and BSD the session addresses `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, `DBUS_SESSION_BUS_ADDRESS`, and `SSH_AUTH_SOCK`, and on Windows the MCP SDK defaults such as `USERNAME`, `PROGRAMFILES`, and `SYSTEMDRIVE`) plus server-specific configured environment variables, so a server does not inherit LLM provider API keys that are set in Shale's environment. **Note:** `env_clear()` isolates environment variables only — it is **not** an OS sandbox (`seccomp`, AppArmor, or macOS Sandbox); local MCP servers execute with the current user's OS filesystem and network permissions.
- **Local MCP Servers Run With the User's Own Rights:** On Linux, a local server can reach the session keyring, including Shale's own provider keys and MCP credentials while the keyring is unlocked. On X11 it can also read and control other windows, including Shale's approval card. Withholding the session variables would not prevent this, because the sockets are at well-known paths and programs of the same user can usually read each other's environment. The approval gate controls the tool calls that Shale sends, not what the server process does by itself. Install only servers that you trust. See [`docs/MCP.md`](docs/MCP.md#install-only-servers-that-you-trust).
- **Bounded Framing & Timeouts:** JSON-RPC line frames, tool argument payloads, and tool output contents enforce hard size limits, `stderr` is drained separately into a bounded debug buffer, and `initialize`, `tools/list`, and `tools/call` requests enforce cancellable timeouts.
- **HTTP MCP Restrictions:** Streamable HTTP MCP transports enforce `http://`/`https://` schemes, disable automatic redirects, and bound response sizes and request timeouts.

### 3. Local-First Data Handling & Retention

- **Plaintext Local SQLite Storage (Not Encrypted-at-Rest):** Conversations, message trees, preferences, and Local Knowledge Base indexes live in a single local SQLite database (WAL mode, `foreign_keys = ON`) on the user's machine. While API keys and MCP credentials are kept out of SQLite, conversation and indexed document content is stored plaintext on disk; use OS full-disk encryption (FileVault, BitLocker, or LUKS) to protect local data at rest.
- **Data Retention & Deletion:** Deleting a conversation or knowledge folder removes its rows from SQLite (including FTS5/chunk entries); removing the SQLite database file (and its `-wal`/`-shm` sidecars) deletes all local workspace history.
- **Image Metadata Removal:** EXIF (including GPS position, camera serial, and capture time), XMP, IPTC, comments, and embedded thumbnails are removed from PNG, JPEG, WebP, and GIF attachments before they are stored or sent. EXIF rotation is applied to the pixels; when that is not possible, only the orientation tag is kept. Color profiles keep only the values needed to convert colors: names, serial numbers, dates, and private tags are removed. The color values of a calibrated display are themselves specific to it. An image that cannot be cleaned (another format, or too damaged) is left out of the message, and a note in the message says which one and why. Images saved by earlier versions or imported are cleaned before they are sent, but their stored copy is not rewritten.
- **Off-Device Network Flows:** Shale includes no third-party analytics or background telemetry. Data leaves your machine only through features you use or turn on:
  - a configured remote LLM provider, a remote Streamable HTTP MCP server, or an optional non-loopback `/v1/embeddings` endpoint for semantic RAG. Local (`stdio`) MCP servers can also use the network themselves;
  - **web search** (off by default): `web_search` sends a query that the model writes from the chat to the selected search service (your SearXNG instance, Brave, Tavily, or Kagi). With **Provider search** on, Anthropic runs the searches on its own servers without asking you;
  - **page fetching**: `web_fetch` (offered while web search is on) and `@url` connect from your computer (through your proxy, if one is set) to the public site in the address and to any public site it redirects to;
  - a manual update check, which contacts GitHub.

  `web_search` and `web_fetch` also work with local models. Local models (Ollama, LM Studio, llama.cpp, etc.) therefore run offline only while web search is off and no other feature above is in use. The default lexical RAG engine always runs offline. See [`docs/WEB_SEARCH.md`](docs/WEB_SEARCH.md).

### 4. Untrusted Input Hardening & Continuous Fuzzing

All ten parsers that process untrusted bytes (provider SSE streams, Markdown blocks, LaTeX math, Mermaid diagrams, PDF text streams, chat history importers, external IDE/app config importers, Zed theme JSON, MCP JSON-RPC framing, and `@url` page extraction) enforce strict input size, nesting depth, and allocation bounds and are paired with both `proptest` property suites (for `@url` page extraction, a malformed-markup regression test instead) and coverage-guided `cargo-fuzz` / `libFuzzer` harnesses under `fuzz/` with committed seed corpora (`fuzz/corpus/<target>/`).

- **Stable corpus replay:** `cargo test --manifest-path fuzz/Cargo.toml --no-default-features`
- **Coverage-guided fuzzing (nightly):** `cargo +nightly fuzz build` and `cargo +nightly fuzz run <target> -- -max_total_time=60 -rss_limit_mb=2048`
- **Automated smoke runs:** `.github/workflows/fuzz.yml` runs the stable corpus replay check on pull requests that touch the fuzz harness or the parser crates, and runs both the replay and time-bounded nightly `libFuzzer` smoke runs on schedule and on demand. Any crasher discovered by fuzzing is fixed with a dedicated regression test and added to the seed corpus.

### 5. Release Integrity & Provenance

Every tagged release is published by `.github/workflows/release.yml` with:

- **A signed checksum manifest:** `SHA256SUMS.txt` with a detached minisign signature, `SHA256SUMS.txt.minisig`. The public key is committed at `crates/shale-providers/release-signing.pub` and compiled into Shale, and the update checker rejects a manifest that is missing, unsigned, tampered with, or signed for another release. The checker does not download the release itself, so [check the file you download](#checking-a-download-yourself).
- **Build provenance:** a keyless GitHub attestation for every asset. Verify it with `gh attestation verify <asset> --repo nkmohit/shale`.
- **An SBOM:** `shale-<version>-sbom.cdx.json` (CycloneDX) lists the Cargo dependencies for all targets and the WiX Toolset version that built the MSI.

A tag cannot be released until the maintainer has configured the signing key. See [Release Signing](CONTRIBUTING.md#release-signing).

#### Checking a download yourself

A valid signature only proves that the manifest is genuine. The downloaded file is genuine only if its hash is also in that manifest, so do both steps.

1. Put the downloaded file, `SHA256SUMS.txt`, and `SHA256SUMS.txt.minisig` from the same release in one folder. Add `release-signing.pub` from `crates/shale-providers/` on the `main` branch of this repository, not from the release page.
2. Verify the signature on the manifest:

   ```bash
   minisign -V -p release-signing.pub -m SHA256SUMS.txt -x SHA256SUMS.txt.minisig
   ```

   It must report that the signature was verified, with the trusted comment `shale release <tag>` for the release you downloaded. Stop if it does not.
3. Compare the hash of the downloaded file with the verified manifest:

   ```bash
   # Linux
   sha256sum --ignore-missing -c SHA256SUMS.txt
   # macOS
   shasum -a 256 --ignore-missing -c SHA256SUMS.txt
   ```

   ```powershell
   # Windows: prints True only if the manifest lists this exact name and hash
   $file = "<downloaded file>"
   $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLower()
   (Get-Content SHA256SUMS.txt) -ccontains "$hash  $file"
   ```

   On Linux and macOS, the name of the downloaded file must appear followed by `OK`. Do not rename the file first. Do not run it if the name is missing, the check reports `FAILED`, or PowerShell prints `False`.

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
