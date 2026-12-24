<p align="center">
  <h1 align="center">Shale</h1>
  <p align="center">
    <strong>A fast, native, local-first AI workspace built in Rust on <a href="https://github.com/zed-industries/gpui">GPUI</a>.</strong>
  </p>
  <p align="center">
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-4A55D6.svg" alt="Apache-2.0 License"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/release_download-24.12_MB_gzip-1F8F55.svg" alt="Release Download 24.12 MB gzip-9"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/100k_FTS5_search-21.21_ms_p50-1F8F55.svg" alt="100k FTS5 Search 21.21 ms p50"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/1k_local_RAG-4.20_ms_p50-1F8F55.svg" alt="1k Local RAG 4.20 ms p50"></a>
    <a href="BENCHMARKS.md"><img src="https://img.shields.io/badge/branch_switch-56.3_%C2%B5s_p50-1F8F55.svg" alt="Branch Switch 56.3 µs p50"></a>
  </p>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/chat-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/chat-light.png">
    <img alt="Shale GPU-native chat interface with streaming Markdown, cited local knowledge sources, branch tree map, and inline MCP tool approval" src="docs/screenshots/chat-dark.png" width="100%">
  </picture>
</p>

Shale is a native, local-first AI desktop workspace built in Rust on official `gpui 0.3.0` (`gpui-kit`), featuring branching conversations, 4-model side-by-side Arena comparison, private SQLite WAL + FTS5 storage with local folder RAG, and deny-by-default MCP tool execution. API keys and MCP credentials are stored in the OS keychain (falling back to a volatile, session-only in-memory store on headless Linux without a D-Bus Secret Service daemon).

---

## Head-to-Head Comparison: Shale vs. Cherry Studio & Chatbox

All three apps were measured side-by-side on the **same machine** (`Ubuntu 24.04.5 LTS`, `x86_64`, 2-vCPU Intel Xeon @ 2.30 GHz, `Xvfb` + Lavapipe software Vulkan) via [`shale-bench compare`](crates/shale-bench) across **10 cold launches each** (empty profiles, OS page caches dropped via `/proc/sys/vm/drop_caches` before all 30/30 runs, 2.5 s settle window, full child-process trees summed via `/proc/<pid>/smaps_rollup`). Raw per-run data: [`benchmarks/compare_linux_xvfb.csv`](benchmarks/compare_linux_xvfb.csv).

| Metric (`x86_64` Linux, 10 cold runs each) | **Shale `0.1.0`** (Rust + GPUI) | **Chatbox `v1.25.1`** (Electron) | **Cherry Studio `v2.2.8`** (Electron) | **Measured Ratio** |
| --- | ---: | ---: | ---: | --- |
| **Linux x64 Download** *(decimal MB)* | **20.9 MB** *(gzip-9 binary)* | 154.6 MB *(`.deb` installer)* | 354.9 MB *(`.AppImage`)* | **7.4×** vs Chatbox · **17.0×** vs Cherry Studio |
| **Unpacked Disk Size** *(binary MiB)* | **46.7 MiB** *(1 binary)* | 546 MiB | ~1,126 MiB *(1.1 GiB)* | **11.7×** vs Chatbox · **24.1×** vs Cherry Studio |
| **Cold Start (`p50` / `p95`)** | **616.7 ms** / 740.6 ms | 5,766.7 ms / 6,165.3 ms | 6,289.0 ms / 7,122.1 ms | **9.4× faster** vs Chatbox · **10.2× faster** vs Cherry Studio |
| **Idle Full Process-Tree RSS (`p50`)** | **174.7 MiB** *(incl. Lavapipe)* | 1,012.1 MiB | 1,173.9 MiB | **5.8× less** vs Chatbox · **6.7× less** vs Cherry Studio |
| **Idle Full Process-Tree PSS (`p50`)** | **153.9 MiB** | 722.7 MiB | 750.2 MiB | **4.7× less** vs Chatbox · **4.9× less** vs Cherry Studio |
| **OS Processes (`p50`)** | **1** | 6 | 7 | **6×–7× fewer** |

