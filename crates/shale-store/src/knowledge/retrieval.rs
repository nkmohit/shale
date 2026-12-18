//! SQLite FTS5, CJK substring, and quantized/semantic vector candidate retrieval.

use std::collections::{HashMap, HashSet};

use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use crate::error::{StoreError, StoreResult};

use super::embeddings::{
    cosine_similarity_f32_le, cosine_similarity_quantized, is_cjk, is_stop_word,
};
use super::{EMBEDDING_DIM, MAX_OR_TERMS, MIN_SEMANTIC_SIMILARITY, MIN_VECTOR_SIMILARITY};

// ---------------------------------------------------------------------------
// Safe FTS5 OR fallback sanitizer & SQL helpers
// ---------------------------------------------------------------------------

pub(super) fn sanitize_fts_or_query(input: &str) -> Option<String> {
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

    let chosen = if content_terms.is_empty() {
        all_terms
    } else {
        content_terms
    };
    if chosen.is_empty() {
        None
    } else {
        Some(chosen.join(" OR "))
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
         WHERE knowledge_chunks_fts MATCH ?1
           AND kf.enabled = 1",
    );

    let mut bind_values: Vec<SqlValue> = Vec::new();
    bind_values.push(SqlValue::Text(fts_expr.to_owned()));

    if let Some(ids) = folder_ids {
        sql.push_str(" AND kc.folder_id IN (");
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
         WHERE kf.enabled = 1
           AND ({where_expr})"
    );

    if let Some(ids) = folder_ids {
        sql.push_str(" AND kc.folder_id IN (");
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

pub(super) fn count_eligible_chunks(
    conn: &rusqlite::Connection,
    folder_ids: Option<&[String]>,
) -> StoreResult<i64> {
    let mut sql = String::from(
        "SELECT COALESCE(SUM(chunk_count), 0) FROM knowledge_folders WHERE enabled = 1",
    );
    let mut bind_values: Vec<SqlValue> = Vec::new();
    if let Some(ids) = folder_ids {
        sql.push_str(" AND id IN (");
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
         WHERE kf.enabled = 1
           AND kc.semantic_model = ?1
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
        sql.push_str(" AND kc.folder_id IN (");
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
    }
    let total: i64 = conn.query_row(&sql, params_from_iter(bind_values), |r| r.get(0))?;
    Ok(total)
}

pub(super) fn scan_semantic_vector_candidates(
    conn: &rusqlite::Connection,
    query_unit: &[f32],
    model_id: &str,
    folder_ids: Option<&[String]>,
    top_n: usize,
    max_scan: i64,
) -> StoreResult<Vec<(i64, f32)>> {
    let mut sql = String::from(
        "SELECT kc.seq, kc.semantic_vector_blob
         FROM knowledge_chunks kc
         JOIN knowledge_folders kf ON kf.id = kc.folder_id
         WHERE kf.enabled = 1
           AND kc.semantic_model = ?1
           AND kc.semantic_vector_blob IS NOT NULL",
    );
    let mut bind_values: Vec<SqlValue> = Vec::new();
    bind_values.push(SqlValue::Text(model_id.to_owned()));
    if let Some(ids) = folder_ids {
        sql.push_str(" AND kc.folder_id IN (");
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
    }
    let limit_param = bind_values.len() + 1;
    sql.push_str(" LIMIT ?");
    sql.push_str(&limit_param.to_string());
    bind_values.push(SqlValue::Integer(max_scan));

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_values))?;

    let mut top: Vec<(i64, f32)> = Vec::with_capacity(top_n.saturating_add(1));
    let mut min_kept = MIN_SEMANTIC_SIMILARITY;

    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let blob = row
            .get_ref(1)?
            .as_blob_or_null()
            .map_err(|e| StoreError::corrupt("knowledge chunk semantic_vector_blob", e))?;
        let Some(blob) = blob else { continue };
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
    Ok(top)
}

pub(super) fn scan_vector_candidates(
    conn: &rusqlite::Connection,
    query_vec: &[f32; EMBEDDING_DIM],
    folder_ids: Option<&[String]>,
    top_n: usize,
    max_scan: i64,
) -> StoreResult<Vec<(i64, f32)>> {
    let mut sql = String::from(
        "SELECT kc.seq, kc.vector_blob
         FROM knowledge_chunks kc
         JOIN knowledge_folders kf ON kf.id = kc.folder_id
         WHERE kf.enabled = 1",
    );
    let mut bind_values: Vec<SqlValue> = Vec::new();
    if let Some(ids) = folder_ids {
        sql.push_str(" AND kc.folder_id IN (");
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
    }
    let limit_param = bind_values.len() + 1;
    sql.push_str(" LIMIT ?");
    sql.push_str(&limit_param.to_string());
    bind_values.push(SqlValue::Integer(max_scan));

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_values))?;

    let mut top: Vec<(i64, f32)> = Vec::with_capacity(top_n.saturating_add(1));
    let mut min_kept = MIN_VECTOR_SIMILARITY;

    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let blob = row
            .get_ref(1)?
            .as_blob_or_null()
            .map_err(|e| StoreError::corrupt("knowledge chunk vector_blob", e))?;
        let Some(blob) = blob else { continue };
        let sim = cosine_similarity_quantized(query_vec, blob);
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
    Ok(top)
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
