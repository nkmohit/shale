<p align="center">
  <h1 align="center">Shale</h1>
  <p align="center">
    <strong>A GPU-native, local-first AI desktop client built in Rust on <a href="https://github.com/zed-industries/gpui">GPUI</a>.</strong>
  </p>
  <p align="center">
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-4A55D6.svg" alt="Apache-2.0 License"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/release_binary-29.16_MB-1F8F55.svg" alt="Release Binary 29.16 MB"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/100k_FTS5_search-18.67_ms_p50-1F8F55.svg" alt="100k FTS5 Search 18.67 ms p50"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/1k_local_RAG-4.39_ms_p50-1F8F55.svg" alt="1k Local RAG 4.39 ms p50"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/branch_switch-55.5_%C2%B5s_p50-1F8F55.svg" alt="Branch Switch 55.5 µs p50"></a>
  </p>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/chat-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/chat-light.png">
    <img alt="Shale GPU-native chat interface with streaming Markdown, cited local knowledge sources, branch tree map, and inline MCP tool approval" src="docs/screenshots/chat-dark.png" width="100%">
  </picture>
</p>

Shale is an open-source desktop workspace for working with cloud and local LLMs without an Electron runtime. It renders directly on Metal, Vulkan, and DirectX via official `gpui 0.3.0` (`gpui-kit`), stores your full branching conversation history and on-device Folder Knowledge Base in a single local SQLite WAL + FTS5 database, imports chat history from 8 formats and MCP/provider configs from 5 desktop apps and IDEs, and keeps every API key and MCP credential exclusively in the OS keychain.

---

## Measured Performance (7/7 Release Gates Passing)

All numbers below are real, reproducible release measurements captured by [`shale-bench`](crates/shale-bench) on Ubuntu 24.04.5 LTS (`x86_64`, 2-vCPU Intel Xeon @ 2.30 GHz, `rustc 1.100.0`, deterministic seed `0x5348414C455F4231`). See [`BENCHMARKS.md`](BENCHMARKS.md) and [`benchmarks/ci_results.csv`](benchmarks/ci_results.csv) for full host disclosure and percentiles.

| Benchmark Gate | Workload | Budget | Measured (Release) |
| --- | --- | --- | ---: |
| **Stripped Release Binary** | `target/release/shale` (GPUI WGPU, `syntect`, SQLite WAL + FTS5 + RAG, 29 presets, MCP, global hotkey) | `< 30.0 MB` | **29.16 MB** (`29,163,952 B` / `27.81 MiB`) |
| **ConversationTree Load** | 10,000 branching messages (`from_messages`) | `p50 < 25.0 ms` | **5.50 ms** (`p95 8.77 ms`) |
| **Branch Switch** | `switch_sibling` at depth 1,000 (100 switches) | `p50 < 1.0 ms` | **0.055 ms** (`55.5 µs`) |
| **SQLite FTS5 Search** | 100,000 messages (2,000 chats × 50), 50 `Store::search_messages` queries | `p50 < 50.0 ms` | **18.67 ms** (`358.1 MiB` DB) |
| **Local Knowledge Base Hybrid RAG** | 1,000 local docs (`1,193` chunks indexed at `830 docs/s`), 30 BM25 + 256-dim `i8` RRF queries | `p50 < 200.0 ms` | **4.39 ms** (`p95 7.11 ms`) |
| **Working-Set Memory RSS** | 50 chats × 500 messages (25,000 loaded `shale-store` trees + WAL handle, isolated child) | `< 250 MiB` | **134.59 MiB** (`132.1 MiB` PSS) |
| **4-Way Arena SSE Throughput** | 4 concurrent `shale-providers` streams × 80 tok/s (`323.2` agg tok/s, 8 ms coalescer + Markdown) | `p95 < 2.0 ms`, 0 dropped | **0.013 ms p95** (`p50 0.007 ms`, `800/800`) |

Reproduce all 7 deterministic CI gates locally or benchmark cold startup and full process-tree RSS/PSS against Electron-based clients on your own desktop hardware:

