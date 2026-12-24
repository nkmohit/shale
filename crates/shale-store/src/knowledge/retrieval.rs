//! SQLite FTS5, CJK substring, and quantized/semantic vector candidate retrieval.

use std::collections::{HashMap, HashSet};

use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use crate::error::{StoreError, StoreResult};

use super::embeddings::{
    cosine_similarity_f32_le, cosine_similarity_quantized, is_cjk, is_stop_word,
    tokenize_with_identifiers,
};
use super::{EMBEDDING_DIM, MAX_OR_TERMS, MIN_SEMANTIC_SIMILARITY, MIN_VECTOR_SIMILARITY};

// ---------------------------------------------------------------------------
// Safe FTS5 OR fallback sanitizer & SQL helpers
// ---------------------------------------------------------------------------

pub(super) fn sanitize_fts_or_query(input: &str) -> Option<String> {
    let terms = fts_or_terms(input);
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

/// Quoted FTS5 terms of `input` without stop words, or with them when the input
/// has nothing else.
pub(super) fn fts_or_terms(input: &str) -> Vec<String> {
    let cleaned: String = input
        .chars()
        .map(|c| if c == '\0' || c.is_control() { ' ' } else { c })
        .collect();

    let mut all_terms: Vec<String> = Vec::new();
    let mut content_terms: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for raw in cleaned.split(|c: char| !c.is_alphanumeric() && c != '_') {
        let trimmed = raw.trim_matches('_');
        if trimmed.is_empty() || !trimmed.chars().any(char::is_alphanumeric) {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if !seen.insert(lower.clone()) {
            continue;
        }
        let escaped = trimmed.replace('"', "\"\"");
        let quoted = format!("\"{escaped}\"");
        if all_terms.len() < MAX_OR_TERMS {
            all_terms.push(quoted.clone());
        }
        if !is_stop_word(&lower) && lower.chars().count() >= 2 && content_terms.len() < MAX_OR_TERMS
        {
            content_terms.push(quoted);
        }
    }

    if content_terms.is_empty() {
        all_terms
    } else {
        content_terms
    }
}

pub(super) struct FtsHitRow {
    pub(super) rowid: i64,
    pub(super) folder_id: String,
    pub(super) relative_path: String,
    pub(super) start_line: usize,
    pub(super) end_line: usize,
    pub(super) content: String,
    pub(super) vector_blob: Vec<u8>,
    pub(super) semantic_vector_blob: Option<Vec<u8>>,
    pub(super) semantic_model: Option<String>,
}

pub(super) struct CandidateChunk {
    pub(super) folder_id: String,
    pub(super) relative_path: String,
    pub(super) start_line: usize,
    pub(super) end_line: usize,
    pub(super) content: String,
    pub(super) fts_rank: Option<usize>,
    pub(super) cosine_sim: f32,
    pub(super) is_semantic: bool,
}

/// Folder filter used when the caller names no folders: only folders enabled by
/// default. An explicit folder list is already the caller's final selection, so
/// it is not narrowed again; a conversation can use a folder that is off by default.
const DEFAULT_FOLDERS_FILTER: &str = " AND kf.enabled = 1";

pub(super) fn run_fts_candidates(
    conn: &rusqlite::Connection,
    fts_expr: &str,
    folder_ids: Option<&[String]>,
    limit: usize,
) -> StoreResult<Vec<FtsHitRow>> {
    let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut sql = String::from(
        "SELECT kc.seq, kc.folder_id, kc.relative_path, kc.start_line, kc.end_line,
                kc.content, kc.vector_blob, kc.semantic_vector_blob, kc.semantic_model
         FROM knowledge_chunks_fts
         JOIN knowledge_chunks kc ON kc.seq = knowledge_chunks_fts.rowid
         JOIN knowledge_folders kf ON kf.id = kc.folder_id
         WHERE knowledge_chunks_fts MATCH ?1",
    );

    let mut bind_values: Vec<SqlValue> = Vec::new();
    bind_values.push(SqlValue::Text(fts_expr.to_owned()));

    if let Some(ids) = folder_ids {
        sql.push_str(" AND kf.id IN (");
        for (idx, id) in ids.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            let param_num = idx + 2;
            sql.push('?');
            sql.push_str(&param_num.to_string());
            bind_values.push(SqlValue::Text(id.clone()));
        }
        sql.push(')');
    } else {
        sql.push_str(DEFAULT_FOLDERS_FILTER);
    }

    let limit_param = bind_values.len() + 1;
    sql.push_str(" ORDER BY knowledge_chunks_fts.rank ASC LIMIT ?");
    sql.push_str(&limit_param.to_string());
    bind_values.push(SqlValue::Integer(limit_sql));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(bind_values), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Vec<u8>>(6)?,
                r.get::<_, Option<Vec<u8>>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(rows
        .into_iter()
        .map(
            |(
                rowid,
                folder_id,
                relative_path,
                start_line,
                end_line,
                content,
                vector_blob,
                semantic_vector_blob,
                semantic_model,
            )| FtsHitRow {
                rowid,
                folder_id,
                relative_path,
                start_line: usize::try_from(start_line).unwrap_or(1),
                end_line: usize::try_from(end_line).unwrap_or(1),
                content,
                vector_blob,
                semantic_vector_blob,
                semantic_model,
            },
        )
        .collect())
}

pub(super) fn extract_cjk_query_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    for raw in query.split(|c: char| !is_cjk(c)) {
        if raw.is_empty() {
            continue;
        }
        if seen.insert(raw.to_owned()) {
            terms.push(raw.to_owned());
            if terms.len() >= MAX_OR_TERMS {
                break;
            }
        }
    }
    terms
}

