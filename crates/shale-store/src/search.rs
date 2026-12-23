//! Full-text search over message content using SQLite FTS5.
//!
//! User input is never passed to FTS5 verbatim. [`sanitize_fts_query`] turns it
//! into a conjunction of quoted phrases so operators and punctuation (`"`, `*`,
//! `-`, `:`, `OR`, `NEAR(`, parentheses, …) can never raise an FTS5 syntax error.

use std::ops::Range;
use std::time::Instant;

use rusqlite::params;
use shale_core::SearchHit;
pub use shale_core::{SNIPPET_CLOSE, SNIPPET_OPEN};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::{enum_from_string, from_micros};

/// Maximum number of terms honoured in a single query.
const MAX_TERMS: usize = 16;
/// Maximum number of snippet tokens.
const SNIPPET_TOKENS: usize = 18;
/// Maximum number of Unicode scalar values in [`SearchHit::snippet`],
/// including ellipses and highlight markers.
pub const SNIPPET_MAX_CHARS: usize = 240;

/// Converts free-form user text into a safe FTS5 `MATCH` expression.
///
/// * Whitespace-separated words become quoted phrases ANDed together, so
///   `a-b` matches the tokens `a` and `b` adjacent to each other.
/// * Text inside balanced double quotes is kept as one phrase.
/// * A trailing `*` on a word or quoted phrase requests prefix matching.
/// * Words without any alphanumeric character (`-`, `*`, `""`) are dropped.
/// * `OR`, `AND`, `NOT`, `NEAR` are treated as ordinary words.
///
/// Returns `None` when nothing searchable remains.
#[must_use]
pub fn sanitize_fts_query(input: &str) -> Option<String> {
    let cleaned: String = input
        .chars()
        .map(|c| if c == '\0' || c.is_control() { ' ' } else { c })
        .collect();
    let mut terms: Vec<String> = Vec::new();
    let mut chars = cleaned.chars().peekable();

    while terms.len() < MAX_TERMS {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else { break };
        let (text, prefix) = if first == '"' {
            chars.next();
            let mut phrase = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                phrase.push(c);
            }
            let prefix = chars.peek() == Some(&'*');
            if prefix {
                chars.next();
            }
            (phrase, prefix)
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == '"' {
                    break;
                }
                word.push(c);
                chars.next();
            }
            let prefix = word.ends_with('*');
            (word.trim_end_matches('*').to_owned(), prefix)
        };
        if text.chars().any(char::is_alphanumeric) {
            let escaped = text.replace('"', "\"\"");
            let mut term = format!("\"{escaped}\"");
            if prefix {
                term.push('*');
            }
            terms.push(term);
        }
    }

    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

impl Store {
    /// Searches message content, returning up to `limit` hits ranked by BM25
    /// (best first) with highlighted snippets, plus the elapsed milliseconds.
    ///
    /// Empty or punctuation-only queries return no hits.
    pub fn search_messages(&self, query: &str, limit: usize) -> StoreResult<(Vec<SearchHit>, u64)> {
        let started = Instant::now();
        let Some(expr) = sanitize_fts_query(query) else {
            return Ok((Vec::new(), elapsed_ms(started)));
        };
        if limit == 0 {
            return Ok((Vec::new(), elapsed_ms(started)));
        }
        let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);

        let hits = self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "WITH top_hits AS MATERIALIZED (
                     SELECT rowid AS fts_rowid, rank AS fts_rank,
                            highlight(messages_fts, 0, ?3, ?4) AS highlighted
                     FROM messages_fts
                     WHERE messages_fts MATCH ?1
                     ORDER BY rank
                     LIMIT ?2
                 )
                 SELECT m.id, m.conversation_id, c.title,
                        m.content, m.role, m.created_at, t.highlighted
                 FROM top_hits t
                 JOIN messages m ON m.seq = t.fts_rowid
                 JOIN conversations c ON c.id = m.conversation_id
                 ORDER BY t.fts_rank ASC",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        expr,
                        limit_sql,
                        SNIPPET_OPEN.to_string(),
                        SNIPPET_CLOSE.to_string()
                    ],
                    |r| {
                        // Built per row, so only one message's text is held at a time.
                        let content = r.get_ref(3)?.as_str()?;
                        let matches = highlighted_ranges(content, r.get_ref(6)?.as_str()?);
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            build_highlighted_snippet(content, &matches),
                            r.get::<_, String>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let mut hits = Vec::with_capacity(rows.len());
            for (message_id, conversation_id, title, snippet, role, created) in rows {
                hits.push(SearchHit {
                    conversation_id: conversation_id
                        .parse()
                        .map_err(|e| StoreError::corrupt("search conversation id", e))?,
                    conversation_title: title,
                    message_id: message_id
                        .parse()
                        .map_err(|e| StoreError::corrupt("search message id", e))?,
                    snippet,
                    role: enum_from_string("search role", &role)?,
                    created_at: from_micros("search created_at", created)?,
                });
            }
            Ok(hits)
        })?;

        Ok((hits, elapsed_ms(started)))
    }

    /// Merges FTS5 b-tree segments for optimal full-text query latency after bulk writes.
    pub fn optimize_fts(&self) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO messages_fts(messages_fts) VALUES('optimize')",
                [],
            )?;
            Ok(())
        })
    }
}

