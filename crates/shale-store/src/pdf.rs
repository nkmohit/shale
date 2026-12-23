//! Pure-Rust, zero-panic PDF text-stream extractor for the local knowledge base.
//!
//! Supports:
//! - Uncompressed and `/Filter /FlateDecode` (RFC 1950 zlib / RFC 1951 deflate)
//!   content streams with strict per-stream and per-document decompressed byte
//!   caps to prevent zip-bomb DoS.
//! - PDF 1.7 §7.3.8.1 keyword-boundary parsing for `stream` and `endstream`
//!   (never desynchronizing on `"upstream"`, `"downstream"`, `"bitstream"`, or
//!   comment lines).
//! - Fonts: each shown string is decoded with the font selected by `Tf`, through
//!   its `/ToUnicode` CMap, else its `/Encoding` (WinAnsi, MacRoman, or Standard
//!   plus `/Differences` glyph names), else its built-in Type 1 or CFF encoding. Objects
//!   may sit in the file body or in object streams.
//! - Literal strings `(...)` (with nested parens and octal escapes) and hex
//!   strings `<...>`. In files that define no fonts these are read as WinAnsi, or
//!   as UTF-16BE or UTF-8 when they start with a BOM.
//! - `TJ` array negative-kerning word-space insertion (`<= -120`).
//!
//! Text in a font that says nothing about its codes is dropped and counted, never
//! guessed. A file that is mostly such text, or is encrypted, is an error.
//!
//! Only streams that a page of the newest revision uses count as its content.
//! Page content that an earlier edit left behind in the file is not read.

mod cmap;
mod document;
mod encodings;
mod fonts;
mod type1c;

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};

use document::{Document, StreamRole, read_stream_body, scan_streams, skip_value};
use encodings::is_unspaced_cjk;
use fonts::{DecodeStats, FontId, FontResolver};

/// Maximum decompressed bytes allowed for any single PDF `FlateDecode` stream (8 MiB).
pub const MAX_PDF_DECOMPRESSED_STREAM_BYTES: usize = 8 * 1024 * 1024;

/// Maximum cumulative decompressed bytes allowed across all streams in one PDF (8 MiB),
/// not counting object streams.
pub const MAX_PDF_DECOMPRESSED_DOC_BYTES: usize = 8 * 1024 * 1024;

/// Maximum cumulative decompressed bytes of object streams in one PDF (8 MiB).
///
/// They are read before any page content, and the structure tree of a tagged PDF
/// can be large, so they must not use up the allowance for the text itself.
pub const MAX_PDF_OBJECT_STREAM_BYTES: usize = 8 * 1024 * 1024;

/// Maximum extracted text bytes accumulated from a single PDF (8 MiB).
const MAX_PDF_EXTRACTED_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum bytes scanned backwards before `stream` to locate its stream dictionary.
const MAX_DICT_LOOKBACK_BYTES: usize = 64 * 1024;

/// Negative kerning offset threshold inside `TJ` arrays that represents a word space.
const TJ_WORD_SPACE_KERNING_THRESHOLD: f64 = -120.0;

/// Maximum graphics states saved by nested `q` operators in one page.
const MAX_GRAPHICS_STATE_DEPTH: usize = 64;

/// How far apart, in ems, two baselines may be and still be the same line.
const SAME_BASELINE_EMS: f64 = 0.1;

/// Horizontal gaps, in ems, between two pieces of text on one line. Up to the
/// first they are kerning or letter spacing inside a word, up to the second a
/// word space, and beyond that a new column or table cell.
const MAX_LETTER_GAP_EMS: f64 = 0.15;
const MAX_WORD_GAP_EMS: f64 = 1.5;

/// Text that starts further back than this overprints or restarts the line.
const MAX_BACKWARD_GAP_EMS: f64 = 0.5;

/// After this many malformed inline dictionaries in one content stream, stop
/// trying to skip them whole, so junk input cannot cause repeated long scans.
const MAX_MALFORMED_INLINE_DICTS: usize = 64;

/// A file missing more than one in this many characters is reported as incomplete.
/// Below that it is stray bullets and symbols.
const INCOMPLETE_TEXT_DIVISOR: usize = 50;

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

/// Why no text could be read from a PDF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PdfTextError {
    #[error("file is not a PDF")]
    NotPdf,
    #[error("PDF is encrypted")]
    Encrypted,
    #[error("PDF uses embedded font encodings Shale can't decode")]
    UndecodableFonts,
    #[error("PDF unpacks to more data than Shale can read")]
    TooLarge,
    #[error("PDF contains no extractable text")]
    NoText,
}

