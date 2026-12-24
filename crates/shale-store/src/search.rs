//! Full-text search over message content using SQLite FTS5.
//!
//! User input is never passed to FTS5 verbatim. [`sanitize_fts_query`] turns it
//! into a conjunction of quoted phrases so operators and punctuation (`"`, `*`,
//! `-`, `:`, `OR`, `NEAR(`, parentheses, …) can never raise an FTS5 syntax error.

use std::borrow::Cow;
use std::time::Instant;

use rusqlite::params;
use shale_core::SearchHit;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::fts_text::{REINDEX_BEFORE_SETTING_KEY, is_unspaced_script, separate_unspaced_scripts};
use crate::repo::{enum_from_string, from_micros, get_setting_tx, set_setting_tx};

/// Marker inserted before a matched term in [`SearchHit::snippet`].
pub const SNIPPET_OPEN: &str = "<mark>";
/// Marker inserted after a matched term in [`SearchHit::snippet`].
pub const SNIPPET_CLOSE: &str = "</mark>";

/// Maximum number of terms honoured in a single query.
const MAX_TERMS: usize = 16;
/// Maximum number of unspaced-script characters honoured in a single query. Each
/// one is its own index token and costs a posting list scan, so a pasted
/// paragraph would otherwise take seconds.
const MAX_UNSPACED_CHARS: usize = 64;
/// Maximum number of rows one [`Store::reindex_unspaced_text_batch`] call visits.
const REINDEX_BATCH_ROWS: usize = 500;
/// Number of characters after which such a batch ends early, so that a batch of
/// long messages does not hold the write lock for long either.
const REINDEX_BATCH_CHARS: i64 = 100_000;
/// Maximum number of snippet tokens.
const SNIPPET_TOKENS: u32 = 18;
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

/// Result of one [`Store::reindex_unspaced_text_batch`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReindexBatch {
    /// Number of index rows this batch rewrote.
    pub updated: usize,
    /// `true` once no rows are left to visit.
    pub finished: bool,
}

impl Store {
    /// Searches message content, returning up to `limit` hits ranked by BM25
    /// (best first) with highlighted snippets, plus the elapsed milliseconds.
    ///
    /// Text in scripts written without spaces between words (Chinese, Japanese,
    /// Thai, …) matches at any position inside a sentence. Of such text, only the
    /// first 64 characters of the query are used; anything after is ignored.
    ///
    /// Empty or punctuation-only queries return no hits.
    pub fn search_messages(&self, query: &str, limit: usize) -> StoreResult<(Vec<SearchHit>, u64)> {
        let started = Instant::now();
        let query = truncate_unspaced_query(query);
        let Some(expr) = sanitize_fts_query(query) else {
            return Ok((Vec::new(), elapsed_ms(started)));
        };
        if limit == 0 {
            return Ok((Vec::new(), elapsed_ms(started)));
        }
        // Tokenize the query the way the index triggers tokenize content. Spaces
        // are only added inside the quoted phrases, so the expression stays valid.
        let expr = match separate_unspaced_scripts(&expr) {
            // Rows that are not converted yet still hold the text as written, so ask
            // for that form too. Otherwise the update would hide matches until then.
            Cow::Owned(separated) if self.search_reindex_progress()?.is_some() => {
                format!("({expr}) OR ({separated})")
            }
            separated => separated.into_owned(),
        };
        let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);

        let highlight_terms = extract_highlight_terms(query);

