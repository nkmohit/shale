//! Shared fuzz driver entry points for all 9 untrusted input parsers in Shale.
//!
//! Each `fuzz_targets/*.rs` binary delegates directly to its corresponding
//! `fuzz_*` function in this library so the exact same parser paths and
//! structural invariants can be exercised both under coverage-guided
//! `cargo-fuzz` / libFuzzer (nightly) and under deterministic corpus replay
//! unit tests (stable Rust).

use std::io::{Cursor, Read};
use std::sync::Arc;

use shale_core::markdown::{
    split_frozen_and_tail, split_markdown_blocks, split_rich_blocks, split_rich_frozen_and_tail,
};
use shale_core::math::{
    find_math_spans, parse_latex_detailed, render_inline_math_unicode, render_latex_unicode,
    split_inline_math,
};
use shale_core::mermaid::{MAX_MERMAID_EDGES, MAX_MERMAID_NODES, parse_and_layout_mermaid};
use shale_core::theme::{RgbaColor, import_zed_theme_json};
use shale_mcp::http::SseParser as McpSseParser;
use shale_mcp::jsonrpc::{
    Incoming, MAX_JSON_DEPTH, exceeds_json_depth, parse_payload, reply_to_server_request,
};
use shale_mcp::output::format_tool_result;
use shale_mcp::transport::transport_event_channel;
use shale_providers::config_import::{
    detect_and_import_external_config, import_claude_desktop_mcp_json, import_continue_config_json,
    import_cursor_mcp_json, import_vscode_mcp_json, import_zed_settings_json,
};
use shale_providers::sse::{SseEvent, SseParser, ThinkSegment, ThinkTagSplitter};
use shale_store::{
    ImportOptions, MAX_IMPORT_JSON_DEPTH, MemorySecretStore, Store, detect_import_format,
    extract_pdf_text, import_auto, import_chatgpt_reader,
};

/// Upper bound on input bytes passed to heavier SQLite-backed importer fuzzing
/// per iteration so fuzzing stays fast and memory-bounded.
const FUZZ_IMPORTER_MAX_BYTES: usize = 256 * 1024;
/// Upper bound on lines split per iteration in MCP stdio line-framing fuzzing.
const FUZZ_MCP_MAX_LINES: usize = 64;
/// Upper bound on HTTP SSE framing buffer in MCP fuzzing.
const FUZZ_MCP_SSE_CAP: usize = 64 * 1024;

/// Function signature shared by all fuzz target drivers.
pub type FuzzDriver = fn(&[u8]);

/// Registry of all 9 fuzz targets and their driver functions.
pub const TARGETS: &[(&str, FuzzDriver)] = &[
    ("fuzz_sse", fuzz_sse),
    ("fuzz_markdown", fuzz_markdown),
    ("fuzz_math", fuzz_math),
    ("fuzz_mermaid", fuzz_mermaid),
    ("fuzz_pdf", fuzz_pdf),
    ("fuzz_importers", fuzz_importers),
    ("fuzz_config_import", fuzz_config_import),
    ("fuzz_theme_json", fuzz_theme_json),
    ("fuzz_mcp_jsonrpc", fuzz_mcp_jsonrpc),
];

/// Fuzz driver for `shale-providers` SSE framing and inline `<think>` splitting.
pub fn fuzz_sse(data: &[u8]) {
    let whole = run_sse_chunked(data, data.len().max(1));

    // Derive a deterministic chunk size in 1..=16 from input bytes so split
    // `\r\n`, UTF-8 code points, and field boundaries are systematically hit.
    let stride = data.first().map_or(1, |&b| usize::from(b % 16) + 1);
    let chunked = run_sse_chunked(data, stride);

    // Byte-level SSE parsing must be chunk-boundary invariant.
    assert_eq!(whole.is_ok(), chunked.is_ok());
    if let (Ok(w), Ok(c)) = (&whole, &chunked) {
        assert_eq!(w, c, "SseParser output diverged across chunk boundaries");
    }

    // Exercise ThinkTagSplitter on both raw UTF-8 text and decoded SSE data.
    let text = String::from_utf8_lossy(data);
    check_think_splitter_chunk_invariant(&text, stride);

    if let Ok(events) = whole {
        for ev in events.iter().take(16) {
            check_think_splitter_chunk_invariant(&ev.data, stride);
        }
    }
}

