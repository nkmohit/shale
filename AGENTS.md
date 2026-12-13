# Shale Engineering Guide

Shale is a GPU-native, local-first AI desktop client written in Rust on GPUI (`gpui-kit` backed by official `gpui = "=0.3.0"`).

## Workspace Architecture & Crate Boundaries

```
crates/
├── shale-core       # Pure domain models, conversation tree, pricing, themes, command/event protocol (NO UI, NO network, NO disk)
├── shale-store      # SQLite + FTS5 persistence, OS keychain SecretStore, export/import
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
4. Depend on `gpui-kit` (not `gpui` directly) so the workspace resolves a single `gpui 0.3.0` crate in `Cargo.lock`.

## GPUI & `gpui-kit` Conventions

- Always inspect the vendored references at `vendor/gpui-kit` and `vendor/gpui` before writing or modifying UI code. Never guess pre-1.0 GPUI APIs.
- Use `extern crate gpui_kit as gpui;` (or `gpui_kit::actions!`) when defining actions or using GPUI derive macros so macro expansions resolve through `gpui-kit`.
- Keep views reactive to `CoreEvent` updates and coalesce streaming text deltas cleanly to stay well within frame budgets.
- Prefer virtualized scrolling (`gpui_kit::component::list` / virtual list APIs) for message histories so 10,000+ messages render smoothly.

## Error Handling

- Library crates (`shale-core`, `shale-store`, `shale-providers`, `shale-mcp`) expose typed errors built with `thiserror`.
- Use `anyhow` only in application binaries (`shale-app`, `shale-bench`) and tests.
- Never silently swallow errors on I/O or protocol boundaries; surface actionable messages via `CoreEvent::StreamError` or `CoreEvent::Notification`.

## Secret Hygiene

- API keys live exclusively in the OS keychain (via `SecretStore`) and are represented in memory by `shale_core::provider::SecretKey`.
- `SecretKey` redacts itself to `"[REDACTED]"` in both `Debug` and `Display`, does not implement `Serialize`, and zeroes its buffer on `Drop`.
- Never log API keys, never store API keys in SQLite or JSON config files, and never interpolate credentials into error strings.
- MCP transport headers and environment maps redact values in `Debug` output.

## Performance Budgets

| Metric | Target |
| --- | --- |
| Cold start to first frame | < 150 ms |
| Idle memory footprint | < 50 MB RSS |
| Chat timeline scroll (10,000 messages) | 120 FPS (< 8.3 ms/frame) |
| Streaming token render overhead | < 2 ms/frame |
| SQLite FTS5 search (10,000 messages) | < 15 ms |
| Conversation tree branch switch | < 1 ms (`O(depth)`) |
| Stripped release binary | < 30 MB |

## Build, Lint & Test Commands

```bash
# Fast workspace type-check
cargo check --workspace

# Run core domain unit tests
cargo test -p shale-core

# Run all workspace tests
cargo test --workspace

# Lint with warnings denied
cargo clippy --workspace --all-targets -- -D warnings

# Format check
cargo fmt --all -- --check

# Release binary
cargo build --release -p shale-app
```
