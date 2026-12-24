//! Decides which lexical hits say something specific about the query.
//!
//! In semantic mode every BM25 hit also has a neural similarity, so plain
//! Reciprocal Rank Fusion pays it twice, while a chunk found only by meaning is
//! paid once. That is right for a chunk that holds the exact name or number the
//! user asked about, and wrong for one that merely contains "app". No word list
//! can tell the two apart in every language, so this counts how many indexed
//! chunks a word appears in.

use std::collections::HashSet;

use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use crate::error::StoreResult;

use super::embeddings::is_cjk;
use super::retrieval::{count_eligible_chunks, extract_cjk_query_terms, fts_or_terms};
use super::{MAX_RARE_MATCHES, MIN_RARE_MATCHES, RARE_MATCH_DIVISOR};

/// Returns the rowids of searched chunks that match something distinctive in
/// `query`: a code name, a word that few chunks contain, the only word of the
/// query, or the whole query (`strict_fts`) when few chunks satisfy it.
pub(super) fn distinctive_match_rowids(
    conn: &rusqlite::Connection,
    query: &str,
    strict_fts: Option<&str>,
    folder_ids: Option<&[String]>,
) -> StoreResult<HashSet<i64>> {
    let rare_limit = (count_eligible_chunks(conn, folder_ids)? / RARE_MATCH_DIVISOR)
        .clamp(MIN_RARE_MATCHES, MAX_RARE_MATCHES);
    let cjk_terms = extract_cjk_query_terms(query);
    // FTS5 stores an unspaced CJK sentence as one token, so its counts make
    // common CJK words look rare. The substring search counts those instead.
    let mut word_terms = fts_or_terms(query);
    word_terms.retain(|term| !term.chars().any(is_cjk));
    // A query of one word asks for exactly that word, however common it is.
    let is_single_word = word_terms.len() + cjk_terms.len() == 1;

    let mut distinctive = HashSet::new();
    for term in word_terms {
        let limit = (!is_single_word && !is_code_name(&term)).then_some(rare_limit);
        distinctive.extend(matching_rowids(conn, FTS_MATCH, &term, folder_ids, limit)?);
    }
    for term in &cjk_terms {
        let limit = (!is_single_word).then_some(rare_limit);
        let rows = matching_rowids(conn, SUBSTRING_MATCH, term, folder_ids, limit)?;
        distinctive.extend(rows);
    }
    if cjk_terms.is_empty()
        && let Some(whole_query) = strict_fts
    {
        let rows = matching_rowids(conn, FTS_MATCH, whole_query, folder_ids, Some(rare_limit))?;
        distinctive.extend(rows);
    }
    Ok(distinctive)
}

/// `snake_case` and `camelCase` words name one exact thing, however many chunks
/// mention it.
fn is_code_name(term: &str) -> bool {
    term.contains('_')
        || term
            .chars()
            .zip(term.chars().skip(1))
            .any(|(left, right)| left.is_lowercase() && right.is_uppercase())
}

const FTS_MATCH: &str = "knowledge_chunks_fts
     JOIN knowledge_chunks kc ON kc.seq = knowledge_chunks_fts.rowid
     JOIN knowledge_folders kf ON kf.id = kc.folder_id
     WHERE knowledge_chunks_fts MATCH ?1";
const SUBSTRING_MATCH: &str = "knowledge_chunks kc
     JOIN knowledge_folders kf ON kf.id = kc.folder_id
     WHERE (instr(kc.content, ?1) > 0 OR instr(kc.relative_path, ?1) > 0)";

/// Rowids of searched chunks that match `term`, or nothing when there are more
/// than `limit`. Reading stops there, so common words stay cheap.
///
/// Named folders are not checked for `enabled` again. The candidate queries
/// decide which folders a search may return; this only counts matches in them.
fn matching_rowids(
    conn: &rusqlite::Connection,
    source: &str,
    term: &str,
    folder_ids: Option<&[String]>,
    limit: Option<i64>,
) -> StoreResult<Vec<i64>> {
    let mut bind_values = vec![SqlValue::Text(term.to_owned())];
    let mut sql = format!("SELECT kc.seq FROM {source}");
    if let Some(ids) = folder_ids {
        let placeholders = vec!["?"; ids.len()].join(", ");
        sql.push_str(&format!(" AND kc.folder_id IN ({placeholders})"));
        bind_values.extend(ids.iter().cloned().map(SqlValue::Text));
    } else {
        sql.push_str(" AND kf.enabled = 1");
    }
    if let Some(limit) = limit {
        sql.push_str(" LIMIT ?");
        bind_values.push(SqlValue::Integer(limit + 1));
    }

    let mut stmt = conn.prepare(&sql)?;
    let rowids = stmt
        .query_map(params_from_iter(bind_values), |row| row.get(0))?
        .collect::<Result<Vec<i64>, _>>()?;
    let is_common = limit.is_some_and(|limit| rowids.len() as i64 > limit);
    Ok(if is_common { Vec::new() } else { rowids })
}
