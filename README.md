<p align="center">
  <h1 align="center">Shale</h1>
  <p align="center">
    <strong>A GPU-native, local-first AI desktop client built in Rust on <a href="https://github.com/zed-industries/gpui">GPUI</a>.</strong>
  </p>
  <p align="center">
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-4A55D6.svg" alt="Apache-2.0 License"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/release_binary-27.76_MB-1F8F55.svg" alt="Release Binary 27.76 MB"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/100k_FTS5_search-15.15_ms_p50-1F8F55.svg" alt="100k FTS5 Search 15.15 ms p50"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/branch_switch-55_%C2%B5s_p50-1F8F55.svg" alt="Branch Switch 55 µs p50"></a>
  </p>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/chat-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/chat-light.png">
    <img alt="Shale GPU-native chat interface with streaming Markdown, branch tree map, and inline MCP tool approval" src="docs/screenshots/chat-dark.png" width="100%">
  </picture>
</p>

Shale is an open-source desktop workspace for working with cloud and local LLMs without an Electron runtime. It renders directly on Metal, Vulkan, and DirectX via official `gpui 0.3.0` (`gpui-kit`), stores your full branching conversation history in a single local SQLite WAL + FTS5 database, and keeps every API key and MCP credential exclusively in the OS keychain.

---

## Measured Performance

All numbers below are real, reproducible release measurements captured by [`shale-bench`](crates/shale-bench) on Ubuntu 24.04 (`x86_64`, 2-vCPU Intel Xeon @ 2.30 GHz, `rustc 1.100.0`, deterministic seed `0x5348414C455F4231`). See [`BENCHMARKS.md`](BENCHMARKS.md) and [`benchmarks/ci_results.csv`](benchmarks/ci_results.csv) for full host disclosure and percentiles.

| Benchmark Gate | Workload | Budget | Measured (Release) |
| --- | --- | --- | ---: |
| **Stripped Release Binary** | `target/release/shale` (with `syntect`, GPUI WGPU, SQLite FTS5, 7 providers, MCP) | `< 30.0 MB` | **27.76 MB** (`26.48 MiB`) |
| **ConversationTree Load** | 10,000 branching messages (`from_messages`) | `p50 < 25.0 ms` | **5.27 ms** (`p95 8.78 ms`) |
| **Branch Switch** | `switch_sibling` at depth 1,000 (100 switches) | `p50 < 1.0 ms` | **0.055 ms** (`54.8 µs`) |
| **SQLite FTS5 Search** | 100,000 messages (2,000 chats × 50), 50 `bm25` + excerpt queries | `p50 < 50.0 ms` | **15.15 ms** (`215.5 MiB` DB) |
| **Working-Set Memory RSS** | 50 chats × 500 messages (25,000 loaded nodes + WAL handle) | `< 250 MB` | **72.24 MiB** (`71.5 MiB PSS`) |
| **4-Way Arena SSE Throughput** | 4 concurrent streams × 80 tok/s (`321.3` agg tok/s, 8 ms coalescer) | `p95 < 2.0 ms`, 0 dropped | **0.001 ms** (`800/800`) |

Reproduce all CI gates locally or benchmark cold startup and full process-tree RSS/PSS against Electron-based clients on your own desktop hardware:

```bash
# Run all 6 deterministic release gates
cargo build --release -p shale-app -p shale-bench --locked
./target/release/shale-bench ci --messages 100000 --binary target/release/shale --fail-on-budget

# Compare cold launch and full process-tree RSS/PSS on your machine (20 runs)
./target/release/shale-bench compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv
```

---

## Interface Gallery

<table>
  <tr>
    <td width="33%">
      <img src="docs/screenshots/arena-dark.png" alt="Shale 4-Model Arena Comparison">
      <p align="center"><strong>4-Model Side-by-Side Arena</strong><br>Stream up to 4 models concurrently with synced scrolling, live TTFT/tok/s/cost telemetry, and winner selection.</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/quick-ask-dark.png" alt="Shale Quick Ask Floating Window">
      <p align="center"><strong>Quick Ask (<code>--quick-ask</code>)</strong><br>Spotlight-style 680 px borderless floating launcher with instant streaming and one-keystroke promotion to a full thread.</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/settings-cost-dark.png" alt="Shale Usage and Cost Analytics">
      <p align="center"><strong>Per-Model Usage &amp; Cost Analytics</strong><br>Track exact input, cached, reasoning, and output tokens across cloud and zero-cost local models.</p>
    </td>
  </tr>
</table>

---

## Core Features