> **Methodology & environment disclosure:** Measured in a headless 2-vCPU Linux VM under `Xvfb` + Lavapipe software Vulkan (`shale` built at `74a632e` with `RUSTFLAGS="-C link-arg=-fuse-ld=mold -C force-unwind-tables=no"`, readiness via `SHALE_BENCH_READY_FILE`; Electron apps launched with `--no-sandbox --disable-gpu-sandbox --disable-gpu` under headless Xvfb, readiness via `xdotool` X11 window mapping; download row compares Shale's compressed standalone binary against full competitor packages; current builds keep unwind tables for crash recovery and are larger, 24.12 MB compressed and 53.0 MiB unpacked). Native hardware-GPU desktop benchmarks on macOS, Windows, and Linux are tracked separately in [`BENCHMARKS.md`](BENCHMARKS.md#4-unmeasured-full-gui-desktop--cross-application-targets).

---

## Measured Performance (Deterministic Headless CI Gates)

All numbers below are reproducible **headless library and storage microbenchmarks** captured by [`shale-bench`](crates/shale-bench) on a **2-vCPU Lavapipe software-Vulkan VM** (Ubuntu 24.04.5 LTS, `x86_64`, Intel Xeon @ 2.30 GHz, deterministic seed `0x5348414C455F4231`), paired with the current CI-verified release binary size from [`Performance & Size Gates`](https://github.com/nkmohit/shale/actions/runs/51372952840) (`8f23a2a4`, `rustc 1.100.1`). See [`BENCHMARKS.md`](BENCHMARKS.md) and [`benchmarks/ci_results.csv`](benchmarks/ci_results.csv) for full host disclosure, percentiles, and methodology.

| Benchmark Gate | Workload | Budget | Measured (Release) |
| --- | --- | --- | ---: |
| **Release Download Size (`gzip -9`)** | `target/release/shale` (`-C link-arg=-fuse-ld=mold`, stripped) | `< 30.0 MB` gzip-9 (`< 60.0 MB` raw) | **24.12 MB** (`24,118,056 B` gzip-9; **55.56 MB** / `55,561,672 B` raw) |
| **ConversationTree Load** | 10,000 branching messages (`from_messages`) | `p50 < 25.0 ms` | **6.03 ms** (`p95 10.00 ms`) |
| **Branch Switch** | `switch_sibling` at depth 1,000 (100 switches) | `p50 < 1.0 ms` | **0.056 ms** (`56.3 µs`) |
| **SQLite FTS5 Search** | 100,000 messages (2,000 chats × 50), 50 `Store::search_messages` queries (older, easier workload; see [`BENCHMARKS.md`](BENCHMARKS.md#gpui-and-app-runtime-proxies-gates-8a9c)) | `p50 < 50.0 ms` | **21.21 ms** (`358.1 MiB` DB) |
| **Local Knowledge Base Hybrid RAG** | 1,000 local docs (`1,193` chunks indexed at `857 docs/s`), 30 BM25 + 256-dim `i8` lexical feature-hashed RRF queries | `p50 < 200.0 ms` | **4.20 ms** (`p95 5.50 ms`) |
| **Store Working-Set RSS (Headless)** | 50 chats × 500 messages (25,000 `shale-store` trees via headless `Store::load_tree`, isolated child; excludes GPUI, fonts, layout, GPU buffers) | `< 250 MiB` | **134.66 MiB** (`132.2 MiB` PSS) |
| **4-Way Arena Flush CPU, Tokens Dropped (Headless)** | 4 concurrent `shale-providers` streams × 80 tok/s (`323.3` agg tok/s, 8 ms coalescer + Markdown string append/block split; no GPUI paint) | `p95 < 2.0 ms`, 0 dropped tokens | **0.014 ms p95** (`p50 0.008 ms`, `800/800` tokens, 0 dropped) |

> **Measurement scope:** The CI gate table above covers headless crate operations and binary size on a 2-vCPU Lavapipe VM. **Hardware-GPU full-GUI working-set RAM** (50 chats × 500 messages including GPUI, fonts, text layout, and GPU buffers), **end-to-end token-to-pixel latency**, **GPU frame pacing / FPS** (and dropped frames), and **native Metal/DirectX Electron competitor baselines** are **not yet measured** and are tracked separately in [`BENCHMARKS.md`](BENCHMARKS.md#4-unmeasured-full-gui-desktop--cross-application-targets).

`shale-bench ci` runs 14 gates in total. The other seven are the shareable HTML export (10), whose release figure is not recorded yet, and CPU or software-rendering proxies: headless GPUI scroll, stream-delta-to-paint and key-input-to-paint timings (8a–8c), and cold start, idle RSS and idle CPU of the real binary under Xvfb/Lavapipe (9a–9c). Their CI results are in [`BENCHMARKS.md`](BENCHMARKS.md#gpui-and-app-runtime-proxies-gates-8a9c).

Reproduce all 14 CI gates locally or measure cold startup and full process-tree RSS/PSS against Electron-based clients on your own desktop hardware:

```bash
# Run all 14 CI gates (on a headless Linux host, prefix the second command with
# `xvfb-run -a -s "-screen 0 1280x1024x24 -noreset"`)
cargo build --release -p shale-app -p shale-bench --locked
./target/release/shale-bench ci --messages 100000 --binary target/release/shale --app-gates --fail-on-budget

# Compare cold launch and full process-tree RSS/PSS on your machine (20 runs)
./target/release/shale-bench compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv
```

---

## Interface Gallery

> **Screenshot provenance:** The hero preview and gallery images in [`docs/screenshots/`](docs/screenshots) are deterministic offscreen Vulkan/Metal renders generated by [`crates/shale-ui/tests/render_screenshots.rs`](crates/shale-ui/tests/render_screenshots.rs) from synthetic fixture states (`demo_showcase_state()` and `demo_math_mermaid_state()`) rather than live end-to-end provider captures. The harness is a smoke render: it checks image dimensions and that each frame is not blank, and it does not compare against a baseline image. Reproduce them locally with `SHALE_SCREENSHOT_DIR=/tmp/shale-screenshots cargo test -p shale-ui --test render_screenshots`.

<table>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/math-mermaid-dark.png" alt="Shale Native GPUI LaTeX Math and Mermaid Diagram Rendering">
      <p align="center"><strong>Native LaTeX Math &amp; Mermaid GPUI Rendering</strong><br>Render display equations (fractions, radicals, summations, Greek symbols) and Mermaid flowcharts, sequence, and state diagrams natively on the GPU with zero WebView.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/arena-diff-dark.png" alt="Shale 4-Model Arena with Live Winner Badges and Myers Diff">
      <p align="center"><strong>Arena Live Winner Badges &amp; Myers Diff</strong><br>Auto-highlighted <code>Selected Winner</code>, <code>Highest tok/s</code>, <code>Fastest TTFT</code>, and <code>Lowest Cost</code> pills plus one-click <code>Diff vs Winner</code> Myers line-level diffs across columns.</p>
    </td>
  </tr>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/providers-dark.png" alt="Shale Local Runtime Auto-Discovery and 29 Provider Presets">
      <p align="center"><strong>Local Runtime Auto-Discovery &amp; 29 Provider Presets</strong><br>Probe localhost for 8 local runtimes (Ollama, LM Studio, llama.cpp, vLLM, Jan, LocalAI, MLX, KoboldCpp) with one-click install. Shale ships 29 presets (21 cloud + 8 local), with API keys kept in the OS keychain.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/empty-state-dark.png" alt="Shale Raycast-Style Empty State and Quick Onboarding">
      <p align="center"><strong>Raycast-Style Empty State &amp; Instant Onboarding</strong><br>Jump straight into 8-format chat migration, auto-detected local models, 4-Model Arena, or one of your first five assistant presets from a distraction-free start view.</p>
    </td>
  </tr>
</table>

<table>
  <tr>
    <td width="33%">
      <img src="docs/screenshots/arena-dark.png" alt="Shale 4-Model Arena Comparison">
      <p align="center"><strong>4-Model Side-by-Side Arena</strong><br>Stream up to 4 models concurrently with synced scrolling, live TTFT/tok/s/cost telemetry, winner badges, and one-click thread promotion.</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/quick-ask-dark.png" alt="Shale Quick Ask Floating Window">
      <p align="center"><strong>Quick Ask (<code>--quick-ask</code>)</strong><br>Spotlight-style 680 px borderless floating launcher with global hotkey support, instant streaming, and one-keystroke thread promotion (plus Arena from the in-app overlay).</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/settings-cost-dark.png" alt="Shale Usage, Cost Analytics, and Monthly Spend Guardrails">
      <p align="center"><strong>Usage, Cost &amp; Spend Guardrails</strong><br>Track exact input, cached, reasoning, and output tokens across cloud and zero-cost local models with configurable monthly USD guardrails.</p>
    </td>
  </tr>
  <tr>
    <td width="33%">
      <img src="docs/screenshots/slash-commands-dark.png" alt="Shale Inline Slash Commands and Local Knowledge Citations">
      <p align="center"><strong><code>/</code> Slash Commands &amp; Cited RAG</strong><br>Inline prompt-template picker with live filtering alongside expandable <code>[1]</code> file:line Local Knowledge citations.</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/themes-dark.png" alt="Shale 8 Built-in Themes and Live Zed Theme JSON Importer">
      <p align="center"><strong>8 Built-in Themes &amp; Zed JSON</strong><br>Switch palettes live across 8 curated themes or paste any standard Zed theme family JSON document.</p>
    </td>
    <td width="33%">
      <img src="docs/screenshots/compact-1024x700.png" alt="Shale Responsive Compact Layout at 1024x700">
      <p align="center"><strong>Responsive Compact Mode</strong><br>Auto-adapts at <code>1024×700</code> while preserving inline MCP approval cards, live <code>tok/s</code> sparklines, and full keyboard control.</p>
    </td>
  </tr>
</table>

---

## Core Capabilities

- **GPU-Native Rendering & Native Math/Mermaid**: Virtualized variable-height chat timeline (`MessageScroller`), 8 ms coalesced streaming, live tokens/sec sparklines, `syntect` syntax highlighting across ~200 languages, and zero-WebView GPUI rendering for **LaTeX math equations** and **Mermaid flowcharts, sequence, and state diagrams** (with clean source fallback and one-click copy).
- **Raycast-Style Empty State & Keyboard-First UX**: Focused start screen with instant action cards for chat migration, live-detected local runtimes, 4-Model Arena, and pills for your first five assistant presets; `⌘1`–`⌘9` / `Ctrl+1`–`Ctrl+9` preset shortcuts; inline `/` slash command & prompt library picker, fuzzy Command Palette (`⌘K` / `Ctrl+K`), Global FTS5 Search from the sidebar search button or the Command Palette (no shortcut), and instant **Keyboard Cheat-Sheet** (`⌘/` / `Ctrl+/`).
- **Non-Destructive Branching & Visual Branch Map**: Edit any user prompt or regenerate any assistant response to create a sibling branch (`< 2/3 >`), inspect every fork in the right-hand Branch Tree Map, and switch branches in microseconds (`O(siblings + depth)`). Right-click a message to permanently delete it together with the branch below it.
- **4-Model Side-by-Side Arena with Live Winner Badges & Myers Diff**: Send a single prompt to up to 4 models simultaneously with your active preset's system prompt and parameters (or a per-column override), reopen past runs from the Arena history, compare TTFT, throughput, and estimated USD cost with live `Fastest TTFT`, `Highest tok/s`, and `Lowest Cost` badges, toggle line-level **Myers `Diff vs Winner`** across columns, sync scroll, and promote the winning response into a full chat thread.
- **29 Provider Presets & 8 Local Runtime Auto-Discovery**: Native OpenAI, Anthropic, Google Gemini, OpenRouter, and OpenAI-compatible wire adapters plus **29 curated provider presets** (Groq, DeepSeek, Together AI, Mistral, Perplexity, xAI, Fireworks, Cerebras, SambaNova, Cohere, GitHub Models, Hugging Face, NVIDIA NIM, Hyperbolic, Nebius, SiliconFlow, Novita, LiteLLM, Azure OpenAI, Vercel AI Gateway, Cloudflare AI Gateway, and 8 local runtimes) with strict loopback auto-discovery for **Ollama, LM Studio, llama.cpp server, vLLM, Jan, LocalAI, MLX LM Server, and KoboldCpp** — supporting multi-instance installs, streaming reasoning replay, vision attachments, and connect-time DNS SSRF/redirect hardening.
- **Local Folder Knowledge Base RAG (`docs/KNOWLEDGE.md`)**: Built directly into SQLite WAL + FTS5. Manage folders and optional semantic embeddings in **Settings → Data → Local Knowledge Base (RAG)** and choose folders per conversation or reindex them from the right **Inspector** (`⌘I` / `Ctrl+I`) or composer pills. Incrementally hashes local code/docs/PDF folders (with `.gitignore`/`.shaleignore`, sensitive-file denylisting, symlink blocking, and pre-indexing secret redaction). Ships with a 100% offline zero-download **lexical** default (FTS5 BM25 + 256-dim quantized `i8` feature-hashed n-gram vectors fused via RRF — **4.20 ms p50** across 1,000 docs, not neural embeddings) and supports **optional neural semantic embeddings** via any configured Ollama, LM Studio, or OpenAI-compatible `/v1/embeddings` endpoint with automatic lexical fallback, injecting grounded **`[1]` file:line citations**.
- **Voice Dictation & Read-Aloud (`docs/VOICE.md`)**: Dictate into the draft with `⌘⇧L` / `Ctrl+Shift+L` through any OpenAI-compatible `/v1/audio/transcriptions` endpoint (OpenAI, Groq, local whisper.cpp), and listen to responses with offline system voices or an optional `/v1/audio/speech` endpoint.
- **8-Format Universal Migration Suite (`docs/MIGRATION.md`)**: Auto-detecting, bounded-memory chat history importer reachable from **Settings → Data → Universal Chat Import (8 Formats)** (or the **Import chats** start card), supporting **ChatGPT (streaming + branches), Claude, Cherry Studio, Chatbox, Open WebUI (branching trees), Shale JSON, Markdown, and JSONL**, plus idempotent deduplication and instant FTS5 indexing.
- **Opt-In Encrypted Multi-Device Sync (`docs/SYNC.md`)**: Keep chats, folders, presets, and prompts in step through a folder you own (Dropbox, iCloud Drive, Syncthing) from **Settings → Data → Multi-Device Sync**. Off by default, end-to-end encrypted, no hosted service, and API keys and MCP credentials are never synced.
- **5 IDE & Desktop MCP/Config Importers**: Clean-room, read-only JSON and YAML importers reachable from **Settings → Data → Import External IDE / App Config** (plus one-click platform-path buttons for Claude Desktop, Cursor, VS Code, and Zed in **Settings → MCP Servers**) for **Claude Desktop (`claude_desktop_config.json`), Cursor (`.cursor/mcp.json`), VS Code (`.vscode/mcp.json`), Zed (`settings.json`), and Continue (`~/.continue/config.yaml` or the deprecated `config.json`)** that automatically isolate every API key and secret env/header into the OS keychain.
- **Built-In Web Search (`docs/WEB_SEARCH.md`)**: Optional `web_search` and `web_fetch` tools (SearXNG, Brave, Tavily, or Kagi) with `[1]` citations. Each call waits for your approval unless you chose **Always allow** for that tool. Off by default; no MCP server required. The separate **Provider search** option, also off by default, uses Anthropic's own search for Claude 4.5 and later: Anthropic bills each search and runs it without asking you.
- **Deny-by-Default MCP Client**: Connect Model Context Protocol servers over stdio (with `.env_clear()` subprocess isolation and bounded stderr draining) or Streamable HTTP. Every tool call waits for your approval unless you chose **Always allow** for that tool, and a grant pauses while the chat holds text from outside. Server prompts appear in the `/` menu and server resources under `@mcp`, size-capped and labelled as external content.
- **8 Built-in Themes & Live Zed JSON Import**: Ships with **Shale Dark**, **Shale Light**, **Shale High-Contrast Dark**, **Shale High-Contrast Light**, **Catppuccin Mocha**, **Gruvbox Dark**, **Tokyo Night**, and **Rosé Pine Dawn**, and imports standard Zed theme family JSON files live.
- **Pure-Rust Core & Desktop Engines**: Built-in zero-JS engines for **LaTeX Math** (`math.rs`), **Mermaid Diagrams** (`mermaid.rs`), **Structured Myers Diffs** (`diff.rs`), **Prompt Template Library** (`prompts.rs` with `/command text` and the built-ins `{{clipboard}}`, `{{date}}`, `{{model}}`, and `{{selection}}`, which asks you for the text; a line that starts with a template command runs it, unless you press `Esc` first to send it as text), **Context-Window & Spend Budgeting / Branch Compaction** (`context_budget.rs`), and **Cross-Platform Global Hotkeys + Wayland XDG GlobalShortcuts Portal** (`crates/shale-app/src/hotkey/`).
- **OS Keychain Secret Isolation**: API keys and MCP environment/header secrets are stored via the OS keychain (`SecretKey` zeroes its full backing buffer with `write_volatile` on drop and redacts to `[REDACTED]` in logs) and never enter SQLite or atomic `0600` exports. On Linux the keychain is the D-Bus Secret Service; without that daemon, keys stay in a volatile in-memory store and are discarded on exit.

---

## Keyboard-First Workflow

| Action | macOS | Linux / Windows |
| --- | --- | --- |
| Command Palette | `⌘K` | `Ctrl+K` |
| Keyboard Cheat-Sheet | `⌘/` | `Ctrl+/` |
| Global FTS5 Search | No shortcut — sidebar search button or Command Palette | No shortcut — sidebar search button or Command Palette |
| Find in Conversation | `⌘F` | `Ctrl+F` |
| Quick Ask Mode | `⌘⇧Space` | `Ctrl+Shift+Space` |
| 4-Model Arena Mode | `⌘⇧A` | `Ctrl+Shift+A` |
| New Conversation | `⌘N` | `Ctrl+N` |
| Switch Assistant Preset (1–9) | `⌘1` – `⌘9` | `Ctrl+1` – `Ctrl+9` |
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
├── shale-net        # Shared SSRF blocklist, DNS-pinning resolver, and proxy preflight for provider & MCP HTTP clients
├── shale-store      # SQLite WAL + FTS5 persistence, Local Folder Knowledge Base RAG, 8-format Universal Migration Suite, OS keychain SecretStore
├── shale-providers  # Streaming HTTP/SSE adapters, 29 provider presets, 8 local runtime auto-discovery, 5 IDE/MCP config importers, 8 ms coalescer
├── shale-mcp        # JSON-RPC 2.0 MCP client (stdio & Streamable HTTP), .env_clear() isolation, Pending -> Approved gate
├── shale-ui         # GPUI views, virtualized chat timeline, Arena, Inspector, Quick Ask, `/` slash picker, cheat-sheet, themes (zero network/disk I/O)
├── shale-app        # Desktop binary wiring GPUI event loop to dedicated Tokio ShaleEngine, global hotkey/Wayland XDG portal, and live RSS telemetry
└── shale-bench      # Deterministic corpus generator, mock SSE server, 14-gate CI & headline budget verifier, and process-tree comparison harness
```

Deep dive: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

---

## Installing the Linux Release Archive

There are also `.deb`, `.rpm`, Flatpak and AppImage files for `x86_64` and `aarch64`. See [Installing Shale on Linux](docs/INSTALL_LINUX.md) for all of them, for what Shale needs from your system, and for the limits of the Flatpak.

Extract the archive and run its installer as your normal user, not with `sudo`. It installs for that user only:

```bash
tar -xzf shale-<version>-x86_64-unknown-linux-gnu.tar.gz
cd shale-<version>-x86_64-unknown-linux-gnu
./install.sh
```

It copies the binary to `~/.local/bin/shale`, and the desktop entry, icon, and AppStream metadata to `${XDG_DATA_HOME:-~/.local/share}`. The desktop entry uses the absolute path of the binary, so the app launcher works even when `~/.local/bin` is not on `PATH`. Run a newer archive's `install.sh` to update. If one of these files was not put there by the installer, or was changed since, the installer names it and stops without replacing anything; `./install.sh --replace` replaces it. To uninstall, delete `~/.local/bin/shale` and, under the data directory, `applications/dev.shale.app.desktop`, `icons/hicolor/scalable/apps/shale.svg`, `metainfo/dev.shale.app.metainfo.xml`, and `dev.shale.app.installed-files`.

---

## Building & Running from Source

### Prerequisites

- Rust 1.100.0+ (`edition = "2024"`). `rust-toolchain.toml` pins 1.100.1 for development and CI.
- **Linux**: `clang`, `mold`, `pkg-config`, `libfontconfig-dev`, `libwayland-dev`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`, `libx11-xcb-dev`, `libzstd-dev`, the Vulkan loader and drivers (`libvulkan1`, `mesa-vulkan-drivers`), and `Inter` / `JetBrains Mono` fonts. Persistent API keys require a D-Bus **Secret Service** daemon (GNOME Keyring or KWallet) on the session bus. Headless, minimal, and window-manager-only setups without that daemon fall back to a volatile in-memory store: keys are discarded when Shale exits and are never written to disk.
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
# (or activate Quick Ask in the instance that is already running)
./target/release/shale --quick-ask

# Use a custom SQLite database file (or :memory:)
./target/release/shale --db ./my-workspace.db
```

Quit every open Shale window before you update. An update can change the database format, and an older version that is still running may then fail to save messages.

### Run Tests & Checks

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --exclude shale-ui --no-fail-fast --locked
cargo test -p shale-ui --lib --test ui_interactions --no-fail-fast --locked

# Regenerate deterministic offscreen gallery screenshots from demo_showcase_state() fixtures
SHALE_SCREENSHOT_DIR=/tmp/shale-screenshots cargo test -p shale-ui --test render_screenshots
```

---

## Documentation

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — Crate boundaries, threading model, and coalesced GPU streaming pipeline
- [`docs/KNOWLEDGE.md`](docs/KNOWLEDGE.md) — Local Folder Knowledge Base RAG, built-in lexical BM25 + feature-hashed fallback, optional `/v1/embeddings` semantic retrieval, and `[1]` citations
- [`docs/MIGRATION.md`](docs/MIGRATION.md) — Switching from ChatGPT, Claude, Cherry Studio, Chatbox, Open WebUI, Claude Desktop, Cursor, VS Code, Zed, and Continue
- [`docs/PROVIDERS.md`](docs/PROVIDERS.md) — Configuring 29 presets (21 cloud + 8 local), startup detection of Ollama and LM Studio, and on-demand discovery of 8 local runtimes
- [`docs/INSTALL_LINUX.md`](docs/INSTALL_LINUX.md) — Linux packages, what they need from the system, and the limits of the Flatpak
- [`docs/VOICE.md`](docs/VOICE.md) — Dictation, read-aloud, transcription and speech endpoints, and microphone permissions
- [`docs/MCP.md`](docs/MCP.md) — Configuring stdio and Streamable HTTP MCP servers and tool approval security
- [`docs/WEB_SEARCH.md`](docs/WEB_SEARCH.md) — Built-in web search and page fetch tools, search backends, and provider-native search
- [`docs/THEMES.md`](docs/THEMES.md) — 8 built-in themes, design tokens, and live Zed theme JSON import
- [`docs/LOCALIZATION.md`](docs/LOCALIZATION.md) — Interface languages, message catalogs, and how to improve or add a translation
- [`docs/KEYBINDINGS.md`](docs/KEYBINDINGS.md) — Complete keyboard shortcuts reference
- [`BENCHMARKS.md`](BENCHMARKS.md) — Full reproducible 14-gate benchmark disclosure, headline budgets, scope notes, and methodology
- [`CONTRIBUTING.md`](CONTRIBUTING.md) & [`SECURITY.md`](SECURITY.md) — Contribution guidelines and security policy

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