fn run_sse_chunked(data: &[u8], chunk_size: usize) -> Result<Vec<SseEvent>, String> {
    let mut parser = SseParser::new();
    let mut out = Vec::new();
    for chunk in data.chunks(chunk_size.max(1)) {
        parser
            .push_into(chunk, &mut out)
            .map_err(|e| e.to_string())?;
    }
    if let Some(ev) = parser.finish().map_err(|e| e.to_string())? {
        out.push(ev);
    }
    Ok(out)
}

fn check_think_splitter_chunk_invariant(text: &str, char_stride: usize) {
    let mut single = ThinkTagSplitter::new();
    let mut single_out = Vec::new();
    single.push(text, &mut single_out);
    single.finish(&mut single_out);

    let mut incremental = ThinkTagSplitter::new();
    let mut inc_out = Vec::new();
    let step = char_stride.max(1);
    let mut start = 0usize;
    let mut chars_in_chunk = 0usize;
    for (idx, ch) in text.char_indices() {
        chars_in_chunk += 1;
        if chars_in_chunk >= step {
            let end = idx + ch.len_utf8();
            incremental.push(&text[start..end], &mut inc_out);
            start = end;
            chars_in_chunk = 0;
        }
    }
    if start < text.len() {
        incremental.push(&text[start..], &mut inc_out);
    }
    incremental.finish(&mut inc_out);

    assert_eq!(
        flatten_think(single_out),
        flatten_think(inc_out),
        "ThinkTagSplitter output diverged across chunk boundaries"
    );
}

fn flatten_think(segments: Vec<ThinkSegment>) -> (String, String) {
    let mut text = String::new();
    let mut reasoning = String::new();
    for seg in segments {
        match seg {
            ThinkSegment::Text(s) => text.push_str(&s),
            ThinkSegment::Reasoning(s) => reasoning.push_str(&s),
        }
    }
    (text, reasoning)
}

/// Fuzz driver for `shale-core` Markdown & rich block parsers.
pub fn fuzz_markdown(data: &[u8]) {
    let text = String::from_utf8_lossy(data);

    let blocks = split_markdown_blocks(&text);
    let mut prev_end = 0usize;
    for block in &blocks {
        assert!(block.start <= block.end);
        assert!(block.end <= text.len());
        assert!(text.is_char_boundary(block.start));
        assert!(text.is_char_boundary(block.end));
        assert!(block.start >= prev_end);
        let _ = block.as_str(&text);
        prev_end = block.end;
    }

    let (frozen, tail) = split_frozen_and_tail(&text);
    assert!(frozen <= text.len());
    assert!(text.is_char_boundary(frozen));
    assert_eq!(tail, &text[frozen..]);

    let rich_blocks = split_rich_blocks(&text);
    for rb in &rich_blocks {
        let range = rb.byte_range();
        assert!(range.start <= range.end);
        assert!(range.end <= text.len());
        assert!(text.is_char_boundary(range.start));
        assert!(text.is_char_boundary(range.end));
        let _ = rb.as_str(&text);
    }

    let (rich_frozen, rich_tail) = split_rich_frozen_and_tail(&text);
    assert!(rich_frozen <= text.len());
    assert!(text.is_char_boundary(rich_frozen));
    assert_eq!(rich_tail, &text[rich_frozen..]);

    // Streaming monotonicity check on a valid UTF-8 prefix.
    if !text.is_empty() {
        let mid = text.floor_char_boundary(text.len() / 2);
        let prefix = &text[..mid];
        let (prefix_frozen, _) = split_frozen_and_tail(prefix);
        assert!(
            prefix_frozen <= frozen,
            "split_frozen_and_tail decreased from {prefix_frozen} to {frozen}"
        );
        let (prefix_rich_frozen, _) = split_rich_frozen_and_tail(prefix);
        assert!(
            prefix_rich_frozen <= rich_frozen,
            "split_rich_frozen_and_tail decreased from {prefix_rich_frozen} to {rich_frozen}"
        );
    }
}