pub(super) fn run_cjk_substring_candidates(
    conn: &rusqlite::Connection,
    cjk_terms: &[String],
    folder_ids: Option<&[String]>,
    limit: usize,
) -> StoreResult<Vec<FtsHitRow>> {
    if cjk_terms.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut bind_values: Vec<SqlValue> = Vec::with_capacity(cjk_terms.len() + 4);
    for term in cjk_terms {
        bind_values.push(SqlValue::Text(term.clone()));
    }

    let mut score_expr = String::new();
    let mut where_expr = String::new();
    for idx in 0..cjk_terms.len() {
        let p = idx + 1;
        if idx > 0 {
            score_expr.push_str(" + ");
            where_expr.push_str(" OR ");
        }
        score_expr.push_str(&format!(
            "(CASE WHEN instr(kc.content, ?{p}) > 0 OR instr(kc.relative_path, ?{p}) > 0 THEN 1 ELSE 0 END)"
        ));
        where_expr.push_str(&format!(
            "instr(kc.content, ?{p}) > 0 OR instr(kc.relative_path, ?{p}) > 0"
        ));
    }

    let mut sql = format!(
        "SELECT kc.seq, kc.folder_id, kc.relative_path, kc.start_line, kc.end_line,
                kc.content, kc.vector_blob, kc.semantic_vector_blob, kc.semantic_model,
                ({score_expr}) AS match_hits
         FROM knowledge_chunks kc
         JOIN knowledge_folders kf ON kf.id = kc.folder_id
         WHERE ({where_expr})"
    );

    if let Some(ids) = folder_ids {
        sql.push_str(" AND kf.id IN (");
        for (idx, id) in ids.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            let param_num = bind_values.len() + 1;
            sql.push('?');
            sql.push_str(&param_num.to_string());
            bind_values.push(SqlValue::Text(id.clone()));
        }
        sql.push(')');
    } else {
        sql.push_str(DEFAULT_FOLDERS_FILTER);
    }

    let limit_param = bind_values.len() + 1;
    sql.push_str(" ORDER BY match_hits DESC, kc.seq ASC LIMIT ?");
    sql.push_str(&limit_param.to_string());
    bind_values.push(SqlValue::Integer(limit_sql));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(bind_values), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Vec<u8>>(6)?,
                r.get::<_, Option<Vec<u8>>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(rows
        .into_iter()
        .map(
            |(
                rowid,
                folder_id,
                relative_path,
                start_line,
                end_line,
                content,
                vector_blob,
                semantic_vector_blob,
                semantic_model,
            )| FtsHitRow {
                rowid,
                folder_id,
                relative_path,
                start_line: usize::try_from(start_line).unwrap_or(1),
                end_line: usize::try_from(end_line).unwrap_or(1),
                content,
                vector_blob,
                semantic_vector_blob,
                semantic_model,
            },
        )
        .collect())
}