/// Returns the byte ranges of `content` that `highlighted` encloses in
/// [`SNIPPET_OPEN`] and [`SNIPPET_CLOSE`].
///
/// `highlighted` is the output of FTS5 `highlight()`, so these are the tokens the
/// index matched, with its own stemming, case and diacritics rules. Both strings
/// are walked together, and a character is only taken for a marker if it is not the
/// next one of `content`. Text that contains the marker characters itself
/// therefore cannot shift a range, and separators that only the indexed copy has
/// are skipped.
fn highlighted_ranges(content: &str, highlighted: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut open: Option<usize> = None;
    let mut rest = content;
    for c in highlighted.chars() {
        let pos = content.len() - rest.len();
        if let Some(after) = rest.strip_prefix(c) {
            rest = after;
        } else if c == SNIPPET_OPEN {
            open = Some(pos);
        } else if c == SNIPPET_CLOSE
            && let Some(start) = open.take()
            && start < pos
        {
            ranges.push(start..pos);
        }
    }
    ranges
}

/// Returns `(byte_len, char_count)` for the longest prefix of `s` containing at
/// most `max_chars` Unicode scalar values.
fn take_prefix_chars(s: &str, max_chars: usize) -> (usize, usize) {
    if max_chars == 0 || s.is_empty() {
        return (0, 0);
    }
    let mut count = 0usize;
    for (idx, ch) in s.char_indices() {
        count += 1;
        if count == max_chars {
            return (idx + ch.len_utf8(), count);
        }
    }
    (s.len(), count)
}

/// Returns `(start_byte, char_count)` for the longest suffix of `s` containing
/// at most `max_chars` Unicode scalar values.
fn take_suffix_chars(s: &str, max_chars: usize) -> (usize, usize) {
    if max_chars == 0 || s.is_empty() {
        return (s.len(), 0);
    }
    let mut count = 0usize;
    for (idx, _) in s.char_indices().rev() {
        count += 1;
        if count == max_chars {
            return (idx, count);
        }
    }
    (0, count)
}

/// Renders `content[window]` on one line, with every range of `matches` inside it
/// enclosed in markers and an ellipsis on each side where text was cut off.
/// `matches` must be sorted and must not overlap.
fn render_snippet(content: &str, window: Range<usize>, matches: &[Range<usize>]) -> String {
    let mut out = String::with_capacity(window.len() + 16);
    if !content[..window.start].trim().is_empty() {
        out.push('…');
    }
    let mut upcoming = matches.iter();
    let mut current = upcoming.next();
    let mut is_open = false;
    let mut wrote_text = false;
    let mut pending_space = false;
    for (offset, c) in content[window.clone()].char_indices() {
        let pos = window.start + offset;
        while current.is_some_and(|m| m.end <= pos) {
            if std::mem::take(&mut is_open) {
                out.push(SNIPPET_CLOSE);
            }
            current = upcoming.next();
        }
        if c.is_whitespace() {
            pending_space = wrote_text;
            continue;
        }
        // The text's own marker characters would be read as match boundaries.
        if matches!(c, SNIPPET_OPEN | SNIPPET_CLOSE) {
            continue;
        }
        if std::mem::take(&mut pending_space) {
            out.push(' ');
        }
        if !is_open && current.is_some_and(|m| m.contains(&pos)) {
            out.push(SNIPPET_OPEN);
            is_open = true;
        }
        out.push(c);
        wrote_text = true;
    }
    if is_open {
        out.push(SNIPPET_CLOSE);
    }
    if !content[window.end..].trim().is_empty() {
        out.push('…');
    }
    out
}

