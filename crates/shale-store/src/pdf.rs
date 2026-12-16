//! Pure-Rust, zero-panic PDF text-stream extractor for the local knowledge base.
//!
//! Supports:
//! - Uncompressed and `/Filter /FlateDecode` (RFC 1950 zlib / RFC 1951 deflate)
//!   content streams with strict per-stream and per-document decompressed byte
//!   caps to prevent zip-bomb DoS.
//! - PDF 1.7 §7.3.8.1 keyword-boundary parsing for `stream` and `endstream`
//!   (never desynchronizing on `"upstream"`, `"downstream"`, `"bitstream"`, or
//!   comment lines).
//! - Literal strings `(...)` (with nested parens, octal escapes, WinAnsi /
//!   Latin-1 `0x80..=0xFF`, UTF-16BE BOM, and UTF-8 BOM) and hex strings `<...>`
//!   (including UTF-16BE `FE FF` BOM with BMP, CJK, and surrogate pairs).
//! - `TJ` array negative-kerning word-space insertion (`<= -120`).

use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};

/// Maximum decompressed bytes allowed for any single PDF `FlateDecode` stream (8 MiB).
pub const MAX_PDF_DECOMPRESSED_STREAM_BYTES: usize = 8 * 1024 * 1024;

/// Maximum cumulative decompressed bytes allowed across all streams in one PDF (8 MiB).
pub const MAX_PDF_DECOMPRESSED_DOC_BYTES: usize = 8 * 1024 * 1024;

/// Maximum extracted text bytes accumulated from a single PDF (8 MiB).
const MAX_PDF_EXTRACTED_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum bytes scanned backwards before `stream` to locate its stream dictionary.
const MAX_DICT_LOOKBACK_BYTES: usize = 64 * 1024;

/// Negative kerning offset threshold inside `TJ` arrays that represents a word space.
const TJ_WORD_SPACE_KERNING_THRESHOLD: f64 = -120.0;