/// The searched folders in the order in which the scans below visit them: by id
/// when folders are named, otherwise all enabled ones by name.
pub(super) fn searched_folder_ids(
    conn: &rusqlite::Connection,
    folder_ids: Option<&[String]>,
) -> StoreResult<Vec<String>> {
    if let Some(ids) = folder_ids {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        return Ok(ids);
    }
    let sql = format!(
        "SELECT kf.id FROM knowledge_folders kf WHERE 1 = 1{DEFAULT_FOLDERS_FILTER} ORDER BY kf.name, kf.rowid"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let ids = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

pub(super) fn count_eligible_chunks(
    conn: &rusqlite::Connection,
    folder_ids: Option<&[String]>,
) -> StoreResult<i64> {
    let mut sql =
        String::from("SELECT COALESCE(SUM(chunk_count), 0) FROM knowledge_folders kf WHERE 1 = 1");
    let mut bind_values: Vec<SqlValue> = Vec::new();
    if let Some(ids) = folder_ids {
        sql.push_str(" AND kf.id IN (");
        for (idx, id) in ids.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            let param_num = idx + 1;
            sql.push('?');
            sql.push_str(&param_num.to_string());
            bind_values.push(SqlValue::Text(id.clone()));
        }
        sql.push(')');
    } else {
        sql.push_str(DEFAULT_FOLDERS_FILTER);
    }
    let total: i64 = conn.query_row(&sql, params_from_iter(bind_values), |r| r.get(0))?;
    Ok(total)
}

pub(super) fn count_eligible_semantic_chunks(
    conn: &rusqlite::Connection,
    folder_ids: Option<&[String]>,
    model_id: &str,
    expected_blob_len: Option<usize>,
) -> StoreResult<i64> {
    let mut sql = String::from(
        "SELECT COUNT(*)
         FROM knowledge_chunks kc
         JOIN knowledge_folders kf ON kf.id = kc.folder_id
         WHERE kc.semantic_model = ?1
           AND kc.semantic_vector_blob IS NOT NULL",
    );
    let mut bind_values: Vec<SqlValue> = Vec::new();
    bind_values.push(SqlValue::Text(model_id.to_owned()));
    if let Some(blob_len) = expected_blob_len {
        let param_num = bind_values.len() + 1;
        sql.push_str(" AND length(kc.semantic_vector_blob) = ?");
        sql.push_str(&param_num.to_string());
        bind_values.push(SqlValue::Integer(
            i64::try_from(blob_len).unwrap_or(i64::MAX),
        ));
    }
    if let Some(ids) = folder_ids {
        sql.push_str(" AND kf.id IN (");
        for (idx, id) in ids.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            let param_num = bind_values.len() + 1;
            sql.push('?');
            sql.push_str(&param_num.to_string());
            bind_values.push(SqlValue::Text(id.clone()));
        }
        sql.push(')');
    } else {
        sql.push_str(DEFAULT_FOLDERS_FILTER);
    }
    let total: i64 = conn.query_row(&sql, params_from_iter(bind_values), |r| r.get(0))?;
    Ok(total)
}

/// Compares the query with at most `max_scan` neural vectors read from SQLite.
/// Returns the best `top_n` and the number of vectors compared.
pub(super) fn scan_semantic_vector_candidates(
    conn: &rusqlite::Connection,
    query_unit: &[f32],
    model_id: &str,
    folder_ids: Option<&[String]>,
    top_n: usize,
    max_scan: i64,
) -> StoreResult<(Vec<(i64, f32)>, i64)> {
    let mut sql = String::from(
        "SELECT kc.seq, kc.semantic_vector_blob
         FROM knowledge_chunks kc
         JOIN knowledge_folders kf ON kf.id = kc.folder_id
         WHERE kc.semantic_model = ?1
           AND kc.semantic_vector_blob IS NOT NULL",
    );
    let mut bind_values: Vec<SqlValue> = Vec::new();
    bind_values.push(SqlValue::Text(model_id.to_owned()));
    if let Some(ids) = folder_ids {
        sql.push_str(" AND kf.id IN (");
        for (idx, id) in ids.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            let param_num = bind_values.len() + 1;
            sql.push('?');
            sql.push_str(&param_num.to_string());
            bind_values.push(SqlValue::Text(id.clone()));
        }
        sql.push(')');
    } else {
        sql.push_str(DEFAULT_FOLDERS_FILTER);
    }
    let limit_param = bind_values.len() + 1;
    sql.push_str(" LIMIT ?");
    sql.push_str(&limit_param.to_string());
    bind_values.push(SqlValue::Integer(max_scan));

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_values))?;

    let mut top: Vec<(i64, f32)> = Vec::with_capacity(top_n.saturating_add(1));
    let mut min_kept = MIN_SEMANTIC_SIMILARITY;
    let mut compared = 0;

    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let blob = row
            .get_ref(1)?
            .as_blob_or_null()
            .map_err(|e| StoreError::corrupt("knowledge chunk semantic_vector_blob", e))?;
        let Some(blob) = blob else { continue };
        if blob.len() == size_of_val(query_unit) {
            compared += 1;
        }
        let Some(sim) = cosine_similarity_f32_le(query_unit, blob) else {
            continue;
        };
        if sim < min_kept {
            continue;
        }
        top.push((rowid, sim));
        if top.len() > top_n.saturating_mul(2) {
            top.sort_by(|a, b| b.1.total_cmp(&a.1));
            top.truncate(top_n);
            if let Some(&(_, lowest)) = top.last() {
                min_kept = lowest.max(MIN_SEMANTIC_SIMILARITY);
            }
        }
    }

    top.sort_by(|a, b| b.1.total_cmp(&a.1));
    top.truncate(top_n);
    Ok((top, compared))
}