/// Fuzz driver for `shale-core` LaTeX math span detection, parsing, and Unicode rendering.
pub fn fuzz_math(data: &[u8]) {
    let text = String::from_utf8_lossy(data);

    let spans = find_math_spans(&text);
    let mut prev_end = 0usize;
    for span in &spans {
        assert!(span.start <= span.content_start);
        assert!(span.content_start <= span.content_end);
        assert!(span.content_end <= span.end);
        assert!(span.end <= text.len());
        assert!(text.is_char_boundary(span.start));
        assert!(text.is_char_boundary(span.content_start));
        assert!(text.is_char_boundary(span.content_end));
        assert!(text.is_char_boundary(span.end));
        assert!(span.start >= prev_end);
        let _ = span.content(&text);
        prev_end = span.end;
    }

    let _ = split_inline_math(&text);
    let _ = render_inline_math_unicode(&text);

    let parsed = parse_latex_detailed(&text);
    let _ = parsed.ast.is_empty();
    let _ = parsed.ast.node_count();
    let _ = parsed.ast.render_unicode();
    let _ = render_latex_unicode(&text);
}

/// Fuzz driver for `shale-core` Mermaid diagram parser and deterministic layered layout engine.
pub fn fuzz_mermaid(data: &[u8]) {
    let text = String::from_utf8_lossy(data);

    if let Ok(graph) = parse_and_layout_mermaid(&text) {
        assert!(graph.width.is_finite() && graph.width >= 0.0);
        assert!(graph.height.is_finite() && graph.height >= 0.0);
        assert!(graph.nodes.len() <= MAX_MERMAID_NODES);
        assert!(graph.edges.len() <= MAX_MERMAID_EDGES);

        for node in &graph.nodes {
            assert!(node.x.is_finite() && node.y.is_finite());
            assert!(node.w.is_finite() && node.w > 0.0);
            assert!(node.h.is_finite() && node.h > 0.0);
        }
        for edge in &graph.edges {
            for pt in &edge.points {
                assert!(pt.x.is_finite() && pt.y.is_finite());
            }
        }
        let _ = graph.render_text_summary();
    }
}

/// Fuzz driver for `shale-store` pure-Rust PDF text extractor.
pub fn fuzz_pdf(data: &[u8]) {
    if let Some(extracted) = extract_pdf_text(data) {
        assert!(!extracted.is_empty());
        assert!(extracted.chars().any(char::is_alphanumeric));
    }
}

/// Fuzz driver for `shale-store` auto-detecting universal & streaming ChatGPT importers.
pub fn fuzz_importers(data: &[u8]) {
    use std::cell::RefCell;

    thread_local! {
        static EMPTY_STORE: RefCell<Option<Store>> = const { RefCell::new(None) };
    }

    let _ = detect_import_format(data);

    let store = EMPTY_STORE
        .with(|slot| slot.borrow_mut().take())
        .or_else(|| Store::open_in_memory(Arc::new(MemorySecretStore::new())).ok());
    let Some(store) = store else {
        return;
    };

    let opts = ImportOptions {
        format_override: None,
        skip_existing: true,
        default_title: Some("Fuzz Conversation".to_owned()),
        max_bytes: FUZZ_IMPORTER_MAX_BYTES,
        max_json_depth: MAX_IMPORT_JSON_DEPTH,
        max_messages: 2_000,
        optimize_fts: false,
    };

    if let Ok(report) = import_auto(&store, data, opts) {
        let _ = report.summary();
    }

    // Also exercise the streaming serde Visitor ChatGPT importer directly,
    // regardless of what format `detect_import_format` picked.
    let bounded_reader = Cursor::new(data).take(FUZZ_IMPORTER_MAX_BYTES as u64);
    if let Ok(report) = import_chatgpt_reader(&store, bounded_reader) {
        let _ = report.summary();
    }

    // Only recycle the in-memory store if nothing was written; otherwise drop it
    // so subsequent iterations always start from a completely clean database.
    if store.list_conversations().is_ok_and(|c| c.is_empty()) {
        EMPTY_STORE.with(|slot| {
            *slot.borrow_mut() = Some(store);
        });
    }
}