/// Incremental read buffer size for bounded inflate loops.
const INFLATE_CHUNK_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamFilter {
    None,
    FlateDecode,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamDictInfo {
    filter: StreamFilter,
    length: Option<usize>,
    is_image: bool,
}

impl Default for StreamDictInfo {
    fn default() -> Self {
        Self {
            filter: StreamFilter::None,
            length: None,
            is_image: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InflateError {
    LimitExceeded,
    InvalidData,
}

/// Pure-Rust best-effort PDF text-stream extractor supporting uncompressed and
/// `/Filter /FlateDecode` compressed PDFs.
///
/// Safely returns `None` on non-PDF input, corrupt/image-only streams, or
/// oversized decompression bombs without panicking.
#[must_use]
pub fn extract_pdf_text(bytes: &[u8]) -> Option<String> {
    let header_window = &bytes[..bytes.len().min(32)];
    find_subslice(header_window, b"%PDF-")?;

    let mut extracted = String::new();
    let mut pos = 0usize;
    let mut saw_stream = false;
    let mut remaining_decompressed_budget = MAX_PDF_DECOMPRESSED_DOC_BYTES;

    while let Some((kw_start, body_start)) = find_next_stream_keyword(bytes, pos) {
        let dict_info = parse_preceding_stream_dict(bytes, kw_start);
        let Some((body_end, next_pos)) =
            find_endstream_keyword(bytes, body_start, dict_info.length)
        else {
            break;
        };

        saw_stream = true;
        pos = next_pos;

        if dict_info.is_image || extracted.len() >= MAX_PDF_EXTRACTED_TEXT_BYTES {
            continue;
        }

        let stream_bytes = &bytes[body_start..body_end];
        match dict_info.filter {
            StreamFilter::None => {
                if looks_like_text_pdf_stream(stream_bytes) {
                    extract_pdf_text_objects(
                        stream_bytes,
                        &mut extracted,
                        MAX_PDF_EXTRACTED_TEXT_BYTES,
                    );
                }
            }
            StreamFilter::FlateDecode => {
                let stream_cap =
                    remaining_decompressed_budget.min(MAX_PDF_DECOMPRESSED_STREAM_BYTES);
                if stream_cap == 0 {
                    continue;
                }
                match decompress_flate_bounded(stream_bytes, stream_cap) {
                    Ok(decompressed) => {
                        remaining_decompressed_budget =
                            remaining_decompressed_budget.saturating_sub(decompressed.len());
                        if looks_like_text_pdf_stream(&decompressed)
                            || find_subslice(&decompressed, b"BT").is_some()
                        {
                            extract_pdf_text_objects(
                                &decompressed,
                                &mut extracted,
                                MAX_PDF_EXTRACTED_TEXT_BYTES,
                            );
                        }
                    }
                    Err(InflateError::LimitExceeded) => {
                        // Exhaust document decompression budget after a zip-bomb stream so
                        // repeated bomb streams cannot cause quadratic CPU work.
                        remaining_decompressed_budget = 0;
                    }
                    Err(InflateError::InvalidData) => {}
                }
            }
            StreamFilter::Unsupported => {}
        }
    }

    // Fallback for minimal synthetic PDFs with top-level BT..ET blocks and no streams.
    if !saw_stream {
        extract_pdf_text_objects(bytes, &mut extracted, MAX_PDF_EXTRACTED_TEXT_BYTES);
    }

    let cleaned = cleanup_pdf_text(&extracted);
    if cleaned.chars().any(char::is_alphanumeric) {
        Some(cleaned)
    } else {
        None
    }
}

/// Finds the next valid PDF `stream` keyword starting at or after `start`.
///
/// Per PDF 1.7 §7.3.8.1, `stream` must be preceded by whitespace or `>` (end of
/// a stream dictionary), must not be inside a `%` comment line, and must be
/// immediately followed by `\r\n` or `\n`.
///
/// Returns `(keyword_start, body_start)` where `body_start` points to the first
/// byte after the mandatory EOL marker.
fn find_next_stream_keyword(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut cursor = start;
    while cursor < bytes.len() {
        let rel = find_subslice(&bytes[cursor..], b"stream")?;
        let kw_start = cursor + rel;
        let kw_end = kw_start + b"stream".len();

        let preceded_ok = kw_start == 0
            || bytes
                .get(kw_start - 1)
                .is_some_and(|&b| is_pdf_whitespace(b) || b == b'>');

        if preceded_ok && !is_inside_comment_line(bytes, kw_start) {
            if bytes.get(kw_end..kw_end + 2) == Some(b"\r\n") {
                return Some((kw_start, kw_end + 2));
            }
            if bytes.get(kw_end) == Some(&b'\n') {
                return Some((kw_start, kw_end + 1));
            }
        }

        cursor = kw_end;
    }
    None
}

/// Returns `true` if `pos` lies after an unescaped `%` comment marker on the same line.
fn is_inside_comment_line(bytes: &[u8], pos: usize) -> bool {
    let mut i = pos;
    while i > 0 {
        i -= 1;
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            return false;
        }
        if b == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
            return true;
        }
    }
    false
}

/// Locates the matching `endstream` keyword for a stream starting at `body_start`.
///
/// If the stream dictionary declared a direct integer `/Length`, validates that
/// `endstream` appears immediately after `body_start + length` (allowing an
/// optional EOL) first. Otherwise scans forward for `endstream` on a keyword
/// boundary.
///
/// Returns `(body_end, next_pos)` where `next_pos` is the byte index immediately
/// after `endstream`.
fn find_endstream_keyword(
    bytes: &[u8],
    body_start: usize,
    declared_length: Option<usize>,
) -> Option<(usize, usize)> {
    if let Some(len) = declared_length
        && let Some(expected_end) = body_start.checked_add(len)
        && expected_end <= bytes.len()
    {
        let mut probe = expected_end;
        let max_probe = bytes.len().min(expected_end.saturating_add(4));
        while probe < max_probe && matches!(bytes[probe], b'\r' | b'\n' | b' ' | b'\t') {
            probe += 1;
        }
        let kw_end = probe.saturating_add(b"endstream".len());
        if bytes.get(probe..kw_end) == Some(b"endstream")
            && is_endstream_trailing_boundary(bytes, kw_end)
        {
            return Some((expected_end, kw_end));
        }
    }

    let mut cursor = body_start;
    while cursor < bytes.len() {
        let rel = find_subslice(&bytes[cursor..], b"endstream")?;
        let kw_start = cursor + rel;
        let kw_end = kw_start + b"endstream".len();

        let preceded_ok = kw_start == body_start
            || bytes
                .get(kw_start - 1)
                .is_some_and(|&b| is_pdf_whitespace(b) || !b.is_ascii_alphanumeric());

        if preceded_ok && is_endstream_trailing_boundary(bytes, kw_end) {
            let mut body_end = kw_start;
            if body_end >= body_start + 2 && bytes.get(body_end - 2..body_end) == Some(b"\r\n") {
                body_end -= 2;
            } else if body_end > body_start
                && matches!(bytes.get(body_end - 1), Some(b'\n' | b'\r'))
            {
                body_end -= 1;
            }
            return Some((body_end, kw_end));
        }

        cursor = kw_end;
    }
    None
}

fn is_endstream_trailing_boundary(bytes: &[u8], kw_end: usize) -> bool {
    kw_end == bytes.len()
        || bytes
            .get(kw_end)
            .is_some_and(|&b| is_pdf_whitespace(b) || is_pdf_delimiter(b))
}

/// Parses the PDF dictionary (`<< ... >>`) immediately preceding `stream`, if present.
fn parse_preceding_stream_dict(bytes: &[u8], stream_kw_start: usize) -> StreamDictInfo {
    let Some(dict_bytes) = extract_preceding_dict(bytes, stream_kw_start) else {
        return StreamDictInfo::default();
    };

    let mut info = StreamDictInfo::default();
    let mut i = 0usize;
    let mut dict_depth = 0usize;

    while i < dict_bytes.len() {
        skip_pdf_ws_and_comments(dict_bytes, &mut i);
        if i >= dict_bytes.len() {
            break;
        }

        if dict_bytes.get(i..i + 2) == Some(b"<<") {
            dict_depth += 1;
            i += 2;
            continue;
        }
        if dict_bytes.get(i..i + 2) == Some(b">>") {
            dict_depth = dict_depth.saturating_sub(1);
            i += 2;
            continue;
        }

        match dict_bytes[i] {
            b'(' => {
                let (_, next_i) = parse_pdf_literal_raw(dict_bytes, i);
                i = next_i;
                continue;
            }
            b'<' => {
                let (_, next_i) = parse_pdf_hex_raw(dict_bytes, i);
                i = next_i;
                continue;
            }
            b'/' if dict_depth == 1 => {
                let (name, next_i) = read_pdf_name(dict_bytes, i);
                i = next_i;
                match name {
                    b"Filter" => {
                        info.filter = parse_dict_filter_value(dict_bytes, &mut i);
                    }
                    b"Subtype" => {
                        skip_pdf_ws_and_comments(dict_bytes, &mut i);
                        if dict_bytes.get(i) == Some(&b'/') {
                            let (subtype, after) = read_pdf_name(dict_bytes, i);
                            i = after;
                            if subtype == b"Image" {
                                info.is_image = true;
                            }
                        }
                    }
                    b"Length" => {
                        info.length = parse_dict_direct_length(dict_bytes, &mut i);
                    }
                    _ => {}
                }
                continue;
            }
            _ => {
                i += 1;
            }
        }
    }

    info
}

fn extract_preceding_dict(bytes: &[u8], stream_kw_start: usize) -> Option<&[u8]> {
    let mut end = stream_kw_start;
    while end > 0 && is_pdf_whitespace(bytes[end - 1]) {
        end -= 1;
    }
    if end < 2 || bytes.get(end - 2..end) != Some(b">>") {
        return None;
    }

    let min_start = end.saturating_sub(MAX_DICT_LOOKBACK_BYTES);
    let mut depth = 0usize;
    let mut i = end;
    while i >= min_start + 2 {
        if bytes.get(i - 2..i) == Some(b">>") {
            depth += 1;
            i -= 2;
        } else if bytes.get(i - 2..i) == Some(b"<<") {
            depth = depth.saturating_sub(1);
            i -= 2;
            if depth == 0 {
                return Some(&bytes[i..end]);
            }
        } else {
            i -= 1;
        }
    }
    None
}

fn parse_dict_filter_value(dict_bytes: &[u8], i: &mut usize) -> StreamFilter {
    skip_pdf_ws_and_comments(dict_bytes, i);
    match dict_bytes.get(*i) {
        Some(b'/') => {
            let (filter_name, next_i) = read_pdf_name(dict_bytes, *i);
            *i = next_i;
            if filter_name == b"FlateDecode" {
                StreamFilter::FlateDecode
            } else {
                StreamFilter::Unsupported
            }
        }
        Some(b'[') => {
            *i += 1;
            let mut filters = Vec::new();
            while *i < dict_bytes.len() {
                skip_pdf_ws_and_comments(dict_bytes, i);
                if *i >= dict_bytes.len() {
                    break;
                }
                if dict_bytes[*i] == b']' {
                    *i += 1;
                    break;
                }
                if dict_bytes[*i] == b'/' {
                    let (name, next_i) = read_pdf_name(dict_bytes, *i);
                    filters.push(name);
                    *i = next_i;
                } else {
                    *i += 1;
                }
            }
            if filters.len() == 1 && filters[0] == b"FlateDecode" {
                StreamFilter::FlateDecode
            } else if filters.is_empty() {
                StreamFilter::None
            } else {
                StreamFilter::Unsupported
            }
        }
        _ => StreamFilter::None,
    }
}

fn parse_dict_direct_length(dict_bytes: &[u8], i: &mut usize) -> Option<usize> {
    skip_pdf_ws_and_comments(dict_bytes, i);
    let num_start = *i;
    while *i < dict_bytes.len() && dict_bytes[*i].is_ascii_digit() {
        *i += 1;
    }
    if *i == num_start {
        return None;
    }
    let len_val = std::str::from_utf8(&dict_bytes[num_start..*i])
        .ok()?
        .parse::<usize>()
        .ok()?;

    // Check whether this integer is actually an indirect reference (`N M R`).
    let mut lookahead = *i;
    skip_pdf_ws_and_comments(dict_bytes, &mut lookahead);
    let gen_start = lookahead;
    while lookahead < dict_bytes.len() && dict_bytes[lookahead].is_ascii_digit() {
        lookahead += 1;
    }
    if lookahead > gen_start {
        skip_pdf_ws_and_comments(dict_bytes, &mut lookahead);
        if dict_bytes.get(lookahead) == Some(&b'R') {
            return None;
        }
    }

    Some(len_val)
}

fn skip_pdf_ws_and_comments(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() {
        let b = bytes[*i];
        if is_pdf_whitespace(b) {
            *i += 1;
        } else if b == b'%' {
            while *i < bytes.len() && bytes[*i] != b'\n' && bytes[*i] != b'\r' {
                *i += 1;
            }
        } else {
            break;
        }
    }
}

fn read_pdf_name(bytes: &[u8], start: usize) -> (&[u8], usize) {
    let mut i = start.saturating_add(1);
    let name_start = i;
    while i < bytes.len() && !is_pdf_whitespace(bytes[i]) && !is_pdf_delimiter(bytes[i]) {
        i += 1;
    }
    (&bytes[name_start..i], i)
}

fn decompress_flate_bounded(data: &[u8], max_bytes: usize) -> Result<Vec<u8>, InflateError> {
    if max_bytes == 0 || data.is_empty() {
        return Err(InflateError::InvalidData);
    }
    match inflate_reader_bounded(ZlibDecoder::new(data), max_bytes) {
        Ok(out) => Ok(out),
        Err(InflateError::LimitExceeded) => Err(InflateError::LimitExceeded),
        Err(InflateError::InvalidData) => {
            inflate_reader_bounded(DeflateDecoder::new(data), max_bytes)
        }
    }
}

fn inflate_reader_bounded<R: Read>(
    mut reader: R,
    max_bytes: usize,
) -> Result<Vec<u8>, InflateError> {
    let mut out = Vec::new();
    let mut buf = [0u8; INFLATE_CHUNK_BYTES];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Err(InflateError::InvalidData),
        };
        if out.len().saturating_add(n) > max_bytes {
            return Err(InflateError::LimitExceeded);
        }
        out.extend_from_slice(&buf[..n]);
    }
    if out.is_empty() {
        Err(InflateError::InvalidData)
    } else {
        Ok(out)
    }
}

