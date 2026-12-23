# Shale Performance Benchmarks

All numbers below are real measurements captured directly by `shale-bench`.

**Measurement Scope:** Section 1 reports **headless library and storage microbenchmarks** plus release binary size captured on the host disclosed below. They do **not** measure full-GUI application RAM (GPUI runtime, fonts, text layout, GPU textures/buffers), end-to-end token-to-pixel latency, GPU scroll/streaming frame pacing (FPS or dropped frames), or Electron competitor baselines. Hardware-dependent GUI and cross-application metrics are listed separately in Section 4 as **not yet measured** until captured on real desktop GPU hardware.

## Host & Build Environment Disclosure

| Property | Value |
| --- | --- |
| Timestamp (UTC) | `2026-12-14T07:29:35Z` |
| Operating System | Ubuntu 24.04.5 LTS (`Linux 6.18.65`) |
| Architecture | `x86_64` |
| CPU | Intel(R) Xeon(R) CPU @ 2.30GHz (2 logical cores) |
| System RAM | 7958 MiB |
| Graphics / Display | Lavapipe Software Vulkan (no hardware /dev/dri); X11 (:99) |
| Rust Toolchain | `rustc 1.100.0 (0ef1bc386 2026-11-09)` |
| Build Profile | `release` |
| Deterministic Seed | `0x5348414C455F4231` |

> Interpret all timings and memory figures strictly in the context of the host hardware and graphics environment disclosed above (2-vCPU Lavapipe software-Vulkan VM, not desktop GPU hardware).

## 1. Deterministic Headless CI Gates (Library & Storage Microbenchmarks)

| Gate | Workload | Budget | p50 | p95 | p99 | Max | Status | Notes |
| --- | --- | --- | ---: | ---: | ---: | ---: | :---: | --- |
| **ConversationTree Load** | 10000 branching messages (`from_messages`) | `p50 < 25.0 ms` | 6.034 ms | 9.995 ms | 10.349 ms | 10.438 ms | **PASS** | meets < 10 ms O(N) target (10000 nodes, max trunk depth >= 1000) |
| **ConversationTree Branch Switch** | `switch_sibling` at depth 1000 (100 switches) | `p50 < 1.0 ms` | 0.056 ms | 0.080 ms | 0.098 ms | 0.116 ms | **PASS** | O(depth) ancestor update + preferred leaf descent (56.3 µs median) |
| **SQLite FTS5 Search** | 100000 messages (2000 chats × 50), 50 `Store::search_messages` queries (`LIMIT 50`) | `p50 < 50.0 ms` | 21.210 ms | 70.381 ms | 76.198 ms | 76.886 ms | **PASS** | 2250 ranked hits across 50 `shale-store` queries; DB size 358.1 MiB (seeded in 94.72s, WAL + porter unicode61) |
| **Store Working-Set RSS (Headless)** | 50 chats × 500 messages = 25000 loaded `shale-store` trees + summaries + WAL handle (headless `Store::load_tree` probe; excludes GPUI, fonts, layout, GPU buffers) | `< 250 MiB` | 134.66 MiB | — | — | 134.66 MiB | **PASS** | VmRSS 134.7 MiB (PSS 132.2 MiB; working-set delta +131.3 MiB; isolated child process; library-only, not full GUI app RAM) |
| **4-Way Arena Flush CPU, Tokens Dropped (Headless)** | 4 concurrent `shale-providers` streams × 80 tok/s (800 tokens, 8 ms coalescer + Markdown string append/block split; no GPUI layout/paint) | `p95 < 2.0 ms/flush & 0 dropped tokens` | 0.008 ms | 0.014 ms | 0.037 ms | 0.044 ms | **PASS** | 800/800 tokens verified (0 dropped tokens; does not measure token-to-pixel or dropped frames), 323.3 agg tok/s, avg TTFT 41.5 ms, 322 coalesced flushes (60% reduction), 334 Markdown blocks parsed |
| **Release Download Size (`gzip -9`)** | `target/release/shale` (`-C link-arg=-fuse-ld=mold -C force-unwind-tables=no`, stripped, CI run `50271852814` @ `74a632e`) | `< 30.0 MB` gzip-9 (`< 60.0 MB` raw) | 20.93 MB | — | — | 20.93 MB | **PASS** | 20,932,936 B compressed (20.93 MB / 19.96 MiB, headroom +9.07 MB / 30.2%); 48,991,688 B raw (48.99 MB / 46.72 MiB, headroom +11.01 MB / 18.3%) |
| **Knowledge Base Hybrid Search** | 1000 local docs (1193 chunks), 30 hybrid BM25+vector queries (`top_k=8`) | `p50 < 200.0 ms` | 4.197 ms | 5.505 ms | 5.926 ms | 6.037 ms | **PASS** | indexed 1000 docs (1193 chunks) in 1166.4 ms (857.3 docs/s); 30/30 queries returned 240 cited passages; DB 12.3 MiB |

