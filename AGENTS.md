# Shale Engineering Guide

Shale is a GPU-native, local-first AI desktop client written in Rust on GPUI (`gpui-kit` backed by official `gpui = "=0.3.0"`).

## Workspace Architecture & Crate Boundaries

```
crates/
├── shale-core       # Pure domain models, conversation tree, pricing, themes, command/event protocol (NO UI, NO network, NO disk)
├── shale-net        # Shared SSRF/IP blocklist, DNS-pinning resolver, and proxy preflight for all HTTP clients
├── shale-store      # SQLite + FTS5 persistence, OS keychain SecretStore, export/import, encrypted folder sync
├── shale-providers  # Streaming LLM clients (OpenAI, Anthropic, Google, OpenRouter, Ollama, LM Studio, OpenAI-compatible)
├── shale-mcp        # Model Context Protocol (MCP) client over stdio and HTTP transports
├── shale-ui         # GPUI views, virtualized chat timeline, arena, inspector, command palette (NO network, NO disk)
├── shale-app        # Desktop binary wiring GPUI event loop to Tokio runtime & engine
└── shale-bench      # Performance benchmarks, mock SSE provider server, headless Vulkan screenshot harness
```

### Strict Dependency Rules

1. `shale-core` must remain pure: zero UI, HTTP, SQLite, or filesystem dependencies.
2. `shale-ui` must NEVER perform network requests, SQLite queries, or filesystem I/O. All side effects cross the boundary via `shale_core::events::AppCommand` and `shale_core::events::CoreEvent`.
3. Never block the GPUI UI thread. All storage, streaming HTTP, and MCP process I/O run on background Tokio tasks.
4. URL hygiene, IP/host blocklists, connect-time DNS validation, and proxy preflight live only in `shale-net`. Never copy them into another crate.
5. Depend on `gpui-kit` (not `gpui` directly) so the workspace resolves a single `gpui 0.3.0` crate in `Cargo.lock`.
6. Clippy (`clippy.toml` in the root, `shale-core`, and `shale-ui`) and `crates/shale-app/tests/workspace_boundaries.rs` enforce these boundaries; every `unsafe` needs its own `// SAFETY:` comment, and `unwrap()`/`expect()` are denied outside tests (integration test crates opt out with `#![allow(clippy::expect_used, clippy::unwrap_used)]`).

## GPUI & `gpui-kit` Conventions

- `vendor/` is git-ignored (`.gitignore`) and populated on demand by `./scripts/setup-vendor.sh`, which fetches the exact `gpui-kit` revision and `gpui` version pinned in `Cargo.toml` and `Cargo.lock` (failing loudly if the pins drift). Run `./scripts/setup-vendor.sh` on a fresh checkout and inspect `vendor/gpui-kit` and `vendor/gpui` before writing or modifying UI code; never guess pre-1.0 GPUI APIs.
- Use `extern crate gpui_kit as gpui;` (or `gpui_kit::actions!`) when defining actions or using GPUI derive macros so macro expansions resolve through `gpui-kit`.
- Keep views reactive to `CoreEvent` updates and coalesce streaming text deltas cleanly to stay well within frame budgets.
- Prefer virtualized scrolling (`gpui_kit::component::list` / virtual list APIs) for message histories so 10,000+ messages render smoothly.

## Localization

- Translated text in `crates/shale-ui/src/views/` comes from the Fluent catalogs in `crates/shale-ui/locales/`: `self.state.language.t("key")`, or `t_with` for placeholders. Other text is a plain English literal, and new text may start as one.
- A key needs an entry in every catalog, with the same placeholders. `cargo test -p shale-ui --lib i18n` checks this, and rejects unknown and unused keys. Keep a text about money, privacy, deleting, or permissions in English unless its translation is complete and unambiguous. See [`docs/LOCALIZATION.md`](docs/LOCALIZATION.md).

## UI Terminology & Casing

Use one canonical term per concept in user-facing strings (internal types such as `Conversation` and element IDs such as `sidebar-thread-*` stay unchanged):

| Term | Meaning | Avoid in UI strings |
| --- | --- | --- |
| **chat** | A conversation listed in the sidebar | "conversation", "thread" |
| **branch** | An alternate message path inside one chat (edit & branch, regenerate) | "fork" (for in-chat branches) |
| **duplicate chat** | Copying a chat (or part of it) into a separate sidebar chat | "fork" (except the `/fork` command name) |
| **preset** | Saved system prompt, model, and settings bound to `⌘1–9` / `Ctrl+1–9` | "persona", "provider preset" |
| **prompt** | A reusable template invoked with `/` in the composer | "prompt library" (use "Prompts") |
| **provider** | A model service or local runtime in **Settings → Providers** | — |
| **tool server** | An MCP server configured in **Settings → MCP servers** | — |

- **Capitalization:** Use sentence case for buttons, headings, tabs, menu items, toggles, status badges, tooltips, and toast titles (keep proper nouns and acronyms such as `Shale`, `Arena`, `Quick Ask`, `Command Palette`, `Settings`, `MCP`, `JSON`, `Markdown`, and `Zed`).
- **Ellipsis:** Use the Unicode ellipsis character `…` (U+2026), not three ASCII dots `...`.
- **Settings navigation:** Every Settings nav label matches its page heading (`General`, `Providers`, `MCP servers`, `Appearance`, `Presets`, `Prompts`, `Keyboard shortcuts`, `Usage & cost`, `Data`).