/// Compares the query with at most `max_scan` feature-hashed vectors read from
/// SQLite. Returns the best `top_n` and the number of vectors compared.
pub(super) fn scan_vector_candidates(
    conn: &rusqlite::Connection,
    query_vec: &[f32; EMBEDDING_DIM],
    folder_ids: Option<&[String]>,
    top_n: usize,
    max_scan: i64,
) -> StoreResult<(Vec<(i64, f32)>, i64)> {
    let mut sql = String::from(
        "SELECT kc.seq, kc.vector_blob
         FROM knowledge_chunks kc
         JOIN knowledge_folders kf ON kf.id = kc.folder_id
         WHERE 1 = 1",
    );
    let mut bind_values: Vec<SqlValue> = Vec::new();
    if let Some(ids) = folder_ids {
        sql.push_str(" AND kf.id IN (");
        for (idx, id) in ids.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            let param_num = idx + 1;
            sql.push('?');
            sql.push_str(&param_num.to_string());
            bind_values.push(SqlValue::Text(id.clone()));
        }
        sql.push(')');
    } else {
        sql.push_str(DEFAULT_FOLDERS_FILTER);
    }
    let limit_param = bind_values.len() + 1;
    sql.push_str(" LIMIT ?");
    sql.push_str(&limit_param.to_string());
    bind_values.push(SqlValue::Integer(max_scan));

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_values))?;

    let mut top: Vec<(i64, f32)> = Vec::with_capacity(top_n.saturating_add(1));
    let mut min_kept = MIN_VECTOR_SIMILARITY;
    let mut compared = 0;

    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let blob = row
            .get_ref(1)?
            .as_blob_or_null()
            .map_err(|e| StoreError::corrupt("knowledge chunk vector_blob", e))?;
        let Some(blob) = blob else { continue };
        let sim = cosine_similarity_quantized(query_vec, blob);
        compared += 1;
        if sim < min_kept {
            continue;
        }
        top.push((rowid, sim));
        if top.len() > top_n.saturating_mul(2) {
            top.sort_by(|a, b| b.1.total_cmp(&a.1));
            top.truncate(top_n);
            if let Some(&(_, lowest)) = top.last() {
                min_kept = lowest.max(MIN_VECTOR_SIMILARITY);
            }
        }
    }

    top.sort_by(|a, b| b.1.total_cmp(&a.1));
    top.truncate(top_n);
    Ok((top, compared))
}