> Release builds have since switched to `panic = "unwind"` with unwind tables so that background panics are recoverable. In an otherwise identical local cross build for Linux x86_64 at `400db5a`, this grew the stripped binary from 20.92 MB to 24.01 MB `gzip -9` and from 48.94 MB to 55.31 MB raw. The size rows here predate the change.

### Methodology & Scope Notes

- **Store Working-Set RSS (Headless)**: Runs `shale-bench working-set-probe` in an isolated child process that only calls `Store::list_conversations` and `Store::load_tree`. It does **not** initialize GPUI, load fonts, run text layout, or allocate GPU buffers; full-GUI application RAM with 50 chats × 500 messages loaded is **not yet measured**.
- **4-Way Arena Flush CPU, Tokens Dropped (Headless)**: Measures only headless 8 ms coalescer flush CPU (string append + incremental Markdown block splitting) and verifies dropped *tokens* against a local mock SSE server. It does **not** measure end-to-end token-to-pixel latency or UI dropped frames; both are **not yet measured**.
- **Core & Storage Microbenchmarks**: `ConversationTree` load/switch, SQLite FTS5 search, and Local Knowledge Base hybrid search time headless `shale-core` and `shale-store` crate paths directly without GUI rendering.

## 2. 4-Way Parallel Arena SSE Stream Telemetry (Headless)

Headless `shale-providers` + `shale-core::markdown` telemetry against the local deterministic mock SSE server (no GPU layout or painting):

| Column | Model | Tokens | Coalesced Flushes | Markdown Blocks | TTFT (ms) | Total (ms) | Stream Rate (tok/s) |
| :---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | `shale-mock-alpha` | 200 | 79 | 83 | 42 | 2502 | 81.3 |
| 2 | `shale-mock-beta` | 200 | 79 | 83 | 41 | 2515 | 80.8 |
| 3 | `shale-mock-gamma` | 200 | 82 | 85 | 41 | 2515 | 80.8 |
| 4 | `shale-mock-delta` | 200 | 82 | 83 | 42 | 2516 | 80.8 |

## 3. Local Knowledge Base Indexing & Hybrid Search Telemetry (Headless)

| Metric | Value |
| --- | ---: |
| Documents Indexed | 1000 (300 `.md`, 300 `.rs`, 200 `.ts`, 200 `.txt`) |
| Chunks Written | 1193 |
| Corpus / Index Size | 2.02 MiB corpus / 12.34 MiB SQLite+WAL |
| Indexing Wall Time | 1166.4 ms |
| Indexing Throughput | 857.3 docs/sec (1022.8 chunks/sec) |
| Hybrid Queries (BM25 + Vector RRF) | 30/30 with hits (240 cited passages) |
| Hybrid Query Latency (p50 / p95 / p99 / max) | 4.197 / 5.505 / 5.926 / 6.037 ms |

## 3.5 Head-to-Head Linux Xvfb Comparison (Shale vs. Cherry Studio & Chatbox)

Captured on `2026-12-18` on the exact same Ubuntu 24.04.5 LTS (`x86_64`, 2-vCPU Intel Xeon @ 2.30 GHz, `Xvfb` + Lavapipe software Vulkan) host using `shale-bench compare --mode cold --runs 10 --settle-ms 2500 --dataset none` with OS page caches dropped (`sudo /proc/sys/vm/drop_caches`) before all 30/30 cold launches. Raw per-run data: [`benchmarks/compare_linux_xvfb.csv`](benchmarks/compare_linux_xvfb.csv).