/// Fuzz driver for `shale-providers` external IDE/app config importers (JSON & JSONC).
pub fn fuzz_config_import(data: &[u8]) {
    let text = String::from_utf8_lossy(data);

    if let Ok(imported) = detect_and_import_external_config(None, &text) {
        for server in &imported.mcp_servers {
            let _ = format!("{server:?}");
            let _ = server.to_mcp_server_config();
        }
        for model in &imported.provider_models {
            let _ = format!("{model:?}");
            let _ = model.to_provider_config();
        }
    }

    // Exercise each app-specific importer directly so mutations reach all schemas.
    if let Ok(servers) = import_claude_desktop_mcp_json(&text) {
        for s in &servers {
            let _ = s.to_mcp_server_config();
        }
    }
    if let Ok(servers) = import_cursor_mcp_json(&text) {
        for s in &servers {
            let _ = s.to_mcp_server_config();
        }
    }
    if let Ok(servers) = import_vscode_mcp_json(&text) {
        for s in &servers {
            let _ = s.to_mcp_server_config();
        }
    }
    if let Ok(zed) = import_zed_settings_json(&text) {
        for s in &zed.mcp_servers {
            let _ = s.to_mcp_server_config();
        }
        for m in &zed.provider_models {
            let _ = m.to_provider_config();
        }
    }
    if let Ok(models) = import_continue_config_json(&text) {
        for m in &models {
            let _ = m.to_provider_config();
        }
    }
}

/// Fuzz driver for `shale-core` Zed theme JSON and hex color parser.
pub fn fuzz_theme_json(data: &[u8]) {
    let text = String::from_utf8_lossy(data);

    let _ = RgbaColor::from_hex(&text);

    if let Ok(themes) = import_zed_theme_json(&text) {
        for theme in &themes {
            let lum_bg = theme.background.relative_luminance();
            let lum_fg = theme.text.relative_luminance();
            let contrast = theme.background.contrast_ratio(theme.text);
            assert!(lum_bg.is_finite() && (0.0..=1.0).contains(&lum_bg));
            assert!(lum_fg.is_finite() && (0.0..=1.0).contains(&lum_fg));
            assert!(contrast.is_finite() && contrast >= 1.0);
            let _ = theme.background.to_hex();
        }
    }
}

/// Fuzz driver for `shale-mcp` JSON-RPC 2.0 classification, stdio line framing,
/// Streamable HTTP SSE framing, notification bounding, and tool result formatting.
pub fn fuzz_mcp_jsonrpc(data: &[u8]) {
    let (tx, _rx) = transport_event_channel(8);

    // 1. Direct single-message or batch JSON-RPC payload parsing.
    if let Ok(messages) = parse_payload(data) {
        exercise_incoming_messages(&messages, &tx);
    }

    // 2. Line-delimited JSON-RPC framing (stdio transport style).
    for line in data.split(|&b| b == b'\n').take(FUZZ_MCP_MAX_LINES) {
        let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(messages) = parse_payload(trimmed) {
            exercise_incoming_messages(&messages, &tx);
        }
    }

    // 3. Streamable HTTP `text/event-stream` framing + payload parsing.
    let stride = data.first().map_or(1, |&b| usize::from(b % 16) + 1);
    let mut sse = McpSseParser::new(FUZZ_MCP_SSE_CAP);
    for chunk in data.chunks(stride) {
        match sse.push(chunk) {
            Ok(events) => {
                for ev in events {
                    if let Ok(messages) = parse_payload(&ev) {
                        exercise_incoming_messages(&messages, &tx);
                    }
                }
            }
            Err(_) => return,
        }
    }
    if let Ok(Some(ev)) = sse.finish()
        && let Ok(messages) = parse_payload(&ev)
    {
        exercise_incoming_messages(&messages, &tx);
    }
}

