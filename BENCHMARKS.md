# Shale Performance Benchmarks

All numbers below are real measurements captured directly by `shale-bench`. Hardware-dependent GPU frame-pacing and cross-application desktop comparisons are cleanly separated from deterministic headless CI gates and never fabricated.

## Host & Build Environment Disclosure

| Property | Value |
| --- | --- |
| Timestamp (UTC) | `2026-12-13T10:01:55Z` |
| Operating System | Ubuntu 24.04.5 LTS (`Linux 6.18.65`) |
| Architecture | `x86_64` |
| CPU | Intel(R) Xeon(R) CPU @ 2.30GHz (2 logical cores) |
| System RAM | 7958 MiB |
| Graphics / Display | Lavapipe Software Vulkan (no hardware /dev/dri); X11 (:99) |
| Rust Toolchain | `rustc 1.100.0 (0ef1bc386 2026-11-09)` |
| Build Profile | `release` |
| Deterministic Seed | `0x5348414C455F4231` |

## 1. Deterministic CI Performance Gates (Measured)

| Gate | Workload | Budget | p50 | p95 | p99 | Max | Status | Notes |
| --- | --- | --- | ---: | ---: | ---: | ---: | :---: | --- |
| **ConversationTree Load** | 10000 branching messages (`from_messages`) | `p50 < 25.0 ms` | 5.266 ms | 8.775 ms | 8.838 ms | 8.853 ms | **PASS** | meets < 10 ms O(N) target (10000 nodes, max trunk depth >= 1000) |
| **ConversationTree Branch Switch** | `switch_sibling` at depth 1000 (100 switches) | `p50 < 1.0 ms` | 0.055 ms | 0.072 ms | 0.083 ms | 0.099 ms | **PASS** | O(depth) ancestor update + preferred leaf descent (54.8 µs median) |
| **SQLite FTS5 Search** | 100000 messages (2000 chats × 50), 50 `bm25`+`snippet` queries (`LIMIT 50`) | `p50 < 50.0 ms` | 15.150 ms | 60.956 ms | 68.192 ms | 73.373 ms | **PASS** | 2000 ranked hits across 50 queries; DB size 215.5 MiB (seeded in 23.41s, WAL + porter unicode61) |
| **Working-Set Memory RSS** | 50 chats × 500 messages = 25000 loaded nodes + summaries + WAL handle | `< 250 MB` | 72.24 MiB | — | — | 72.24 MiB | **PASS** | VmRSS 72.2 MiB (PSS 71.5 MiB; working-set delta +0.0 MiB) |
| **4-Way Arena Parallel SSE Flush CPU** | 4 concurrent streams × 80 tok/s (800 tokens total, 8 ms frame coalescer) | `p95 < 2.0 ms/flush & 0 dropped` | 0.000 ms | 0.001 ms | 0.001 ms | 0.033 ms | **PASS** | 800/800 tokens verified (0 dropped), 321.3 agg tok/s, avg TTFT 42.2 ms, 800 coalesced flushes |
| **Stripped Release Binary Size** | `target/release/shale` | `< 30.0 MB (< 30,000,000 B)` | 27.76 MB | — | — | 27.76 MB | **PASS** | 27764880 bytes (27.76 MB / 26.48 MiB) |

## 2. 4-Way Parallel Arena SSE Stream Telemetry

| Column | Model | Tokens | Coalesced Flushes | TTFT (ms) | Total (ms) | Stream Rate (tok/s) |
| :---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | `shale-mock-alpha` | 200 | 200 | 43 | 2532 | 80.4 |
| 2 | `shale-mock-beta` | 200 | 200 | 42 | 2532 | 80.3 |
| 3 | `shale-mock-gamma` | 200 | 200 | 42 | 2531 | 80.4 |
| 4 | `shale-mock-delta` | 200 | 200 | 42 | 2531 | 80.4 |

## 3. Desktop GPU & Cross-Application Comparison Targets

Headless CI VMs frequently run software rasterizers (e.g., Lavapipe Vulkan over Xvfb) and do not have proprietary/third-party desktop clients installed. Run `shale-bench compare` on target Metal (macOS) or hardware Vulkan (Linux/Windows) workstations to populate side-by-side numbers:

| Metric | Shale Target Budget | Cherry Studio / Chatbox Baseline | Measurement Command |
| --- | --- | --- | --- |
| Cold start to first frame | `p50 < 150 ms` | Run `shale-bench compare` on target hardware | `cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv` |
| Idle full process-tree RSS / PSS | `p50 < 50 MB` | Run `shale-bench compare` on target hardware | Sums main + all Electron renderer/GPU/utility child processes |
| 10,000-message GPU scroll pacing | `p50 < 8.3 ms` (`p95 < 12.0 ms`, 120 FPS) | Run on hardware Metal/Vulkan display | Seed identical corpus via `shale-bench seed --preset 10k` |

### Reproducing Benchmarks Locally

```bash
# 1. Run all deterministic CI performance gates
cargo run --release -p shale-bench -- ci --out-md BENCHMARKS.md --out-csv bench_results.csv --fail-on-budget

# 2. Generate identical 1k / 10k / 100k SQLite, JSON, and ChatGPT archives
cargo run --release -p shale-bench -- seed --preset all --out-dir ./bench-corpus

# 3. Launch deterministic 80 tok/s OpenAI-compatible mock SSE server
cargo run --release -p shale-bench -- mock-server --port 11499 --tps 80 --ttft-ms 120

# 4. Run 20-iteration cold-launch & full process-tree RSS/PSS comparison
cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv
```
