# Shale Performance Benchmarks

All numbers below are real measurements captured directly by `shale-bench`. Hardware-dependent GPU frame-pacing and cross-application desktop comparisons are cleanly separated from deterministic headless CI gates and never fabricated.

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

## 1. Deterministic CI Performance Gates (Measured)

| Gate | Workload | Budget | p50 | p95 | p99 | Max | Status | Notes |
| --- | --- | --- | ---: | ---: | ---: | ---: | :---: | --- |
| **ConversationTree Load** | 10000 branching messages (`from_messages`) | `p50 < 25.0 ms` | 6.034 ms | 9.995 ms | 10.349 ms | 10.438 ms | **PASS** | meets < 10 ms O(N) target (10000 nodes, max trunk depth >= 1000) |
| **ConversationTree Branch Switch** | `switch_sibling` at depth 1000 (100 switches) | `p50 < 1.0 ms` | 0.056 ms | 0.080 ms | 0.098 ms | 0.116 ms | **PASS** | O(depth) ancestor update + preferred leaf descent (56.3 µs median) |
| **SQLite FTS5 Search** | 100000 messages (2000 chats × 50), 50 `Store::search_messages` queries (`LIMIT 50`) | `p50 < 50.0 ms` | 21.210 ms | 70.381 ms | 76.198 ms | 76.886 ms | **PASS** | 2250 ranked hits across 50 `shale-store` queries; DB size 358.1 MiB (seeded in 94.72s, WAL + porter unicode61) |
| **Working-Set Memory RSS** | 50 chats × 500 messages = 25000 loaded `shale-store` trees + summaries + WAL handle | `< 250 MiB` | 134.66 MiB | — | — | 134.66 MiB | **PASS** | VmRSS 134.7 MiB (PSS 132.2 MiB; working-set delta +131.3 MiB; isolated child process) |
| **4-Way Arena Parallel SSE Flush CPU** | 4 concurrent `shale-providers` streams × 80 tok/s (800 tokens, 8 ms coalescer + incremental Markdown) | `p95 < 2.0 ms/flush & 0 dropped` | 0.008 ms | 0.014 ms | 0.037 ms | 0.044 ms | **PASS** | 800/800 tokens verified (0 dropped), 323.3 agg tok/s, avg TTFT 41.5 ms, 322 coalesced flushes (60% reduction), 334 Markdown blocks parsed |
| **Stripped Release Binary Size** | `target/release/shale` | `< 30.0 MB (< 30,000,000 B)` | 29.93 MB | — | — | 29.93 MB | **PASS** | 29932496 bytes (29.93 MB / 28.55 MiB) |
| **Knowledge Base Hybrid Search** | 1000 local docs (1193 chunks), 30 hybrid BM25+vector queries (`top_k=8`) | `p50 < 200.0 ms` | 4.197 ms | 5.505 ms | 5.926 ms | 6.037 ms | **PASS** | indexed 1000 docs (1193 chunks) in 1166.4 ms (857.3 docs/s); 30/30 queries returned 240 cited passages; DB 12.3 MiB |

## 2. 4-Way Parallel Arena SSE Stream Telemetry

| Column | Model | Tokens | Coalesced Flushes | Markdown Blocks | TTFT (ms) | Total (ms) | Stream Rate (tok/s) |
| :---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | `shale-mock-alpha` | 200 | 79 | 83 | 42 | 2502 | 81.3 |
| 2 | `shale-mock-beta` | 200 | 79 | 83 | 41 | 2515 | 80.8 |
| 3 | `shale-mock-gamma` | 200 | 82 | 85 | 41 | 2515 | 80.8 |
| 4 | `shale-mock-delta` | 200 | 82 | 83 | 42 | 2516 | 80.8 |

## 3. Local Knowledge Base Indexing & Hybrid Search Telemetry

| Metric | Value |
| --- | ---: |
| Documents Indexed | 1000 (300 `.md`, 300 `.rs`, 200 `.ts`, 200 `.txt`) |
| Chunks Written | 1193 |
| Corpus / Index Size | 2.02 MiB corpus / 12.34 MiB SQLite+WAL |
| Indexing Wall Time | 1166.4 ms |
| Indexing Throughput | 857.3 docs/sec (1022.8 chunks/sec) |
| Hybrid Queries (BM25 + Vector RRF) | 30/30 with hits (240 cited passages) |
| Hybrid Query Latency (p50 / p95 / p99 / max) | 4.197 / 5.505 / 5.926 / 6.037 ms |

## 4. Desktop GPU & Cross-Application Comparison Targets

Headless CI VMs frequently run software rasterizers (e.g., Lavapipe Vulkan over Xvfb) and do not have proprietary/third-party desktop clients installed. Run `shale-bench compare` on target Metal (macOS) or hardware Vulkan (Linux/Windows) workstations to populate side-by-side numbers:

| Metric | Shale Target Budget | Cherry Studio / Chatbox Baseline | Measurement Command |
| --- | --- | --- | --- |
| Cold start to first frame | `p50 < 150 ms` | Run `shale-bench compare` on target hardware | `cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv` |
| Idle full process-tree RSS / PSS | `p50 < 50 MiB` | Run `shale-bench compare` on target hardware | Sums main + all Electron renderer/GPU/utility child processes |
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