fn looks_like_text_pdf_stream(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.contains(&0) {
        return false;
    }
    let sample_len = bytes.len().min(2048);
    let printable = bytes[..sample_len]
        .iter()
        .filter(|&&b| {
            (0x20..=0x7e).contains(&b)
                || (0xA0..=0xFF).contains(&b)
                || matches!(b, b'\n' | b'\r' | b'\t')
        })
        .count();
    printable.saturating_mul(10) >= sample_len.saturating_mul(8)
}

fn extract_pdf_text_objects(bytes: &[u8], out: &mut String, max_out_bytes: usize) {
    let mut i = 0usize;
    let mut in_text = false;
    let mut pending_strings: Vec<String> = Vec::new();
    let mut in_array = false;
    let mut pending_kerning_space = false;

    while i < bytes.len() && out.len() < max_out_bytes {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        if b == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }

        if bytes.get(i..i + 2) == Some(b"<<") || bytes.get(i..i + 2) == Some(b">>") {
            i += 2;
            continue;
        }

        if in_text && b == b'(' {
            let (parsed, next_i) = parse_pdf_literal_string(bytes, i);
            push_pending_string(
                &mut pending_strings,
                parsed,
                in_array,
                &mut pending_kerning_space,
            );
            i = next_i;
            continue;
        }

        if in_text && b == b'<' {
            let (parsed, next_i) = parse_pdf_hex_string(bytes, i);
            push_pending_string(
                &mut pending_strings,
                parsed,
                in_array,
                &mut pending_kerning_space,
            );
            i = next_i;
            continue;
        }

        if in_text && b == b'[' {
            in_array = true;
            pending_kerning_space = false;
            i += 1;
            continue;
        }

        if in_text && b == b']' {
            in_array = false;
            pending_kerning_space = false;
            i += 1;
            continue;
        }

        // Parse operator / keyword / numeric token.
        let tok_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'(' | b')' | b'[' | b']' | b'<' | b'>' | b'%')
        {
            i += 1;
        }
        if i == tok_start {
            i += 1;
            continue;
        }

        let token = &bytes[tok_start..i];
        if in_text && in_array {
            if let Ok(token_str) = std::str::from_utf8(token)
                && let Ok(kerning) = token_str.parse::<f64>()
                && kerning <= TJ_WORD_SPACE_KERNING_THRESHOLD
                && !pending_strings.is_empty()
            {
                pending_kerning_space = true;
            }
            continue;
        }

        match token {
            b"BT" => {
                in_text = true;
                in_array = false;
                pending_kerning_space = false;
                pending_strings.clear();
            }
            b"ET" => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                in_text = false;
                in_array = false;
                pending_kerning_space = false;
                pending_strings.clear();
            }
            b"Tj" | b"TJ" | b"'" | b"\"" if in_text && !in_array => {
                if matches!(token, b"'" | b"\"") && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                for seg in pending_strings.drain(..) {
                    if out.len().saturating_add(seg.len()) > max_out_bytes {
                        break;
                    }
                    out.push_str(&seg);
                }
                if !out.ends_with('\n') && !out.ends_with(' ') && out.len() < max_out_bytes {
                    out.push('\n');
                }
            }
            b"Td" | b"TD" | b"T*"
                if in_text && !in_array && !out.is_empty() && !out.ends_with('\n') =>
            {
                out.push('\n');
            }
            _ => {}
        }
    }
}

