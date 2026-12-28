//! Scope-aware, line-accurate document and code chunking.
//!
//! Splits source files and prose documents into bounded chunks while preserving
//! exact 1-indexed `start_line..=end_line` citations. For core programming languages
//! (Rust, TypeScript/JavaScript, Python, Go), tracks comment/string/scope structure so
//! chunks break cleanly at top-level and member declarations and keep leading
//! doc-comments, attributes, and decorators attached to their declaration.

use std::path::Path;

use super::{
    CHUNK_OVERLAP_LINES, LineChunk, MAX_CHUNK_CHARS, MAX_CHUNK_LINES, MIN_CHUNK_LINES,
    TARGET_CHUNK_LINES,
};

/// Earliest line offset at which the chunker may break cleanly before a declaration
/// anchor when no declaration boundary exists in `[MIN_CHUNK_LINES..=MAX_CHUNK_LINES]`.
const MIN_SCOPE_CHUNK_LINES: usize = 18;

/// Programming or markup language recognized by the scope-aware chunker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkLanguage {
    Rust,
    TypeScriptJavaScript,
    Python,
    Go,
    Markdown,
    Generic,
}

impl ChunkLanguage {
    /// Detects the chunking language from a relative or absolute file path's extension.
    #[must_use]
    pub fn from_path(path: &str) -> Self {
        let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else {
            return Self::Generic;
        };
        match ext.to_ascii_lowercase().as_str() {
            "rs" => Self::Rust,
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Self::TypeScriptJavaScript,
            "py" => Self::Python,
            "go" => Self::Go,
            "md" | "markdown" | "rst" => Self::Markdown,
            _ => Self::Generic,
        }
    }
}

/// Splits a text document into line-aware chunks while preserving exact 1-indexed
/// `start_line` and `end_line` coordinates.
#[must_use]
pub fn chunk_document(content: &str) -> Vec<LineChunk> {
    chunk_document_with_language(content, ChunkLanguage::Generic)
}

/// Splits a document using language-aware scope and declaration rules inferred from
/// `relative_path`, preserving exact 1-indexed `start_line` and `end_line` coordinates.
#[must_use]
pub fn chunk_document_for_path(relative_path: &str, content: &str) -> Vec<LineChunk> {
    chunk_document_with_language(content, ChunkLanguage::from_path(relative_path))
}

/// Splits `content` using explicit [`ChunkLanguage`] rules.
#[must_use]
pub(super) fn chunk_document_with_language(content: &str, lang: ChunkLanguage) -> Vec<LineChunk> {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }

    let analysis = analyze_lines(&lines, lang);
    let mut chunks = Vec::new();
    let mut start = 0usize;

    while start < lines.len() {
        let end = choose_chunk_end(&lines, &analysis, start);
        let raw = lines[start..end].join("\n");
        if !raw.trim().is_empty() {
            if raw.chars().count() > MAX_CHUNK_CHARS {
                for segment in split_long_chunk(&raw, MAX_CHUNK_CHARS) {
                    chunks.push(LineChunk {
                        start_line: start + 1,
                        end_line: end,
                        content: segment,
                    });
                }
            } else {
                chunks.push(LineChunk {
                    start_line: start + 1,
                    end_line: end,
                    content: raw,
                });
            }
        }

        if end >= lines.len() {
            break;
        }
        start = choose_next_start(&analysis, start, end);
    }

    chunks
}

/// Splits an oversized single-line or multi-line string into consecutive
/// UTF-8-safe segments of at most `max_chars` Unicode scalar values without
/// silently dropping trailing text.
pub(super) fn split_long_chunk(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 {
        return Vec::new();
    }
    let mut segments = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let hard_split = rest
            .char_indices()
            .nth(max_chars)
            .map_or(rest.len(), |(idx, _)| idx);
        let split_byte = if hard_split < rest.len() {
            // Prefer splitting right after a nearby whitespace boundary so prose
            // words are not sliced in half, while falling back to the exact
            // character boundary on minified/unspaced text.
            let candidate_slice = &rest[..hard_split];
            let min_lookback_byte = hard_split.saturating_sub(256);
            candidate_slice
                .char_indices()
                .rev()
                .take_while(|&(idx, _)| idx >= min_lookback_byte)
                .find(|&(_, ch)| ch.is_whitespace())
                .map(|(idx, ch)| idx + ch.len_utf8())
                .filter(|&end_idx| end_idx > 0 && end_idx <= hard_split)
                .unwrap_or(hard_split)
        } else {
            hard_split
        };

        let segment = &rest[..split_byte];
        if !segment.trim().is_empty() {
            segments.push(segment.to_owned());
        }
        rest = &rest[split_byte..];
    }
    segments
}

