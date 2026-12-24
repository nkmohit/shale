//! Shared fuzz driver entry points for all 11 untrusted input parsers in Shale.
//!
//! Each `fuzz_targets/*.rs` binary delegates directly to its corresponding
//! `fuzz_*` function in this library so the exact same parser paths and
//! structural invariants can be exercised both under coverage-guided
//! `cargo-fuzz` / libFuzzer (nightly) and under deterministic corpus replay
//! unit tests (stable Rust).

// The importer and stream-decoder checks live next to the property tests that
// also use them, so both kinds of test enforce the same invariants.
#[path = "../../crates/shale-store/tests/support/import_oracle.rs"]
mod import_oracle;
#[path = "../../crates/shale-providers/tests/support/stream_oracle.rs"]
mod stream_oracle;

use std::future::Future;
use std::io::{Cursor, Read};
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use shale_core::markdown::{
    split_frozen_and_tail, split_markdown_blocks, split_rich_blocks, split_rich_frozen_and_tail,
};
use shale_core::math::{
    find_math_spans, parse_latex_detailed, render_inline_math_unicode, render_latex_unicode,
    split_inline_math,
};
use shale_core::mermaid::{MAX_MERMAID_EDGES, MAX_MERMAID_NODES, parse_and_layout_mermaid};
use shale_core::provider::ProviderKind;
use shale_core::theme::{RgbaColor, import_zed_theme_json};
use shale_mcp::http::SseParser as McpSseParser;
use shale_mcp::jsonrpc::{
    Incoming, MAX_JSON_DEPTH, exceeds_json_depth, parse_payload, reply_to_server_request,
};
use shale_mcp::output::format_tool_result;
use shale_mcp::stdio::extract_oversized_response_id;
use shale_mcp::transport::{
    LineRead, OVERSIZED_PREFIX_BYTES, read_line_capped, transport_event_channel,
};
use shale_providers::MAX_TOOL_CALL_ARG_BYTES;
use shale_providers::config_import::{
    detect_and_import_external_config, import_claude_desktop_mcp_json, import_continue_config,
    import_continue_config_json, import_cursor_mcp_json, import_vscode_mcp_json,
    import_zed_settings_json,
};
use shale_providers::sse::{SseEvent, SseParser, ThinkSegment, ThinkTagSplitter};
use shale_providers::{strip_html_to_text, validate_context_url};
use shale_store::{
    ImportOptions, MAX_IMPORT_JSON_DEPTH, MemorySecretStore, Store, detect_import_format,
    extract_pdf_text, import_auto, import_chatgpt_reader,
};
use tokio::io::BufReader;

use import_oracle::{StoreSnapshot, assert_import_consistent};
use stream_oracle::check_stream;

/// Upper bound on input bytes passed to heavier SQLite-backed importer fuzzing
/// per iteration so fuzzing stays fast and memory-bounded.
const FUZZ_IMPORTER_MAX_BYTES: usize = 256 * 1024;
/// Upper bound on event bytes decoded per provider in stream-decoder fuzzing,
/// after expanding `: repeat` lines. Twice the per-call argument cap, so that
/// cap stays reachable.
const FUZZ_STREAM_MAX_BYTES: usize = 2 * MAX_TOOL_CALL_ARG_BYTES;
/// Upper bound on events decoded per provider in stream-decoder fuzzing.
const FUZZ_STREAM_MAX_EVENTS: usize = 4096;
/// One provider kind per decoder configuration: OpenAI without and with inline
/// `<think>` splitting, Anthropic, and Gemini.
const FUZZ_STREAM_KINDS: [ProviderKind; 4] = [
    ProviderKind::OpenAi,
    ProviderKind::OpenAiCompatible,
    ProviderKind::Anthropic,
    ProviderKind::Google,
];
/// Upper bound on lines read per iteration in MCP stdio line-framing fuzzing.
const FUZZ_MCP_MAX_LINES: usize = 64;
/// Small per-line cap used when fuzzing `read_line_capped` so both normal lines
/// and oversized-line recovery paths are exercised on compact inputs.
const FUZZ_MCP_STDIO_LINE_CAP: usize = 256;
/// Upper bound on HTTP SSE framing buffer in MCP fuzzing.
const FUZZ_MCP_SSE_CAP: usize = 64 * 1024;