        let hits = self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "WITH top_hits AS MATERIALIZED (
                     SELECT rowid AS fts_rowid, rank AS fts_rank
                     FROM messages_fts
                     WHERE messages_fts MATCH ?1
                     ORDER BY rank
                     LIMIT ?2
                 )
                 SELECT m.id, m.conversation_id, c.title,
                        m.content, m.role, m.created_at
                 FROM top_hits t
                 JOIN messages m ON m.seq = t.fts_rowid
                 JOIN conversations c ON c.id = m.conversation_id
                 ORDER BY t.fts_rank ASC",
            )?;
            let rows = stmt
                .query_map(params![expr, limit_sql], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut hits = Vec::with_capacity(rows.len());
            for (message_id, conversation_id, title, content, role, created) in rows {
                let snippet = build_highlighted_snippet(
                    &content,
                    &highlight_terms,
                    SNIPPET_OPEN,
                    SNIPPET_CLOSE,
                    SNIPPET_TOKENS as usize,
                );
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

    /// Returns `None` if [`Self::search_messages`] covers every message, or roughly how
    /// many percent of the messages stored before schema version 9 are converted while
    /// [`Self::reindex_unspaced_text_batch`] still has work to do.
    ///
    /// Read it before searching, not after: otherwise the conversion may finish in
    /// between, and an incomplete result would pass for a complete one.
    pub fn search_reindex_progress(&self) -> StoreResult<Option<u8>> {
        self.with_read_conn(|conn| {
            let Some(raw) = get_setting_tx(conn, REINDEX_BEFORE_SETTING_KEY)? else {
                return Ok(None);
            };
            // Rows are visited from the highest `seq` down, so the saved bound also
            // tells the progress after a restart.
            let newest: Option<i64> =
                conn.query_row("SELECT MAX(seq) FROM messages", [], |r| r.get(0))?;
            let end = newest.unwrap_or(0).max(0).saturating_add(1);
            let before = raw.parse::<i64>().unwrap_or(end).clamp(0, end);
            let percent = i128::from(end - before) * 100 / i128::from(end);
            Ok(Some(u8::try_from(percent).unwrap_or(100)))
        })
    }

    /// Converts the next batch of search index rows written before schema version 9
    /// to one token per unspaced-script character, newest messages first.
    ///
    /// Call it repeatedly until [`ReindexBatch::finished`], with pauses in between
    /// so other writers get their turn. Each batch commits together with its
    /// progress, so stopping at any point is safe and a later call, also after a
    /// restart, carries on from there. Until then, searches for such text can miss
    /// messages that have not been visited yet. Message rows are never modified.
    pub fn reindex_unspaced_text_batch(&self) -> StoreResult<ReindexBatch> {
        const DONE: ReindexBatch = ReindexBatch {
            updated: 0,
            finished: true,
        };
        // Nearly every launch ends here, without taking the write lock.
        if self.get_setting(REINDEX_BEFORE_SETTING_KEY)?.is_none() {
            return Ok(DONE);
        }
        self.with_tx(|tx| {
            // Read again under the write lock: another process may have advanced it.
            let Some(raw) = get_setting_tx(tx, REINDEX_BEFORE_SETTING_KEY)? else {
                return Ok(DONE);
            };
            // Visiting a row twice is harmless, so start over on a damaged value.
            let before = raw.parse::<i64>().unwrap_or(i64::MAX);

            let mut lowest = None;
            let mut visited = 0;
            let mut chars = 0;
            {
                let mut stmt = tx.prepare(
                    "SELECT rowid, length(content) FROM messages_fts
                     WHERE rowid < ?1 ORDER BY rowid DESC",
                )?;
                let mut rows = stmt.query(params![before])?;
                while visited < REINDEX_BATCH_ROWS
                    && chars < REINDEX_BATCH_CHARS
                    && let Some(row) = rows.next()?
                {
                    lowest = Some(row.get::<_, i64>(0)?);
                    chars += row.get::<_, i64>(1)?;
                    visited += 1;
                }
            }
            let Some(lowest) = lowest else {
                tx.execute(
                    "DELETE FROM app_settings WHERE key = ?1",
                    params![REINDEX_BEFORE_SETTING_KEY],
                )?;
                return Ok(DONE);
            };
            let updated = tx.execute(
                "UPDATE messages_fts SET content = shale_fts_text(content)
                 WHERE rowid >= ?1 AND rowid < ?2 AND shale_fts_text(content) != content",
                params![lowest, before],
            )?;
            set_setting_tx(tx, REINDEX_BEFORE_SETTING_KEY, &lowest.to_string())?;
            Ok(ReindexBatch {
                updated,
                finished: false,
            })
        })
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

/// Cuts `query` before its unspaced-script character number
/// `MAX_UNSPACED_CHARS + 1`. A shorter query can only match more, never miss.
fn truncate_unspaced_query(query: &str) -> &str {
    query
        .char_indices()
        .filter(|&(_, c)| is_unspaced_script(c))
        .nth(MAX_UNSPACED_CHARS)
        .map_or(query, |(end, _)| &query[..end])
}

fn extract_highlight_terms(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in query.split_whitespace() {
        let trimmed = raw.trim_matches('"').trim_end_matches('*');
        for part in trimmed.split(|c: char| !c.is_alphanumeric() && c != '_') {
            if !part.is_empty() {
                out.push(part.to_lowercase());
            }
        }
    }
    out
}

fn word_matches_terms(word_lower: &str, terms: &[String]) -> bool {
    terms.iter().any(|t| {
        word_lower == t
            || word_lower.starts_with(t.as_str())
            || (t.len() >= 4 && word_lower.len() >= 4 && t.starts_with(word_lower))
    })
}

fn token_matches_terms(token: &str, terms: &[String], max_term_chars: usize) -> bool {
    if terms.is_empty() || max_term_chars == 0 {
        return false;
    }
    let cleaned: String = token
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .take(max_term_chars + 1)
        .flat_map(char::to_lowercase)
        .collect();
    if cleaned.chars().any(is_unspaced_script) {
        // A run of unspaced script is a sentence, not a word: only an exact match
        // may highlight all of it. Otherwise `find_substring_match_bytes` locates
        // the term inside the run.
        return terms.contains(&cleaned);
    }
    !cleaned.is_empty() && word_matches_terms(&cleaned, terms)
}

fn exceeds_char_budget(words: &[&str], budget: usize) -> bool {
    let mut total = 0usize;
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            total += 1;
        }
        for _ in w.chars() {
            total += 1;
            if total > budget {
                return true;
            }
        }
    }
    false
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

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn narrow_run_match(run: &str, terms: &[String], max_term_chars: usize) -> (usize, usize) {
    let max_whole_word = max_term_chars.saturating_add(16);
    let (prefix_bytes, prefix_chars) = take_prefix_chars(run, max_whole_word + 1);
    if prefix_chars <= max_whole_word {
        return (0, run.len());
    }
    let (probe_bytes, _) = take_prefix_chars(&run[..prefix_bytes], max_term_chars + 4);
    find_substring_match_bytes(&run[..probe_bytes], terms).unwrap_or((0, probe_bytes))
}

fn find_token_run_match(
    s: &str,
    terms: &[String],
    max_term_chars: usize,
    include_underscore: bool,
) -> Option<(usize, usize)> {
    let is_token_char = |c: char| c.is_alphanumeric() || (include_underscore && c == '_');
    let mut run_start: Option<usize> = None;
    for (idx, ch) in s.char_indices() {
        if is_token_char(ch) {
            if run_start.is_none() {
                run_start = Some(idx);
            }
        } else if let Some(start) = run_start.take() {
            let run = &s[start..idx];
            if token_matches_terms(run, terms, max_term_chars) {
                let (sub_start, sub_end) = narrow_run_match(run, terms, max_term_chars);
                return Some((start + sub_start, start + sub_end));
            }
        }
    }
    if let Some(start) = run_start {
        let run = &s[start..];
        if token_matches_terms(run, terms, max_term_chars) {
            let (sub_start, sub_end) = narrow_run_match(run, terms, max_term_chars);
            return Some((start + sub_start, start + sub_end));
        }
    }
    None
}

/// Finds the byte span `(start, end)` in `s` of the earliest case-insensitive
/// substring match for any non-empty term in `terms`.
/// Returned offsets are guaranteed to lie on valid UTF-8 char boundaries in `s`.
fn find_substring_match_bytes(s: &str, terms: &[String]) -> Option<(usize, usize)> {
    if terms.is_empty() || s.is_empty() {
        return None;
    }
    if s.is_ascii() {
        let lower = s.to_ascii_lowercase();
        let mut best: Option<(usize, usize)> = None;
        for term in terms {
            if term.is_empty() {
                continue;
            }
            if let Some(pos) = lower.find(term.as_str()) {
                let end = pos + term.len();
                if best.is_none_or(|(b, _)| pos < b) {
                    best = Some((pos, end));
                }
            }
        }
        return best;
    }

    let mut lower = String::with_capacity(s.len());
    let mut orig_spans: Vec<(usize, usize)> = Vec::with_capacity(s.len());
    for (orig_start, ch) in s.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lc in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            let encoded = lc.encode_utf8(&mut buf);
            lower.push_str(encoded);
            for _ in 0..encoded.len() {
                orig_spans.push((orig_start, orig_end));
            }
        }
    }
    let mut best: Option<(usize, usize)> = None;
    for term in terms {
        if term.is_empty() {
            continue;
        }
        if let Some(pos) = lower.find(term.as_str()) {
            let end_byte = pos + term.len();
            if let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                orig_spans.get(pos),
                end_byte.checked_sub(1).and_then(|i| orig_spans.get(i)),
            ) && orig_start < orig_end
                && best.is_none_or(|(b, _)| orig_start < b)
            {
                best = Some((orig_start, orig_end));
            }
        }
    }
    best
}