## Error Handling

- Library crates (`shale-core`, `shale-net`, `shale-store`, `shale-providers`, `shale-mcp`) expose typed errors built with `thiserror`.
- Use `anyhow` only in application binaries (`shale-app`, `shale-bench`) and tests.
- Never silently swallow errors on I/O or protocol boundaries; surface actionable messages via `CoreEvent::StreamError` or `CoreEvent::Notification`.
- Every profile builds with `panic = "unwind"`: a panicking engine task is reported and the engine keeps running. Do not pass `-C force-unwind-tables=no`.
- Text fields in `tracing` events are withheld from `shale.log` unless listed in `crates/shale-app/src/diagnostics/log_file.rs`. Only list identifiers and fixed labels, and keep event messages literal.

## Secret Hygiene

- API keys live exclusively in the OS keychain (via `SecretStore`) and are represented in memory by `shale_core::provider::SecretKey`.
- `SecretKey` redacts itself to `"[REDACTED]"` in both `Debug` and `Display`, does not implement `Serialize`, and zeroes its buffer on `Drop`.
- Never log API keys, never store API keys in SQLite or JSON config files, and never interpolate credentials into error strings.
- MCP transport headers and environment maps redact values in `Debug` output.

## Performance Budgets

Single source of truth: [`crates/shale-bench/src/budgets.rs`](crates/shale-bench/src/budgets.rs) (`DesktopBudgets` for native hardware targets, `CiBudgets` for deterministic CI & headless Xvfb/Lavapipe proxy ceilings).

| Metric | Target |
| --- | --- |
| Cold start to first frame | < 150 ms `p50` (hardware GPU; `< 500 ms` CI Xvfb/Lavapipe ceiling) |
| Idle memory footprint (empty window, full process tree) | < 50 MiB RSS `p50` (hardware GPU; `< 220 MiB` CI Xvfb/Lavapipe ceiling) |
| Idle CPU (background) | < 1.0% (~0% hardware; `p50 < 2.0%` & `p95 < 5.0%` CI) |
| Chat timeline scroll (10,000 messages) | 120 FPS (`p50 < 8.3 ms`, `p95 < 12.0 ms` hardware; `p50 < 12.0 ms`, `p95 < 25.0 ms` release headless CI proxy) |
| Token arrival to pixels (CI: stream delta apply + CPU paint proxy) | < 1 frame (`p95 < 8.3 ms` hardware; `p50 < 8.3 ms`, `p95 < 16.6 ms` release headless CI proxy, enforced for a new reply; 20 KB and 50 KB replies are reported only) |
| Keystroke to glyph (CI: key input + CPU paint proxy) | `p95 < 10.0 ms` hardware (`p50 < 10.0 ms`, `p95 < 16.6 ms` release headless CI proxy) |
| Streaming Arena flush CPU overhead (4-way 80 tok/s) | `p95 < 2.0 ms`/flush & 0 dropped |
| SQLite FTS5 search (100,000 messages) | `p50 < 50.0 ms` & `p95 < 100.0 ms` |
| Conversation tree load (10,000 nodes) | `p50 < 25.0 ms` CI gate (`< 10 ms` `O(N)` target) |
| Conversation tree branch switch (depth 1,000) | `p50 < 1.0 ms` (`O(depth)`) |
| Loaded working-set RSS (50 chats × 500 messages) | < 250 MiB |
| Knowledge base hybrid search (1,000 docs) | `p50 < 200.0 ms` & `p95 < 250.0 ms` |
| Knowledge base vector search (10,000 and 50,000 chunks) | `p50 < 200.0 ms` & `p95 < 500.0 ms` up to 768 dimensions (`p50 < 500.0 ms` & `p95 < 1000.0 ms` above), `<= 96 MiB` of vectors |
| Shareable HTML export (1,000 messages) | `p50 < 500 ms` goal (`p50 < 1500 ms` CI gate), and at most 3 times as long for 2,000 messages |
| Engine soak (`shale-bench soak --engine`) | registries drained or within their caps, `<= 4` new live tasks & `<= 15 MiB` / `15%` post-warmup RSS growth |
| Release download size (gzip-9 stripped binary) | < 30 MB compressed (< 60 MB raw) with headroom tracking |

## Build, Lint & Test Commands

```bash
# Populate git-ignored vendor/gpui-kit and vendor/gpui at pinned revisions
./scripts/setup-vendor.sh

# Verify vendor script pins match Cargo.toml and Cargo.lock (offline)
./scripts/setup-vendor.sh --check

# Fast workspace type-check
cargo check --workspace

# Run core domain unit tests
cargo test -p shale-core

# Run all workspace tests
cargo test --workspace

# Lint with warnings denied
cargo clippy --workspace --all-targets --locked -- -D warnings

# Format check
cargo fmt --all -- --check

# Release binary
cargo build --release -p shale-app
```