pub(super) fn fetch_chunks_by_rowids(
    conn: &rusqlite::Connection,
    rowids: &[(i64, f32)],
    is_semantic: bool,
) -> StoreResult<Vec<(i64, CandidateChunk)>> {
    if rowids.is_empty() {
        return Ok(Vec::new());
    }
    let sim_by_rowid: HashMap<i64, f32> = rowids.iter().copied().collect();
    let mut sql = String::from(
        "SELECT seq, folder_id, relative_path, start_line, end_line, content
         FROM knowledge_chunks
         WHERE seq IN (",
    );
    let mut bind_values: Vec<SqlValue> = Vec::with_capacity(rowids.len());
    for (idx, &(rowid, _)) in rowids.iter().enumerate() {
        if idx > 0 {
            sql.push_str(", ");
        }
        let param_num = idx + 1;
        sql.push('?');
        sql.push_str(&param_num.to_string());
        bind_values.push(SqlValue::Integer(rowid));
    }
    sql.push(')');

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(bind_values), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(rows
        .into_iter()
        .map(
            |(rowid, folder_id, relative_path, start_line, end_line, content)| {
                let cosine_sim = sim_by_rowid.get(&rowid).copied().unwrap_or(0.0);
                (
                    rowid,
                    CandidateChunk {
                        folder_id,
                        relative_path,
                        start_line: usize::try_from(start_line).unwrap_or(1),
                        end_line: usize::try_from(end_line).unwrap_or(1),
                        content,
                        fts_rank: None,
                        cosine_sim,
                        is_semantic,
                    },
                )
            },
        )
        .collect())
}

// ---------------------------------------------------------------------------
// Lexical-evidence gate for pure lexical-vector candidates
// ---------------------------------------------------------------------------

/// Maximum token length (in Unicode scalar values) eligible for fuzzy typo
/// matching. Longer opaque blobs (e.g. minified code or base64 runs) still
/// match via exact token equality or prefix matching while keeping lexical
/// gating tightly bounded.
const MAX_TYPO_TOKEN_CHARS: usize = 128;

pub(super) struct QueryLexicalTerm {
    token: String,
    chars: Vec<char>,
    has_cjk: bool,
    has_ascii_digit: bool,
}

/// Extracts deduplicated non-stop-word lexical tokens from `query` using the
/// identifier-aware tokenizer (`camelCase`, `snake_case`, and CJK script runs)
/// for gating pure lexical-vector hits.
pub(super) fn extract_lexical_evidence_terms(query: &str) -> Vec<QueryLexicalTerm> {
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    for tok in tokenize_with_identifiers(query) {
        if is_stop_word(&tok) || !seen.insert(tok.clone()) {
            continue;
        }
        let chars: Vec<char> = tok.chars().collect();
        let has_cjk = chars.iter().any(|&c| is_cjk(c));
        let has_ascii_digit = chars.iter().any(char::is_ascii_digit);
        terms.push(QueryLexicalTerm {
            token: tok,
            chars,
            has_cjk,
            has_ascii_digit,
        });
    }
    terms
}

/// Returns `true` when at least one non-stop query token has direct lexical
/// evidence in `relative_path` or `content`:
/// - an exact identifier sub-token match (`camelCase`/`snake_case` splits),
/// - a CJK bigram or single-character match,
/// - a `>= 5`-char alphabetic prefix match covering at least half of the longer
///   token (e.g. `"authenticat"` -> `"authentication"`), or
/// - a banded Optimal String Alignment (Damerau-Levenshtein) typo match
///   (`<= 1` edit for `6..=8` chars, `<= 2` edits for `9..=128` chars, sharing
///   the same leading character, e.g. `"quantizaton"` -> `"quantization"`).
///
/// This prevents 256-dim character-trigram hash collisions on unrelated prose
/// from admitting false-positive citations on out-of-domain queries when FTS5
/// returns zero matches.
pub(super) fn has_lexical_vector_evidence(
    query_terms: &[QueryLexicalTerm],
    relative_path: &str,
    content: &str,
) -> bool {
    if query_terms.is_empty() {
        return false;
    }

    let path_tokens = tokenize_with_identifiers(relative_path);
    let content_tokens = tokenize_with_identifiers(content);
    let mut seen_doc_tokens: HashSet<&str> = HashSet::new();
    for doc_tok in path_tokens.iter().chain(content_tokens.iter()) {
        if is_stop_word(doc_tok) || !seen_doc_tokens.insert(doc_tok.as_str()) {
            continue;
        }
        let doc_chars: Vec<char> = doc_tok.chars().collect();
        let doc_has_cjk = doc_chars.iter().any(|&c| is_cjk(c));
        let doc_has_ascii_digit = doc_chars.iter().any(char::is_ascii_digit);

        if query_terms.iter().any(|q| {
            lexical_token_matches(q, doc_tok, &doc_chars, doc_has_cjk, doc_has_ascii_digit)
        }) {
            return true;
        }
    }
    false
}

fn lexical_token_matches(
    q: &QueryLexicalTerm,
    doc_tok: &str,
    doc_chars: &[char],
    doc_has_cjk: bool,
    doc_has_ascii_digit: bool,
) -> bool {
    if q.token == doc_tok {
        return true;
    }

    if q.has_cjk {
        if !doc_has_cjk {
            return false;
        }
        if q.chars.len() == 1 {
            return doc_tok.contains(q.chars[0]);
        }
        if doc_tok.contains(q.token.as_str()) {
            return true;
        }
        let mut bigram = String::with_capacity(8);
        for win in q.chars.windows(2) {
            bigram.clear();
            bigram.push(win[0]);
            bigram.push(win[1]);
            if doc_tok.contains(bigram.as_str()) {
                return true;
            }
        }
        return false;
    }
    if doc_has_cjk {
        return false;
    }

    // Avoid numeric prefix or fuzzy false positives (e.g. "2024" vs "20240").
    if q.has_ascii_digit || doc_has_ascii_digit {
        return false;
    }

    let q_len = q.chars.len();
    let d_len = doc_chars.len();
    let min_len = q_len.min(d_len);
    let max_len = q_len.max(d_len);

    // Prefix / morphological stem match (requires >= 5 chars and >= 50% length
    // coverage so short generic words like "mode" do not match "modern").
    if min_len >= 5
        && min_len * 2 >= max_len
        && (doc_tok.starts_with(q.token.as_str()) || q.token.starts_with(doc_tok))
    {
        return true;
    }

    // Banded Optimal String Alignment (Damerau-Levenshtein) typo tolerance for
    // words sharing the same initial character, capped at `MAX_TYPO_TOKEN_CHARS`
    // to skip fuzzy matching on giant opaque/minified tokens.
    if min_len >= 6 && max_len <= MAX_TYPO_TOKEN_CHARS && q.chars[0] == doc_chars[0] {
        let max_edits = if min_len >= 9 { 2 } else { 1 };
        if q_len.abs_diff(d_len) <= max_edits && osa_distance_within(&q.chars, doc_chars, max_edits)
        {
            return true;
        }
    }

    false
}

/// Returns `true` when the Optimal String Alignment (restricted Damerau-Levenshtein)
/// distance between `a` and `b` is at most `max_edits`.
///
/// Restricts DP evaluation to the diagonal band `|i - j| <= max_edits` in
/// `O(L * max_edits)` time and `O(max_edits)` space while preserving exact
/// adjacent-transposition semantics (a transposition `(i - 2, j - 2) -> (i, j)`
/// remains on the same diagonal `j - i`).
fn osa_distance_within(a: &[char], b: &[char], max_edits: usize) -> bool {
    let m = a.len();
    let n = b.len();
    if m.abs_diff(n) > max_edits {
        return false;
    }
    if m == 0 || n == 0 {
        return m.max(n) <= max_edits;
    }
    if max_edits == 0 {
        return a == b;
    }

    let inf = max_edits.saturating_add(1);
    let band = max_edits.saturating_mul(2).saturating_add(1);

    // Stack-allocated fast path for the production edit budgets (1 and 2).
    if max_edits <= 2 {
        let mut prev2 = [inf; 5];
        let mut prev1 = [inf; 5];
        let mut curr = [inf; 5];
        osa_distance_within_banded(
            a,
            b,
            max_edits,
            inf,
            &mut prev2[..band],
            &mut prev1[..band],
            &mut curr[..band],
        )
    } else {
        let mut prev2 = vec![inf; band];
        let mut prev1 = vec![inf; band];
        let mut curr = vec![inf; band];
        osa_distance_within_banded(a, b, max_edits, inf, &mut prev2, &mut prev1, &mut curr)
    }
}

fn osa_distance_within_banded<'a>(
    a: &[char],
    b: &[char],
    max_edits: usize,
    inf: usize,
    mut prev2: &'a mut [usize],
    mut prev1: &'a mut [usize],
    mut curr: &'a mut [usize],
) -> bool {
    let m = a.len();
    let n = b.len();
    let band = prev1.len();

    // Row i = 0: slot `idx = j + max_edits` represents column `j`.
    for j in 0..=n.min(max_edits) {
        prev1[max_edits + j] = j;
    }

    for i in 1..=m {
        let mut row_min = inf;
        for idx in 0..band {
            let shifted = i + idx;
            if shifted < max_edits {
                curr[idx] = inf;
                continue;
            }
            let j = shifted - max_edits;
            if j > n {
                curr[idx] = inf;
                continue;
            }
            if j == 0 {
                let val = i.min(inf);
                curr[idx] = val;
                row_min = row_min.min(val);
                continue;
            }

            // Diagonal-offset transitions at row `i`, slot `idx` (`j = i + idx - max_edits`):
            // - deletion      (i - 1, j)     -> prev1[idx + 1]
            // - insertion     (i, j - 1)     -> curr[idx - 1]
            // - substitution  (i - 1, j - 1) -> prev1[idx]
            // - transposition (i - 2, j - 2) -> prev2[idx]
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let del = if idx + 1 < band {
                prev1[idx + 1].saturating_add(1)
            } else {
                inf
            };
            let ins = if idx > 0 {
                curr[idx - 1].saturating_add(1)
            } else {
                inf
            };
            let sub = prev1[idx].saturating_add(cost);
            let mut best = del.min(ins).min(sub);

            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(prev2[idx].saturating_add(1));
            }

            let capped = best.min(inf);
            curr[idx] = capped;
            row_min = row_min.min(capped);
        }

        if row_min > max_edits {
            return false;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }

    let final_idx = n + max_edits - m;
    prev1[final_idx] <= max_edits
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn reference_full_osa(a: &[char], b: &[char]) -> usize {
        let m = a.len();
        let n = b.len();
        let mut dp = vec![vec![0usize; n + 1]; m + 1];
        for (i, row) in dp.iter_mut().enumerate() {
            row[0] = i;
        }
        for (j, cell) in dp[0].iter_mut().enumerate() {
            *cell = j;
        }
        for i in 1..=m {
            for j in 1..=n {
                let cost = usize::from(a[i - 1] != b[j - 1]);
                let mut best = (dp[i - 1][j] + 1)
                    .min(dp[i][j - 1] + 1)
                    .min(dp[i - 1][j - 1] + cost);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    best = best.min(dp[i - 2][j - 2] + 1);
                }
                dp[i][j] = best;
            }
        }
        dp[m][n]
    }

    #[test]
    fn lexical_evidence_accepts_subtokens_prefixes_typos_and_cjk() {
        // camelCase sub-token match
        let q = extract_lexical_evidence_terms("HybridScore");
        assert!(has_lexical_vector_evidence(
            &q,
            "src/scorer.rs",
            "pub fn computeHybridScore() {}"
        ));

        // Morphological / prefix match
        let q = extract_lexical_evidence_terms("authenticat cryptograph");
        assert!(has_lexical_vector_evidence(
            &q,
            "src/auth.rs",
            "Cryptographic signature validation for authentication"
        ));

        // Single-char omission & adjacent transposition typos
        let q = extract_lexical_evidence_terms("quantizaton");
        assert!(has_lexical_vector_evidence(
            &q,
            "src/scorer.rs",
            "Applies reciprocal rank fusion and trigram quantization"
        ));
        let q = extract_lexical_evidence_terms("keychian");
        assert!(has_lexical_vector_evidence(
            &q,
            "docs/keychain_storage.md",
            "OS Keychain credential storage"
        ));

        // CJK bigram match
        let q = extract_lexical_evidence_terms("検索");
        assert!(has_lexical_vector_evidence(
            &q,
            "i18n/ja_search.md",
            "日本語フルテキスト検索ガイド"
        ));
    }

    #[test]
    fn lexical_evidence_rejects_unrelated_prose_and_suffix_collisions() {
        let q1 =
            extract_lexical_evidence_terms("sourdough bread fermentation hydration temperature");
        assert!(!has_lexical_vector_evidence(
            &q1,
            "docs/ssrf_protection.md",
            "Verification isolation architecture conversation notarization"
        ));

        // Suffix-sharing unrelated words ("descent" vs "quiescent") must not match.
        let q2 = extract_lexical_evidence_terms("apollo lunar module descent propulsion telemetry");
        assert!(!has_lexical_vector_evidence(
            &q2,
            "ops/backup_restore.md",
            "Quiescent Profile Backup transactional integrity"
        ));

        // Short generic prefix ("mode" vs "modern") and numeric near-misses must not match.
        let q3 = extract_lexical_evidence_terms("modern 100001");
        assert!(!has_lexical_vector_evidence(
            &q3,
            "docs/sqlite_wal.md",
            "SQLite WAL mode with busy_timeout 100000"
        ));

        // Stop-words-only queries carry no lexical evidence.
        let q4 = extract_lexical_evidence_terms("how is the and of");
        assert!(q4.is_empty());
        assert!(!has_lexical_vector_evidence(
            &q4,
            "docs/sqlite_wal.md",
            "how is the and of"
        ));
    }

    #[test]
    fn banded_osa_matches_full_matrix_osa_including_transpositions() {
        let pairs = [
            ("", ""),
            ("", "a"),
            ("", "ab"),
            ("a", "b"),
            ("ab", "ba"),
            ("abc", "acb"),
            ("abcd", "badc"),
            ("ca", "abc"),
            ("xba", "ab"),
            ("ab", "xba"),
            ("keychain", "keychian"),
            ("quantization", "quantizaton"),
            ("quantization", "qunatizatoin"),
            ("authentication", "authenitcation"),
            ("authentication", "authenitcatino"),
            ("authentication", "authenitcatxyz"),
            ("abcdef", "azcdef"),
            ("abcdef", "azcdxf"),
            ("abcdef", "abcfed"),
            ("kitten", "sitting"),
        ];

        for (lhs, rhs) in pairs {
            let a: Vec<char> = lhs.chars().collect();
            let b: Vec<char> = rhs.chars().collect();
            let exact = reference_full_osa(&a, &b);
            for max_edits in 0..=3 {
                assert_eq!(
                    osa_distance_within(&a, &b, max_edits),
                    exact <= max_edits,
                    "mismatch for ({lhs:?}, {rhs:?}) with max_edits={max_edits} (exact={exact})"
                );
                assert_eq!(
                    osa_distance_within(&b, &a, max_edits),
                    exact <= max_edits,
                    "symmetry mismatch for ({rhs:?}, {lhs:?}) with max_edits={max_edits} (exact={exact})"
                );
            }
        }
    }

    #[test]
    fn banded_osa_handles_long_near_matches_rejections_and_dense_candidates_fast() {
        // Long near-match (7,000 'a' + 'b' vs 7,000 'a' + 'c'): neither token is
        // a prefix of the other, so an unbanded DP computes ~49M cells.
        let mut long_b = vec!['a'; 7_000];
        long_b.push('b');
        let mut long_c = vec!['a'; 7_000];
        long_c.push('c');

        // Long transposition near-match at the tail.
        let mut long_bc = vec!['a'; 7_000];
        long_bc.extend(['b', 'c']);
        let mut long_cb = vec!['a'; 7_000];
        long_cb.extend(['c', 'b']);

        // Long rejection (3 substitutions at the tail, exceeding max_edits = 2).
        let mut long_bbb = vec!['a'; 7_000];
        long_bbb.extend(['b', 'b', 'b']);
        let mut long_ccc = vec!['a'; 7_000];
        long_ccc.extend(['c', 'c', 'c']);

        assert!(osa_distance_within(&long_b, &long_c, 1));
        assert!(osa_distance_within(&long_b, &long_c, 2));
        assert!(osa_distance_within(&long_bc, &long_cb, 1));
        assert!(!osa_distance_within(&long_bbb, &long_ccc, 2));

        // Simulate 30 fallback candidates (top_k = 5 -> vec_limit = 30) evaluated
        // on long near-matches and rejections; O(L * k) stays in low milliseconds.
        let started = Instant::now();
        for _ in 0..30 {
            assert!(osa_distance_within(&long_b, &long_c, 2));
            assert!(osa_distance_within(&long_bc, &long_cb, 2));
            assert!(!osa_distance_within(&long_bbb, &long_ccc, 2));
        }
        let osa_elapsed = started.elapsed();
        assert!(
            osa_elapsed.as_secs() < 2,
            "banded OSA on 90x 7k-char checks should be linear, took {osa_elapsed:?}"
        );

        // Tokens within MAX_TYPO_TOKEN_CHARS still get typo-matched via the gate.
        let near_query_str = format!("{}bc", "a".repeat(100));
        let near_doc_str = format!("{}cb", "a".repeat(100));
        let near_terms = extract_lexical_evidence_terms(&near_query_str);
        assert!(has_lexical_vector_evidence(
            &near_terms,
            "src/long_ident.rs",
            &near_doc_str
        ));

        // Dense/long opaque tokens exceeding MAX_TYPO_TOKEN_CHARS skip fuzzy typo
        // matching (still matching on exact equality) and remain fast across 30 chunks.
        let huge_query_str = format!("{}b", "a".repeat(7_000));
        let huge_doc_str = format!("{}c", "a".repeat(7_000));
        let huge_terms = extract_lexical_evidence_terms(&huge_query_str);
        let dense_started = Instant::now();
        for _ in 0..30 {
            assert!(!has_lexical_vector_evidence(
                &huge_terms,
                "minified/bundle.js",
                &huge_doc_str
            ));
        }
        assert!(has_lexical_vector_evidence(
            &huge_terms,
            "minified/bundle.js",
            &huge_query_str
        ));
        let dense_elapsed = dense_started.elapsed();
        assert!(
            dense_elapsed.as_secs() < 2,
            "lexical gate on 30x 7k-char dense candidates took too long: {dense_elapsed:?}"
        );

        // Dense chunk of 100 unique 64-char tokens sharing the same leading char
        // (all within MAX_TYPO_TOKEN_CHARS so banded OSA runs on every pair) across
        // 30 fallback candidates must also complete rapidly.
        let dense_doc: String = (0..100)
            .map(|i| {
                let c1 = char::from(b'a' + (i / 26) as u8);
                let c2 = char::from(b'a' + (i % 26) as u8);
                format!("a{}{c1}{c2}zzz", "m".repeat(58))
            })
            .collect::<Vec<_>>()
            .join(" ");
        let dense_query = format!("a{}yyy", "m".repeat(60));
        let dense_query_terms = extract_lexical_evidence_terms(&dense_query);
        let dense_multi_started = Instant::now();
        for _ in 0..30 {
            assert!(!has_lexical_vector_evidence(
                &dense_query_terms,
                "src/dense.txt",
                &dense_doc
            ));
        }
        let dense_multi_elapsed = dense_multi_started.elapsed();
        assert!(
            dense_multi_elapsed.as_secs() < 2,
            "lexical gate on 30x dense 100-token chunks took too long: {dense_multi_elapsed:?}"
        );
    }
}