fn find_match_span(s: &str, terms: &[String], max_term_chars: usize) -> Option<(usize, usize)> {
    if terms.is_empty() || s.is_empty() {
        return None;
    }
    find_token_run_match(s, terms, max_term_chars, true)
        .or_else(|| find_token_run_match(s, terms, max_term_chars, false))
        .or_else(|| find_substring_match_bytes(s, terms))
}

fn build_char_bounded_snippet(
    content: &str,
    terms: &[String],
    max_term_chars: usize,
    open_tag: &str,
    close_tag: &str,
    max_chars: usize,
) -> String {
    if max_chars == 0 || content.trim().is_empty() {
        return String::new();
    }
    let tag_chars = open_tag.chars().count() + close_tag.chars().count();
    let match_span = find_match_span(content, terms, max_term_chars);

    if let Some((match_start, raw_match_end)) = match_span
        && max_chars > tag_chars + 2
    {
        let content_budget = max_chars - 2 - tag_chars;
        let (clamped_len, match_chars) =
            take_prefix_chars(&content[match_start..raw_match_end], content_budget);
        let match_end = match_start + clamped_len;
        let context_budget = content_budget.saturating_sub(match_chars);

        let desired_left = context_budget / 2;
        let (mut win_start, left_taken) = take_suffix_chars(&content[..match_start], desired_left);
        let desired_right = context_budget.saturating_sub(left_taken);
        let (right_len, right_taken) = take_prefix_chars(&content[match_end..], desired_right);
        let win_end = match_end + right_len;

        let leftover = context_budget.saturating_sub(left_taken + right_taken);
        if leftover > 0 && win_start > 0 {
            let (extra_start, _) = take_suffix_chars(&content[..win_start], leftover);
            win_start = extra_start;
        }

        let truncated_left = !content[..win_start].trim().is_empty();
        let truncated_right = !content[win_end..].trim().is_empty();

        let left_collapsed = collapse_whitespace(&content[win_start..match_start]);
        let left = left_collapsed.trim_start();
        let matched = collapse_whitespace(&content[match_start..match_end]);
        let right_collapsed = collapse_whitespace(&content[match_end..win_end]);
        let right = right_collapsed.trim_end();

        let mut out = String::with_capacity(
            left.len() + matched.len() + right.len() + open_tag.len() + close_tag.len() + 6,
        );
        if truncated_left {
            out.push('…');
        }
        out.push_str(left);
        out.push_str(open_tag);
        out.push_str(&matched);
        out.push_str(close_tag);
        out.push_str(right);
        if truncated_right {
            out.push('…');
        }
        return out;
    }

    let trimmed = content.trim();
    let (prefix_bytes, _) = take_prefix_chars(trimmed, max_chars);
    if prefix_bytes == trimmed.len() {
        return collapse_whitespace(trimmed);
    }
    let budget = max_chars.saturating_sub(1);
    let (cut_bytes, _) = take_prefix_chars(trimmed, budget);
    let mut out = collapse_whitespace(trimmed[..cut_bytes].trim_end());
    out.push('…');
    out
}

