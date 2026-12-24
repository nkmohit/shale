# Shale Parser Fuzzing (`cargo-fuzz`)

This standalone crate (`shale-fuzz`, excluded from the default workspace via `exclude = ["fuzz"]` in the root `Cargo.toml`) provides coverage-guided `libFuzzer` harnesses and minimal seed corpora for all ten untrusted input parsers in Shale:

| Target | Crate | Parser / Attack Surface |
| --- | --- | --- |
| `fuzz_sse` | `shale-providers` | Byte-level SSE stream framing (`SseParser`) and inline `<think>` splitting (`ThinkTagSplitter`) |
| `fuzz_markdown` | `shale-core` | Streaming Markdown & rich block splitters (`split_markdown_blocks`, `split_frozen_and_tail`, `split_rich_blocks`, `split_rich_frozen_and_tail`) |
| `fuzz_math` | `shale-core` | LaTeX math span detection, lexer/parser AST, and Unicode rendering |
| `fuzz_mermaid` | `shale-core` | Mermaid (`flowchart`, `sequenceDiagram`, `stateDiagram-v2`) parser and deterministic layered layout |
| `fuzz_pdf` | `shale-store` | Pure-Rust PDF text extractor (uncompressed & bounded `FlateDecode` streams, object streams, font encodings, `ToUnicode` CMaps, and embedded Type 1 / CFF encodings) |
| `fuzz_importers` | `shale-store` | 8-format universal chat history detector/importer (`import_auto`) and streaming ChatGPT importer (`import_chatgpt_reader`) |
| `fuzz_config_import` | `shale-providers` | External IDE/app JSON, JSONC & YAML config importers (Claude Desktop, Cursor, VS Code, Zed, Continue) |
| `fuzz_theme_json` | `shale-core` | Zed theme family JSON importer and `RgbaColor::from_hex` parser |
| `fuzz_mcp_jsonrpc` | `shale-mcp` | JSON-RPC 2.0 single/batch classification, stdio line framing, Streamable HTTP SSE framing, notification bounds, and tool output formatting |
| `fuzz_url_context` | `shale-providers` | `@url` HTML-to-text extraction (`strip_html_to_text`) and SSRF URL validation (`validate_context_url`) |

## Prerequisites (Coverage-Guided Fuzzing)

Coverage-guided fuzzing requires Rust **nightly** and [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz):

```bash
rustup toolchain install nightly
cargo install cargo-fuzz
```

## Running Fuzz Targets

Run from the repository root:

```bash
# List all available fuzz targets
cargo +nightly fuzz list

# Build all fuzz targets with instrumentation + AddressSanitizer
cargo +nightly fuzz build

# Fuzz a specific target for 60 seconds using its seed corpus
cargo +nightly fuzz run fuzz_sse -- -max_total_time=60 -rss_limit_mb=2048

# Fuzz all targets for 60 seconds each
for target in $(cargo +nightly fuzz list); do
  cargo +nightly fuzz run "$target" -- -max_total_time=60 -rss_limit_mb=2048
done
```

Crash artifacts are written to `fuzz/artifacts/<target>/` (git-ignored). Minimize and reproduce a crasher with:

```bash
cargo +nightly fuzz tmin <target> fuzz/artifacts/<target>/<crash-file>
cargo +nightly fuzz run <target> fuzz/artifacts/<target>/<crash-file>
```

## Stable-Rust Corpus Replay & Smoke Test

Every fuzz target delegates to a shared driver function in `fuzz/src/lib.rs`. You can replay all committed seed corpora (plus a deterministic mutation smoke pass) on **stable Rust** without installing nightly or `cargo-fuzz`:

```bash
cargo test --manifest-path fuzz/Cargo.toml --no-default-features
```