fn exercise_incoming_messages(
    messages: &[Incoming],
    tx: &shale_mcp::transport::TransportEventSender,
) {
    for msg in messages {
        match msg {
            Incoming::Request { id, method, params } => {
                let _ = id.as_client_id();
                let _ = id.to_value();
                let _ = reply_to_server_request(id, method);
                if let Some(p) = params {
                    assert!(!exceeds_json_depth(p, MAX_JSON_DEPTH));
                }
            }
            Incoming::Notification { method, params } => {
                tx.send_notification(method.clone(), params.clone());
            }
            Incoming::Response { id, outcome } => {
                if let Some(req_id) = id {
                    let _ = req_id.as_client_id();
                }
                if let Ok(val) = outcome {
                    assert!(!exceeds_json_depth(val, MAX_JSON_DEPTH));
                    let _ = format_tool_result(val);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;

    fn corpus_dir(target: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("corpus")
            .join(target)
    }

    /// Deterministic xorshift64* PRNG for repeatable adversarial mutation smoke testing
    /// on stable Rust without pulling in external RNG crates.
    struct XorShift64(u64);

    impl XorShift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn next_usize(&mut self, upper: usize) -> usize {
            if upper == 0 {
                0
            } else {
                (self.next_u64() as usize) % upper
            }
        }
    }

    fn mutate(seed: &[u8], rng: &mut XorShift64) -> Vec<u8> {
        let mut buf = seed.to_vec();
        let ops = 1 + rng.next_usize(4);
        for _ in 0..ops {
            match rng.next_usize(5) {
                0 if !buf.is_empty() => {
                    // Bit flip
                    let idx = rng.next_usize(buf.len());
                    buf[idx] ^= 1u8 << rng.next_usize(8);
                }
                1 if !buf.is_empty() => {
                    // Byte overwrite with interesting boundary values
                    const INTERESTING: &[u8] = &[
                        0x00, b'\n', b'\r', b'\\', b'{', b'}', b'[', b']', b'"', b':', b'$', b'`',
                        b'<', b'>', b'%', 0x7f, 0x80, 0xfe, 0xff,
                    ];
                    let idx = rng.next_usize(buf.len());
                    buf[idx] = INTERESTING[rng.next_usize(INTERESTING.len())];
                }
                2 if buf.len() < 4096 => {
                    // Insert random byte
                    let idx = rng.next_usize(buf.len() + 1);
                    let b = (rng.next_u64() & 0xff) as u8;
                    buf.insert(idx, b);
                }
                3 if !buf.is_empty() => {
                    // Delete slice
                    let start = rng.next_usize(buf.len());
                    let max_del = (buf.len() - start).min(16);
                    let len = 1 + rng.next_usize(max_del);
                    buf.drain(start..start + len);
                }
                _ if !buf.is_empty() && buf.len() < 2048 => {
                    // Duplicate slice (tests nesting & repetition)
                    let start = rng.next_usize(buf.len());
                    let len = (1 + rng.next_usize(16)).min(buf.len() - start);
                    let slice = buf[start..start + len].to_vec();
                    let dst = rng.next_usize(buf.len() + 1);
                    buf.splice(dst..dst, slice);
                }
                _ => {
                    buf.push((rng.next_u64() & 0xff) as u8);
                }
            }
        }
        buf
    }

    #[test]
    fn replay_all_seed_corpora_and_mutated_smoke_inputs() {
        let mut rng = XorShift64(0x5EED_CAFE_BEEF_1337);

        for &(name, driver) in TARGETS {
            let dir = corpus_dir(name);
            assert!(
                dir.is_dir(),
                "missing seed corpus directory for {name}: {}",
                dir.display()
            );

            let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect();
            entries.sort();

            assert!(
                !entries.is_empty(),
                "seed corpus directory for {name} must contain at least one seed file"
            );

            // Empty and pathological single/invalid UTF-8 inputs
            driver(&[]);
            driver(&[0x00]);
            driver(&[0xff, 0xfe, 0xfd]);
            driver(&[b'{'; 256]);
            driver(&[b'['; 256]);

            let mut seeds = Vec::with_capacity(entries.len());
            for path in &entries {
                let bytes = fs::read(path)
                    .unwrap_or_else(|e| panic!("failed to read seed {}: {e}", path.display()));
                driver(&bytes);
                seeds.push(bytes);
            }

            // Deterministic mutation smoke pass per target (fewer rounds for SQLite-backed importers).
            let rounds = if name == "fuzz_importers" { 32 } else { 256 };
            for _ in 0..rounds {
                let base = &seeds[rng.next_usize(seeds.len())];
                let mutated = mutate(base, &mut rng);
                driver(&mutated);
            }
        }
    }
}