fn push_pending_string(
    pending_strings: &mut Vec<String>,
    parsed: String,
    in_array: bool,
    pending_kerning_space: &mut bool,
) {
    if parsed.is_empty() {
        return;
    }
    if in_array && *pending_kerning_space {
        let prev_ends_ws = pending_strings
            .last()
            .and_then(|s| s.chars().next_back())
            .is_some_and(char::is_whitespace);
        let next_starts_ws = parsed.chars().next().is_some_and(char::is_whitespace);
        if !prev_ends_ws && !next_starts_ws && !pending_strings.is_empty() {
            pending_strings.push(" ".to_owned());
        }
        *pending_kerning_space = false;
    }
    pending_strings.push(parsed);
}

fn parse_pdf_literal_string(bytes: &[u8], start: usize) -> (String, usize) {
    let (raw, next_i) = parse_pdf_literal_raw(bytes, start);
    (decode_pdf_string_bytes(&raw), next_i)
}

fn parse_pdf_literal_raw(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut i = start.saturating_add(1);
    let mut depth = 1usize;
    let mut raw = Vec::new();

    while i < bytes.len() && depth > 0 {
        let b = bytes[i];
        match b {
            b'\\' => {
                i += 1;
                let Some(&esc) = bytes.get(i) else { break };
                match esc {
                    b'n' => raw.push(b'\n'),
                    b'r' => raw.push(b'\r'),
                    b't' => raw.push(b'\t'),
                    b'b' => raw.push(0x08),
                    b'f' => raw.push(0x0C),
                    b'(' | b')' | b'\\' => raw.push(esc),
                    b'\r' => {
                        if bytes.get(i + 1) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    b'\n' => {}
                    b'0'..=b'7' => {
                        let mut val: u8 = esc - b'0';
                        for _ in 0..2 {
                            if let Some(&next_d) = bytes.get(i + 1)
                                && (b'0'..=b'7').contains(&next_d)
                            {
                                val = val.wrapping_mul(8).wrapping_add(next_d - b'0');
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        raw.push(val);
                    }
                    other => raw.push(other),
                }
                i += 1;
            }
            b'(' => {
                depth += 1;
                raw.push(b'(');
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth > 0 {
                    raw.push(b')');
                }
                i += 1;
            }
            b'\r' => {
                // PDF 1.7 §7.3.4.2: unescaped CR or CRLF inside a literal string normalizes to LF.
                raw.push(b'\n');
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            other => {
                raw.push(other);
                i += 1;
            }
        }
    }
    (raw, i)
}

fn parse_pdf_hex_string(bytes: &[u8], start: usize) -> (String, usize) {
    let (raw, next_i) = parse_pdf_hex_raw(bytes, start);
    (decode_pdf_string_bytes(&raw), next_i)
}

fn parse_pdf_hex_raw(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut i = start.saturating_add(1);
    let mut hex_digits = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if b == b'>' {
            break;
        }
        if b.is_ascii_hexdigit() {
            hex_digits.push(b);
        }
    }

    let mut raw = Vec::with_capacity(hex_digits.len().div_ceil(2));
    let mut idx = 0usize;
    while idx < hex_digits.len() {
        let hi = hex_nibble(hex_digits[idx]).unwrap_or(0);
        let lo = hex_digits
            .get(idx + 1)
            .and_then(|&b| hex_nibble(b))
            .unwrap_or(0);
        raw.push((hi << 4) | lo);
        idx += 2;
    }
    (raw, i)
}

/// Decodes raw PDF string bytes into a clean UTF-8 Rust `String`:
/// - `FE FF` BOM -> UTF-16BE (full Unicode including Latin accents, CJK, surrogates)
/// - `EF BB BF` BOM -> UTF-8 (PDF 2.0)
/// - Otherwise -> single-byte WinAnsi / Latin-1 (`0x20..=0x7E`, `0x80..=0xFF`)
fn decode_pdf_string_bytes(raw: &[u8]) -> String {
    if let Some(utf16_bytes) = raw.strip_prefix(&[0xFE, 0xFF]) {
        let units = utf16_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes);
        let mut out = String::with_capacity(utf16_bytes.len() / 2);
        for decoded in char::decode_utf16(units) {
            if let Ok(ch) = decoded
                && is_allowed_decoded_char(ch)
            {
                out.push(ch);
            }
        }
        return out;
    }

    if let Some(utf8_bytes) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let s = String::from_utf8_lossy(utf8_bytes);
        return s
            .chars()
            .filter(|&ch| is_allowed_decoded_char(ch))
            .collect();
    }

    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if let Some(ch) = decode_winansi_byte(b) {
            out.push(ch);
        }
    }
    out
}