// ---------------------------------------------------------------------------
// Single-pass lexical & scope analysis
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclKind {
    TopLevel,
    Member,
    Heading,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriviaKind {
    None,
    /// Single- or multi-line comment attachable to a following declaration.
    Comment,
    /// Multi-line comment interior/continuation line (may be blank inside `/* ... */`).
    BlockCommentBody,
    /// Attribute (`#[...]`) or decorator (`@foo(...)`) line or continuation.
    AttributeOrDecorator,
}

#[derive(Debug, Clone, Copy)]
struct LineMeta {
    /// Whether this line begins inside a multi-line comment or multi-line string literal.
    in_multiline: bool,
    /// Brace depth (for brace languages) or space indentation (for Python) at start of line.
    scope_level: usize,
    /// Declaration started on this line, if any.
    decl_kind: Option<DeclKind>,
    /// Attachable trivia classification of this line.
    trivia: TriviaKind,
    /// True if this line closes a top-level brace scope (returns depth to 0).
    closes_top_level: bool,
    /// True if this line closes a member brace scope (returns depth to 1).
    closes_member: bool,
}

struct LineAnalysis {
    metas: Vec<LineMeta>,
    /// Priority (>= 4) when `split_idx` begins a declaration (at its attached trivia anchor)
    /// or a Markdown heading.
    decl_anchor_rank: Vec<i32>,
    /// For lines inside an attached `(anchor + 1)..=decl_line` header/signature span,
    /// points back to `anchor` so splits and overlaps never strand doc-comments or decorators.
    attached_owner: Vec<Option<usize>>,
    /// Index of the last line that contains non-whitespace characters, or `None` if all blank.
    last_non_blank: Option<usize>,
}

fn analyze_lines(lines: &[&str], lang: ChunkLanguage) -> LineAnalysis {
    let metas = match lang {
        ChunkLanguage::Rust => scan_rust_lines(lines),
        ChunkLanguage::TypeScriptJavaScript => scan_ts_js_lines(lines),
        ChunkLanguage::Python => scan_python_lines(lines),
        ChunkLanguage::Go => scan_go_lines(lines),
        ChunkLanguage::Markdown => scan_markdown_lines(lines),
        ChunkLanguage::Generic => scan_generic_lines(lines),
    };

    let n = lines.len();
    let mut decl_anchor_rank = vec![0_i32; n];
    let mut attached_owner: Vec<Option<usize>> = vec![None; n];

    for d in 0..n {
        let Some(kind) = metas[d].decl_kind else {
            continue;
        };

        let anchor = match kind {
            DeclKind::Heading => d,
            DeclKind::TopLevel | DeclKind::Member => find_attached_anchor(lines, &metas, lang, d),
        };

        let prev_is_blank = anchor
            .checked_sub(1)
            .and_then(|i| lines.get(i))
            .is_some_and(|l| l.trim().is_empty());
        let prev_closes_outer = anchor
            .checked_sub(1)
            .and_then(|i| metas.get(i))
            .is_some_and(|m| m.closes_top_level || (kind == DeclKind::Member && m.closes_member));

        let base_rank = match kind {
            DeclKind::TopLevel => {
                if prev_is_blank || prev_closes_outer {
                    7
                } else {
                    6
                }
            }
            DeclKind::Heading => {
                if prev_is_blank {
                    6
                } else {
                    5
                }
            }
            DeclKind::Member => {
                if prev_is_blank || prev_closes_outer {
                    5
                } else {
                    4
                }
            }
        };

        if base_rank > decl_anchor_rank[anchor] {
            decl_anchor_rank[anchor] = base_rank;
        }
        for slot in attached_owner.iter_mut().take(d + 1).skip(anchor + 1) {
            *slot = Some(anchor);
        }
    }

    let last_non_blank = lines.iter().rposition(|l| !l.trim().is_empty());

    LineAnalysis {
        metas,
        decl_anchor_rank,
        attached_owner,
        last_non_blank,
    }
}

/// Walks backwards from declaration line `decl_idx` over contiguous attachable doc-comments,
/// comments, attributes, and decorators at the same scope level.
fn find_attached_anchor(
    lines: &[&str],
    metas: &[LineMeta],
    lang: ChunkLanguage,
    decl_idx: usize,
) -> usize {
    let decl_scope = metas[decl_idx].scope_level;
    let mut anchor = decl_idx;
    let mut idx = decl_idx;

    while idx > 0 {
        idx -= 1;
        let meta = metas[idx];
        // Never absorb an earlier declaration or a line that closed an earlier block.
        if meta.decl_kind.is_some() || meta.closes_top_level || meta.closes_member {
            break;
        }
        match meta.trivia {
            TriviaKind::BlockCommentBody => {
                // Interior of a multi-line `/* ... */` or `/** ... */` block comment.
                anchor = idx;
            }
            TriviaKind::Comment | TriviaKind::AttributeOrDecorator => {
                // For Python, attachable comments/decorators must match the declaration's
                // indentation (or be continuation lines of a multi-line decorator).
                if lang == ChunkLanguage::Python
                    && meta.trivia == TriviaKind::Comment
                    && meta.scope_level != decl_scope
                {
                    break;
                }
                if lang != ChunkLanguage::Python
                    && meta.scope_level != decl_scope
                    && !meta.in_multiline
                {
                    break;
                }
                anchor = idx;
            }
            TriviaKind::None => {
                // Blank lines or code statements stop attachment.
                let _ = lines[idx];
                break;
            }
        }
    }

    anchor
}

// ---------------------------------------------------------------------------
// Chunk boundary & overlap selection
// ---------------------------------------------------------------------------

fn choose_chunk_end(lines: &[&str], analysis: &LineAnalysis, start: usize) -> usize {
    let remaining = lines.len().saturating_sub(start);
    let mut char_total = 0usize;
    let mut hard_end = start;
    while hard_end < lines.len() && hard_end < start + MAX_CHUNK_LINES {
        let line_chars = lines[hard_end].chars().count() + 1;
        if hard_end > start && char_total + line_chars > MAX_CHUNK_CHARS {
            break;
        }
        char_total += line_chars;
        hard_end += 1;
    }

    if remaining <= MAX_CHUNK_LINES && hard_end == lines.len() {
        return lines.len();
    }

    let min_end = (start + MIN_CHUNK_LINES).min(hard_end);
    let target_end = (start + TARGET_CHUNK_LINES).min(hard_end);

    if min_end >= hard_end {
        return hard_end;
    }

    let mut best_end = target_end;
    let mut best_rank = i32::MIN;
    let mut best_dist = usize::MAX;

    for candidate in min_end..=hard_end {
        if leaves_only_trailing_blanks(analysis, candidate, lines.len()) {
            continue;
        }
        let priority = boundary_priority(lines, analysis, candidate);
        let dist = candidate.abs_diff(target_end);
        if priority > best_rank || (priority == best_rank && dist < best_dist) {
            best_rank = priority;
            best_dist = dist;
            best_end = candidate;
        }
    }

    // If the primary window landed inside a long function/class body without any
    // declaration anchor (`best_rank < 4`), look slightly earlier for a clean
    // declaration anchor so the next declaration stays whole with its doc-comments.
    if best_rank < 4 {
        let early_min = (start + MIN_SCOPE_CHUNK_LINES).min(min_end);
        let mut early_best: Option<(usize, i32)> = None;
        for candidate in (early_min..min_end).rev() {
            if leaves_only_trailing_blanks(analysis, candidate, lines.len()) {
                continue;
            }
            let anchor_rank = analysis.decl_anchor_rank[candidate];
            if anchor_rank >= 4 {
                match early_best {
                    None => early_best = Some((candidate, anchor_rank)),
                    Some((_, prev_rank)) if anchor_rank > prev_rank => {
                        early_best = Some((candidate, anchor_rank));
                    }
                    _ => {}
                }
            }
        }
        if let Some((early_end, _)) = early_best {
            return early_end.max(start + 1);
        }
    }

    // Avoid splitting inside an attached doc-comment/decorator block when a clean
    // anchor exists earlier in this chunk.
    if best_rank < 0
        && let Some(anchor) = analysis.attached_owner.get(best_end).copied().flatten()
        && anchor > start
    {
        return anchor;
    }

    if best_rank == i32::MIN {
        return hard_end.max(start + 1);
    }

    best_end.max(start + 1)
}

fn leaves_only_trailing_blanks(analysis: &LineAnalysis, candidate: usize, total: usize) -> bool {
    if candidate >= total {
        return false;
    }
    match analysis.last_non_blank {
        Some(last_idx) => candidate > last_idx,
        None => false,
    }
}

fn choose_next_start(analysis: &LineAnalysis, start: usize, end: usize) -> usize {
    // At a clean declaration or heading boundary, start the next chunk directly on the
    // declaration's anchor line so unrelated trailing lines from the previous item do not
    // pollute the new chunk or skew its starting citation line.
    if analysis
        .decl_anchor_rank
        .get(end)
        .is_some_and(|&rank| rank >= 4)
    {
        return end.max(start + 1);
    }

    let chunk_lines = end.saturating_sub(start);
    let overlap = (chunk_lines / 2).min(CHUNK_OVERLAP_LINES);
    let mut next_start = end.saturating_sub(overlap);

    // If overlap landed inside an attached doc-comment/decorator header, pull back to its
    // anchor line (while preserving strict forward progress).
    if let Some(anchor) = analysis.attached_owner.get(next_start).copied().flatten()
        && anchor > start
    {
        next_start = anchor;
    }

    next_start.max(start + 1)
}

fn boundary_priority(lines: &[&str], analysis: &LineAnalysis, split_idx: usize) -> i32 {
    if split_idx >= lines.len() {
        return 10;
    }
    if analysis.attached_owner[split_idx].is_some() {
        return -2;
    }
    if analysis.metas[split_idx].in_multiline {
        return -1;
    }
    if analysis.decl_anchor_rank[split_idx] > 0 {
        return analysis.decl_anchor_rank[split_idx];
    }

    let prev_meta = split_idx.checked_sub(1).and_then(|i| analysis.metas.get(i));
    let prev_trimmed = split_idx
        .checked_sub(1)
        .and_then(|i| lines.get(i))
        .map_or("", |l| l.trim());

    if prev_meta.is_some_and(|m| m.closes_top_level) {
        return 3;
    }
    if prev_trimmed.is_empty() {
        return if analysis.metas[split_idx].scope_level <= 1 {
            2
        } else {
            1
        };
    }
    if prev_meta.is_some_and(|m| m.closes_member)
        || lines
            .get(split_idx.saturating_sub(1))
            .is_some_and(|l| l.starts_with('}'))
    {
        return 1;
    }
    0
}

// ---------------------------------------------------------------------------
// Language scanners (strictly linear O(N) over characters)
// ---------------------------------------------------------------------------

fn scan_rust_lines(lines: &[&str]) -> Vec<LineMeta> {
    let mut out = Vec::with_capacity(lines.len());
    let mut brace_depth = 0usize;
    let mut block_comment_depth = 0usize;
    let mut block_comment_is_inner = false;
    let mut in_string = false;
    let mut raw_string_hashes: Option<usize> = None;
    let mut attr_bracket_depth = 0usize;

    for &line in lines {
        let trimmed = line.trim();
        let depth_before = brace_depth;
        let in_multiline_before =
            block_comment_depth > 0 || in_string || raw_string_hashes.is_some();
        let in_attr_before = attr_bracket_depth > 0;

        let mut trivia = TriviaKind::None;
        let mut decl_kind = None;

        if block_comment_depth > 0 {
            if !block_comment_is_inner {
                trivia = TriviaKind::BlockCommentBody;
            }
        } else if !in_multiline_before {
            if in_attr_before || trimmed.starts_with("#[") {
                trivia = TriviaKind::AttributeOrDecorator;
            } else if trimmed.starts_with("///")
                || (trimmed.starts_with("//") && !trimmed.starts_with("//!"))
                || (trimmed.starts_with("/*") && !trimmed.starts_with("/*!"))
            {
                trivia = TriviaKind::Comment;
            } else if !trimmed.is_empty() && depth_before <= 1 && is_rust_decl_start(trimmed) {
                decl_kind = Some(if depth_before == 0 {
                    DeclKind::TopLevel
                } else {
                    DeclKind::Member
                });
            }
        }

        // Scan bytes of this line to update comment, string, attribute bracket, and brace state.
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut tracking_attr =
            in_attr_before || (!in_multiline_before && trimmed.starts_with("#["));
        while i < bytes.len() {
            if let Some(hashes) = raw_string_hashes {
                if bytes[i] == b'"' && count_byte_run(bytes, i + 1, b'#') >= hashes {
                    i += 1 + hashes;
                    raw_string_hashes = None;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_string {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'"' {
                    in_string = false;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }
            if block_comment_depth > 0 {
                if bytes.get(i..i + 2) == Some(b"/*") {
                    block_comment_depth += 1;
                    i += 2;
                } else if bytes.get(i..i + 2) == Some(b"*/") {
                    block_comment_depth -= 1;
                    if block_comment_depth == 0 {
                        block_comment_is_inner = false;
                    }
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            if bytes.get(i..i + 2) == Some(b"//") {
                break;
            }
            if bytes.get(i..i + 2) == Some(b"/*") {
                block_comment_is_inner =
                    bytes.get(i + 2) == Some(&b'!') && block_comment_depth == 0;
                block_comment_depth = 1;
                i += 2;
                continue;
            }
            // Raw string literal: r"...", r#"..."#, br"...", cr"..."
            if let Some((next_i, hashes)) = try_rust_raw_string_open(bytes, i) {
                raw_string_hashes = Some(hashes);
                i = next_i;
                continue;
            }
            if bytes[i] == b'"' {
                in_string = true;
                i += 1;
                continue;
            }
            // Skip char literals `'x'`, `'\n'`, `'\''` without misreading lifetimes `'a`.
            if bytes[i] == b'\'' {
                if let Some(next_i) = try_skip_rust_char_literal(bytes, i) {
                    i = next_i;
                    continue;
                }
                i += 1;
                continue;
            }

            match bytes[i] {
                b'{' if attr_bracket_depth == 0 => brace_depth += 1,
                b'}' if attr_bracket_depth == 0 => brace_depth = brace_depth.saturating_sub(1),
                b'[' if tracking_attr => attr_bracket_depth += 1,
                b']' if tracking_attr => {
                    attr_bracket_depth = attr_bracket_depth.saturating_sub(1);
                    if attr_bracket_depth == 0 {
                        tracking_attr = false;
                    }
                }
                _ => {}
            }
            i += 1;
        }

        // A single-line `/* ... */` comment followed by code on the same line isn't pure trivia.
        if trivia == TriviaKind::Comment
            && trimmed.starts_with("/*")
            && block_comment_depth == 0
            && !trimmed.ends_with("*/")
        {
            trivia = TriviaKind::None;
        }

        out.push(LineMeta {
            in_multiline: in_multiline_before,
            scope_level: depth_before,
            decl_kind,
            trivia,
            closes_top_level: depth_before > 0 && brace_depth == 0,
            closes_member: depth_before > 1 && brace_depth == 1,
        });
    }

    out
}

fn try_rust_raw_string_open(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    // Ensure `r` is not part of an identifier (e.g., `foo_r#type`).
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        return None;
    }
    let r_pos = match bytes.get(i) {
        Some(b'r') => i,
        Some(b'b' | b'c') if bytes.get(i + 1) == Some(&b'r') => i + 1,
        _ => return None,
    };
    let hashes = count_byte_run(bytes, r_pos + 1, b'#');
    let quote_pos = r_pos + 1 + hashes;
    if bytes.get(quote_pos) == Some(&b'"') {
        Some((quote_pos + 1, hashes))
    } else {
        None
    }
}

fn try_skip_rust_char_literal(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i + 1) == Some(&b'\\') {
        // Escaped char literal such as `'\''`, `'\\'`, `'\n'`, `'\u{1234}'`.
        let mut j = i + 2;
        if j < bytes.len() {
            j += 1;
        }
        while j < bytes.len() && j <= i + 14 {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            j += 1;
        }
        return None;
    }
    // Single ASCII or UTF-8 scalar char literal `'a'`, `'é'`.
    let rest = std::str::from_utf8(bytes.get(i + 1..)?).ok()?;
    let ch = rest.chars().next()?;
    let close = i + 1 + ch.len_utf8();
    (bytes.get(close) == Some(&b'\'')).then_some(close + 1)
}

fn count_byte_run(bytes: &[u8], start: usize, target: u8) -> usize {
    bytes[start..].iter().take_while(|&&b| b == target).count()
}

fn is_rust_decl_start(trimmed: &str) -> bool {
    let mut s = strip_rust_visibility(trimmed);

    // Strip leading item qualifiers (`default`, `async`, `unsafe`, `const` before `fn`/`unsafe`, `extern`).
    loop {
        if let Some(rest) = strip_kw(s, "default") {
            s = rest;
        } else if let Some(rest) = strip_kw(s, "async") {
            s = rest;
        } else if let Some(rest) = strip_kw(s, "unsafe") {
            s = rest;
        } else if let Some(rest) = strip_kw(s, "const")
            && (rest.starts_with("fn ")
                || rest.starts_with("unsafe ")
                || rest.starts_with("extern "))
        {
            s = rest;
        } else if let Some(rest) = strip_rust_extern(s) {
            s = rest;
        } else {
            break;
        }
    }

    s.starts_with("fn ")
        || s.starts_with("struct ")
        || s.starts_with("enum ")
        || s.starts_with("union ")
        || s.starts_with("trait ")
        || s.starts_with("impl ")
        || s.starts_with("impl<")
        || s.starts_with("type ")
        || s.starts_with("mod ")
        || s.starts_with("macro_rules!")
        || s.starts_with("const ")
        || s.starts_with("static ")
}

fn strip_rust_visibility(s: &str) -> &str {
    let Some(rest) = s.strip_prefix("pub") else {
        return s;
    };
    if let Some(after_ws) = rest.strip_prefix(|c: char| c.is_ascii_whitespace()) {
        return after_ws.trim_start();
    }
    if let Some(after_paren) = rest.strip_prefix('(')
        && let Some((_, after_close)) = after_paren.split_once(')')
    {
        return after_close.trim_start();
    }
    s
}

fn strip_rust_extern(s: &str) -> Option<&str> {
    let rest = s.strip_prefix("extern")?;
    let rest = rest
        .strip_prefix(|c: char| c.is_ascii_whitespace())?
        .trim_start();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let (_, after_abi) = after_quote.split_once('"')?;
        return Some(after_abi.trim_start());
    }
    Some(rest)
}

fn strip_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    let rest = rest.strip_prefix(|c: char| c.is_ascii_whitespace())?;
    Some(rest.trim_start())
}

fn scan_ts_js_lines(lines: &[&str]) -> Vec<LineMeta> {
    let mut out = Vec::with_capacity(lines.len());
    let mut brace_depth = 0usize;
    let mut in_block_comment = false;
    let mut in_template = false;
    let mut decorator_paren_depth = 0usize;

    for &line in lines {
        let trimmed = line.trim();
        let depth_before = brace_depth;
        let in_multiline_before = in_block_comment || in_template;
        let in_decorator_before = decorator_paren_depth > 0;

        let mut trivia = TriviaKind::None;
        let mut decl_kind = None;

        if in_block_comment {
            trivia = TriviaKind::BlockCommentBody;
        } else if !in_multiline_before {
            if in_decorator_before || is_decorator_start(trimmed) {
                trivia = TriviaKind::AttributeOrDecorator;
            } else if trimmed.starts_with("//") || trimmed.starts_with("/*") {
                trivia = TriviaKind::Comment;
            } else if !trimmed.is_empty() {
                if depth_before == 0 && is_ts_js_top_level_decl(trimmed) {
                    decl_kind = Some(DeclKind::TopLevel);
                } else if depth_before == 1 && is_ts_js_member_decl(trimmed) {
                    decl_kind = Some(DeclKind::Member);
                }
            }
        }

        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut in_single = false;
        let mut in_double = false;
        let mut tracking_decorator =
            in_decorator_before || (!in_multiline_before && is_decorator_start(trimmed));

        while i < bytes.len() {
            if in_block_comment {
                if bytes.get(i..i + 2) == Some(b"*/") {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_template {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'`' {
                    in_template = false;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_single {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'\'' {
                    in_single = false;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_double {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'"' {
                    in_double = false;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }

            if bytes.get(i..i + 2) == Some(b"//") {
                break;
            }
            if bytes.get(i..i + 2) == Some(b"/*") {
                in_block_comment = true;
                i += 2;
                continue;
            }
            match bytes[i] {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'`' => in_template = true,
                b'{' if decorator_paren_depth == 0 => brace_depth += 1,
                b'}' if decorator_paren_depth == 0 => brace_depth = brace_depth.saturating_sub(1),
                b'(' if tracking_decorator => decorator_paren_depth += 1,
                b')' if tracking_decorator => {
                    decorator_paren_depth = decorator_paren_depth.saturating_sub(1);
                    if decorator_paren_depth == 0 {
                        tracking_decorator = false;
                    }
                }
                _ => {}
            }
            i += 1;
        }

        if trivia == TriviaKind::Comment
            && trimmed.starts_with("/*")
            && !in_block_comment
            && !trimmed.ends_with("*/")
        {
            trivia = TriviaKind::None;
        }

        out.push(LineMeta {
            in_multiline: in_multiline_before,
            scope_level: depth_before,
            decl_kind,
            trivia,
            closes_top_level: depth_before > 0 && brace_depth == 0,
            closes_member: depth_before > 1 && brace_depth == 1,
        });
    }

    out
}

fn is_decorator_start(trimmed: &str) -> bool {
    trimmed
        .strip_prefix('@')
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
}

fn is_ts_js_top_level_decl(trimmed: &str) -> bool {
    let mut s = trimmed;
    let mut exported = false;
    loop {
        if let Some(rest) = strip_kw(s, "export") {
            exported = true;
            s = rest;
        } else if let Some(rest) = strip_kw(s, "default")
            .or_else(|| strip_kw(s, "declare"))
            .or_else(|| strip_kw(s, "abstract"))
            .or_else(|| strip_kw(s, "async"))
        {
            s = rest;
        } else {
            break;
        }
    }

    if s.starts_with("function ")
        || s.starts_with("function*")
        || s.starts_with("function(")
        || s.starts_with("class ")
        || s.starts_with("interface ")
        || s.starts_with("type ")
        || s.starts_with("enum ")
        || s.starts_with("const enum ")
        || s.starts_with("namespace ")
        || s.starts_with("module ")
    {
        return true;
    }

    // `export const foo = ...` or `const foo = (...) =>` / `const foo = function(...)`
    if let Some(after_var) = strip_kw(s, "const")
        .or_else(|| strip_kw(s, "let"))
        .or_else(|| strip_kw(s, "var"))
    {
        if exported && after_var.contains('=') {
            return true;
        }
        if let Some((_, rhs)) = after_var.split_once('=') {
            let rhs = rhs.trim_start();
            return rhs.contains("=>")
                || rhs.starts_with("async ")
                || rhs.starts_with("function ")
                || rhs.starts_with("function(")
                || rhs.starts_with("class ");
        }
    }
    false
}

fn is_ts_js_member_decl(trimmed: &str) -> bool {
    let mut s = trimmed;
    let mut has_modifier = false;
    while let Some(rest) = strip_kw(s, "public")
        .or_else(|| strip_kw(s, "private"))
        .or_else(|| strip_kw(s, "protected"))
        .or_else(|| strip_kw(s, "static"))
        .or_else(|| strip_kw(s, "async"))
        .or_else(|| strip_kw(s, "abstract"))
        .or_else(|| strip_kw(s, "override"))
        .or_else(|| strip_kw(s, "get"))
        .or_else(|| strip_kw(s, "set"))
    {
        has_modifier = true;
        s = rest;
    }

    if s.starts_with("constructor(") || s.starts_with("constructor ") {
        return true;
    }

    let ident_len = s
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
        .count();
    if ident_len == 0 {
        return false;
    }
    let ident = &s[..ident_len];
    if matches!(
        ident,
        "if" | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "catch"
            | "finally"
            | "try"
            | "return"
            | "throw"
            | "new"
            | "await"
            | "yield"
            | "delete"
            | "typeof"
            | "void"
            | "with"
    ) {
        return false;
    }
    let after_ident = s[ident_len..].trim_start();
    let looks_like_method_sig = after_ident.starts_with('(') || after_ident.starts_with('<');
    looks_like_method_sig && (has_modifier || s.contains('{'))
}

fn scan_python_lines(lines: &[&str]) -> Vec<LineMeta> {
    let mut out = Vec::with_capacity(lines.len());
    let mut triple_quote: Option<u8> = None; // b'"' or b'\''
    let mut decorator_paren_depth = 0usize;

    for &line in lines {
        let trimmed = line.trim();
        let indent = leading_indent(line);
        let in_multiline_before = triple_quote.is_some();
        let in_decorator_before = decorator_paren_depth > 0;

        let mut trivia = TriviaKind::None;
        let mut decl_kind = None;

        if !in_multiline_before {
            if in_decorator_before || is_decorator_start(trimmed) {
                trivia = TriviaKind::AttributeOrDecorator;
            } else if trimmed.starts_with('#') {
                trivia = TriviaKind::Comment;
            } else if is_python_decl_start(trimmed) {
                decl_kind = Some(if indent == 0 {
                    DeclKind::TopLevel
                } else {
                    DeclKind::Member
                });
            }
        }

        // Track triple-quoted multi-line strings and multi-line decorator parentheses.
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut in_single_line_quote: Option<u8> = None;
        let mut tracking_decorator =
            in_decorator_before || (!in_multiline_before && is_decorator_start(trimmed));

        while i < bytes.len() {
            if let Some(q) = triple_quote {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes.get(i..i + 3) == Some(&[q, q, q]) {
                    triple_quote = None;
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some(q) = in_single_line_quote {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == q {
                    in_single_line_quote = None;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }

            if bytes[i] == b'#' {
                break;
            }
            if bytes.get(i..i + 3) == Some(b"\"\"\"") {
                triple_quote = Some(b'"');
                i += 3;
                continue;
            }
            if bytes.get(i..i + 3) == Some(b"'''") {
                triple_quote = Some(b'\'');
                i += 3;
                continue;
            }
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                in_single_line_quote = Some(bytes[i]);
                i += 1;
                continue;
            }
            if tracking_decorator {
                match bytes[i] {
                    b'(' | b'[' | b'{' => decorator_paren_depth += 1,
                    b')' | b']' | b'}' => {
                        decorator_paren_depth = decorator_paren_depth.saturating_sub(1);
                        if decorator_paren_depth == 0 {
                            tracking_decorator = false;
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }

        out.push(LineMeta {
            in_multiline: in_multiline_before,
            scope_level: indent,
            decl_kind,
            trivia,
            closes_top_level: false,
            closes_member: false,
        });
    }

    out
}

fn leading_indent(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn is_python_decl_start(trimmed: &str) -> bool {
    let rest = strip_kw(trimmed, "async").unwrap_or(trimmed);
    rest.starts_with("def ") || rest.starts_with("class ")
}

fn scan_go_lines(lines: &[&str]) -> Vec<LineMeta> {
    let mut out = Vec::with_capacity(lines.len());
    let mut brace_depth = 0usize;
    let mut in_block_comment = false;
    let mut in_raw_string = false;

    for &line in lines {
        let trimmed = line.trim();
        let depth_before = brace_depth;
        let in_multiline_before = in_block_comment || in_raw_string;

        let mut trivia = TriviaKind::None;
        let mut decl_kind = None;

        if in_block_comment {
            trivia = TriviaKind::BlockCommentBody;
        } else if !in_multiline_before {
            if trimmed.starts_with("//") || trimmed.starts_with("/*") {
                trivia = TriviaKind::Comment;
            } else if depth_before == 0 && is_go_decl_start(trimmed) {
                decl_kind = Some(DeclKind::TopLevel);
            }
        }

        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut in_double = false;
        let mut in_rune = false;

        while i < bytes.len() {
            if in_block_comment {
                if bytes.get(i..i + 2) == Some(b"*/") {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_raw_string {
                if bytes[i] == b'`' {
                    in_raw_string = false;
                }
                i += 1;
                continue;
            }
            if in_double {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'"' {
                    in_double = false;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_rune {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'\'' {
                    in_rune = false;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }

            if bytes.get(i..i + 2) == Some(b"//") {
                break;
            }
            if bytes.get(i..i + 2) == Some(b"/*") {
                in_block_comment = true;
                i += 2;
                continue;
            }
            match bytes[i] {
                b'`' => in_raw_string = true,
                b'"' => in_double = true,
                b'\'' => in_rune = true,
                b'{' => brace_depth += 1,
                b'}' => brace_depth = brace_depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }

        if trivia == TriviaKind::Comment
            && trimmed.starts_with("/*")
            && !in_block_comment
            && !trimmed.ends_with("*/")
        {
            trivia = TriviaKind::None;
        }

        out.push(LineMeta {
            in_multiline: in_multiline_before,
            scope_level: depth_before,
            decl_kind,
            trivia,
            closes_top_level: depth_before > 0 && brace_depth == 0,
            closes_member: false,
        });
    }

    out
}

fn is_go_decl_start(trimmed: &str) -> bool {
    trimmed.starts_with("func ")
        || trimmed.starts_with("type ")
        || trimmed.starts_with("const (")
        || trimmed.starts_with("var (")
}

fn scan_markdown_lines(lines: &[&str]) -> Vec<LineMeta> {
    let mut out = Vec::with_capacity(lines.len());
    let mut fence: Option<(u8, usize)> = None;

    for &line in lines {
        let trimmed = line.trim_start();
        let in_fence_before = fence.is_some();

        if let Some((mark, min_len)) = fence {
            let run = trimmed.bytes().take_while(|&b| b == mark).count();
            if run >= min_len && trimmed[run..].trim().is_empty() {
                fence = None;
            }
        } else if let Some(first) = trimmed.bytes().next().filter(|&b| b == b'`' || b == b'~') {
            let run = trimmed.bytes().take_while(|&b| b == first).count();
            if run >= 3 {
                fence = Some((first, run));
            }
        }

        let decl_kind = (!in_fence_before && fence.is_none() && is_markdown_heading(trimmed))
            .then_some(DeclKind::Heading);

        out.push(LineMeta {
            in_multiline: in_fence_before,
            scope_level: 0,
            decl_kind,
            trivia: TriviaKind::None,
            closes_top_level: false,
            closes_member: false,
        });
    }

    out
}

fn scan_generic_lines(lines: &[&str]) -> Vec<LineMeta> {
    let mut out = Vec::with_capacity(lines.len());
    let mut in_block_comment = false;

    for &line in lines {
        let trimmed = line.trim();
        let in_multiline_before = in_block_comment;
        let mut trivia = TriviaKind::None;
        let mut decl_kind = None;

        if in_block_comment {
            trivia = TriviaKind::BlockCommentBody;
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
        } else if trimmed.starts_with("#[") || is_decorator_start(trimmed) {
            trivia = TriviaKind::AttributeOrDecorator;
        } else if trimmed.starts_with("///") || trimmed.starts_with("/**") {
            trivia = TriviaKind::Comment;
            if trimmed.starts_with("/**") && !trimmed.contains("*/") {
                in_block_comment = true;
            }
        } else if is_markdown_heading(trimmed) {
            decl_kind = Some(DeclKind::Heading);
        } else if is_rust_decl_start(trimmed)
            || is_ts_js_top_level_decl(trimmed)
            || is_python_decl_start(trimmed)
            || is_go_decl_start(trimmed)
        {
            decl_kind = Some(if leading_indent(line) == 0 {
                DeclKind::TopLevel
            } else {
                DeclKind::Member
            });
        }

        out.push(LineMeta {
            in_multiline: in_multiline_before,
            scope_level: usize::from(leading_indent(line) > 0),
            decl_kind,
            trivia,
            closes_top_level: line.starts_with('}'),
            closes_member: false,
        });
    }

    out
}

fn is_markdown_heading(trimmed: &str) -> bool {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    matches!(trimmed.as_bytes().get(hashes), None | Some(b' ' | b'\t'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_exact_line_citations(content: &str, chunks: &[LineChunk]) {
        let lines: Vec<&str> = content.lines().collect();
        assert!(!chunks.is_empty(), "expected non-empty chunks");
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks.last().expect("last").end_line, lines.len());

        for chunk in chunks {
            assert!(chunk.start_line >= 1 && chunk.start_line <= chunk.end_line);
            assert!(chunk.end_line <= lines.len());
            assert!(
                chunk.end_line - chunk.start_line < MAX_CHUNK_LINES,
                "chunk lines exceeded MAX_CHUNK_LINES: {}..={}",
                chunk.start_line,
                chunk.end_line
            );
            let expected = lines[(chunk.start_line - 1)..chunk.end_line].join("\n");
            assert_eq!(
                chunk.content, expected,
                "citation range {}..={} must match source lines exactly",
                chunk.start_line, chunk.end_line
            );
        }

        for pair in chunks.windows(2) {
            assert!(pair[1].start_line <= pair[0].end_line + 1);
            assert!(pair[1].start_line > pair[0].start_line);
        }
    }

    #[test]
    fn rust_chunking_keeps_doc_comments_and_multiline_attributes_attached() {
        let mut src = String::from("//! Module header comment\n\n");
        for i in 0..4 {
            src.push_str(&format!("/// Doc line 1 for handler_{i}.\n"));
            src.push_str(&format!("/// Doc line 2 for handler_{i}.\n"));
            src.push_str("#[\n    allow(dead_code),\n    inline,\n]\n");
            src.push_str(&format!("pub(crate) async fn handler_{i}() -> usize {{\n"));
            for line in 0..32 {
                src.push_str(&format!("    let v_{line} = {line};\n"));
            }
            src.push_str("    0\n}\n\n");
        }

        let chunks = chunk_document_for_path("src/handlers.rs", &src);
        assert_exact_line_citations(&src, &chunks);

        // Every handler's doc comment and attribute must live in the SAME chunk as its `fn`.
        for i in 0..4 {
            let fn_sig = format!("pub(crate) async fn handler_{i}()");
            let doc_line = format!("/// Doc line 1 for handler_{i}.");
            let owner = chunks
                .iter()
                .find(|c| c.content.contains(&fn_sig))
                .unwrap_or_else(|| panic!("missing chunk for handler_{i}"));
            assert!(
                owner.content.contains(&doc_line),
                "doc comment for handler_{i} was stranded from its fn:\n{}",
                owner.content
            );
            assert!(
                owner.content.contains("allow(dead_code)"),
                "attribute for handler_{i} was stranded from its fn:\n{}",
                owner.content
            );
        }
    }

    #[test]
    fn typescript_chunking_keeps_jsdoc_and_decorators_attached() {
        let mut src = String::new();
        for i in 0..4 {
            src.push_str(&format!("/**\n * Service method {i} JSDoc.\n */\n"));
            src.push_str(&format!("@Injectable({{\n  scope: 'req_{i}',\n}})\n"));
            src.push_str(&format!(
                "export async function executeTask{i}(id: string): Promise<number> {{\n"
            ));
            for line in 0..32 {
                src.push_str(&format!("  const step{line} = id.length + {line};\n"));
            }
            src.push_str("  return id.length;\n}\n\n");
        }

        let chunks = chunk_document_for_path("src/tasks.ts", &src);
        assert_exact_line_citations(&src, &chunks);

        for i in 0..4 {
            let fn_sig = format!("export async function executeTask{i}");
            let jsdoc = format!("Service method {i} JSDoc.");
            let dec = format!("scope: 'req_{i}'");
            let owner = chunks
                .iter()
                .find(|c| c.content.contains(&fn_sig))
                .expect("chunk for task");
            assert!(
                owner.content.contains(&jsdoc),
                "JSDoc stranded for task {i}"
            );
            assert!(
                owner.content.contains(&dec),
                "decorator stranded for task {i}"
            );
        }
    }

    #[test]
    fn python_chunking_keeps_decorators_and_comments_attached_and_ignores_inline_hashes() {
        let mut src = String::new();
        for i in 0..4 {
            src.push_str(&format!("# Computes pipeline step {i}.\n"));
            src.push_str(&format!("@router.post(\n    \"/v1/step_{i}\",\n)\n"));
            src.push_str(&format!(
                "async def process_step_{i}(payload: dict) -> int:\n"
            ));
            src.push_str("    \"\"\"Docstring inside function.\"\"\"\n");
            for line in 0..30 {
                if line == 15 {
                    src.push_str("    # Inline comment inside body must not force split\n");
                }
                src.push_str(&format!("    val_{line} = {line}\n"));
            }
            src.push_str("    return 0\n\n");
        }

        let chunks = chunk_document_for_path("app/pipeline.py", &src);
        assert_exact_line_citations(&src, &chunks);

        for i in 0..4 {
            let fn_sig = format!("async def process_step_{i}");
            let comment = format!("# Computes pipeline step {i}.");
            let dec = format!("\"/v1/step_{i}\"");
            let owner = chunks
                .iter()
                .find(|c| c.content.contains(&fn_sig))
                .expect("chunk for py fn");
            assert!(
                owner.content.contains(&comment),
                "leading comment stranded for py fn {i}:\n{}",
                owner.content
            );
            assert!(
                owner.content.contains(&dec),
                "multiline decorator stranded for py fn {i}:\n{}",
                owner.content
            );
        }
    }

    #[test]
    fn go_chunking_keeps_godoc_comments_attached_to_receiver_methods() {
        let mut src = String::from("package server\n\n");
        for i in 0..4 {
            src.push_str(&format!(
                "// HandleRoute{i} serves HTTP requests for route {i}.\n"
            ));
            src.push_str("//go:noinline\n");
            src.push_str(&format!("func (s *Server) HandleRoute{i}(id int) int {{\n"));
            for line in 0..33 {
                src.push_str(&format!("\tx{line} := id + {line}\n"));
            }
            src.push_str("\treturn id\n}\n\n");
        }

        let chunks = chunk_document_for_path("pkg/server.go", &src);
        assert_exact_line_citations(&src, &chunks);

        for i in 0..4 {
            let sig = format!("func (s *Server) HandleRoute{i}");
            let godoc = format!("// HandleRoute{i} serves HTTP requests");
            let owner = chunks
                .iter()
                .find(|c| c.content.contains(&sig))
                .expect("chunk for go func");
            assert!(
                owner.content.contains(&godoc),
                "godoc stranded for HandleRoute{i}:\n{}",
                owner.content
            );
            assert!(
                owner.content.contains("//go:noinline"),
                "go directive stranded for HandleRoute{i}:\n{}",
                owner.content
            );
        }
    }

    #[test]
    fn member_methods_inside_rust_impl_and_python_class_keep_trivia_attached() {
        // Rust impl block with multiple methods
        let mut rust_impl = String::from("pub struct Router;\n\nimpl Router {\n");
        for i in 0..4 {
            rust_impl.push_str(&format!("    /// Dispatches route_{i} requests.\n"));
            rust_impl.push_str("    #[must_use]\n");
            rust_impl.push_str(&format!(
                "    pub fn dispatch_{i}(&self, n: usize) -> usize {{\n"
            ));
            for k in 0..30 {
                rust_impl.push_str(&format!("        let tmp_{k} = n + {k};\n"));
            }
            rust_impl.push_str("        n\n    }\n\n");
        }
        rust_impl.push_str("}\n");

        let rust_chunks = chunk_document_for_path("src/router.rs", &rust_impl);
        assert_exact_line_citations(&rust_impl, &rust_chunks);
        for i in 0..4 {
            let sig = format!("pub fn dispatch_{i}(&self");
            let doc = format!("/// Dispatches route_{i} requests.");
            let owner = rust_chunks
                .iter()
                .find(|c| c.content.contains(&sig))
                .expect("rust method chunk");
            assert!(
                owner.content.contains(&doc),
                "doc stranded for dispatch_{i}"
            );
            assert!(
                owner.content.contains("#[must_use]"),
                "attr stranded for dispatch_{i}"
            );
        }

        // Python class with multiple decorated methods
        let mut py_cls = String::from("class Worker:\n");
        for i in 0..4 {
            py_cls.push_str(&format!("    # Handles job_{i} execution.\n"));
            py_cls.push_str("    @staticmethod\n");
            py_cls.push_str(&format!("    def run_job_{i}(x: int) -> int:\n"));
            for k in 0..30 {
                py_cls.push_str(&format!("        v_{k} = x + {k}\n"));
            }
            py_cls.push_str("        return x\n\n");
        }

        let py_chunks = chunk_document_for_path("src/worker.py", &py_cls);
        assert_exact_line_citations(&py_cls, &py_chunks);
        for i in 0..4 {
            let sig = format!("def run_job_{i}(x: int)");
            let comment = format!("# Handles job_{i} execution.");
            let owner = py_chunks
                .iter()
                .find(|c| c.content.contains(&sig))
                .expect("py method chunk");
            assert!(
                owner.content.contains(&comment),
                "comment stranded for run_job_{i}"
            );
            assert!(
                owner.content.contains("@staticmethod"),
                "decorator stranded for run_job_{i}"
            );
        }
    }

    #[test]
    fn char_capped_long_line_window_still_selects_scope_boundary() {
        // Construct two Rust functions whose lines are ~175 chars each so MAX_CHUNK_CHARS (8,000)
        // caps `hard_end` around line 45 (between MIN_CHUNK_LINES=35 and MAX_CHUNK_LINES=60).
        // With `break` instead of early `return hard_end`, scope-boundary selection runs inside
        // the char-capped window and splits cleanly before `pub fn second_handler` and its doc.
        let padding = "x".repeat(145);
        let mut src = String::new();
        src.push_str("/// Handles the first long-line operation.\n");
        src.push_str("pub fn first_handler(input: usize) -> usize {\n");
        for i in 0..35 {
            src.push_str(&format!(
                "    let step_{i:02} = input + {i}; // {padding}\n"
            ));
        }
        src.push_str("    input\n}\n\n");
        // Line 41 starts the second function's doc-comment + signature.
        src.push_str("/// Handles the second long-line operation.\n");
        src.push_str("pub fn second_handler(input: usize) -> usize {\n");
        for i in 0..20 {
            src.push_str(&format!(
                "    let next_{i:02} = input + {i}; // {padding}\n"
            ));
        }
        src.push_str("    input\n}\n");

        let chunks = chunk_document_for_path("src/long_lines.rs", &src);
        assert_exact_line_citations(&src, &chunks);
        assert!(chunks.len() >= 2, "expected multiple chunks");
        assert!(
            chunks[0].content.chars().count() <= MAX_CHUNK_CHARS,
            "first chunk exceeded MAX_CHUNK_CHARS"
        );
        // Chunk 0 must finish cleanly at the end of `first_handler` and NOT cut mid-`second_handler`.
        assert!(
            !chunks[0].content.contains("pub fn second_handler"),
            "chunk 0 cut into second_handler instead of breaking at scope boundary:\n{}",
            chunks[0].content
        );
        let second_owner = chunks
            .iter()
            .find(|c| c.content.contains("pub fn second_handler"))
            .expect("second_handler chunk");
        assert!(
            second_owner
                .content
                .contains("/// Handles the second long-line operation."),
            "doc comment stranded from second_handler:\n{}",
            second_owner.content
        );
    }
}