- **Shale `0.1.0`** (`74a632e`, `RUSTFLAGS="-C link-arg=-fuse-ld=mold -C force-unwind-tables=no"`): `48,991,688 B` (`48.99 MB` / `46.72 MiB`) stripped raw binary, `20,932,936 B` (`20.93 MB` / `19.96 MiB`) `gzip -9`; `SHALE_BENCH_READY_FILE` first-frame signal.
- **Cherry Studio `v2.2.8`** (`Cherry-Studio-2.2.8-linux-x64.AppImage`, `354,930,143 B` = `354.9 MB` / `338.5 MiB` download, `~1,126 MiB` / `1.1 GiB` extracted): launched with `--no-sandbox --disable-gpu-sandbox --disable-gpu`, verified X11 window mapping via `xdotool`.
- **Chatbox `v1.25.1`** (`Chatbox-1.25.1-amd64.deb`, `154.6 MB` / `147.5 MiB` download, `546 MiB` extracted): launched with `--no-sandbox --disable-gpu-sandbox --disable-gpu`, verified X11 window mapping via `xdotool`.

| Application | Linux x64 Download *(decimal MB)* | Unpacked Disk *(binary MiB)* | Cold Start p50 / p95 (ms) | Idle Tree RSS p50 / p95 (MiB) | Idle Tree PSS p50 (MiB) | Processes (p50) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Shale `0.1.0`** | **20.9 MB** *(gzip-9 binary)* | **46.7 MiB** | **616.74 / 740.64** | **174.70 / 174.83** | **153.85** | **1** |
| **Chatbox `v1.25.1`** | 154.6 MB *(`.deb` installer)* | 546 MiB | 5,766.65 / 6,165.28 | 1,012.06 / 1,027.51 | 722.69 | 6 |
| **Cherry Studio `v2.2.8`** | 354.9 MB *(`.AppImage`)* | ~1,126 MiB | 6,288.95 / 7,122.08 | 1,173.94 / 1,201.25 | 750.16 | 7 |

> **Note:** On native desktop hardware (Apple Silicon Metal / Linux hardware Vulkan / Windows DirectX), Shale avoids Lavapipe's software-Vulkan RSS and CPU shader initialization overhead, while Electron runs with GPU acceleration enabled. Native hardware-GPU desktop baselines remain tracked in Section 4 below.

## 4. Unmeasured Full-GUI Desktop & Cross-Application Targets

Headless CI VMs run software rasterizers (e.g., Lavapipe Vulkan over Xvfb) and do not have third-party desktop clients installed. **None of the hardware-GPU full-GUI metrics or native Metal/DirectX Electron competitor baselines below have been measured yet**, and no claims are made for them until captured on real Metal (macOS) or hardware Vulkan/DirectX (Linux/Windows) workstations:

| Metric | Design Target | Status | Competitor Baseline | Measurement Command |
| --- | --- | :---: | --- | --- |
| Cold start to first frame | `p50 < 150 ms` | Not yet measured | Run `shale-bench compare` on target hardware | `cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv` |
| Idle full process-tree RSS / PSS | `p50 < 50 MiB` | Not yet measured | Run `shale-bench compare` on target hardware | Sums main + all Electron renderer/GPU/utility child processes |
| Full-GUI working-set RAM (50 chats × 500 msgs, incl. GPUI/fonts/GPU) | `< 250 MiB` | Not yet measured | Not yet measured | Measure live GUI process tree on desktop hardware |
| Token-to-pixel streaming latency & 4-way Arena dropped frames | `< 1 frame` / `0 dropped frames` | Not yet measured | Not yet measured | Requires live GPU frame-timing instrumentation on desktop hardware |
| 10,000-message GPU scroll frame pacing | `p50 < 8.3 ms` (`p95 < 12.0 ms`) | Not yet measured | Run on hardware Metal/Vulkan display | Seed identical corpus via `shale-bench seed --preset 10k` |

### Reproducing Benchmarks Locally

```bash
# 1. Run all deterministic headless CI performance gates
cargo run --release -p shale-bench -- ci --out-md BENCHMARKS.md --out-csv bench_results.csv --fail-on-budget

# 2. Generate identical 1k / 10k / 100k SQLite, JSON, and ChatGPT archives
cargo run --release -p shale-bench -- seed --preset all --out-dir ./bench-corpus

# 3. Launch deterministic 80 tok/s OpenAI-compatible mock SSE server
cargo run --release -p shale-bench -- mock-server --port 11499 --tps 80 --ttft-ms 120

# 4. Run 20-iteration cold-launch & full process-tree RSS/PSS comparison
cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv
```