/// Text read from a PDF by [`read_pdf_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfText {
    pub text: String,
    /// Approximate number of characters left out of `text` because their font
    /// does not say what its codes mean.
    pub undecodable_chars: usize,
    /// Whether content was left out because the PDF exceeds a size limit.
    pub exceeds_limits: bool,
    /// Whether enough is missing that the user should be told.
    pub is_incomplete: bool,
}

/// Best-effort PDF text extraction, or `None` if there is no usable text.
///
/// Shorthand for [`read_pdf_text`] for callers that do not report the reason or
/// partly missing text.
#[must_use]
pub fn extract_pdf_text(bytes: &[u8]) -> Option<String> {
    read_pdf_text(bytes).ok().map(|pdf| pdf.text)
}

/// Pure-Rust best-effort PDF text extractor supporting uncompressed and
/// `/Filter /FlateDecode` compressed PDFs.
///
/// Never panics on corrupt input or decompression bombs. Never returns raw
/// character codes as if they were text: see [`PdfTextError::UndecodableFonts`]
/// and [`PdfText::undecodable_chars`].
pub fn read_pdf_text(bytes: &[u8]) -> Result<PdfText, PdfTextError> {
    let header_window = &bytes[..bytes.len().min(32)];
    if find_subslice(header_window, b"%PDF-").is_none() {
        return Err(PdfTextError::NotPdf);
    }

    let (records, tail) = scan_streams(bytes);
    let mut exceeds_limits = false;
    let mut object_stream_budget = MAX_PDF_OBJECT_STREAM_BYTES;
    let object_streams: Vec<Option<Cow<'_, [u8]>>> = records
        .iter()
        .map(|record| {
            if record.role != StreamRole::ObjectStream {
                return None;
            }
            let body = read_stream_body(
                record,
                MAX_PDF_DECOMPRESSED_STREAM_BYTES,
                &mut object_stream_budget,
            );
            exceeds_limits |= matches!(body, Err(InflateError::LimitExceeded));
            body.ok()
        })
        .collect();
    let doc = Document::index(&records, tail, &object_streams);
    if doc.is_encrypted() {
        return Err(PdfTextError::Encrypted);
    }

    let mut inflate_budget = MAX_PDF_DECOMPRESSED_DOC_BYTES;
    let mut fonts = FontResolver::new(&doc);
    let mut out = TextOutput::new(MAX_PDF_EXTRACTED_TEXT_BYTES);
    // The parts of a page's `/Contents` array share one graphics state.
    let mut page_states: HashMap<u32, GraphicsState> = HashMap::new();

    for (idx, record) in records.iter().enumerate() {
        if record.role != StreamRole::MaybeText || doc.is_superseded(idx) {
            continue;
        }
        let owner = doc.owner(idx);
        let own_resources = doc.own_resources(idx);
        // Whether text missing from this stream is missing from the document.
        let counts = owner.is_some() || !doc.knows_page_content();
        if !counts && own_resources.is_none() && !doc.is_form(idx) {
            continue;
        }
        if out.is_full() {
            exceeds_limits |= counts;
            continue;
        }
        let content = match record.info.filter {
            StreamFilter::None => Cow::Borrowed(record.body),
            StreamFilter::FlateDecode => {
                if inflate_budget == 0 {
                    exceeds_limits |= counts;
                    continue;
                }
                match decompress_flate_bounded(
                    record.body,
                    MAX_PDF_DECOMPRESSED_STREAM_BYTES,
                    &mut inflate_budget,
                ) {
                    Ok(decompressed) => Cow::Owned(decompressed),
                    Err(InflateError::LimitExceeded) => {
                        // Exhaust document decompression budget after a zip-bomb stream so
                        // repeated bomb streams cannot cause quadratic CPU work.
                        inflate_budget = 0;
                        exceeds_limits |= counts;
                        continue;
                    }
                    Err(InflateError::InvalidData) => continue,
                }
            }
            StreamFilter::Unsupported => continue,
        };
        // Page content may hold raw two-byte codes, so only unidentified streams
        // have to look like text.
        let is_content = owner.is_some()
            || looks_like_text_pdf_stream(&content)
            || (record.info.filter == StreamFilter::FlateDecode
                && find_subslice(&content, b"BT").is_some());
        if !is_content {
            continue;
        }

        // A form's own resources come before those of the page that draws it.
        let resources = own_resources.or_else(|| owner.and_then(|owner| owner.resources));
        let page = owner.and_then(|owner| owner.page);
        let mut state = page
            .and_then(|page| page_states.remove(&page))
            .unwrap_or_default();
        let stats_before = out.stats;
        extract_pdf_text_objects(
            &content,
            &mut out,
            &mut state,
            &mut FontScope {
                resolver: &mut fonts,
                resources,
                inflate_budget: &mut inflate_budget,
            },
        );
        if !counts {
            out.stats = stats_before;
        }
        if let Some(page) = page {
            page_states.insert(page, state);
        }
    }

    // Fallback for minimal synthetic PDFs with top-level BT..ET blocks and no streams.
    if records.is_empty() {
        extract_pdf_text_objects(
            bytes,
            &mut out,
            &mut GraphicsState::default(),
            &mut FontScope {
                resolver: &mut fonts,
                resources: None,
                inflate_budget: &mut inflate_budget,
            },
        );
    }

    exceeds_limits |= out.is_full();
    let DecodeStats {
        decoded,
        undecodable,
    } = out.stats;
    let cleaned = cleanup_pdf_text(&out.text);
    let has_text = cleaned.chars().any(char::is_alphanumeric);
    let is_mostly_undecodable = undecodable > 0 && (!has_text || undecodable >= decoded);
    if exceeds_limits && (is_mostly_undecodable || !has_text) {
        // The font definitions may be among the data that was not unpacked.
        return Err(PdfTextError::TooLarge);
    }
    if is_mostly_undecodable {
        return Err(PdfTextError::UndecodableFonts);
    }
    if !has_text {
        return Err(PdfTextError::NoText);
    }
    Ok(PdfText {
        text: cleaned,
        undecodable_chars: undecodable,
        exceeds_limits,
        is_incomplete: exceeds_limits
            || undecodable.saturating_mul(INCOMPLETE_TEXT_DIVISOR) > decoded,
    })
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

        let body_start = if bytes.get(kw_end..kw_end + 2) == Some(b"\r\n") {
            Some(kw_end + 2)
        } else if bytes.get(kw_end) == Some(&b'\n') {
            Some(kw_end + 1)
        } else {
            None
        };

        if let Some(body_start) = body_start {
            let preceded_ok = kw_start == 0
                || bytes
                    .get(kw_start - 1)
                    .is_some_and(|&b| is_pdf_whitespace(b) || b == b'>');

            if preceded_ok && !is_inside_comment_line(bytes, kw_start) {
                return Some((kw_start, body_start));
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
                .is_some_and(|&b| is_pdf_whitespace(b) || !b.is_ascii_alphanumeric())
            // Some writers put no EOL after the data, whose last byte can be a
            // letter. `endobj` then confirms that this is the keyword.
            || is_followed_by_endobj(bytes, kw_end);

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

fn is_followed_by_endobj(bytes: &[u8], kw_end: usize) -> bool {
    let after = bytes.get(kw_end..).unwrap_or_default();
    let blank = after
        .iter()
        .take(4)
        .take_while(|&&b| is_pdf_whitespace(b))
        .count();
    blank > 0 && after[blank..].starts_with(b"endobj")
}

fn is_endstream_trailing_boundary(bytes: &[u8], kw_end: usize) -> bool {
    kw_end == bytes.len()
        || bytes
            .get(kw_end)
            .is_some_and(|&b| is_pdf_whitespace(b) || is_pdf_delimiter(b))
}

/// Reads the filter, length, and image flag from a stream dictionary.
fn parse_stream_dict(dict_bytes: &[u8]) -> StreamDictInfo {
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

/// Finds the dictionary (`<< ... >>`) immediately preceding `stream`, if present.
fn extract_preceding_dict(bytes: &[u8], stream_kw_start: usize, min_pos: usize) -> Option<&[u8]> {
    let floor = min_pos.min(stream_kw_start);
    let mut end = stream_kw_start;
    while end > floor && is_pdf_whitespace(bytes[end - 1]) {
        end -= 1;
    }
    if end < floor.saturating_add(2) || bytes.get(end - 2..end) != Some(b">>") {
        return None;
    }

    let min_start = end.saturating_sub(MAX_DICT_LOOKBACK_BYTES).max(floor);
    let mut depth = 0usize;
    let mut i = end;
    while i >= min_start.saturating_add(2) {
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

fn decompress_flate_bounded(
    data: &[u8],
    max_stream_bytes: usize,
    remaining_budget: &mut usize,
) -> Result<Vec<u8>, InflateError> {
    if *remaining_budget == 0 || max_stream_bytes == 0 || data.is_empty() {
        return Err(InflateError::InvalidData);
    }
    match inflate_reader_bounded(ZlibDecoder::new(data), max_stream_bytes, remaining_budget) {
        Ok(out) => Ok(out),
        Err(InflateError::LimitExceeded) => Err(InflateError::LimitExceeded),
        Err(InflateError::InvalidData) => {
            if *remaining_budget == 0 {
                return Err(InflateError::LimitExceeded);
            }
            inflate_reader_bounded(
                DeflateDecoder::new(data),
                max_stream_bytes,
                remaining_budget,
            )
        }
    }
}

fn inflate_reader_bounded<R: Read>(
    mut reader: R,
    max_stream_bytes: usize,
    remaining_budget: &mut usize,
) -> Result<Vec<u8>, InflateError> {
    let mut out = Vec::new();
    let mut buf = [0u8; INFLATE_CHUNK_BYTES];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Err(InflateError::InvalidData),
        };
        if n > *remaining_budget || out.len().saturating_add(n) > max_stream_bytes {
            *remaining_budget = 0;
            return Err(InflateError::LimitExceeded);
        }
        *remaining_budget -= n;
        out.extend_from_slice(&buf[..n]);
    }
    if out.is_empty() {
        Err(InflateError::InvalidData)
    } else {
        Ok(out)
    }
}

/// Inflates at most `max_bytes` from the start of a stream, keeping whatever was
/// decoded before any error.
fn inflate_prefix(data: &[u8], max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    // A read error only ends the prefix early, so the bytes before it are kept.
    let _ = ZlibDecoder::new(data)
        .take(max_bytes as u64)
        .read_to_end(&mut out);
    out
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

/// Affine transform `[a b c d e f]` as PDF writes it.
#[derive(Debug, Clone, Copy)]
struct Matrix([f64; 6]);

impl Matrix {
    const IDENTITY: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    const fn translation(x: f64, y: f64) -> Self {
        Self([1.0, 0.0, 0.0, 1.0, x, y])
    }

    /// The transform that applies `self` first and `outer` second.
    fn then(self, outer: Self) -> Self {
        let [a, b, c, d, e, f] = self.0;
        let [oa, ob, oc, od, oe, of] = outer.0;
        Self([
            a * oa + b * oc,
            a * ob + b * od,
            c * oa + d * oc,
            c * ob + d * od,
            e * oa + f * oc + oe,
            e * ob + f * od + of,
        ])
    }
}

/// The parts of the graphics state that affect text extraction.
#[derive(Debug, Clone, Copy)]
struct TextState {
    /// `None` until the first `Tf`.
    font: Option<FontId>,
    font_size: f64,
    char_spacing: f64,
    word_spacing: f64,
    horizontal_scale: f64,
    leading: f64,
    transform: Matrix,
}

#[derive(Debug, Clone)]
struct GraphicsState {
    current: TextState,
    saved: Vec<TextState>,
    /// `q` operators beyond [`MAX_GRAPHICS_STATE_DEPTH`], whose `Q` is ignored.
    unsaved: usize,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            current: TextState {
                font: None,
                font_size: 1.0,
                char_spacing: 0.0,
                word_spacing: 0.0,
                horizontal_scale: 1.0,
                leading: 0.0,
                transform: Matrix::IDENTITY,
            },
            saved: Vec::new(),
            unsaved: 0,
        }
    }
}

impl GraphicsState {
    fn save(&mut self) {
        if self.saved.len() < MAX_GRAPHICS_STATE_DEPTH {
            self.saved.push(self.current);
        } else {
            self.unsaved = self.unsaved.saturating_add(1);
        }
    }

    fn restore(&mut self) {
        if self.unsaved > 0 {
            self.unsaved -= 1;
        } else if let Some(saved) = self.saved.pop() {
            self.current = saved;
        }
    }
}

/// Where a piece of shown text starts and ends on the page.
#[derive(Debug, Clone, Copy)]
struct Placement {
    start: (f64, f64),
    /// Position after the last glyph.
    end: (f64, f64),
    /// Whether the font gave the widths needed to trust `end`.
    end_known: bool,
    /// Writing direction, one em long.
    em: (f64, f64),
}

impl Placement {
    /// Where `next` starts relative to the end of `self`: the distance along the
    /// line and the distance between baselines, in ems of `next`.
    fn gap_to(&self, next: &Self) -> (f64, f64) {
        let (dx, dy) = (next.start.0 - self.end.0, next.start.1 - self.end.1);
        let (ex, ey) = next.em;
        let em_squared = ex * ex + ey * ey;
        (
            (dx * ex + dy * ey) / em_squared,
            ((dy * ex - dx * ey) / em_squared).abs(),
        )
    }
}

/// What separates the next shown text from the text before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextBreak {
    /// Nothing moved: the text continues.
    None,
    /// The position was set, perhaps to a point further along the same line.
    Moved,
    NewLine,
}

/// Extracted text of the whole document, with line breaks added lazily.
#[derive(Debug)]
struct TextOutput {
    text: String,
    stats: DecodeStats,
    max_bytes: usize,
    pending_break: TextBreak,
    last: Option<Placement>,
}

impl TextOutput {
    fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            stats: DecodeStats::default(),
            max_bytes,
            pending_break: TextBreak::None,
            last: None,
        }
    }

    fn is_full(&self) -> bool {
        self.text.len() >= self.max_bytes
    }

    fn moved(&mut self) {
        if self.pending_break == TextBreak::None {
            self.pending_break = TextBreak::Moved;
        }
    }

    fn show(&mut self, shown: &str, placement: Placement) {
        let Some(first) = shown.chars().next() else {
            return;
        };
        if let Some(last) = self.text.chars().next_back()
            && last != '\n'
        {
            match self.separator(last, first, &placement) {
                Some(' ') if last.is_whitespace() || first.is_whitespace() => {}
                Some(separator) => self.text.push(separator),
                None => {}
            }
        }
        if self.text.len().saturating_add(shown.len()) <= self.max_bytes {
            self.text.push_str(shown);
        } else {
            // Keep `is_full` true from here on.
            self.max_bytes = self.text.len();
        }
        self.pending_break = TextBreak::None;
        self.last = Some(placement);
    }

    /// What to write between two pieces of text.
    ///
    /// Chrome repositions after every kerned letter pair and macOS after every
    /// font change, so a move alone does not mean that a word has ended.
    fn separator(&self, last: char, first: char, placement: &Placement) -> Option<char> {
        match self.pending_break {
            TextBreak::None => return None,
            TextBreak::NewLine => return Some('\n'),
            TextBreak::Moved => {}
        }
        let Some(previous) = &self.last else {
            return Some('\n');
        };
        let (gap, baseline_gap) = previous.gap_to(placement);
        // NaN, from a degenerate matrix, is in no range and so is a new line.
        if !(0.0..=SAME_BASELINE_EMS).contains(&baseline_gap) {
            return Some('\n');
        }
        let is_cjk = is_unspaced_cjk(last) && is_unspaced_cjk(first);
        if !previous.end_known {
            // These scripts have no word spaces, so a break could split a word.
            return (!is_cjk).then_some('\n');
        }
        if !(-MAX_BACKWARD_GAP_EMS..=MAX_WORD_GAP_EMS).contains(&gap) {
            Some('\n')
        } else if gap <= MAX_LETTER_GAP_EMS || is_cjk {
            None
        } else {
            Some(' ')
        }
    }
}

