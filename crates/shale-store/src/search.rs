//! Full-text search over message content using SQLite FTS5.
//!
//! User input is never passed to FTS5 verbatim. [`sanitize_fts_query`] turns it
//! into a conjunction of quoted phrases so operators and punctuation (`"`, `*`,
//! `-`, `:`, `OR`, `NEAR(`, parentheses, …) can never raise an FTS5 syntax error.

use std::borrow::Cow;
use std::ops::Range;
use std::time::Instant;

use rusqlite::params;
use rusqlite::types::ValueRef;
use shale_core::{Role, SearchHit, SearchHitSource};
pub use shale_core::{SNIPPET_CLOSE, SNIPPET_OPEN};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::fts_text::{
    REINDEX_BEFORE_SETTING_KEY, extract_attachments_fts_text, extract_tool_calls_fts_text,
    is_unspaced_script, separate_unspaced_scripts,
};
use crate::repo::{enum_from_string, enum_to_string, from_micros, get_setting_tx, set_setting_tx};
use crate::search_matches::MatchFinder;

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
const SNIPPET_TOKENS: usize = 18;
/// Maximum number of Unicode scalar values in [`SearchHit::snippet`],
/// including ellipses and highlight markers.
pub const SNIPPET_MAX_CHARS: usize = 240;
/// Maximum number of title hits reserved ahead of message hits when both overflow `limit`.
const MAX_TITLE_HITS: usize = 10;

const SQL_SEARCH_TITLES: &str = "WITH top_titles AS MATERIALIZED (
     SELECT rowid AS conv_rowid, rank AS conv_rank
     FROM conversations_fts
     WHERE conversations_fts MATCH ?1
     ORDER BY rank
     LIMIT ?2
 )
 SELECT c.id, c.title, c.updated_at
 FROM top_titles t
 JOIN conversations_fts_keys k ON k.fts_rowid = t.conv_rowid
 JOIN conversations c ON c.id = k.conversation_id
 ORDER BY t.conv_rank ASC";

const SQL_SEARCH_UNFILTERED: &str = "WITH top_hits AS MATERIALIZED (
     SELECT rowid AS fts_rowid, rank AS fts_rank
     FROM messages_fts
     WHERE messages_fts MATCH ?1
     ORDER BY rank
     LIMIT ?2
 )
 SELECT m.id, m.conversation_id, c.title,
        m.content, m.reasoning, m.tool_calls_json, m.attachments_json,
        m.role, m.created_at,
        instr(m.content, '`') > 0
 FROM top_hits t
 JOIN messages m ON m.seq = t.fts_rowid
 JOIN conversations c ON c.id = m.conversation_id
 ORDER BY t.fts_rank ASC";

const SQL_SEARCH_BY_ROLE: &str = "WITH top_hits AS MATERIALIZED (
     SELECT messages_fts.rowid AS fts_rowid, messages_fts.rank AS fts_rank
     FROM messages_fts
     JOIN messages m ON m.seq = messages_fts.rowid
     WHERE messages_fts MATCH ?1
       AND m.role = ?3
     ORDER BY messages_fts.rank
     LIMIT ?2
 )
 SELECT m.id, m.conversation_id, c.title,
        m.content, m.reasoning, m.tool_calls_json, m.attachments_json,
        m.role, m.created_at,
        instr(m.content, '`') > 0
 FROM top_hits t
 JOIN messages m ON m.seq = t.fts_rowid
 JOIN conversations c ON c.id = m.conversation_id
 ORDER BY t.fts_rank ASC";

const SQL_SEARCH_HAS_CODE: &str = "WITH top_hits AS MATERIALIZED (
     SELECT messages_fts.rowid AS fts_rowid, messages_fts.rank AS fts_rank
     FROM messages_fts
     JOIN messages m ON m.seq = messages_fts.rowid
     WHERE messages_fts MATCH ?1
       AND instr(m.content, '`') > 0
     ORDER BY messages_fts.rank
     LIMIT ?2
 )
 SELECT m.id, m.conversation_id, c.title,
        m.content, m.reasoning, m.tool_calls_json, m.attachments_json,
        m.role, m.created_at,
        1
 FROM top_hits t
 JOIN messages m ON m.seq = t.fts_rowid
 JOIN conversations c ON c.id = m.conversation_id
 ORDER BY t.fts_rank ASC";