/// Function signature shared by all fuzz target drivers.
pub type FuzzDriver = fn(&[u8]);

/// Registry of all 11 fuzz targets and their driver functions.
pub const TARGETS: &[(&str, FuzzDriver)] = &[
    ("fuzz_sse", fuzz_sse),
    ("fuzz_provider_stream", fuzz_provider_stream),
    ("fuzz_markdown", fuzz_markdown),
    ("fuzz_math", fuzz_math),
    ("fuzz_mermaid", fuzz_mermaid),
    ("fuzz_pdf", fuzz_pdf),
    ("fuzz_importers", fuzz_importers),
    ("fuzz_config_import", fuzz_config_import),
    ("fuzz_theme_json", fuzz_theme_json),
    ("fuzz_mcp_jsonrpc", fuzz_mcp_jsonrpc),
    ("fuzz_url_context", fuzz_url_context),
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
            // The text so far turned out to be reasoning, as `</think>` without an opening tag shows.
            ThinkSegment::TextWasReasoning => reasoning.push_str(&std::mem::take(&mut text)),
        }
    }
    (text, reasoning)
}

/// Fuzz driver for the OpenAI-compatible, Anthropic, and Gemini stream decoders.
///
/// The input is decoded by every provider, so seeds need no provider marker.
pub fn fuzz_provider_stream(data: &[u8]) {
    let events = parse_stream_events(&String::from_utf8_lossy(data));
    for kind in FUZZ_STREAM_KINDS {
        let _ = check_stream(kind, &events);
    }
}

/// Splits fuzz input into provider events, one per line.
///
/// Lines look like an SSE capture, but every non-empty line counts, so
/// mutations rarely lose an event: `event: <name>` names the next event, the
/// comment `: repeat <n>` repeats it (short inputs can reach the size and count
/// caps this way), and anything else is event data with an optional `data:`.
fn parse_stream_events(text: &str) -> Vec<SseEvent> {
    let mut events = Vec::new();
    let mut budget = FUZZ_STREAM_MAX_BYTES;
    let mut name = None;
    let mut repeat = 1usize;
    for line in text.split(['\r', '\n']).filter(|line| !line.is_empty()) {
        if let Some(value) = line.strip_prefix("event: ") {
            name = Some(value.to_owned());
            continue;
        }
        if let Some(count) = line.strip_prefix(": repeat ") {
            repeat = count.trim().parse().unwrap_or(1);
            continue;
        }
        let event = SseEvent {
            event: name.take(),
            data: line.strip_prefix("data: ").unwrap_or(line).to_owned(),
            ..SseEvent::default()
        };
        for _ in 0..std::mem::replace(&mut repeat, 1) {
            if events.len() >= FUZZ_STREAM_MAX_EVENTS || event.data.len() > budget {
                return events;
            }
            budget -= event.data.len();
            events.push(event.clone());
        }
    }
    events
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
        // Mapping targets for glyphs without a meaning must never leak through.
        assert!(!extracted.contains('\0'));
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

    let before = StoreSnapshot::capture(&store);
    if let Ok(report) = import_auto(&store, data, opts) {
        let _ = report.summary();
        assert_import_consistent(
            &store,
            &before,
            report.conversations_imported,
            report.messages_imported,
            report.messages_merged,
        );
    }

    // Also exercise the streaming serde Visitor ChatGPT importer directly,
    // regardless of what format `detect_import_format` picked.
    let before = StoreSnapshot::capture(&store);
    let bounded_reader = Cursor::new(data).take(FUZZ_IMPORTER_MAX_BYTES as u64);
    if let Ok(report) = import_chatgpt_reader(&store, bounded_reader) {
        let _ = report.summary();
        assert_import_consistent(
            &store,
            &before,
            report.imported_conversations,
            report.imported_messages,
            0,
        );
    }

    // Only recycle the in-memory store if nothing was written; otherwise drop it
    // so subsequent iterations always start from a completely clean database.
    if store.list_conversations().is_ok_and(|c| c.is_empty()) {
        EMPTY_STORE.with(|slot| {
            *slot.borrow_mut() = Some(store);
        });
    }
}