fn build_highlighted_snippet(
    content: &str,
    terms: &[String],
    open_tag: &str,
    close_tag: &str,
    max_tokens: usize,
) -> String {
    build_highlighted_snippet_bounded(
        content,
        terms,
        open_tag,
        close_tag,
        max_tokens,
        SNIPPET_MAX_CHARS,
    )
}

fn build_highlighted_snippet_bounded(
    content: &str,
    terms: &[String],
    open_tag: &str,
    close_tag: &str,
    max_tokens: usize,
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let words: Vec<&str> = content.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let max_term_chars = terms.iter().map(|t| t.chars().count()).max().unwrap_or(0);
    let window = max_tokens.max(1);

    let first_match = words
        .iter()
        .position(|w| token_matches_terms(w, terms, max_term_chars));

    if let Some(match_idx) = first_match {
        let half = window / 3;
        let start = match_idx.saturating_sub(half);
        let end = (start + window).min(words.len());
        let start = end.saturating_sub(window);

        if !exceeds_char_budget(&words[start..end], max_chars) {
            let mut out = String::with_capacity(window * 10);
            if start > 0 {
                out.push('…');
            }
            for (idx, word) in words[start..end].iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                if token_matches_terms(word, terms, max_term_chars) {
                    out.push_str(open_tag);
                    out.push_str(word);
                    out.push_str(close_tag);
                } else {
                    out.push_str(word);
                }
            }
            if end < words.len() {
                out.push('…');
            }
            if out.chars().count() <= max_chars {
                return out;
            }
        }
    } else if !exceeds_char_budget(&words[..window.min(words.len())], max_chars)
        && find_match_span(content, terms, max_term_chars).is_none()
    {
        let end = window.min(words.len());
        let mut out = words[..end].join(" ");
        if end < words.len() {
            out.push('…');
        }
        if out.chars().count() <= max_chars {
            return out;
        }
    }

    build_char_bounded_snippet(
        content,
        terms,
        max_term_chars,
        open_tag,
        close_tag,
        max_chars,
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{
        SNIPPET_CLOSE, SNIPPET_MAX_CHARS, SNIPPET_OPEN, SNIPPET_TOKENS, build_highlighted_snippet,
        extract_highlight_terms, sanitize_fts_query,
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
        let ascii_blob = format!("{}-needle-{}", "a".repeat(10_000), "b".repeat(10_000));
        let terms = extract_highlight_terms("needle");
        let snippet = build_highlighted_snippet(
            &ascii_blob,
            &terms,
            SNIPPET_OPEN,
            SNIPPET_CLOSE,
            SNIPPET_TOKENS as usize,
        );
        assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS);
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
        assert!(snippet.contains("<mark>needle</mark>"));

        // CJK + emoji + Turkish capital dotted I (case folding changes UTF-8 byte length).
        let unicode_blob = format!(
            "{}İstanbul🚀needle{}",
            "漢".repeat(4_000),
            "語".repeat(4_000)
        );
        let snippet = build_highlighted_snippet(
            &unicode_blob,
            &terms,
            SNIPPET_OPEN,
            SNIPPET_CLOSE,
            SNIPPET_TOKENS as usize,
        );
        assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS);
        assert!(snippet.contains("<mark>needle</mark>"));

        // No match in a huge multi-byte blob still caps cleanly without panic.
        let no_match_terms = extract_highlight_terms("absent");
        let fallback = build_highlighted_snippet(
            &unicode_blob,
            &no_match_terms,
            SNIPPET_OPEN,
            SNIPPET_CLOSE,
            SNIPPET_TOKENS as usize,
        );
        assert!(fallback.chars().count() <= SNIPPET_MAX_CHARS);
        assert!(fallback.ends_with('…'));
    }
}
