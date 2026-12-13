//! Full-text search over message content using SQLite FTS5.
//!
//! User input is never passed to FTS5 verbatim. [`sanitize_fts_query`] turns it
//! into a conjunction of quoted phrases so operators and punctuation (`"`, `*`,
//! `-`, `:`, `OR`, `NEAR(`, parentheses, …) can never raise an FTS5 syntax error.

use std::time::Instant;

use rusqlite::params;
use shale_core::SearchHit;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::{enum_from_string, from_micros};

/// Marker inserted before a matched term in [`SearchHit::snippet`].
pub const SNIPPET_OPEN: &str = "<mark>";
/// Marker inserted after a matched term in [`SearchHit::snippet`].
pub const SNIPPET_CLOSE: &str = "</mark>";

/// Maximum number of terms honoured in a single query.
const MAX_TERMS: usize = 16;
/// Maximum number of snippet tokens.
const SNIPPET_TOKENS: u32 = 18;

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

        let highlight_terms = extract_highlight_terms(query);

        let hits = self.with_conn(|conn| {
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

fn build_highlighted_snippet(
    content: &str,
    terms: &[String],
    open_tag: &str,
    close_tag: &str,
    max_tokens: usize,
) -> String {
    let words: Vec<&str> = content.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let window = max_tokens.max(1);
    let first_match = words
        .iter()
        .position(|w| {
            let cleaned: String = w
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '_')
                .flat_map(char::to_lowercase)
                .collect();
            !cleaned.is_empty() && word_matches_terms(&cleaned, terms)
        })
        .unwrap_or(0);

    let half = window / 3;
    let start = first_match.saturating_sub(half);
    let end = (start + window).min(words.len());
    let start = end.saturating_sub(window);

    let mut out = String::with_capacity(window * 10);
    if start > 0 {
        out.push('…');
    }
    for (idx, word) in words[start..end].iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let cleaned: String = word
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_')
            .flat_map(char::to_lowercase)
            .collect();
        if !cleaned.is_empty() && word_matches_terms(&cleaned, terms) {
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
    out
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::sanitize_fts_query;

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
}
