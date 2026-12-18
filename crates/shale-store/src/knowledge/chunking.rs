//! Line-aware document chunking preserving headings, symbols, and overlap.

use super::{
    CHUNK_OVERLAP_LINES, LineChunk, MAX_CHUNK_CHARS, MAX_CHUNK_LINES, MIN_CHUNK_LINES,
    TARGET_CHUNK_LINES,
};

// ---------------------------------------------------------------------------
// Line-aware chunker
// ---------------------------------------------------------------------------

/// Splits a text document into overlapping line-aware chunks while preserving
/// exact 1-indexed `start_line` and `end_line` coordinates.
#[must_use]
pub fn chunk_document(content: &str) -> Vec<LineChunk> {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }

    let mut chunks = Vec::new();
    let mut start = 0usize;

    while start < lines.len() {
        let end = choose_chunk_end(&lines, start);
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
        let chunk_lines = end.saturating_sub(start);
        let overlap = (chunk_lines / 2).min(CHUNK_OVERLAP_LINES);
        let next_start = end.saturating_sub(overlap);
        start = next_start.max(start + 1);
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

pub(super) fn choose_chunk_end(lines: &[&str], start: usize) -> usize {
    let remaining = lines.len().saturating_sub(start);
    let mut char_total = 0usize;
    let mut hard_end = start;
    while hard_end < lines.len() && hard_end < start + MAX_CHUNK_LINES {
        let line_chars = lines[hard_end].chars().count() + 1;
        if hard_end > start && char_total + line_chars > MAX_CHUNK_CHARS {
            return hard_end;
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
    let mut best_rank: i32 = -1;
    let mut best_dist = usize::MAX;

    for candidate in min_end..=hard_end {
        let priority = boundary_priority(lines, candidate);
        if priority <= 0 {
            continue;
        }
        let dist = candidate.abs_diff(target_end);
        if priority > best_rank || (priority == best_rank && dist < best_dist) {
            best_rank = priority;
            best_dist = dist;
            best_end = candidate;
        }
    }

    best_end.max(start + 1)
}

pub(super) fn boundary_priority(lines: &[&str], split_idx: usize) -> i32 {
    if split_idx >= lines.len() {
        return 4;
    }
    let next_trimmed = lines[split_idx].trim_start();
    let prev_trimmed = split_idx
        .checked_sub(1)
        .and_then(|i| lines.get(i))
        .map_or("", |l| l.trim());

    if is_heading_or_symbol_start(next_trimmed) {
        if prev_trimmed.is_empty() {
            return 4;
        }
        return 3;
    }
    if prev_trimmed.is_empty() {
        return 2;
    }
    if lines
        .get(split_idx.saturating_sub(1))
        .is_some_and(|l| l.starts_with('}'))
    {
        return 1;
    }
    0
}

pub(super) fn is_heading_or_symbol_start(trimmed: &str) -> bool {
    trimmed.starts_with('#')
        || trimmed.starts_with("pub fn ")
        || trimmed.starts_with("pub(crate) fn ")
        || trimmed.starts_with("pub async fn ")
        || trimmed.starts_with("async fn ")
        || trimmed.starts_with("fn ")
        || trimmed.starts_with("pub struct ")
        || trimmed.starts_with("struct ")
        || trimmed.starts_with("pub enum ")
        || trimmed.starts_with("enum ")
        || trimmed.starts_with("pub trait ")
        || trimmed.starts_with("trait ")
        || trimmed.starts_with("impl ")
        || trimmed.starts_with("impl<")
        || trimmed.starts_with("def ")
        || trimmed.starts_with("async def ")
        || trimmed.starts_with("class ")
        || trimmed.starts_with("function ")
        || trimmed.starts_with("export function ")
        || trimmed.starts_with("export async function ")
        || trimmed.starts_with("export class ")
        || trimmed.starts_with("export interface ")
        || trimmed.starts_with("interface ")
        || trimmed.starts_with("func ")
        || trimmed.starts_with("type ")
}