const SQL_SEARCH_BY_ROLE_AND_CODE: &str = "WITH top_hits AS MATERIALIZED (
     SELECT messages_fts.rowid AS fts_rowid, messages_fts.rank AS fts_rank
     FROM messages_fts
     JOIN messages m ON m.seq = messages_fts.rowid
     WHERE messages_fts MATCH ?1
       AND m.role = ?3
       AND instr(m.content, '`') > 0
     ORDER BY messages_fts.rank
     LIMIT ?2
 )
 SELECT m.id, m.conversation_id, c.title,
        m.content, m.reasoning, m.tool_calls_json, m.attachments_json,
        m.role, m.created_at,
        1
 FROM top_hits t
 JOIN messages m ON m.seq = t.fts_rowid
 JOIN conversations c ON c.id = m.conversation_id
 ORDER BY t.fts_rank ASC";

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
    let terms = quoted_terms(input);
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Returns the quoted phrases that [`sanitize_fts_query`] joins.
pub(crate) fn quoted_terms(input: &str) -> Vec<String> {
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

    terms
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
    /// Searches message content without role or code filters, returning up to
    /// `limit` hits ranked by BM25 (best first) with highlighted snippets, plus
    /// the elapsed milliseconds.
    ///
    /// Equivalent to calling [`Self::search_messages_filtered`] with `role = None`
    /// and `has_code = false`.
    pub fn search_messages(&self, query: &str, limit: usize) -> StoreResult<(Vec<SearchHit>, u64)> {
        self.search_messages_filtered(query, limit, None, false)
    }

    /// Searches message content with optional `role` and `has_code` constraints
    /// applied before `LIMIT`, returning up to `limit` hits ranked by BM25 (best
    /// first) with highlighted snippets, plus the elapsed milliseconds.
    ///
    /// When `has_code` is `true`, only messages whose full content contains a
    /// backtick (`` ` ``, covering both inline and fenced code) are returned.
    ///
    /// Text in scripts written without spaces between words (Chinese, Japanese,
    /// Thai, …) matches at any position inside a sentence. Of such text, only the
    /// first 64 characters of the query are used; anything after is ignored.
    ///
    /// Empty or punctuation-only queries return no hits.
    pub fn search_messages_filtered(
        &self,
        query: &str,
        limit: usize,
        role: Option<Role>,
        has_code: bool,
    ) -> StoreResult<(Vec<SearchHit>, u64)> {
        let started = Instant::now();
        let terms = quoted_terms(truncate_unspaced_query(query));
        if terms.is_empty() || limit == 0 {
            return Ok((Vec::new(), elapsed_ms(started)));
        }
        let expr = terms.join(" ");
        // Tokenize the query the way the index triggers tokenize content. Spaces
        // are only added inside the quoted phrases, so the expression stays valid.
        let separated = separate_unspaced_scripts(&expr);
        let title_expr = separated.clone().into_owned();
        let expr = match separated {
            // Rows that are not converted yet still hold the text as written, so ask
            // for that form too. Otherwise the update would hide matches until then.
            Cow::Owned(separated) if self.search_reindex_progress()?.is_some() => {
                format!("({expr}) OR ({separated})")
            }
            separated => separated.into_owned(),
        };
        let match_finder = MatchFinder::new(&terms)?;
        let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);
        let role_sql = role.as_ref().map(enum_to_string).transpose()?;

        let hits = self.with_read_conn(|conn| {
            let mut title_hits = Vec::new();
            if role_sql.is_none() && !has_code {
                let mut title_stmt = conn.prepare_cached(SQL_SEARCH_TITLES)?;
                let mut title_rows = title_stmt.query(params![title_expr, limit_sql])?;
                while let Some(row) = title_rows.next()? {
                    let title = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
                    let snippet = build_highlighted_snippet(title, &match_finder.find(title)?);
                    title_hits.push(SearchHit {
                        conversation_id: row
                            .get::<_, String>(0)?
                            .parse()
                            .map_err(|e| StoreError::corrupt("search conversation id", e))?,
                        conversation_title: title.to_owned(),
                        message_id: None,
                        snippet,
                        role: Role::System,
                        created_at: from_micros("search updated_at", row.get(2)?)?,
                        has_code: false,
                        source: SearchHitSource::Title,
                    });
                }
            }

            let mut stmt = match (role_sql.is_some(), has_code) {
                (false, false) => conn.prepare_cached(SQL_SEARCH_UNFILTERED)?,
                (true, false) => conn.prepare_cached(SQL_SEARCH_BY_ROLE)?,
                (false, true) => conn.prepare_cached(SQL_SEARCH_HAS_CODE)?,
                (true, true) => conn.prepare_cached(SQL_SEARCH_BY_ROLE_AND_CODE)?,
            };
            let mut rows = match role_sql.as_deref() {
                Some(role_str) => stmt.query(params![expr, limit_sql, role_str])?,
                None => stmt.query(params![expr, limit_sql])?,
            };
            let mut message_hits = Vec::new();
            while let Some(row) = rows.next()? {
                // Built per row, so only one message's text is held at a time.
                let content = row.get_ref(3)?.as_str().map_err(rusqlite::Error::from)?;
                let reasoning = optional_text_ref(row.get_ref(4)?)?;
                let tool_json = row.get_ref(5)?.as_str().map_err(rusqlite::Error::from)?;
                let attachment_json = row.get_ref(6)?.as_str().map_err(rusqlite::Error::from)?;
                let (source, snippet) = resolve_hit_source_and_snippet(
                    &match_finder,
                    content,
                    reasoning,
                    tool_json,
                    attachment_json,
                )?;
                let hit_has_code: bool = row.get(9)?;
                message_hits.push(SearchHit {
                    conversation_id: row
                        .get::<_, String>(1)?
                        .parse()
                        .map_err(|e| StoreError::corrupt("search conversation id", e))?,
                    conversation_title: row.get(2)?,
                    message_id: Some(
                        row.get::<_, String>(0)?
                            .parse()
                            .map_err(|e| StoreError::corrupt("search message id", e))?,
                    ),
                    snippet,
                    role: enum_from_string("search role", &row.get::<_, String>(7)?)?,
                    created_at: from_micros("search created_at", row.get(8)?)?,
                    has_code: hit_has_code,
                    source,
                });
            }

            if title_hits.is_empty() {
                return Ok(message_hits);
            }
            if title_hits.len().saturating_add(message_hits.len()) > limit {
                let title_cap = MAX_TITLE_HITS
                    .max(limit.saturating_sub(message_hits.len()))
                    .min(limit)
                    .min(title_hits.len());
                title_hits.truncate(title_cap);
                message_hits.truncate(limit.saturating_sub(title_hits.len()));
            }
            title_hits.extend(message_hits);
            Ok(title_hits)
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
            conn.execute(
                "INSERT INTO conversations_fts(conversations_fts) VALUES('optimize')",
                [],
            )?;
            Ok(())
        })
    }
}