- **GPU-Native 120 FPS Rendering**: Virtualized variable-height chat timeline (`MessageScroller`), 8 ms frame-coalesced streaming, live tokens/sec sparklines, and `syntect` syntax highlighting across ~200 languages.
- **Non-Destructive Branching & Visual Branch Map**: Edit any user prompt or regenerate any assistant response to create a sibling branch (`< 2/3 >`), inspect every fork in the right-hand Branch Tree Map, and switch branches in microseconds (`O(depth)`).
- **7 Built-In Provider Backends**: OpenAI, Anthropic, Google Gemini, OpenRouter, Ollama (`:11434` auto-detect), LM Studio (`:1234` auto-detect), and custom OpenAI-compatible endpoints — with streaming reasoning/thinking replay, vision attachments, and SSRF/redirect hardening.
- **4-Model Side-by-Side Arena**: Send a single prompt to up to 4 models simultaneously, compare TTFT, throughput, and estimated USD cost live, sync scroll across columns, and promote the winning response.
- **Deny-by-Default MCP Client**: Connect Model Context Protocol servers over stdio (with `.env_clear()` subprocess isolation and bounded stderr draining) or Streamable HTTP. Every tool call starts `Pending` and executes only after explicit user approval.
- **Local-First SQLite + FTS5 & ChatGPT Importer**: All conversations live in one WAL-mode SQLite file with sub-20 ms full-text search across 100k messages, Markdown/JSON export, and a streaming ChatGPT `conversations.json` importer that preserves every edit branch.
- **OS Keychain Secret Isolation**: API keys and MCP environment/header secrets are stored via the OS keychain (`SecretKey` zeroes its full backing buffer with `write_volatile` on drop and redacts to `[REDACTED]` in logs) and never enter SQLite or exports.
- **Zed Theme JSON Compatibility**: Ships with **Shale Dark** and **Shale Light** (plus Catppuccin Mocha, Gruvbox Dark, Tokyo Night, and Rosé Pine Dawn) and imports standard Zed theme family JSON files live.

---

## Keyboard-First Workflow

| Action | macOS | Linux / Windows |
| --- | --- | --- |
| Command Palette | `⌘K` | `Ctrl+K` |
| Global FTS5 Search | `⌘⇧F` | `Ctrl+Shift+F` |
| Find in Conversation | `⌘F` | `Ctrl+F` |
| Quick Ask Mode | `⌘⇧Space` | `Ctrl+Shift+Space` |
| 4-Model Arena Mode | `⌘⇧A` | `Ctrl+Shift+A` |
| New Conversation | `⌘N` | `Ctrl+N` |
| Switch Assistant Preset (1–5) | `⌘1` – `⌘5` | `Ctrl+1` – `Ctrl+5` |
| Toggle Sidebar / Inspector | `⌘B` / `⌘I` | `Ctrl+B` / `Ctrl+I` |
| Stop Generation | `⌘.` | `Ctrl+.` |

Full shortcut reference: [`docs/KEYBINDINGS.md`](docs/KEYBINDINGS.md).

---

## Architecture

Shale enforces strict crate boundaries so the UI thread never blocks on network, SQLite, or subprocess I/O:

```text
crates/
├── shale-core       # Pure domain models, O(depth) ConversationTree, Markdown block splitter, pricing, themes, AppCommand/CoreEvent
├── shale-store      # SQLite WAL + FTS5 persistence, OS keychain SecretStore, Markdown/JSON export, streaming ChatGPT importer
├── shale-providers  # Streaming HTTP/SSE clients for all 7 providers, 8 ms frame coalescer, local discovery, SSRF & DoS guards
├── shale-mcp        # JSON-RPC 2.0 MCP client (stdio & Streamable HTTP), .env_clear() isolation, Pending -> Approved gate
├── shale-ui         # GPUI views, virtualized chat timeline, Arena, Inspector, Quick Ask, overlays (zero network or disk I/O)
├── shale-app        # Desktop binary wiring GPUI event loop to dedicated Tokio ShaleEngine and live RSS telemetry
└── shale-bench      # Deterministic corpus generator, mock SSE server, CI budget gates, and process-tree comparison harness
```

Deep dive: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

---

## Building & Running from Source

### Prerequisites

- Rust 1.88+ (`edition = "2024"`)
- **Linux**: `clang`, `mold`, `libsqlite3-dev`, `libwayland-dev`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`, `libx11-xcb-dev`, Vulkan drivers (`mesa-vulkan-drivers`), and `Inter` / `JetBrains Mono` fonts.
- **macOS**: Xcode Command Line Tools (Metal rendering built in).
- **Windows**: Visual Studio C++ Build Tools (DirectX/WGPU rendering).

### Run Locally

```bash
# Clone and build release binary
git clone https://github.com/nkmohit/shale.git
cd shale
cargo build --release -p shale-app --locked

# Launch Shale
./target/release/shale

# Launch pre-populated with showcase conversations, code blocks, and branches
./target/release/shale --demo-seed

# Launch the centered 680 px borderless Quick Ask window
./target/release/shale --quick-ask

# Use a custom SQLite database file (or :memory:)
./target/release/shale --db ./my-workspace.db
```

### Run Tests & Checks

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --exclude shale-ui --locked
cargo test -p shale-ui --test ui_interactions --locked
```

---

## Documentation

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — Crate boundaries, threading model, and 120 FPS streaming pipeline
- [`docs/PROVIDERS.md`](docs/PROVIDERS.md) — Configuring cloud and local providers (OpenAI, Anthropic, Gemini, OpenRouter, Ollama, LM Studio)
- [`docs/MCP.md`](docs/MCP.md) — Configuring stdio and Streamable HTTP MCP servers and tool approval security
- [`docs/THEMES.md`](docs/THEMES.md) — Design tokens and importing Zed theme JSON files
- [`docs/KEYBINDINGS.md`](docs/KEYBINDINGS.md) — Complete keyboard shortcuts reference
- [`BENCHMARKS.md`](BENCHMARKS.md) — Full reproducible benchmark disclosure and methodology
- [`CONTRIBUTING.md`](CONTRIBUTING.md) & [`SECURITY.md`](SECURITY.md) — Contribution guidelines and security policy

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
