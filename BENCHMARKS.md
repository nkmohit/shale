# Shale Performance Benchmarks

All numbers below are real measurements captured directly by `shale-bench`.

**Measurement Scope:** Section 1 covers all 13 `shale-bench ci` gates in two tables. The first reports **headless library and storage microbenchmarks** plus release binary size captured on the host disclosed below. The second reports headless GPUI and Xvfb/Lavapipe **proxies** captured on a CI runner. Neither table measures full-GUI application RAM (GPUI runtime, fonts, text layout, GPU textures/buffers), end-to-end token-to-pixel latency, GPU scroll/streaming frame pacing (FPS or dropped frames), or Electron competitor baselines. Hardware-dependent GUI and cross-application metrics are listed separately in Section 4 as **not yet measured** until captured on real desktop GPU hardware.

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

> Release builds have since switched to `panic = "unwind"` with unwind tables so that background panics are recoverable. In an otherwise identical local cross build for Linux x86_64 at `400db5a`, this grew the stripped binary from 20.92 MB to 24.01 MB `gzip -9` and from 48.94 MB to 55.31 MB raw. CI measured the switched build at 24,118,056 B (24.12 MB) `gzip -9` and 55,561,672 B (55.56 MB) raw in [run `51372952840`](https://github.com/nkmohit/shale/actions/runs/51372952840) at `8f23a2a4`, which leaves 5.88 MB (19.6%) and 4.44 MB (7.4%) under the budgets. The size rows here predate the change.

### GPUI and App Runtime Proxies (Gates 8a–9c)

These six gates come from a different host than the table above, so do not compare the two tables. The figures are copied from the console log of the scheduled `Performance & Size Gates` run [`50623310235`](https://github.com/nkmohit/shale/actions/runs/50623310235) on `main` at `400db5a` (2026-12-20, GitHub-hosted `ubuntu-26.04` runner, `rustc 1.100.1`, release profile, Xvfb + Lavapipe). That log records neither the CPU model nor the minimum and maximum samples.

The figures of gates 2 and 8a–8c on this page come from **older, easier workloads** and must be replaced by the next full capture. Gate 2 searched text made of six fixed paragraphs, and only for words that it contains. Gate 8a showed about 90 neighbouring rows made of four texts. Gate 8b timed a frame that did not show the new text yet, in a reply of under 300 characters. Gate 8c set the text of the composer directly, without a key event. The current workloads are described in the methodology notes below.

All six are **headless or software-rendered proxies**. Gates 8a–8c time CPU layout and paint without a GPU, and gates 9a–9c launch the release binary under Xvfb/Lavapipe. None of them is a hardware-GPU result; those are still not yet measured (Section 4).

| Gate | Workload | Budget | p50 | p95 | p99 | Max | Status | Notes |
| --- | --- | --- | ---: | ---: | ---: | ---: | :---: | --- |
| **10k Scroll Frame Pacing (Headless GPUI)** | 10000 virtualized messages, 30 scroll steps @ 1440×900 | `p50 < 12.0 ms & p95 < 25.0 ms` | 2.280 ms | 6.044 ms | 6.165 ms | not recorded | **PASS** | headless GPUI CPU layout+paint proxy (no GPU present; hardware target: 120 Hz / p50 < 8.3 ms, p95 < 12.0 ms) |
| **Stream Delta Apply + CPU Paint Proxy (Headless GPUI)** | 30 `StreamDelta` -> `render_frame` commits @ 1440×900 | `p50 < 8.3 ms & p95 < 16.6 ms` | 1.912 ms | 1.969 ms | 1.999 ms | not recorded | **PASS** | headless GPUI CPU delta-apply+paint proxy (no GPU present; hardware target: < 1 frame / 8.3 ms at 120 Hz) |
| **Key Input + CPU Paint Proxy (Headless GPUI)** | 30 composer keystrokes -> `render_frame` @ 1440×900 | `p50 < 10.0 ms & p95 < 16.6 ms` | 1.728 ms | 1.770 ms | 1.802 ms | not recorded | **PASS** | headless GPUI CPU input+layout+paint proxy (no GPU present; hardware target: p95 < 10.0 ms) |
| **Cold Start to First Frame** | 5 isolated launches of `target/release/shale` | `p50 < 2000 ms` | 132.258 ms | 922.968 ms | 1078.060 ms | not recorded | **PASS** | 5/5 verified via SHALE_BENCH_READY_FILE (Xvfb/Lavapipe software Vulkan CI ceiling; hardware desktop target: p50 < 150 ms) |
| **Idle Memory RSS (Empty Window)** | 5 runs, full process tree after 5000 ms settle | `p50 < 250 MiB` | 177.426 MiB | 178.437 MiB | 178.622 MiB | not recorded | **PASS** | 5/5 runs sampled; PSS p50 172.7 MiB; settled 5000 ms (Xvfb/Lavapipe software Vulkan CI ceiling includes Mesa/LLVM software-GPU pages; hardware desktop target: p50 < 50 MiB) |
| **Idle CPU (Background)** | 5 runs, 2000 ms idle window after 5000 ms settle | `p50 < 2.0% & p95 < 5.0%` | 0.500 % | 0.500 % | 0.500 % | not recorded | **PASS** | 5/5 runs sampled over 2000 ms idle window after 5000 ms settle (hardware target: < 1.0% / ~0%) |

> **Known instability:** gates 9a–9c do not pass on every run. At the same commit, the scheduled runs [`50830923637`](https://github.com/nkmohit/shale/actions/runs/50830923637) and [`51075644716`](https://github.com/nkmohit/shale/actions/runs/51075644716) failed them because 2 of 5 and 1 of 5 launches did not signal a first frame within 15 s. Those runs kept no app output. The first failure with output, [run `51348221743`](https://github.com/nkmohit/shale/actions/runs/51348221743), shows that launch 4 of 5 did not hang: it aborted after 224 ms with `failed to connect to X server ":99"`. The likely cause is the test display, not a slow start. By default Xvfb resets when its last client disconnects and drops clients that are still connecting, and the app's global hotkey probe opens and closes a connection while the window backend connects. CI now starts Xvfb with `-noreset`. This explanation comes from the Xvfb and app sources and has not been reproduced in isolation. CI keeps the output of every launch in the `benchmark-report` artifact, so a new failure can be diagnosed.

### Methodology & Scope Notes

- **Store Working-Set RSS (Headless)**: Runs `shale-bench working-set-probe` in an isolated child process that only calls `Store::list_conversations` and `Store::load_tree`. It does **not** initialize GPUI, load fonts, run text layout, or allocate GPU buffers; full-GUI application RAM with 50 chats × 500 messages loaded is **not yet measured**.
- **4-Way Arena Flush CPU, Tokens Dropped (Headless)**: Measures only headless 8 ms coalescer flush CPU (string append + incremental Markdown block splitting) and verifies dropped *tokens* against a local mock SSE server. It does **not** measure end-to-end token-to-pixel latency or UI dropped frames; both are **not yet measured**.
- **SQLite FTS5 Search**: The corpus draws its words from a Zipf-distributed vocabulary of 50,000 words, and some messages contain non-Latin text. Queries form six buckets: common words, selective references (1 to 9 matches), no hit, phrase and prefix, long pasted text, and non-ASCII. Every bucket must meet both ceilings, and the gate reports the slowest one.
- **Headless GPUI Proxies (8a–8c)**: 8a sends wheel events of 360 px to a mixed 10,000-message thread (log-normal lengths, images, long code, tables, LaTeX, Mermaid, reasoning) until it has passed 2,000 rows, starting cold; jumps are a separate bucket whose median must stay below the p95 ceiling. 8b streams into a new reply and into replies of 20 KB and 50 KB with an open code fence, and stops the clock after the frame that shows the text. Only the new reply must meet the ceilings; the long replies are far above them, so they are reported and compared with `main` until a ceiling for them is decided. 8c sends key events through the keymap and the text input handler, to an empty composer and to a 4 KB draft. None of them presents to a GPU, and 8b leaves out the wait of up to 8 ms in the stream coalescer. The app fades new text in over 280 ms of real time. 8b sends its deltas back to back instead of every 8 ms or more, so more pieces fade at once than in the app, and the first frame that holds the text paints it almost transparent.
- **Fastest of three passes**: Gates 2 and 8a–8c repeat the same work three times (long replies run once) and keep the shortest time of each sample. Other programs on a busy runner can only make a sample slower, while a frame or query that is slow in itself is slow in each pass.
- **Comparison with `main`**: In the "Performance & Size Gates" job, pull requests also run `shale-bench regression`. It runs the benchmark of `main` and the one of the pull request in turn on the same runner, and fails when a median is more than 25% slower in a statistically reliable way. The job prints the commit of that `main` build and warns if it is not the commit that the pull request is based on, because a slowdown can then come from `main`.
- **Fast CI job**: "PR Budget Gates (Fast)" is not optimized. It enforces the limits of gates 1 to 4 and 7 with 10,000 messages and skips gates 8a–8c, whose ceilings need optimized code. "Performance & Size Gates" enforces all gates on an optimized build.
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
# 1. Run all 13 CI performance gates (gates 9a-9c launch the release app and need a display)
cargo build --release -p shale-app
cargo run --release -p shale-bench -- ci --app-gates --out-md BENCHMARKS.md --out-csv bench_results.csv --fail-on-budget

# 2. Generate identical 1k / 10k / 100k SQLite, JSON, and ChatGPT archives
cargo run --release -p shale-bench -- seed --preset all --out-dir ./bench-corpus

# 3. Launch deterministic 80 tok/s OpenAI-compatible mock SSE server
cargo run --release -p shale-bench -- mock-server --port 11499 --tps 80 --ttft-ms 120

# 4. Run 20-iteration cold-launch & full process-tree RSS/PSS comparison
cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv
```