fn optional_text_ref<'a>(value: ValueRef<'a>) -> rusqlite::Result<&'a str> {
    match value {
        ValueRef::Null => Ok(""),
        _ => Ok(value.as_str()?),
    }
}

fn resolve_hit_source_and_snippet(
    match_finder: &MatchFinder,
    content: &str,
    reasoning: &str,
    tool_json: &str,
    attachment_json: &str,
) -> StoreResult<(SearchHitSource, String)> {
    let content_matches = match_finder.find(content)?;
    if !content_matches.is_empty() {
        return Ok((
            SearchHitSource::Content,
            build_highlighted_snippet(content, &content_matches),
        ));
    }

    if !reasoning.is_empty() {
        let reasoning_matches = match_finder.find(reasoning)?;
        if !reasoning_matches.is_empty() {
            return Ok((
                SearchHitSource::Reasoning,
                build_highlighted_snippet(reasoning, &reasoning_matches),
            ));
        }
    }

    if tool_json.len() > 2 && tool_json.trim() != "[]" {
        let tool_text = extract_tool_calls_fts_text(tool_json);
        if !tool_text.is_empty() {
            let tool_matches = match_finder.find(&tool_text)?;
            if !tool_matches.is_empty() {
                return Ok((
                    SearchHitSource::ToolOutput,
                    build_highlighted_snippet(&tool_text, &tool_matches),
                ));
            }
        }
    }

    if attachment_json.len() > 2 && attachment_json.trim() != "[]" {
        let attachment_text = extract_attachments_fts_text(attachment_json);
        if !attachment_text.is_empty() {
            let attachment_matches = match_finder.find(&attachment_text)?;
            if !attachment_matches.is_empty() {
                return Ok((
                    SearchHitSource::Attachment,
                    build_highlighted_snippet(&attachment_text, &attachment_matches),
                ));
            }
        }
    }

    Ok((
        SearchHitSource::Content,
        build_highlighted_snippet(content, &[]),
    ))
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
    let text_start = content.len() - content.trim_start().len();
    if text_start == content.len() {
        return String::new();
    }
    let first = matches.first().cloned().unwrap_or(text_start..text_start);

    // Whole words, when they fit. Only words that can be shown are looked at, because
    // the text can be very long.
    let word_range = |word: &str| {
        let start = word.as_ptr() as usize - content.as_ptr() as usize;
        start..start + word.len()
    };
    let match_word_start = content[..first.start]
        .trim_end_matches(|c: char| !c.is_whitespace())
        .len();
    let mut words: Vec<Range<usize>> = content[..match_word_start]
        .split_whitespace()
        .rev()
        .take(SNIPPET_TOKENS)
        .map(word_range)
        .collect();
    words.reverse();
    let match_word = words.len();
    words.extend(
        content[match_word_start..]
            .split_whitespace()
            .take(SNIPPET_TOKENS)
            .map(word_range),
    );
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
        sanitize_fts_query,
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
    fn marker_characters_in_the_text_are_left_out_of_the_snippet() {
        let content = format!("{SNIPPET_CLOSE} icon {SNIPPET_OPEN} then\n  match  end");
        let start = content.find("match").unwrap();
        assert_eq!(
            build_highlighted_snippet(&content, std::slice::from_ref(&(start..start + 5))),
            format!("icon then {SNIPPET_OPEN}match{SNIPPET_CLOSE} end")
        );
    }
}