/// Builds an excerpt of at most [`SNIPPET_MAX_CHARS`] around the first of
/// `matches`, or of the beginning of `content` if there is none.
fn build_highlighted_snippet(content: &str, matches: &[Range<usize>]) -> String {
    let words: Vec<Range<usize>> = content
        .split_whitespace()
        .map(|word| {
            let start = word.as_ptr() as usize - content.as_ptr() as usize;
            start..start + word.len()
        })
        .collect();
    if words.is_empty() {
        return String::new();
    }
    let text_start = words[0].start;
    let first = matches.first().cloned().unwrap_or(text_start..text_start);

    // Whole words, when they fit.
    let match_word = words.partition_point(|word| word.end <= first.start);
    let end = (match_word.saturating_sub(SNIPPET_TOKENS / 3) + SNIPPET_TOKENS).min(words.len());
    let start = end.saturating_sub(SNIPPET_TOKENS);
    let word_bytes: usize = words[start..end].iter().map(Range::len).sum();
    // No character is longer than 4 bytes, so more than this cannot fit.
    if word_bytes <= SNIPPET_MAX_CHARS * 4 {
        let snippet = render_snippet(content, words[start].start..words[end - 1].end, matches);
        if snippet.chars().count() <= SNIPPET_MAX_CHARS {
            return snippet;
        }
    }

    // Otherwise a window of characters centred on the first match, less two
    // ellipses and two markers.
    let budget = SNIPPET_MAX_CHARS - 4;
    let (match_len, match_chars) = take_prefix_chars(&content[first.clone()], budget);
    let shown_match = first.start..first.start + match_len;
    let context = budget - match_chars;
    let (_, left_chars) = take_suffix_chars(&content[..shown_match.start], context / 2);
    let (right_len, right_chars) =
        take_prefix_chars(&content[shown_match.end..], context - left_chars);
    let (window_start, _) = take_suffix_chars(&content[..shown_match.start], context - right_chars);
    render_snippet(
        content,
        window_start..shown_match.end + right_len,
        std::slice::from_ref(&shown_match),
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{
        SNIPPET_CLOSE, SNIPPET_MAX_CHARS, SNIPPET_OPEN, build_highlighted_snippet,
        highlighted_ranges, sanitize_fts_query,
    };

    #[test]
    fn sanitizer_quotes_terms_and_neutralises_operators() {
        assert_eq!(
            sanitize_fts_query("hello world").as_deref(),
            Some("\"hello\" \"world\"")
        );
        assert_eq!(sanitize_fts_query("a-b").as_deref(), Some("\"a-b\""));
        assert_eq!(
            sanitize_fts_query("foo OR bar").as_deref(),
            Some("\"foo\" \"OR\" \"bar\"")
        );
        assert_eq!(sanitize_fts_query("NEAR(").as_deref(), Some("\"NEAR(\""));
        assert_eq!(
            sanitize_fts_query("\"exact phrase\"").as_deref(),
            Some("\"exact phrase\"")
        );
        assert_eq!(sanitize_fts_query("pre*").as_deref(), Some("\"pre\"*"));
        assert_eq!(
            sanitize_fts_query("\"unbalanced").as_deref(),
            Some("\"unbalanced\"")
        );
        assert_eq!(
            sanitize_fts_query("col:val").as_deref(),
            Some("\"col:val\"")
        );
    }

    #[test]
    fn sanitizer_drops_unsearchable_input() {
        assert_eq!(sanitize_fts_query(""), None);
        assert_eq!(sanitize_fts_query("   "), None);
        assert_eq!(sanitize_fts_query("- * \"\" ()"), None);
        assert_eq!(sanitize_fts_query("\0"), None);
    }

    #[test]
    fn snippet_caps_whitespace_free_and_unicode_blobs() {
        let marked_needle = format!("{SNIPPET_OPEN}needle{SNIPPET_CLOSE}");
        let ascii_blob = format!("{}-needle-{}", "a".repeat(10_000), "b".repeat(10_000));
        // CJK + emoji + Turkish capital dotted I (case folding changes UTF-8 byte length).
        let unicode_blob = format!(
            "{}İstanbul🚀needle{}",
            "漢".repeat(4_000),
            "語".repeat(4_000)
        );
        for blob in [&ascii_blob, &unicode_blob] {
            let start = blob.find("needle").unwrap();
            let snippet =
                build_highlighted_snippet(blob, std::slice::from_ref(&(start..start + 6)));
            assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS);
            assert!(snippet.starts_with('…'));
            assert!(snippet.ends_with('…'));
            assert!(snippet.contains(&marked_needle));

            // A match longer than the cap is cut, and no match falls back to the start.
            for whole_text in [Some(0..blob.len()), None] {
                let snippet = build_highlighted_snippet(blob, whole_text.as_slice());
                assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS);
                assert!(snippet.ends_with('…'));
                assert_eq!(snippet.starts_with(SNIPPET_OPEN), whole_text.is_some());
            }
        }
    }

    #[test]
    fn marker_characters_in_the_text_do_not_move_or_fake_a_highlight() {
        let content = format!("{SNIPPET_CLOSE} icon {SNIPPET_OPEN} then\n  match  end");
        let highlighted = content.replace("match", &format!("{SNIPPET_OPEN}match{SNIPPET_CLOSE}"));
        let ranges = highlighted_ranges(&content, &highlighted);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&content[ranges[0].clone()], "match");
        assert_eq!(
            build_highlighted_snippet(&content, &ranges),
            format!("icon then {SNIPPET_OPEN}match{SNIPPET_CLOSE} end")
        );
    }

    #[test]
    fn highlight_ranges_skip_separators_added_for_the_index() {
        let highlighted = format!("我 用 {SNIPPET_OPEN}编 程{SNIPPET_CLOSE} 吧");
        let content = "我用编程吧";
        let ranges = highlighted_ranges(content, &highlighted);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&content[ranges[0].clone()], "编程");
    }
}