/// The fonts one content stream can select.
struct FontScope<'r, 'a> {
    resolver: &'r mut FontResolver<'a>,
    resources: Option<&'a [u8]>,
    inflate_budget: &'r mut usize,
}

impl FontScope<'_, '_> {
    fn select(&mut self, name: &[u8]) -> FontId {
        self.resolver
            .select(self.resources, name, self.inflate_budget)
    }
}

/// Walks one content stream and appends the text it shows to `out`.
fn extract_pdf_text_objects(
    bytes: &[u8],
    out: &mut TextOutput,
    state: &mut GraphicsState,
    fonts: &mut FontScope<'_, '_>,
) {
    let mut i = 0usize;
    let mut in_text = false;
    let mut in_array = false;
    // Text of the operands read since the last show operator.
    let mut pending = String::new();
    let mut pending_kerning_space = false;
    // Raw numeric operands and the last name operand of the current operator.
    let mut numbers: Vec<&[u8]> = Vec::with_capacity(7);
    let mut name: Option<&[u8]> = None;
    // Start of the current line, and the current position within it.
    let mut line_matrix = Matrix::IDENTITY;
    let mut text_matrix = Matrix::IDENTITY;
    // Movement caused by the operands read since the last show operator.
    let mut pending_advance = 0.0;
    let mut advance_known = true;
    let mut malformed_dicts = 0usize;
    let mut may_have_inline_image = true;

    out.pending_break = TextBreak::NewLine;

    while i < bytes.len() && !out.is_full() {
        let b = bytes[i];
        if is_pdf_whitespace(b) {
            i += 1;
            continue;
        }

        if b == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }

        if bytes.get(i..i + 2) == Some(b"<<") {
            // Marked-content properties hold strings (`/Lang`, `/ActualText`)
            // that are not shown, so the dictionary is skipped as a whole.
            let mut after = i;
            if malformed_dicts < MAX_MALFORMED_INLINE_DICTS && skip_value(bytes, &mut after) {
                i = after;
            } else {
                malformed_dicts += 1;
                i += 2;
            }
            continue;
        }
        if bytes.get(i..i + 2) == Some(b">>") {
            i += 2;
            continue;
        }

        if in_text && matches!(b, b'(' | b'<') {
            let (raw, next_i) = if b == b'(' {
                parse_pdf_literal_raw(bytes, i)
            } else {
                parse_pdf_hex_raw(bytes, i)
            };
            i = next_i;
            let before = pending.len();
            let current = &state.current;
            let font = current
                .font
                .unwrap_or_else(|| fonts.resolver.unknown_font());
            let undecodable_before = out.stats.undecodable;
            let advance =
                fonts
                    .resolver
                    .decode(font, &raw, &mut pending, out.max_bytes, &mut out.stats);
            if out.stats.undecodable > undecodable_before && pending.is_empty() {
                // Text is missing here, so do not join what comes before and after.
                out.pending_break = TextBreak::NewLine;
            }
            advance_known &= advance.width.is_some();
            pending_advance += (advance.width.unwrap_or(0.0) * current.font_size
                + advance.codes as f64 * current.char_spacing
                + advance.spaces as f64 * current.word_spacing)
                * current.horizontal_scale;
            if in_array && pending_kerning_space && pending.len() > before {
                let touches_space = pending[..before].ends_with(char::is_whitespace)
                    || pending[before..].starts_with(char::is_whitespace);
                if !touches_space {
                    pending.insert(before, ' ');
                }
                pending_kerning_space = false;
            }
            continue;
        }

        if in_text && matches!(b, b'[' | b']') {
            in_array = b == b'[';
            pending_kerning_space = false;
            i += 1;
            continue;
        }

        // Stray closing delimiters, and strings outside a text object.
        if is_pdf_delimiter(b) && b != b'/' {
            i += 1;
            continue;
        }

        // Parse operator / keyword / name / numeric token.
        let tok_start = i;
        i += 1;
        while i < bytes.len() && !is_pdf_whitespace(bytes[i]) && !is_pdf_delimiter(bytes[i]) {
            i += 1;
        }
        let token = &bytes[tok_start..i];

        if in_text && in_array {
            if let Some(kerning) = parse_pdf_number(token) {
                pending_advance -=
                    kerning * 0.001 * state.current.font_size * state.current.horizontal_scale;
                if kerning <= TJ_WORD_SPACE_KERNING_THRESHOLD && !pending.is_empty() {
                    pending_kerning_space = true;
                }
            }
            continue;
        }
        if b == b'/' {
            name = Some(&token[1..]);
            continue;
        }
        if b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.') {
            // No operator that matters here takes more than six numbers.
            if numbers.len() == 6 {
                numbers.remove(0);
            }
            numbers.push(token);
            continue;
        }

        match token {
            b"BT" => {
                in_text = true;
                in_array = false;
                pending_kerning_space = false;
                pending.clear();
                pending_advance = 0.0;
                advance_known = true;
                line_matrix = Matrix::IDENTITY;
                text_matrix = line_matrix;
                out.moved();
            }
            b"ET" => {
                in_text = false;
                in_array = false;
                pending_kerning_space = false;
                pending.clear();
                out.moved();
            }
            b"Tj" | b"TJ" | b"'" | b"\"" if in_text => {
                if matches!(token, b"'" | b"\"") {
                    line_matrix =
                        Matrix::translation(0.0, -state.current.leading).then(line_matrix);
                    text_matrix = line_matrix;
                    out.pending_break = TextBreak::NewLine;
                }
                let start = text_matrix.then(state.current.transform);
                text_matrix = Matrix::translation(pending_advance, 0.0).then(text_matrix);
                let end = text_matrix.then(state.current.transform);
                let size = state.current.font_size;
                out.show(
                    &pending,
                    Placement {
                        start: (start.0[4], start.0[5]),
                        end: (end.0[4], end.0[5]),
                        end_known: advance_known,
                        em: (start.0[0] * size, start.0[1] * size),
                    },
                );
                pending.clear();
                pending_advance = 0.0;
                advance_known = true;
            }
            b"Tf" => {
                if let Some(name) = name {
                    state.current.font = Some(fonts.select(name));
                }
                if let Some([size]) = parse_operands(&numbers) {
                    state.current.font_size = size;
                }
            }
            b"Tc" | b"Tw" | b"Tz" | b"TL" => {
                if let Some([value]) = parse_operands(&numbers) {
                    match token {
                        b"Tc" => state.current.char_spacing = value,
                        b"Tw" => state.current.word_spacing = value,
                        b"Tz" => state.current.horizontal_scale = value * 0.01,
                        _ => state.current.leading = value,
                    }
                }
            }
            b"Td" | b"TD" if in_text => {
                if let Some([x, y]) = parse_operands(&numbers) {
                    if token == b"TD" {
                        state.current.leading = -y;
                    }
                    line_matrix = Matrix::translation(x, y).then(line_matrix);
                    text_matrix = line_matrix;
                }
                out.moved();
            }
            b"Tm" if in_text => {
                if let Some(matrix) = parse_operands(&numbers) {
                    line_matrix = Matrix(matrix);
                    text_matrix = line_matrix;
                }
                out.moved();
            }
            b"T*" if in_text => {
                line_matrix = Matrix::translation(0.0, -state.current.leading).then(line_matrix);
                text_matrix = line_matrix;
                out.pending_break = TextBreak::NewLine;
            }
            b"q" => state.save(),
            b"Q" => state.restore(),
            b"cm" => {
                if let Some(matrix) = parse_operands(&numbers) {
                    state.current.transform = Matrix(matrix).then(state.current.transform);
                }
            }
            b"ID" if !in_text && may_have_inline_image => {
                // Inline image data is binary and could look like operators.
                match find_inline_image_end(&bytes[i..]) {
                    Some(len) => i += len,
                    None => may_have_inline_image = false,
                }
            }
            _ => {}
        }
        numbers.clear();
        name = None;
    }
}

