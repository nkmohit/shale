//! Hybrid lexical + semantic knowledge query orchestration and RRF fusion.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::db::Store;
use crate::error::StoreResult;
use crate::search::sanitize_fts_query;

use super::embeddings::{
    cosine_similarity_f32_le, cosine_similarity_quantized, embed_text, normalize_f32_vector,
};
use super::retrieval::{
    CandidateChunk, FtsHitRow, count_eligible_chunks, count_eligible_semantic_chunks,
    extract_cjk_query_terms, fetch_chunks_by_rowids, list_enabled_folders,
    run_cjk_substring_candidates, run_fts_candidates, sanitize_fts_or_query,
};
use super::vector_cache::VectorScanReport;
use super::{
    CitedPassage, KnowledgeEmbedder, KnowledgeRetrievalMode, KnowledgeSearchResult,
    MAX_EXCERPT_CHARS, MIN_SEMANTIC_SIMILARITY, MIN_VECTOR_SIMILARITY, RRF_K,
    VECTOR_FULL_SCAN_THRESHOLD, elapsed_ms, truncate_with_ellipsis,
};

impl Store {
    /// Queries the local knowledge base using the built-in zero-dependency
    /// lexical FTS5 BM25 + 256-dim feature-hashed vector retrieval fused with
    /// Reciprocal Rank Fusion (RRF).
    ///
    /// * When `folder_ids` is `None`, all enabled knowledge folders are searched.
    /// * When `folder_ids` is `Some(ids)`, only enabled folders whose id appears
    ///   in `ids` are searched.
    /// * Empty or punctuation-only queries safely return an empty result set.
    pub fn query_knowledge(
        &self,
        folder_ids: Option<&[String]>,
        query: &str,
        top_k: usize,
    ) -> StoreResult<KnowledgeSearchResult> {
        self.query_knowledge_with_semantic_vector(folder_ids, query, top_k, None)
    }

    /// Returns `true` when at least one enabled knowledge folder has indexed chunks.
    pub fn has_enabled_knowledge_chunks(&self, folder_ids: Option<&[String]>) -> StoreResult<bool> {
        if matches!(folder_ids, Some([])) {
            return Ok(false);
        }
        self.with_read_snapshot(|conn| Ok(count_eligible_chunks(conn, folder_ids)? > 0))
    }

    /// Returns `true` when at least one enabled knowledge folder has stored
    /// semantic chunk vectors for `model_id`.
    pub fn has_enabled_semantic_chunks(
        &self,
        folder_ids: Option<&[String]>,
        model_id: &str,
    ) -> StoreResult<bool> {
        let trimmed = model_id.trim();
        if trimmed.is_empty() || matches!(folder_ids, Some([])) {
            return Ok(false);
        }
        self.with_read_snapshot(|conn| {
            Ok(count_eligible_semantic_chunks(conn, folder_ids, trimmed, None)? > 0)
        })
    }

    /// Queries the local knowledge base using an optional [`KnowledgeEmbedder`]
    /// for neural semantic retrieval fused with FTS5 BM25 via RRF.
    ///
    /// Automatically falls back to built-in lexical BM25 + 256-dim feature-hashed
    /// retrieval if `embedder` is `None`, fails to embed the query, or no stored
    /// chunks match the embedder's model identifier.
    pub fn query_knowledge_with_embedder(
        &self,
        folder_ids: Option<&[String]>,
        query: &str,
        top_k: usize,
        embedder: Option<&dyn KnowledgeEmbedder>,
    ) -> StoreResult<KnowledgeSearchResult> {
        if top_k == 0 || !query.chars().any(char::is_alphanumeric) {
            return Ok(KnowledgeSearchResult {
                passages: Vec::new(),
                elapsed_ms: 0,
                retrieval_mode: KnowledgeRetrievalMode::LexicalHybrid,
                vector_scan_truncated: false,
                scanned_chunks: 0,
                eligible_chunks: 0,
            });
        }

        let semantic_owned = match embedder {
            Some(emb) if self.has_enabled_semantic_chunks(folder_ids, emb.model_id())? => {
                match emb.embed_batch(&[query]) {
                    Ok(mut vecs) if vecs.len() == 1 => {
                        let vec = vecs.remove(0);
                        if normalize_f32_vector(&vec).is_some() {
                            Some((emb.model_id().to_owned(), vec))
                        } else {
                            tracing::warn!(
                                model = emb.model_id(),
                                "semantic embedder returned empty/non-finite query vector; falling back to lexical retrieval"
                            );
                            None
                        }
                    }
                    Ok(vecs) => {
                        tracing::warn!(
                            model = emb.model_id(),
                            returned = vecs.len(),
                            "semantic embedder returned unexpected batch size for query; falling back to lexical retrieval"
                        );
                        None
                    }
                    Err(err) => {
                        tracing::warn!(
                            model = emb.model_id(),
                            error = %err,
                            "semantic query embedding failed; falling back to lexical retrieval"
                        );
                        None
                    }
                }
            }
            _ => None,
        };

        let semantic_ref = semantic_owned
            .as_ref()
            .map(|(model, vec)| (model.as_str(), vec.as_slice()));
        self.query_knowledge_with_semantic_vector(folder_ids, query, top_k, semantic_ref)
    }

