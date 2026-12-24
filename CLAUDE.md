# CLAUDE.md

@AGENTS.md

This file provides Claude Code guidance for working in the **Shale** (`nkmohit/shale`) repository. The full engineering guide lives in [`AGENTS.md`](AGENTS.md); keep both files in sync when architecture, tooling, or conventions change.

## Workspace & Crate Boundaries

- `crates/shale-core` — Pure domain models, `ConversationTree`, pricing, themes, and `AppCommand`/`CoreEvent` protocol. **Zero** UI, HTTP, SQLite, or filesystem dependencies.
- `crates/shale-net` — The only implementation of URL hygiene, the SSRF IP/host blocklist, the validating DNS resolver, and proxy preflight. Never copy these checks into another crate.
- `crates/shale-store` — SQLite (WAL + FTS5) persistence, OS keychain `SecretStore`, export/import, encrypted folder sync, and local knowledge indexing.
- `crates/shale-providers` — Streaming LLM HTTP/SSE clients (OpenAI, Anthropic, Google Gemini, OpenRouter, Ollama, LM Studio, OpenAI-compatible).
- `crates/shale-mcp` — Model Context Protocol (MCP) client over `stdio` and Streamable HTTP transports.
- `crates/shale-ui` — GPUI views, virtualized chat timeline, arena, inspector, and command palette. **Zero** network, SQLite, or disk I/O; all side effects cross via `shale_core::events::AppCommand` and `shale_core::events::CoreEvent`.
- `crates/shale-app` — Desktop binary (`shale`) wiring the GPUI event loop to the Tokio runtime and engine.
- `crates/shale-bench` — Deterministic CI performance benchmarks, mock SSE provider server, and headless Vulkan screenshot harness.
- **Single GPUI graph:** Workspace crates must depend on `gpui-kit` (via `[workspace.dependencies]`), never directly on `gpui`, so `Cargo.lock` resolves a single `gpui` crate.
- **Enforcement:** Clippy (`clippy.toml` in the root, `shale-core`, and `shale-ui`) and `crates/shale-app/tests/workspace_boundaries.rs` enforce these boundaries; every `unsafe` needs its own `// SAFETY:` comment, and `unwrap()`/`expect()` are denied outside tests (integration test crates opt out with `#![allow(clippy::expect_used, clippy::unwrap_used)]`).

## UI-Thread & GPUI Rules

- **Never block the GPUI UI thread.** Run all SQLite queries, streaming HTTP requests, MCP subprocess I/O, and synchronous OS keychain operations on background Tokio tasks (using `tokio::task::spawn_blocking` for blocking calls).
- **Inspect vendored GPUI sources before editing UI code.** `vendor/` is git-ignored (`.gitignore`). Run `./scripts/setup-vendor.sh` to populate `vendor/gpui-kit` and `vendor/gpui` at the exact revisions pinned in `Cargo.toml` and `Cargo.lock`, then inspect those sources instead of guessing pre-1.0 GPUI APIs.
- **Macro resolution:** Use `extern crate gpui_kit as gpui;` (or `gpui_kit::actions!`) when defining GPUI actions or derive macros.
- **Error handling:** Use `thiserror` typed errors in library crates (`shale-core`, `shale-net`, `shale-store`, `shale-providers`, `shale-mcp`); restrict `anyhow` to binaries (`shale-app`, `shale-bench`) and tests.
- **Panics & log files:** Every profile builds with `panic = "unwind"`; do not pass `-C force-unwind-tables=no`. Text fields in `tracing` events are withheld from `shale.log` unless listed in `crates/shale-app/src/diagnostics/log_file.rs`.

## Localization

- Translated text in `crates/shale-ui/src/views/` comes from the Fluent catalogs in `crates/shale-ui/locales/`: `self.state.language.t("key")`, or `t_with` for placeholders. Other text is a plain English literal, and new text may start as one.
- A key needs an entry in every catalog, with the same placeholders. `cargo test -p shale-ui --lib i18n` checks this, and rejects unknown and unused keys. Keep a text about money, privacy, deleting, or permissions in English unless its translation is complete and unambiguous. See [`docs/LOCALIZATION.md`](docs/LOCALIZATION.md).

## Build, Lint & Test Commands

```bash
# Populate git-ignored vendor/gpui-kit and vendor/gpui at pinned revisions
./scripts/setup-vendor.sh

# Verify vendor script pins match Cargo.toml and Cargo.lock (offline)
./scripts/setup-vendor.sh --check

# Fast workspace type-check
cargo check --workspace --locked

# Format check
cargo fmt --all -- --check

# Lint with all warnings denied
cargo clippy --workspace --all-targets --locked -- -D warnings

# Run workspace tests (or target a single crate, e.g. -p shale-app)
cargo test --workspace --locked

# Build stripped release binary
cargo build --release -p shale-app --locked
```

## Repo Hygiene & Security

- **Secrets:** API keys live exclusively in the OS keychain via `SecretStore` and in memory as `shale_core::provider::SecretKey` (redacted in `Debug`/`Display`, non-`Serialize`, zeroized on `Drop`). Never commit credentials, never log API keys, and never store keys in SQLite or JSON configs.
- **Git-ignored artifacts:** Keep `/vendor`, `/target`, `*.db*`, and `.env` untracked via `.gitignore`.
- **Clean-room Apache-2.0 policy:** Never copy code from copyleft (`GPL`, `AGPL`, `SSPL`) or unlicensed sources. Keep dependencies compliant with `deny.toml` (`cargo deny check`).
- **Cross-platform safety:** Normalize line endings (`\r\n` vs `\n`) in text assertions and avoid host-specific absolute paths in code, docs, and tests.
- **Commits:** Follow Conventional Commits (`feat:`, `fix:`, `perf:`, `refactor:`, `docs:`, `test:`, `ci:`, `chore:`).