fn is_allowed_decoded_char(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\t') || !ch.is_control()
}

fn decode_winansi_byte(b: u8) -> Option<char> {
    match b {
        0x20..=0x7E | b'\n' | b'\r' | b'\t' => Some(char::from(b)),
        0x08 | 0x0C | 0xA0 => Some(' '),
        0xA1..=0xFF => Some(char::from(b)),
        0x80 => Some('\u{20AC}'), // €
        0x82 => Some('\u{201A}'), // ‚
        0x83 => Some('\u{0192}'), // ƒ
        0x84 => Some('\u{201E}'), // „
        0x85 => Some('\u{2026}'), // …
        0x86 => Some('\u{2020}'), // †
        0x87 => Some('\u{2021}'), // ‡
        0x88 => Some('\u{02C6}'), // ˆ
        0x89 => Some('\u{2030}'), // ‰
        0x8A => Some('\u{0160}'), // Š
        0x8B => Some('\u{2039}'), // ‹
        0x8C => Some('\u{0152}'), // Œ
        0x8E => Some('\u{017D}'), // Ž
        0x91 => Some('\u{2018}'), // ‘
        0x92 => Some('\u{2019}'), // ’
        0x93 => Some('\u{201C}'), // “
        0x94 => Some('\u{201D}'), // ”
        0x95 => Some('\u{2022}'), // •
        0x96 => Some('\u{2013}'), // –
        0x97 => Some('\u{2014}'), // —
        0x98 => Some('\u{02DC}'), // ˜
        0x99 => Some('\u{2122}'), // ™
        0x9A => Some('\u{0161}'), // š
        0x9B => Some('\u{203A}'), // ›
        0x9C => Some('\u{0153}'), // œ
        0x9E => Some('\u{017E}'), // ž
        0x9F => Some('\u{0178}'), // Ÿ
        _ => None,
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn cleanup_pdf_text(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    lines.join("\n")
}

fn is_pdf_whitespace(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

fn is_pdf_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