    /// Queries the local knowledge base with an optional pre-computed neural
    /// semantic query vector `(model_id, raw_vector)`.
    ///
    /// Designed for async callers (such as `shale-app`) that compute the query
    /// embedding asynchronously before entering a blocking SQLite read snapshot.
    /// Falls back transparently to built-in lexical BM25 + feature-hashed
    /// retrieval if `semantic_query` is `None`, invalid, or has no matching
    /// semantic chunk vectors in the enabled folders.
    pub fn query_knowledge_with_semantic_vector(
        &self,
        folder_ids: Option<&[String]>,
        query: &str,
        top_k: usize,
        semantic_query: Option<(&str, &[f32])>,
    ) -> StoreResult<KnowledgeSearchResult> {
        self.query_knowledge_with_semantic_vector_internal(
            folder_ids,
            query,
            top_k,
            semantic_query,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(super) fn query_knowledge_with_semantic_vector_hook(
        &self,
        folder_ids: Option<&[String]>,
        query: &str,
        top_k: usize,
        semantic_query: Option<(&str, &[f32])>,
        after_list_folders: &mut dyn FnMut(),
    ) -> StoreResult<KnowledgeSearchResult> {
        self.query_knowledge_with_semantic_vector_internal(
            folder_ids,
            query,
            top_k,
            semantic_query,
            Some(after_list_folders),
        )
    }

    fn query_knowledge_with_semantic_vector_internal(
        &self,
        folder_ids: Option<&[String]>,
        query: &str,
        top_k: usize,
        semantic_query: Option<(&str, &[f32])>,
        #[cfg(test)] mut after_list_folders: Option<&mut dyn FnMut()>,
    ) -> StoreResult<KnowledgeSearchResult> {
        let started = Instant::now();
        if top_k == 0 || !query.chars().any(char::is_alphanumeric) {
            return Ok(KnowledgeSearchResult {
                passages: Vec::new(),
                elapsed_ms: elapsed_ms(started),
                retrieval_mode: KnowledgeRetrievalMode::LexicalHybrid,
                vector_scan_truncated: false,
                scanned_chunks: 0,
                eligible_chunks: 0,
            });
        }

        let filtered_folders: Option<Vec<String>> = folder_ids.map(|ids| {
            let mut seen = HashSet::with_capacity(ids.len());
            ids.iter()
                .filter(|id| seen.insert((*id).clone()))
                .cloned()
                .collect()
        });
        if matches!(filtered_folders.as_deref(), Some([])) {
            return Ok(KnowledgeSearchResult {
                passages: Vec::new(),
                elapsed_ms: elapsed_ms(started),
                retrieval_mode: KnowledgeRetrievalMode::LexicalHybrid,
                vector_scan_truncated: false,
                scanned_chunks: 0,
                eligible_chunks: 0,
            });
        }

        let normalized_semantic: Option<(&str, Vec<f32>)> =
            semantic_query.and_then(|(model_id, raw_vec)| {
                let trimmed = model_id.trim();
                if trimmed.is_empty() {
                    return None;
                }
                normalize_f32_vector(raw_vec).map(|unit| (trimmed, unit))
            });

        let query_vec = embed_text(query);
        let strict_fts = sanitize_fts_query(query);
        let relaxed_fts = sanitize_fts_or_query(query);
        let fts_limit = (top_k.saturating_mul(8)).clamp(40, 200);
        let vec_limit = (top_k.saturating_mul(6)).clamp(30, 120);

        // Capture cache invalidation generation BEFORE pinning the SQLite WAL
        // read snapshot so any concurrent write batch that commits and
        // invalidates after this snapshot is established prevents stale slab
        // publication from this reader.
        let snapshot_gen = self.vector_cache().generation()?;

        let (passages, retrieval_mode, scan_report) = self.with_read_snapshot(|conn| {
            let enabled_folders = list_enabled_folders(conn, filtered_folders.as_deref())?;
            #[cfg(test)]
            if let Some(ref mut hook) = after_list_folders {
                hook();
            }
            if enabled_folders.is_empty() {
                return Ok((
                    Vec::new(),
                    KnowledgeRetrievalMode::LexicalHybrid,
                    VectorScanReport::default(),
                ));
            }

            let active_semantic: Option<(&str, &[f32])> =
                if let Some((model_id, ref unit_vec)) = normalized_semantic {
                    if self.vector_cache().has_eligible_semantic_chunks(
                        conn,
                        &enabled_folders,
                        model_id,
                        unit_vec.len(),
                    )? {
                        Some((model_id, unit_vec.as_slice()))
                    } else {
                        None
                    }
                } else {
                    None
                };

            let score_hit_similarity = |hit: &FtsHitRow| -> (f32, bool) {
                if let Some((model_id, unit_vec)) = active_semantic
                    && hit.semantic_model.as_deref() == Some(model_id)
                    && let Some(ref sem_blob) = hit.semantic_vector_blob
                    && let Some(sim) = cosine_similarity_f32_le(unit_vec, sem_blob)
                {
                    return (sim, true);
                }
                (
                    cosine_similarity_quantized(&query_vec, &hit.vector_blob),
                    false,
                )
            };

            let mut candidates: HashMap<i64, CandidateChunk> = HashMap::new();
            let mut fts_order: Vec<i64> = Vec::new();
            let mut seen_fts: HashSet<i64> = HashSet::new();

            // Stage 1a: Exact/conjunctive FTS5 BM25 candidates.
            if let Some(ref fts_expr) = strict_fts {
                let hits =
                    run_fts_candidates(conn, fts_expr, filtered_folders.as_deref(), fts_limit)?;
                for hit in hits {
                    if seen_fts.insert(hit.rowid) {
                        fts_order.push(hit.rowid);
                    }
                    let (cos, is_semantic) = score_hit_similarity(&hit);
                    candidates
                        .entry(hit.rowid)
                        .or_insert_with(|| CandidateChunk {
                            folder_id: hit.folder_id,
                            relative_path: hit.relative_path,
                            start_line: hit.start_line,
                            end_line: hit.end_line,
                            content: hit.content,
                            fts_rank: None,
                            cosine_sim: cos,
                            is_semantic,
                        });
                }
            }

            // Stage 1b: Disjunctive FTS5 BM25 candidates for multi-word natural queries.
            if fts_order.len() < fts_limit
                && let Some(ref or_expr) = relaxed_fts
                && relaxed_fts.as_deref() != strict_fts.as_deref()
            {
                let hits =
                    run_fts_candidates(conn, or_expr, filtered_folders.as_deref(), fts_limit)?;
                for hit in hits {
                    if seen_fts.insert(hit.rowid) {
                        fts_order.push(hit.rowid);
                    }
                    let (cos, is_semantic) = score_hit_similarity(&hit);
                    candidates
                        .entry(hit.rowid)
                        .or_insert_with(|| CandidateChunk {
                            folder_id: hit.folder_id,
                            relative_path: hit.relative_path,
                            start_line: hit.start_line,
                            end_line: hit.end_line,
                            content: hit.content,
                            fts_rank: None,
                            cosine_sim: cos,
                            is_semantic,
                        });
                }
            }

            // Stage 1c: CJK substring lexical fallback (FTS5 `porter unicode61`
            // treats unspaced CJK sentences as a single token, missing 2-char words).
            if fts_order.len() < fts_limit {
                let cjk_terms = extract_cjk_query_terms(query);
                if !cjk_terms.is_empty() {
                    let hits = run_cjk_substring_candidates(
                        conn,
                        &cjk_terms,
                        filtered_folders.as_deref(),
                        fts_limit,
                    )?;
                    for hit in hits {
                        if seen_fts.insert(hit.rowid) {
                            fts_order.push(hit.rowid);
                        }
                        let (cos, is_semantic) = score_hit_similarity(&hit);
                        candidates
                            .entry(hit.rowid)
                            .or_insert_with(|| CandidateChunk {
                                folder_id: hit.folder_id,
                                relative_path: hit.relative_path,
                                start_line: hit.start_line,
                                end_line: hit.end_line,
                                content: hit.content,
                                fts_rank: None,
                                cosine_sim: cos,
                                is_semantic,
                            });
                    }
                }
            }

            for (idx, rowid) in fts_order.iter().enumerate() {
                if let Some(cand) = candidates.get_mut(rowid) {
                    cand.fts_rank = Some(idx + 1);
                }
            }

            // Stage 2: Vector candidate augmentation via lazily-loaded,
            // memory-bounded contiguous in-memory vector slabs scored and
            // released one folder at a time (with automatic SQLite streaming
            // fallback if a single folder exceeds the cache cap).
            let scan_report = if let Some((model_id, unit_vec)) = active_semantic {
                let (top_sem_rowids, report) = self.vector_cache().scan_semantic(
                    conn,
                    &enabled_folders,
                    unit_vec,
                    model_id,
                    vec_limit,
                    snapshot_gen,
                )?;

                let missing_rowids: Vec<(i64, f32)> = top_sem_rowids
                    .into_iter()
                    .filter(|(rowid, _)| !candidates.contains_key(rowid))
                    .collect();

                if !missing_rowids.is_empty() {
                    let fetched = fetch_chunks_by_rowids(conn, &missing_rowids, true)?;
                    for (rowid, cand) in fetched {
                        candidates.entry(rowid).or_insert(cand);
                    }
                }
                report
            } else {
                let eligible_chunk_count: usize = enabled_folders
                    .iter()
                    .map(|f| usize::try_from(f.stamp.chunk_count).unwrap_or(0))
                    .sum();
                let need_vector_scan = eligible_chunk_count > 0
                    && (eligible_chunk_count <= VECTOR_FULL_SCAN_THRESHOLD
                        || fts_order.len() < (top_k.saturating_mul(3)).max(15));

                if need_vector_scan {
                    let (top_vec_rowids, report) = self.vector_cache().scan_lexical(
                        conn,
                        &enabled_folders,
                        &query_vec,
                        vec_limit,
                        snapshot_gen,
                    )?;

                    let missing_rowids: Vec<(i64, f32)> = top_vec_rowids
                        .into_iter()
                        .filter(|(rowid, _)| !candidates.contains_key(rowid))
                        .collect();

                    if !missing_rowids.is_empty() {
                        let fetched = fetch_chunks_by_rowids(conn, &missing_rowids, false)?;
                        for (rowid, cand) in fetched {
                            candidates.entry(rowid).or_insert(cand);
                        }
                    }
                    report
                } else {
                    VectorScanReport {
                        scanned_chunks: 0,
                        eligible_chunks: eligible_chunk_count,
                        truncated: false,
                    }
                }
            };

            // Stage 3: Reciprocal Rank Fusion (BM25 rank + cosine similarity rank).
            let mut vec_ranked: Vec<(i64, f32)> = candidates
                .iter()
                .map(|(&rowid, c)| (rowid, c.cosine_sim))
                .collect();
            vec_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            let mut vec_rank_map: HashMap<i64, usize> = HashMap::with_capacity(vec_ranked.len());
            for (idx, (rowid, _)) in vec_ranked.iter().enumerate() {
                vec_rank_map.insert(*rowid, idx + 1);
            }

            let use_semantic = active_semantic.is_some();
            let mut scored: Vec<(f32, CandidateChunk)> = candidates
                .into_iter()
                .filter_map(|(rowid, cand)| {
                    if cand.fts_rank.is_none() {
                        let min_sim = if cand.is_semantic {
                            MIN_SEMANTIC_SIMILARITY
                        } else {
                            MIN_VECTOR_SIMILARITY
                        };
                        if cand.cosine_sim < min_sim {
                            return None;
                        }
                    }
                    let rrf_fts = cand
                        .fts_rank
                        .map_or(0.0_f32, |r| 1.0_f32 / (RRF_K + r as f32));
                    let rrf_vec = if cand.cosine_sim > 0.05 {
                        vec_rank_map
                            .get(&rowid)
                            .map_or(0.0_f32, |&r| 1.0_f32 / (RRF_K + r as f32))
                    } else {
                        0.0
                    };
                    let score = if use_semantic {
                        0.45 * rrf_fts + 0.55 * rrf_vec + 0.05 * cand.cosine_sim.max(0.0_f32)
                    } else {
                        0.60 * rrf_fts + 0.40 * rrf_vec + 0.02 * cand.cosine_sim.max(0.0_f32)
                    };
                    Some((score, cand))
                })
                .collect();

            scored.sort_by(|(sa, ca), (sb, cb)| {
                sb.total_cmp(sa)
                    .then_with(|| ca.relative_path.cmp(&cb.relative_path))
                    .then_with(|| ca.start_line.cmp(&cb.start_line))
            });
            scored.truncate(top_k);

            let passages = scored
                .into_iter()
                .enumerate()
                .map(|(idx, (score, cand))| CitedPassage {
                    citation_index: idx + 1,
                    folder_id: cand.folder_id,
                    relative_path: cand.relative_path,
                    start_line: cand.start_line,
                    end_line: cand.end_line,
                    excerpt: truncate_with_ellipsis(&cand.content, MAX_EXCERPT_CHARS),
                    score,
                })
                .collect();

            let mode = match active_semantic {
                Some((model_id, _)) => KnowledgeRetrievalMode::SemanticHybrid {
                    model_id: model_id.to_owned(),
                },
                None => KnowledgeRetrievalMode::LexicalHybrid,
            };

            Ok((passages, mode, scan_report))
        })?;

        Ok(KnowledgeSearchResult {
            passages,
            elapsed_ms: elapsed_ms(started),
            retrieval_mode,
            vector_scan_truncated: scan_report.truncated,
            scanned_chunks: scan_report.scanned_chunks,
            eligible_chunks: scan_report.eligible_chunks,
        })
    }
}
