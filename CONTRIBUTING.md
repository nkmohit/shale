# Contributing to Shale

Thank you for your interest in contributing to **Shale** (`nkmohit/shale`), a GPU-native, local-first AI desktop client built in Rust on GPUI.

## Prerequisites & Local Setup

Shale requires **Rust 1.100.0+** (edition `2024`). Install Rust via [rustup](https://rustup.rs/). `rust-toolchain.toml` pins **1.100.1** for local development and CI, and rustup selects that pin automatically in this repository.

That minimum is load-bearing. Cargo 1.98 and older cannot resolve the pinned `gpui-kit` revision: `gpui-component-macros` sets `default-features = false` on an inherited dependency, which edition 2024 rejects until Rust 1.99. Rust 1.99 resolves the manifest but still cannot compile `gpui-macros`, which calls `str::trim_prefix` (stabilized in 1.100.0). `cargo +1.100.0 check --workspace --locked` is the first release that succeeds. CI checks that MSRV explicitly; everything else builds with the 1.100.1 pin.

### macOS

- Install Xcode Command Line Tools:
  ```bash
  xcode-select --install
  ```
- Metal is provided natively by macOS (`11.0+`). No additional system libraries are required.

### Linux (Ubuntu / Debian)

Shale's `.cargo/config.toml` configures `clang` with the `mold` linker on `x86_64-unknown-linux-gnu` for fast incremental links. Install `clang`, `mold`, and the required GPUI / Vulkan system libraries:

```bash
sudo apt-get update
sudo apt-get install -y \
  clang mold pkg-config \
  libfontconfig-dev libwayland-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libx11-xcb-dev \
  libssl-dev libzstd-dev libasound2-dev \
  libvulkan1 mesa-vulkan-drivers
```

For running headless UI rendering or benchmark tests on a machine without a physical GPU or display server, also install `xvfb` and run with `xvfb-run -a`. For `shale-bench ci --app-gates`, use `xvfb-run -a -s "-screen 0 1280x1024x24 -noreset"`: without `-noreset`, Xvfb resets whenever its last client disconnects and can drop an app that is still connecting.

To build the `.deb`, `.rpm`, and Flatpak packages, install `cargo-deb`, `cargo-generate-rpm`, `flatpak-builder`, `appstream`, and `desktop-file-utils`, then run `packaging/linux/build-packages.sh <binary> <output dir> <version>`. Set `PACKAGE_FORMATS="deb rpm"` to skip the Flatpak. `packaging/linux/smoke-packages.sh` installs the results in clean Docker containers and runs `shale --version`. The release workflow does both for `x86_64` and `aarch64`.

### Windows

- Install the **Visual Studio Build Tools** (Desktop development with C++ workload, MSVC `x64` or `ARM64` toolchain, Windows 10/11 SDK). ARM64 builds also need LLVM `clang` on `PATH`.
- Install the Rust `x86_64-pc-windows-msvc` or `aarch64-pc-windows-msvc` target (default via `rustup`).
- Optional: install WiX Toolset (`dotnet tool install --global wix --version 5.0.2`, the version pinned in `packaging/scripts/install-pinned-wix.ps1`) if you want to build the `.msi` installer locally using `packaging/windows/shale.wxs`.
- `crates/shale-app/build.rs` embeds `packaging/windows/shale.ico` and the version information into `shale.exe` with the Windows SDK resource compiler. After changing the mark in `packaging/scripts/generate_icons.py`, regenerate the icon with `python packaging/scripts/generate_icons.py --ico packaging/windows/shale.ico`.

## Vendored GPUI & `gpui-kit` Note

Shale builds its interface on `gpui-kit` (backed by official `gpui = "=0.3.0"` with lightweight `syntect` syntax highlighting).

- **Single GPUI graph:** Workspace crates must depend on `gpui-kit` (via `[workspace.dependencies]`), never directly on `gpui`, so `Cargo.lock` resolves exactly one `gpui` crate version.
- **Inspect vendored sources:** `vendor/` is git-ignored (`.gitignore`). Run `./scripts/setup-vendor.sh` to populate `vendor/gpui-kit` and `vendor/gpui` at the exact revisions pinned in `Cargo.toml` and `Cargo.lock` (or `./scripts/setup-vendor.sh --check` to verify pins). Always inspect those vendored references before writing or modifying UI code rather than guessing pre-1.0 GPUI APIs.
- **Macro resolution:** Use `extern crate gpui_kit as gpui;` or `gpui_kit::actions!` when defining GPUI actions or derive macros so expansions resolve cleanly through `gpui-kit`.

## Workspace Crate Layout

| Crate | Responsibility | Allowed Side Effects |
| --- | --- | --- |
| `crates/shale-core` | Pure domain models, `ConversationTree`, pricing, themes, `AppCommand`/`CoreEvent` protocol | None (zero UI, HTTP, SQLite, or fs deps) |
| `crates/shale-net` | Shared URL hygiene, SSRF IP/host blocklist, validating DNS resolver, proxy preflight | DNS lookups |
| `crates/shale-store` | SQLite (WAL + FTS5) persistence, OS keychain `SecretStore`, export/import | Local SQLite & OS keychain |
| `crates/shale-providers` | Streaming LLM clients (OpenAI, Anthropic, Google Gemini, OpenRouter, Ollama, LM Studio, OpenAI-compatible) | Outbound HTTPS / local loopback HTTP |
| `crates/shale-mcp` | Model Context Protocol (MCP) client over `stdio` and Streamable HTTP | Managed child processes & HTTP |
| `crates/shale-ui` | GPUI views, virtualized chat timeline, arena, inspector, command palette | None (UI rendering only; zero network, SQLite, or disk I/O) |
| `crates/shale-app` | Desktop binary (`shale`) wiring GPUI event loop to Tokio runtime and engine | Application orchestration |
| `crates/shale-bench` | Deterministic CI benchmarks, mock SSE server, headless Vulkan screenshot harness | Benchmarks & test fixtures |

### Architectural Invariants

1. `shale-core` remains pure: never add UI, HTTP, SQLite, or filesystem dependencies.
2. `shale-ui` never performs network requests, SQLite queries, or disk I/O; all side effects cross the boundary via `AppCommand` and `CoreEvent`.
3. Never block the GPUI UI thread: all storage, HTTP streaming, MCP subprocess I/O, and synchronous OS keychain operations run off the UI thread (using Tokio tasks and `tokio::task::spawn_blocking` for blocking calls).
4. Library crates expose typed errors via `thiserror`; restrict `anyhow` to binaries (`shale-app`, `shale-bench`) and tests.

These rules are enforced:

- `crates/shale-core/clippy.toml` and `crates/shale-ui/clippy.toml` list the filesystem, network, process, and environment APIs of the standard library that these crates must not call. Both crates deny them in `lib.rs`. Code that needs such a value takes it as an argument or through `ShaleUiState`, and `shale-app` supplies it. Clippy reads only the closest `clippy.toml`, so a rule in the root file must be repeated in these two.
- `crates/shale-app/tests/workspace_boundaries.rs` checks the direct dependencies: allowlists for `shale-core` and `shale-ui`, the workspace crates that each crate may link, no direct `gpui`, no `anyhow` in libraries, and no unused dependencies. Each failure says what to do.
- Every `unsafe` block and `unsafe impl` needs its own `// SAFETY:` comment. `shale-net`, `shale-providers`, and `shale-ui` forbid `unsafe`; `shale-store` allows it for single functions only.
- `unwrap()` and `expect()` are denied outside tests. If a value is always present, use `expect` with `#[expect(clippy::expect_used, reason = "...")]` on that statement or function. Clippy does not exempt helper functions in `tests/`, so start each integration test crate with `#![allow(clippy::expect_used, clippy::unwrap_used)]`. It also does not recognize a module with `#[cfg(all(test, ...))]` as a test; such a module needs the same line without the `!`.

Clippy only sees code for the host platform. When you change `cfg(windows)` or `cfg(target_os = "linux")` code on another OS, check these rules by hand, and use `#[allow]` instead of `#[expect]` for a lint that not every OS reports.

## Development Workflow & Commands

Run these checks before opening a pull request:

```bash
# Fast workspace check
cargo check --workspace

# Format check
cargo fmt --all -- --check

# Lint with all warnings denied
cargo clippy --workspace --all-targets --locked -- -D warnings

# Run the full workspace test suite
cargo test --workspace

# Build the stripped release binary (budget: < 30 MB)
cargo build --release -p shale-app

# Run deterministic performance & memory gates
cargo run --release -p shale-bench -- ci --fail-on-budget

# Compare with a shale-bench that was built from main (as the "Performance & Size Gates" job does). In
# shale-bench, raise `WORKLOAD_REVISION` when a change alters what a gate measures.
cargo run --release -p shale-bench -- regression --baseline <main-shale-bench>

# Run the ignored 100k-message FTS5 latency test (requires --release on an idle host)
cargo test --release --locked -p shale-store --test search_fts5 -- --ignored --nocapture
```

### Parser Fuzzing (`fuzz/`)

Shale maintains a standalone `cargo-fuzz` harness in `fuzz/` (excluded from default workspace builds so stable Rust checks stay unaffected) covering all eleven untrusted input parsers: SSE framing, provider stream decoding, Markdown, LaTeX math, Mermaid, PDF extraction, chat history importers, external config importers, Zed theme JSON, MCP JSON-RPC framing, and `@url` page extraction.

```bash
# Replay all committed seed corpora + deterministic mutation smoke pass on stable Rust
cargo test --manifest-path fuzz/Cargo.toml --locked --no-default-features

# Coverage-guided libFuzzer runs (requires nightly toolchain + cargo-fuzz)
rustup toolchain install nightly
cargo install cargo-fuzz --version 0.13.2 --locked
cargo +nightly fuzz build
cargo +nightly fuzz run fuzz_sse -- -max_total_time=60 -rss_limit_mb=2048
```

See [fuzz/README.md](fuzz/README.md) for the full target matrix, corpus layout, and crash minimization workflow.

## Commit Style (Conventional Commits)

Shale uses [Conventional Commits](https://www.conventionalcommits.org/) for commit messages and PR titles:

- `feat:` — user-facing functionality or new provider/MCP capability
- `fix:` — bug fix
- `perf:` — performance or memory footprint improvement
- `refactor:` — internal code restructuring without behavior changes
- `docs:` — documentation changes
- `test:` — test additions or test harness improvements
- `ci:` — GitHub Actions, release automation, or packaging changes
- `chore:` — maintenance tasks and dependency updates

Examples:

```text
feat(providers): add Anthropic prompt caching token accounting
fix(core): guard RgbaColor::from_hex against non-ASCII UTF-8 input
perf(store): optimize FTS5 snippet query pagination
ci: add cross-platform release packaging workflow
```

## Release Signing

Tagged releases publish `SHA256SUMS.txt` with a minisign signature that the in-app update checker verifies. A release tag cannot be published until the maintainer has done this once. Without the public key it fails before any build starts, and without the secrets it fails in `publish`:

1. Install [minisign](https://jedisct1.github.io/minisign/) 2.0 or newer and create a password-protected Ed25519 key pair outside the repository: `minisign -G -E -p minisign.pub -s minisign.key`. Keep an offline backup of the secret key.
2. Commit the public key: replace `crates/shale-providers/release-signing.pub` with `minisign.pub`.
3. Create a GitHub environment named exactly `release` (**Settings → Environments**), turn on **Required reviewers**, and add the maintainer. Under **Deployment branches and tags**, allow only tags that match `v*`. Do this before pushing a tag: GitHub creates a missing environment by itself when a job names it, and that one has no reviewer.
4. Add both secrets to that environment: `MINISIGN_SECRET_KEY` (the full contents of `minisign.key`) and `MINISIGN_PASSWORD`. If either already exists as a repository or organization secret, delete it there. Any workflow run on a pushed tag or branch can read those copies.

Only the `publish` job, which signs the manifest, uses the `release` environment. On a tag push it waits until the reviewer approves it, so a pushed tag alone cannot reach the key. Before approving, check that the tag points at a reviewed commit on `main`, because the tagged commit supplies the workflow and scripts that receive the key.

The first job of a release fails if the public key is missing or if the secrets can be read outside the environment. It cannot see whether the environment holds them. If they are missing there, signing fails in `publish`, before anything is published.

To rotate the key, repeat these steps. Installed builds trust only the key they were compiled with, so they will reject checksums signed by the new key. They still report that a newer version exists, but they do not offer it for download and must be updated by hand once. Build provenance attestations are keyless and need no setup.

## Licensing & Apache-2.0 Clean-Room Policy

Shale is licensed under the **Apache License, Version 2.0** ([LICENSE](LICENSE)).

- By submitting a pull request, you agree that your contribution is licensed under Apache-2.0.
- **Clean-room rule:** Never copy, paste, or adapt code from copyleft (`GPL`, `AGPL`, `SSPL`) or proprietary / unlicensed projects into Shale. All implementations must be original or derived solely from permissive, Apache-2.0-compatible sources with proper attribution.
- **Dependency license hygiene:** Before adding a new Cargo dependency, verify its license is compatible with Apache-2.0 (e.g. `Apache-2.0`, `MIT`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `BSL-1.0`, or unmodified `MPL-2.0`). Dependencies that are solely `GPL`, `AGPL`, or `SSPL` are not permitted.
- **Automated enforcement:** CI runs `cargo deny check -D advisory-not-detected licenses advisories bans sources` (`deny.toml`). An advisory exemption that no longer matches a locked crate fails the check, so remove it from `deny.toml`. GPL, AGPL, and SSPL are rejected because they are absent from the allow list. Release archives, the macOS bundle, the Windows MSI and zip, the AppImage, and the `.deb`, `.rpm`, and Flatpak packages include a `THIRD_PARTY_LICENSES` notice generated by `cargo-about`. The AppImage also ships license files for the shared libraries it bundles.