/// Offset just past the `EI` that ends inline image data.
fn find_inline_image_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|w| is_pdf_whitespace(w[0]) && &w[1..3] == b"EI" && is_pdf_whitespace(w[3]))
        .map(|pos| pos + 3)
}

fn parse_pdf_number(token: &[u8]) -> Option<f64> {
    std::str::from_utf8(token).ok()?.parse().ok()
}

/// Parses the last `N` numeric operands.
fn parse_operands<const N: usize>(tokens: &[&[u8]]) -> Option<[f64; N]> {
    let tokens = tokens.last_chunk::<N>()?;
    let mut values = [0.0; N];
    for (value, token) in values.iter_mut().zip(tokens) {
        *value = parse_pdf_number(token)?;
    }
    Some(values)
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

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use flate2::{Compression, write::ZlibEncoder};

    use super::*;

    fn zlib_compress(input: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(input).expect("zlib write");
        encoder.finish().expect("zlib finish")
    }

    fn append_flate_stream_obj(pdf: &mut Vec<u8>, obj_num: usize, stream_bytes: &[u8]) {
        pdf.extend_from_slice(
            format!(
                "{obj_num} 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n",
                stream_bytes.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(stream_bytes);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }

    #[test]
    fn adversarial_long_line_repeated_stream_substrings_is_linear() {
        // Previously O(N^2) in find_next_stream_keyword (~120s at 512 KiB in debug).
        let target_line_bytes = 512 * 1024;
        let pattern = b" stream";
        let mut pdf = Vec::with_capacity(target_line_bytes + 256);
        pdf.extend_from_slice(b"%PDF-1.7\n");
        while pdf.len() < target_line_bytes {
            pdf.extend_from_slice(pattern);
        }
        pdf.extend_from_slice(
            b"\n1 0 obj\n<< /Length 26 >>\nstream\nBT (Linear Scan OK) Tj ET\nendstream\nendobj\n%%EOF\n",
        );

        let t0 = Instant::now();
        let text = extract_pdf_text(&pdf).expect("valid trailing stream should extract");
        let elapsed = t0.elapsed();

        assert_eq!(text, "Linear Scan OK");
        assert!(
            elapsed < Duration::from_secs(2),
            "512 KiB repeated ' stream' line took {elapsed:?} (expected linear time)"
        );
    }

    #[test]
    fn adversarial_unmatched_dict_close_repeated_streams_is_linear() {
        // Previously O(N * 64 KiB) in extract_preceding_dict (~41s at 256 KiB in debug).
        let target_bytes = 256 * 1024;
        let pattern = b">>\nstream\nendstream\n";
        let mut pdf = Vec::with_capacity(target_bytes + 256);
        pdf.extend_from_slice(b"%PDF-1.7\n");
        while pdf.len() < target_bytes {
            pdf.extend_from_slice(pattern);
        }
        pdf.extend_from_slice(
            b"1 0 obj\n<< /Length 28 >>\nstream\nBT (Bounded Lookback) Tj ET\nendstream\nendobj\n%%EOF\n",
        );

        let t0 = Instant::now();
        let text = extract_pdf_text(&pdf).expect("valid trailing stream should extract");
        let elapsed = t0.elapsed();

        assert_eq!(text, "Bounded Lookback");
        assert!(
            elapsed < Duration::from_secs(2),
            "256 KiB unmatched '>>' streams took {elapsed:?} (expected linear time)"
        );
    }

    #[test]
    fn adversarial_corrupt_and_truncated_flate_streams_consume_doc_budget() {
        // Build a 3 MiB repetitive payload that compresses to a few KiB.
        let payload = vec![b'A'; 3 * 1024 * 1024];
        let valid_zlib = zlib_compress(&payload);

        // 1. Bad Adler32 trailer: inflates full 3 MiB before failing with InvalidData.
        let mut bad_checksum_zlib = valid_zlib.clone();
        if let Some(last) = bad_checksum_zlib.last_mut() {
            *last ^= 0xFF;
        }

        // 2. Truncated zlib stream: inflates nearly 3 MiB before hitting unexpected EOF.
        let truncated_zlib = valid_zlib[..valid_zlib.len().saturating_sub(16)].to_vec();

        // Direct budget accounting check on both corrupt variants.
        let mut budget = MAX_PDF_DECOMPRESSED_DOC_BYTES;
        let err = decompress_flate_bounded(
            &bad_checksum_zlib,
            MAX_PDF_DECOMPRESSED_STREAM_BYTES,
            &mut budget,
        )
        .expect_err("bad checksum stream must fail");
        assert_eq!(err, InflateError::InvalidData);
        assert!(
            budget < MAX_PDF_DECOMPRESSED_DOC_BYTES - 2 * 1024 * 1024,
            "corrupt checksum stream must deduct inflated bytes from budget (remaining={budget})"
        );

        let mut trunc_budget = MAX_PDF_DECOMPRESSED_DOC_BYTES;
        let err = decompress_flate_bounded(
            &truncated_zlib,
            MAX_PDF_DECOMPRESSED_STREAM_BYTES,
            &mut trunc_budget,
        )
        .expect_err("truncated stream must fail");
        assert_eq!(err, InflateError::InvalidData);
        assert!(
            trunc_budget < MAX_PDF_DECOMPRESSED_DOC_BYTES - 2 * 1024 * 1024,
            "truncated stream must deduct inflated bytes from budget (remaining={trunc_budget})"
        );

        // End-to-end multi-stream document check: 6x 3 MiB corrupt streams (> 8 MiB doc cap)
        // followed by a valid FlateDecode stream. The trailing valid stream must be skipped
        // because the corrupt streams exhausted the 8 MiB document budget.
        let trailing_valid = zlib_compress(b"BT (Trailing Should Be Skipped) Tj ET\n");
        for (label, corrupt_stream) in [
            ("bad_checksum", &bad_checksum_zlib),
            ("truncated", &truncated_zlib),
        ] {
            let mut pdf = Vec::from(&b"%PDF-1.7\n"[..]);
            for obj_num in 1..=6 {
                append_flate_stream_obj(&mut pdf, obj_num, corrupt_stream);
            }
            append_flate_stream_obj(&mut pdf, 7, &trailing_valid);
            pdf.extend_from_slice(b"%%EOF\n");

            let t0 = Instant::now();
            let extracted = extract_pdf_text(&pdf);
            let elapsed = t0.elapsed();

            assert!(
                extracted.is_none(),
                "{label}: corrupt streams must exhaust doc decompression budget and skip trailing stream (got {extracted:?})"
            );
            assert!(
                elapsed < Duration::from_secs(5),
                "{label}: multi-stream corrupt PDF took {elapsed:?}"
            );
        }
    }
}