```bash
# Run all 7 deterministic release gates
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
      <p align="center"><strong>Quick Ask (<code>--quick-ask</code>)</strong><br>Spotlight-style 680 px borderless floating launcher with global hotkey support, instant streaming, and one-keystroke thread promotion.</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/settings-cost-dark.png" alt="Shale Usage and Cost Analytics">
      <p align="center"><strong>Per-Model Usage &amp; Cost Analytics</strong><br>Track exact input, cached, reasoning, and output tokens across cloud and zero-cost local models.</p>
    </td>
  </tr>
  <tr>
    <td width="33%">
      <img src="docs/screenshots/slash-commands-dark.png" alt="Shale Inline Slash Commands and Local Knowledge Citations">
      <p align="center"><strong><code>/</code> Slash Commands &amp; Cited RAG</strong><br>Inline prompt-template picker with live filtering alongside expandable <code>[1]</code> file:line Local Knowledge citations.</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/themes-dark.png" alt="Shale 6 Built-in Themes and Live Zed Theme JSON Importer">
      <p align="center"><strong>6 Built-in Themes &amp; Zed JSON</strong><br>Switch palettes live across 6 curated themes or paste any standard Zed theme family JSON document.</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/compact-1024x700.png" alt="Shale Responsive Compact Layout at 1024x700">
      <p align="center"><strong>Responsive Compact Mode</strong><br>Auto-adapts at <code>1024×700</code> while preserving inline MCP approval cards, live <code>tok/s</code> sparklines, and full keyboard control.</p>
    </td>
  </tr>
</table>

---

## Core Capabilities

- **GPU-Native 120 FPS Rendering**: Virtualized variable-height chat timeline (`MessageScroller`), 8 ms frame-coalesced streaming, live tokens/sec sparklines, and `syntect` syntax highlighting across ~200 languages.
- **Non-Destructive Branching & Visual Branch Map**: Edit any user prompt or regenerate any assistant response to create a sibling branch (`< 2/3 >`), inspect every fork in the right-hand Branch Tree Map, and switch branches in microseconds (`O(depth)`).
- **29 Provider Presets & 8 Local Runtime Auto-Discovery**: Native OpenAI, Anthropic, Google Gemini, OpenRouter, and OpenAI-compatible wire adapters plus **29 curated provider presets** (Groq, DeepSeek, Together AI, Mistral, Perplexity, xAI, Fireworks, Cerebras, SambaNova, Cohere, GitHub Models, Hugging Face, NVIDIA NIM, Hyperbolic, Nebius, SiliconFlow, Novita, LiteLLM, Azure OpenAI, Vercel AI Gateway, Cloudflare AI Gateway, and 8 local runtimes) with strict loopback auto-discovery for **Ollama, LM Studio, llama.cpp server, vLLM, Jan, LocalAI, MLX LM Server, and KoboldCpp** — complete with streaming reasoning replay, vision attachments, and SSRF/redirect hardening.
- **Local Folder Knowledge Base RAG (`docs/KNOWLEDGE.md`)**: 100% on-device, zero-download retrieval built directly into SQLite WAL + FTS5. Incrementally hashes local code/docs/PDF folders (with `.gitignore`/`.shaleignore`, symlink-escape blocking, and secret redaction), embeds line-aware chunks into 256-dim quantized `i8` vectors fused with BM25 via Reciprocal Rank Fusion (RRF), and injects grounded **`[1]` file:line citations** in **4.39 ms p50** across 1,000 docs.
- **8-Format Universal Migration Suite (`docs/MIGRATION.md`)**: Auto-detecting, bounded-memory chat history importer supporting **Claude, ChatGPT (streaming + branches), Cherry Studio, Chatbox, Open WebUI (branching trees), Shale JSON, Markdown, and JSONL**, plus idempotent deduplication and instant FTS5 indexing.
- **5 IDE & Desktop MCP/Config Importers**: Clean-room, read-only importers for **Claude Desktop (`claude_desktop_config.json`), Cursor (`.cursor/mcp.json`), VS Code (`.vscode/mcp.json`), Zed (`settings.json`), and Continue (`~/.continue/config.json`)** that automatically isolate every API key and secret env/header into the OS keychain.
- **4-Model Side-by-Side Arena**: Send a single prompt to up to 4 models simultaneously, compare TTFT, throughput, and estimated USD cost live, sync scroll across columns, and promote the winning response.
- **Deny-by-Default MCP Client**: Connect Model Context Protocol servers over stdio (with `.env_clear()` subprocess isolation and bounded stderr draining) or Streamable HTTP. Every tool call starts `Pending` and executes only after explicit user approval.
- **6 Built-in Themes & Live Zed JSON Import**: Ships with **Shale Dark**, **Shale Light**, **Catppuccin Mocha**, **Gruvbox Dark**, **Tokyo Night**, and **Rosé Pine Dawn**, and imports standard Zed theme family JSON files live.
- **Keyboard-First UX — `/` Slash Commands & Cheat-Sheet**: Inline `/` slash command & prompt library picker, fuzzy Command Palette (`⌘K` / `Ctrl+K`), Global FTS5 Search (`⌘⇧F` / `Ctrl+Shift+F`), and instant **Keyboard Cheat-Sheet** (`⌘/` / `Ctrl+/`).
- **Pure-Rust Core & Desktop Engines**: Built-in zero-JS engines for **LaTeX Math** (`math.rs`), **Mermaid Diagrams** (`mermaid.rs`), **Structured Diffs** (`diff.rs`), **Prompt Template Library** (`prompts.rs` with `{{clipboard}}`, `{{selection}}`, `{{date}}`, `{{model}}`), **Context-Window & Spend Budgeting / Branch Compaction** (`context_budget.rs`), and **Cross-Platform Global Hotkeys + Wayland XDG GlobalShortcuts Portal** (`hotkey.rs`).
- **OS Keychain Secret Isolation**: API keys and MCP environment/header secrets are stored via the OS keychain (`SecretKey` zeroes its full backing buffer with `write_volatile` on drop and redacts to `[REDACTED]` in logs) and never enter SQLite or exports.

---

## Keyboard-First Workflow

| Action | macOS | Linux / Windows |
| --- | --- | --- |
| Command Palette | `⌘K` | `Ctrl+K` |
| Keyboard Cheat-Sheet | `⌘/` | `Ctrl+/` |
| Global FTS5 Search | `⌘⇧F` | `Ctrl+Shift+F` |
| Find in Conversation | `⌘F` | `Ctrl+F` |
| Quick Ask Mode | `⌘⇧Space` | `Ctrl+Shift+Space` |
| 4-Model Arena Mode | `⌘⇧A` | `Ctrl+Shift+A` |
| New Conversation | `⌘N` | `Ctrl+N` |
| Switch Assistant Preset (1–5) | `⌘1` – `⌘5` | `Ctrl+1` – `Ctrl+5` |
| Toggle Sidebar / Inspector | `⌘B` / `⌘I` | `Ctrl+B` / `Ctrl+I` |
| Inline Slash Commands | `/` in composer | `/` in composer |
| Stop Generation | `⌘.` | `Ctrl+.` |

Full shortcut reference: [`docs/KEYBINDINGS.md`](docs/KEYBINDINGS.md).

---

## Architecture

Shale enforces strict crate boundaries so the UI thread never blocks on network, SQLite, or subprocess I/O:

```text
crates/
├── shale-core       # Pure domain models, O(depth) ConversationTree, Markdown/Math/Mermaid/Diff/Prompts/Context-Budget engines, pricing, themes
├── shale-store      # SQLite WAL + FTS5 persistence, Local Folder Knowledge Base RAG, 8-format Universal Migration Suite, OS keychain SecretStore
├── shale-providers  # Streaming HTTP/SSE adapters, 29 provider presets, 8 local runtime auto-discovery, 5 IDE/MCP config importers, 8 ms coalescer
├── shale-mcp        # JSON-RPC 2.0 MCP client (stdio & Streamable HTTP), .env_clear() isolation, Pending -> Approved gate
├── shale-ui         # GPUI views, virtualized chat timeline, Arena, Inspector, Quick Ask, `/` slash picker, cheat-sheet, themes (zero network/disk I/O)
├── shale-app        # Desktop binary wiring GPUI event loop to dedicated Tokio ShaleEngine, global hotkey/Wayland XDG portal, and live RSS telemetry
└── shale-bench      # Deterministic corpus generator, mock SSE server, 7-gate CI budget verifier, and process-tree comparison harness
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
- [`docs/KNOWLEDGE.md`](docs/KNOWLEDGE.md) — Local Folder Knowledge Base RAG, hybrid BM25 + quantized vector RRF, and `[1]` citations
- [`docs/MIGRATION.md`](docs/MIGRATION.md) — Switching from ChatGPT, Claude, Cherry Studio, Chatbox, Open WebUI, Claude Desktop, Cursor, VS Code, Zed, and Continue
- [`docs/PROVIDERS.md`](docs/PROVIDERS.md) — Configuring 29 provider presets and 8 auto-discovered local inference runtimes
- [`docs/MCP.md`](docs/MCP.md) — Configuring stdio and Streamable HTTP MCP servers and tool approval security
- [`docs/THEMES.md`](docs/THEMES.md) — 6 built-in themes, design tokens, and live Zed theme JSON import
- [`docs/KEYBINDINGS.md`](docs/KEYBINDINGS.md) — Complete keyboard shortcuts reference
- [`BENCHMARKS.md`](BENCHMARKS.md) — Full reproducible 7-gate benchmark disclosure and methodology
- [`CONTRIBUTING.md`](CONTRIBUTING.md) & [`SECURITY.md`](SECURITY.md) — Contribution guidelines and security policy

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