/// Fuzz driver for `shale-providers` external IDE/app config importers (JSON, JSONC & YAML).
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
    if let Ok(imported) = import_continue_config(&text) {
        for s in &imported.mcp_servers {
            let _ = s.to_mcp_server_config();
        }
        for m in &imported.provider_models {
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

    // 2. Line-delimited JSON-RPC framing through the production stdio reader
    // (`read_line_capped`) with a small line cap and chunked in-memory `BufReader`
    // so multi-chunk assembly, oversized-line discarding, prefix ID extraction,
    // framing recovery, and EOF handling are all exercised.
    let stride = data.first().map_or(1, |&b| usize::from(b % 16) + 1);
    let mut stdio_reader = BufReader::with_capacity(stride * 4, data);
    for _ in 0..FUZZ_MCP_MAX_LINES {
        match poll_ready_once(read_line_capped(&mut stdio_reader, FUZZ_MCP_STDIO_LINE_CAP)) {
            Ok(LineRead::Line(line)) => {
                assert!(line.len() <= FUZZ_MCP_STDIO_LINE_CAP);
                assert!(!line.contains(&b'\n'));
                let trimmed = line.trim_ascii();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(messages) = parse_payload(trimmed) {
                    exercise_incoming_messages(&messages, &tx);
                }
            }
            Ok(LineRead::Oversized { total, prefix }) => {
                assert!(total > FUZZ_MCP_STDIO_LINE_CAP);
                assert!(prefix.len() <= FUZZ_MCP_STDIO_LINE_CAP.min(OVERSIZED_PREFIX_BYTES));
                assert!(!prefix.contains(&b'\n'));
                let _ = extract_oversized_response_id(&prefix);
            }
            Ok(LineRead::Eof) => break,
            Err(err) => panic!("in-memory read_line_capped unexpectedly failed: {err}"),
        }
    }

    // 3. Streamable HTTP `text/event-stream` framing + payload parsing.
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

fn poll_ready_once<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("in-memory async read unexpectedly returned Pending"),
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

/// Fuzz driver for `shale-providers` `@url` HTML-to-text extraction and URL validation.
pub fn fuzz_url_context(data: &[u8]) {
    let input = String::from_utf8_lossy(data);

    let text = strip_html_to_text(&input);
    assert_eq!(text, text.trim_end());
    // The worst growth is a short `<pre>` that needs a long code fence.
    assert!(
        text.len() <= input.len() * 4 + 64,
        "{} input bytes grew to {}",
        input.len(),
        text.len()
    );

    if let Ok(url) = validate_context_url(&input) {
        assert!(matches!(url.scheme(), "http" | "https"));
        assert!(url.username().is_empty() && url.password().is_none());
        assert!(
            validate_context_url(url.as_str()).is_ok(),
            "accepted URL was rejected after normalization: {url}"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use shale_providers::{FinishReason, StreamPart};
    use shale_store::{ImportSourceFormat, PdfTextError, read_pdf_text};

    use super::*;

    fn corpus_dir(target: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("corpus")
            .join(target)
    }

    fn read_seed(target: &str, filename: &str) -> Vec<u8> {
        let path = corpus_dir(target).join(filename);
        fs::read(&path).unwrap_or_else(|e| panic!("failed to read seed {}: {e}", path.display()))
    }

    fn read_seed_str(target: &str, filename: &str) -> String {
        String::from_utf8(read_seed(target, filename))
            .unwrap_or_else(|e| panic!("seed {target}/{filename} must be valid UTF-8: {e}"))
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

    /// Seeds the generator of one target from its name (FNV-1a), so that adding a
    /// target or a corpus file never changes the mutated inputs of the others.
    fn rng_for_target(name: &str) -> XorShift64 {
        let hash = name.bytes().fold(0xCBF2_9CE4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3)
        });
        // xorshift never leaves the state 0.
        XorShift64(hash.max(1))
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
        for &(name, driver) in TARGETS {
            let mut rng = rng_for_target(name);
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

    /// Each seed must reach the decoder path it was written for.
    #[test]
    fn provider_stream_seeds_exercise_intended_decoder_paths() {
        let decode = |kind, file: &str| {
            check_stream(
                kind,
                &parse_stream_events(&read_seed_str("fuzz_provider_stream", file)),
            )
        };
        let tool_calls = |parts: &[StreamPart]| -> Vec<(String, String)> {
            parts
                .iter()
                .filter_map(|part| match part {
                    StreamPart::ToolCall {
                        name, arguments, ..
                    } => Some((name.clone(), arguments.to_string())),
                    _ => None,
                })
                .collect()
        };
        let call = |name: &str, arguments: &str| (name.to_owned(), arguments.to_owned());

        let parts = decode(ProviderKind::OpenAi, "openai_parallel_tool_calls.txt").unwrap();
        assert_eq!(
            tool_calls(&parts),
            [
                call("fs__read_file", r#"{"path":"Cargo.toml"}"#),
                call("fs__list_dir", r#"{"dir":"."}"#),
            ]
        );
        assert!(parts.iter().any(|p| matches!(p, StreamPart::Usage(_))));

        let parts = decode(ProviderKind::OpenAi, "openai_reused_index.txt").unwrap();
        assert_eq!(
            tool_calls(&parts),
            [call("first", r#"{"a":1}"#), call("second", r#"{"b":2}"#)]
        );

        let parts = decode(ProviderKind::OpenAi, "openai_calls_without_index.txt").unwrap();
        assert_eq!(
            tool_calls(&parts),
            [call("first", r#"{"a":1}"#), call("second", r#"{"b":2}"#)]
        );

        let parts = decode(ProviderKind::OpenAi, "openai_truncated_args.txt").unwrap();
        assert_eq!(tool_calls(&parts), [call("write", r#""{\"path\":\"a""#)]);
        assert_eq!(
            parts.last(),
            Some(&StreamPart::Finish(FinishReason::Length))
        );

        let parts = decode(ProviderKind::OpenAiCompatible, "openai_think_tags.txt").unwrap();
        assert!(parts.iter().any(|p| matches!(p, StreamPart::Reasoning(_))));

        for (file, call_count) in [
            ("openai_lone_close_think_tag.txt", 0),
            ("openai_lone_close_think_tag_then_call.txt", 1),
        ] {
            let parts = decode(ProviderKind::OpenAiCompatible, file).unwrap();
            assert!(parts.contains(&StreamPart::TextWasReasoning), "{file}");
            assert_eq!(tool_calls(&parts).len(), call_count, "{file}");
            // OpenAI's own models never write the tag, so it stays visible there.
            let parts = decode(ProviderKind::OpenAi, file).unwrap();
            assert!(!parts.contains(&StreamPart::TextWasReasoning), "{file}");
        }

        let parts = decode(ProviderKind::Anthropic, "anthropic_thinking_tool_use.txt").unwrap();
        assert_eq!(tool_calls(&parts), [call("fs__read", r#"{"path":"a.rs"}"#)]);
        assert!(parts.iter().any(|p| matches!(
            p,
            StreamPart::ToolCall {
                provider_state: Some(_),
                ..
            }
        )));

        // The tool call has no id, so its minted id is repeated in the replay state.
        let parts = decode(ProviderKind::Anthropic, "anthropic_web_search.txt").unwrap();
        assert_eq!(tool_calls(&parts), [call("fs__read", r#"{"path":"a.rs"}"#)]);
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, StreamPart::WebCitation(_)))
        );
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, StreamPart::ReplayState { .. }))
        );

        let error = decode(ProviderKind::Anthropic, "anthropic_error.txt").unwrap_err();
        assert!(error.contains("Overloaded"), "{error}");

        let parts = decode(ProviderKind::Google, "gemini_thought_and_call.txt").unwrap();
        assert_eq!(
            tool_calls(&parts),
            [call("wx__get_weather", r#"{"city":"Paris"}"#)]
        );

        for (kind, file) in [
            (ProviderKind::OpenAi, "openai_too_many_calls.txt"),
            (ProviderKind::OpenAi, "openai_oversized_args.txt"),
            (ProviderKind::Anthropic, "anthropic_oversized_args.txt"),
        ] {
            let error = decode(kind, file).unwrap_err();
            assert!(error.contains("exceed limit"), "{file}: {error}");
        }
    }

    #[test]
    fn valid_importer_seeds_actually_import_expected_records() {
        let cases = [
            (
                "shale_native.json",
                ImportSourceFormat::ShaleJson,
                1u64,
                1u64,
            ),
            ("chatgpt.json", ImportSourceFormat::ChatGpt, 1, 3),
            (
                "chatgpt_current_node_has_replies.json",
                ImportSourceFormat::ChatGpt,
                1,
                2,
            ),
            ("claude.json", ImportSourceFormat::Claude, 1, 2),
            ("cherry_studio.json", ImportSourceFormat::CherryStudio, 1, 2),
            ("chatbox.json", ImportSourceFormat::Chatbox, 1, 2),
            ("open_webui.json", ImportSourceFormat::OpenWebUi, 1, 2),
            ("markdown_chat.md", ImportSourceFormat::Markdown, 1, 2),
            ("jsonl_chat.jsonl", ImportSourceFormat::Jsonl, 2, 4),
        ];

        for (file, expected_format, expected_convs, expected_msgs) in cases {
            let bytes = read_seed("fuzz_importers", file);
            let detected = detect_import_format(&bytes)
                .unwrap_or_else(|e| panic!("detect_import_format failed for {file}: {e}"));
            assert_eq!(detected, expected_format, "unexpected format for {file}");

            let store =
                Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");
            let opts = ImportOptions {
                format_override: None,
                skip_existing: true,
                default_title: Some("Smoke Seed".to_owned()),
                max_bytes: FUZZ_IMPORTER_MAX_BYTES,
                max_json_depth: MAX_IMPORT_JSON_DEPTH,
                max_messages: 2_000,
                optimize_fts: false,
            };
            let report = import_auto(&store, &bytes[..], opts)
                .unwrap_or_else(|e| panic!("import_auto failed for {file}: {e}"));
            assert_eq!(report.format, expected_format, "report format for {file}");
            assert_eq!(
                report.conversations_imported, expected_convs,
                "conversations_imported mismatch for {file}: {report:?}"
            );
            assert_eq!(
                report.messages_imported, expected_msgs,
                "messages_imported mismatch for {file}: {report:?}"
            );
        }

        // Verify the streaming ChatGPT reader imports the chatgpt.json seed as well.
        let chatgpt_bytes = read_seed("fuzz_importers", "chatgpt.json");
        let stream_store =
            Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");
        let stream_report = import_chatgpt_reader(&stream_store, Cursor::new(&chatgpt_bytes))
            .expect("import_chatgpt_reader should import chatgpt.json seed");
        assert_eq!(stream_report.imported_conversations, 1);
        assert_eq!(stream_report.imported_messages, 3);

        // Adversarial deeply-nested JSON seed must be rejected rather than imported.
        let deep_bytes = read_seed("fuzz_importers", "deep_nested.json");
        let deep_store =
            Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");
        assert!(
            import_auto(&deep_store, &deep_bytes[..], ImportOptions::default()).is_err(),
            "deep_nested.json seed should be rejected by depth limit"
        );
    }

    #[test]
    fn mcp_stdio_reader_handles_oversized_recovery_and_eof() {
        let seed = read_seed("fuzz_mcp_jsonrpc", "stdio_oversized_recovery.jsonl");

        // Exercise both the fuzz line cap (256 < OVERSIZED_PREFIX_BYTES) and a cap
        // larger than OVERSIZED_PREFIX_BYTES (600) so prefix truncation is covered.
        for cap in [FUZZ_MCP_STDIO_LINE_CAP, 600] {
            let mut reader = BufReader::with_capacity(16, &seed[..]);

            // Line 1: oversized JSON-RPC response line; body discarded, header id preserved.
            match poll_ready_once(read_line_capped(&mut reader, cap)).expect("read line 1") {
                LineRead::Oversized { total, prefix } => {
                    assert!(total > cap, "expected line 1 total ({total}) > cap ({cap})");
                    assert_eq!(prefix.len(), cap.min(OVERSIZED_PREFIX_BYTES));
                    assert_eq!(extract_oversized_response_id(&prefix), Some(7));
                }
                other => panic!("expected Oversized for line 1 (cap={cap}), got {other:?}"),
            }

            // Line 2: framing recovers and yields the following valid JSON-RPC response.
            let line2 =
                match poll_ready_once(read_line_capped(&mut reader, cap)).expect("read line 2") {
                    LineRead::Line(bytes) => bytes,
                    other => panic!("expected Line for line 2 (cap={cap}), got {other:?}"),
                };
            let msgs2 = parse_payload(line2.trim_ascii()).expect("valid JSON-RPC after oversized");
            assert_eq!(msgs2.len(), 1);
            match &msgs2[0] {
                Incoming::Response { id, outcome } => {
                    assert_eq!(id.as_ref().and_then(|r| r.as_client_id()), Some(8));
                    let result = outcome.as_ref().expect("ok result");
                    assert!(
                        format_tool_result(result)
                            .content
                            .contains("recovered after oversized line"),
                        "unexpected formatted tool result"
                    );
                }
                other => panic!("expected Incoming::Response on line 2, got {other:?}"),
            }

            // Line 3: valid JSON-RPC notification terminated by EOF (no trailing newline).
            let line3 =
                match poll_ready_once(read_line_capped(&mut reader, cap)).expect("read line 3") {
                    LineRead::Line(bytes) => bytes,
                    other => {
                        panic!("expected Line for EOF-terminated line 3 (cap={cap}), got {other:?}")
                    }
                };
            let msgs3 = parse_payload(line3.trim_ascii()).expect("valid EOF-terminated JSON-RPC");
            assert_eq!(msgs3.len(), 1);
            assert!(matches!(
                &msgs3[0],
                Incoming::Notification { method, .. }
                    if method == "notifications/tools/list_changed"
            ));

            // Subsequent read hits clean EOF.
            assert_eq!(
                poll_ready_once(read_line_capped(&mut reader, cap)).expect("read EOF"),
                LineRead::Eof
            );
        }

        // Also verify an oversized line terminated directly by EOF (no `\n`).
        let oversized_eof = format!(
            r#"{{"jsonrpc":"2.0","id":9,"result":"{}"}}"#,
            "z".repeat(400)
        );
        let mut eof_reader = BufReader::with_capacity(12, oversized_eof.as_bytes());
        match poll_ready_once(read_line_capped(&mut eof_reader, FUZZ_MCP_STDIO_LINE_CAP))
            .expect("read oversized EOF")
        {
            LineRead::Oversized { total, prefix } => {
                assert_eq!(total, oversized_eof.len());
                assert_eq!(prefix.len(), FUZZ_MCP_STDIO_LINE_CAP);
                assert_eq!(extract_oversized_response_id(&prefix), Some(9));
            }
            other => panic!("expected Oversized at EOF, got {other:?}"),
        }
        assert_eq!(
            poll_ready_once(read_line_capped(&mut eof_reader, FUZZ_MCP_STDIO_LINE_CAP))
                .expect("read trailing EOF"),
            LineRead::Eof
        );
    }

    #[test]
    fn valid_non_importer_seeds_exercise_intended_parsers() {
        // fuzz_sse
        let openai = run_sse_chunked(&read_seed("fuzz_sse", "openai_stream.txt"), 5)
            .expect("openai_stream.txt should parse");
        assert_eq!(openai.len(), 3);
        let anthropic = run_sse_chunked(&read_seed("fuzz_sse", "anthropic_crlf_bom.txt"), 3)
            .expect("anthropic_crlf_bom.txt should parse");
        assert_eq!(anthropic.len(), 2);
        let think_text = read_seed_str("fuzz_sse", "think_tags_split.txt");
        let mut splitter = ThinkTagSplitter::new();
        let mut segs = Vec::new();
        splitter.push(&think_text, &mut segs);
        splitter.finish(&mut segs);
        let (plain, reasoning) = flatten_think(segs);
        assert!(reasoning.contains("Step 1"));
        assert!(plain.contains("Final answer"));

        // fuzz_markdown
        for file in [
            "blocks_and_tables.md",
            "nested_delimiters.md",
            "rich_math_mermaid.md",
        ] {
            let md = read_seed_str("fuzz_markdown", file);
            assert!(
                split_markdown_blocks(&md).len() >= 2,
                "{file} should yield multiple Markdown blocks"
            );
            assert!(
                !split_rich_blocks(&md).is_empty(),
                "{file} should yield rich blocks"
            );
        }

        // fuzz_math
        let inline_math = read_seed_str("fuzz_math", "inline_and_currency.txt");
        let math_spans: Vec<&str> = find_math_spans(&inline_math)
            .into_iter()
            .map(|span| span.content(&inline_math))
            .collect();
        assert!(
            math_spans.contains(&r"\alpha_1 + \beta^2"),
            "inline_and_currency.txt should extract inline math span: {math_spans:?}"
        );
        assert!(
            math_spans.contains(&r"\sum_{i=1}^n \frac{1}{i^2}"),
            "inline_and_currency.txt should extract display math span: {math_spans:?}"
        );
        assert!(
            !math_spans.contains(&"a+b"),
            "inline_and_currency.txt should skip inline code span: {math_spans:?}"
        );
        let matrices = read_seed_str("fuzz_math", "matrices_and_roots.txt");
        let parsed_math = parse_latex_detailed(&matrices);
        assert!(!parsed_math.ast.is_empty());
        assert!(!parsed_math.ast.render_unicode().trim().is_empty());

        // fuzz_mermaid
        for file in [
            "flowchart_cycle.mmd",
            "sequence_blocks.mmd",
            "state_composite.mmd",
        ] {
            let src = read_seed_str("fuzz_mermaid", file);
            let graph = parse_and_layout_mermaid(&src)
                .unwrap_or_else(|e| panic!("mermaid seed {file} failed to parse/layout: {e}"));
            assert!(!graph.nodes.is_empty(), "{file} should produce nodes");
            assert!(!graph.edges.is_empty(), "{file} should produce edges");
        }

        // fuzz_pdf
        let minimal_pdf = extract_pdf_text(&read_seed("fuzz_pdf", "minimal_text.pdf"))
            .expect("minimal_text.pdf should extract text");
        assert!(minimal_pdf.contains("Hello"));
        let hex_pdf = extract_pdf_text(&read_seed("fuzz_pdf", "hex_utf16be.pdf"))
            .expect("hex_utf16be.pdf should extract UTF-16BE text");
        assert!(hex_pdf.contains("Hi"));
        let flate_pdf = extract_pdf_text(&read_seed("fuzz_pdf", "flate_stream.pdf"))
            .expect("flate_stream.pdf should decompress and extract text");
        assert!(!flate_pdf.trim().is_empty());
        assert!(
            extract_pdf_text(&read_seed("fuzz_pdf", "malformed_flate.pdf")).is_none(),
            "malformed_flate.pdf should cleanly yield None"
        );
        for (file, expected) in [
            (
                "type0_to_unicode.pdf",
                "Quarterly office \u{65E5}\u{672C}\u{8A9E}",
            ),
            ("mac_roman_differences.pdf", "Caf\u{e9} \u{416}"),
            ("object_stream_type1c.pdf", "A\u{e1}\u{416}"),
        ] {
            assert_eq!(
                extract_pdf_text(&read_seed("fuzz_pdf", file)).as_deref(),
                Some(expected),
                "{file}"
            );
        }
        for (file, expected) in [
            ("identity_h_undecodable.pdf", PdfTextError::UndecodableFonts),
            ("cmap_hostile.pdf", PdfTextError::UndecodableFonts),
            ("encrypted.pdf", PdfTextError::Encrypted),
        ] {
            assert_eq!(
                read_pdf_text(&read_seed("fuzz_pdf", file)),
                Err(expected),
                "{file}"
            );
        }

        // fuzz_config_import
        let claude_cfg = read_seed_str("fuzz_config_import", "claude_desktop.json");
        assert_eq!(
            detect_and_import_external_config(None, &claude_cfg)
                .expect("auto-detect claude_desktop.json")
                .mcp_servers
                .len(),
            1
        );
        assert_eq!(
            import_claude_desktop_mcp_json(&claude_cfg)
                .expect("claude_desktop.json")
                .len(),
            1
        );
        let continue_cfg = read_seed_str("fuzz_config_import", "continue_config.json");
        assert_eq!(
            detect_and_import_external_config(None, &continue_cfg)
                .expect("auto-detect continue_config.json")
                .provider_models
                .len(),
            2
        );
        assert_eq!(
            import_continue_config_json(&continue_cfg)
                .expect("continue_config.json")
                .len(),
            2
        );
        let continue_yaml = detect_and_import_external_config(
            None,
            &read_seed_str("fuzz_config_import", "continue_config.yaml"),
        )
        .expect("auto-detect continue_config.yaml");
        assert_eq!(continue_yaml.provider_models.len(), 1);
        assert_eq!(continue_yaml.mcp_servers.len(), 1);
        let vscode_cfg = read_seed_str("fuzz_config_import", "vscode_mcp.json");
        assert_eq!(
            detect_and_import_external_config(None, &vscode_cfg)
                .expect("auto-detect vscode_mcp.json")
                .mcp_servers
                .len(),
            1
        );
        assert_eq!(
            import_vscode_mcp_json(&vscode_cfg)
                .expect("vscode_mcp.json")
                .len(),
            1
        );
        let vscode_ssrf = read_seed_str("fuzz_config_import", "vscode_mcp_ssrf.json");
        assert!(
            import_vscode_mcp_json(&vscode_ssrf).is_err(),
            "vscode_mcp_ssrf.json should be rejected by SSRF validation"
        );
        let zed_cfg = read_seed_str("fuzz_config_import", "zed_settings.jsonc");
        assert!(
            !detect_and_import_external_config(None, &zed_cfg)
                .expect("auto-detect zed_settings.jsonc")
                .mcp_servers
                .is_empty()
        );
        let zed_imported = import_zed_settings_json(&zed_cfg).expect("zed_settings.jsonc");
        assert!(!zed_imported.mcp_servers.is_empty());

        // fuzz_theme_json
        let zed_themes =
            import_zed_theme_json(&read_seed_str("fuzz_theme_json", "zed_theme_family.json"))
                .expect("zed_theme_family.json should import");
        assert_eq!(zed_themes.len(), 2);

        // fuzz_mcp_jsonrpc (single, batch, SSE, deep-nested)
        let single_msgs = parse_payload(&read_seed("fuzz_mcp_jsonrpc", "single_response.json"))
            .expect("single_response.json");
        assert_eq!(single_msgs.len(), 1);
        let batch_msgs = parse_payload(&read_seed("fuzz_mcp_jsonrpc", "batch_mixed.json"))
            .expect("batch_mixed.json");
        assert_eq!(batch_msgs.len(), 3);
        let mut mcp_sse = McpSseParser::new(FUZZ_MCP_SSE_CAP);
        let mut sse_msgs = Vec::new();
        for ev in mcp_sse
            .push(&read_seed("fuzz_mcp_jsonrpc", "sse_stream.txt"))
            .expect("sse_stream.txt push")
        {
            sse_msgs.extend(parse_payload(&ev).expect("valid JSON-RPC in SSE event"));
        }
        if let Some(ev) = mcp_sse.finish().expect("sse_stream.txt finish") {
            sse_msgs.extend(parse_payload(&ev).expect("valid trailing JSON-RPC SSE event"));
        }
        assert_eq!(sse_msgs.len(), 2);
        assert!(
            parse_payload(&read_seed("fuzz_mcp_jsonrpc", "deep_nested.json")).is_err(),
            "deep_nested.json should be rejected by JSON depth limit"
        );

        // fuzz_url_context
        let page = strip_html_to_text(&read_seed_str("fuzz_url_context", "docs_page.html"));
        assert!(page.contains("```\ndef f(x):\n    return x\n```"), "{page}");
        assert!(page.contains("Name | Type\nid | int"), "{page}");
        assert!(!page.contains("hidden"), "{page}");
        let entities =
            strip_html_to_text(&read_seed_str("fuzz_url_context", "dense_entities.html"));
        assert!(entities.starts_with("&<>—’…"), "{entities}");
        assert!(
            validate_context_url(read_seed_str("fuzz_url_context", "public_url.txt").trim())
                .is_ok()
        );
    }
}
