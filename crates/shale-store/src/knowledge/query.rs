//! Hybrid lexical + semantic knowledge query orchestration and RRF fusion.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use rusqlite::params;

use crate::db::Store;
use crate::error::StoreResult;
use crate::search::sanitize_fts_query;

use super::citations::{cited_block_chars, prefix_with_escaped_len};
use super::embeddings::{
    cosine_similarity_f32_le, cosine_similarity_quantized, embed_text, normalize_f32_vector,
};
use super::evidence::distinctive_match_rowids;
use super::retrieval::{
    CandidateChunk, FtsHitRow, count_eligible_chunks, count_eligible_semantic_chunks,
    extract_cjk_query_terms, extract_lexical_evidence_terms, fetch_chunks_by_rowids,
    has_lexical_vector_evidence, run_cjk_substring_candidates, run_fts_candidates,
    sanitize_fts_or_query, scan_semantic_vector_candidates, scan_vector_candidates,
    searched_folder_ids,
};
use super::vector_memory::{SearchVectors, VectorKind, best_hashed, best_semantic};
use super::{
    CitedPassage, HASHED_WEIGHT, KnowledgeEmbedder, KnowledgeRetrievalMode, KnowledgeSearchResult,
    KnowledgeVectorCoverage, LEXICAL_MODE_FTS_WEIGHT, MAX_ESCAPED_EXCERPT_CHARS, MAX_EXCERPT_CHARS,
    MAX_VECTOR_FALLBACK_SCAN, MIN_RANKED_SIMILARITY, MIN_SEMANTIC_SIMILARITY,
    MIN_VECTOR_SIMILARITY, PROMPT_PASSAGE_CHARS, RRF_K, SEMANTIC_MODE_FTS_WEIGHT, SEMANTIC_WEIGHT,
    VECTOR_FULL_SCAN_THRESHOLD, elapsed_ms, last_covered_line, truncate_chars,
};

impl Store {
    /// Queries the local knowledge base using the built-in zero-dependency
    /// lexical FTS5 BM25 + 256-dim feature-hashed vector retrieval fused with
    /// Reciprocal Rank Fusion (RRF).
    ///
    /// * When `folder_ids` is `None`, all enabled knowledge folders are searched.
    /// * When `folder_ids` is `Some(ids)`, exactly those folders are searched, even
    ///   if one is disabled by default (see
    ///   [`Store::conversation_knowledge_folder_ids`]).
    /// * Empty or punctuation-only queries safely return an empty result set.
    pub fn query_knowledge(
        &self,
        folder_ids: Option<&[String]>,
        query: &str,
        top_k: usize,
    ) -> StoreResult<KnowledgeSearchResult> {
        self.query_knowledge_with_semantic_vector(folder_ids, query, top_k, None)
    }

    /// Returns `true` when at least one selected knowledge folder has indexed chunks.
    /// `folder_ids` selects folders as in [`Store::query_knowledge`].
    pub fn has_enabled_knowledge_chunks(&self, folder_ids: Option<&[String]>) -> StoreResult<bool> {
        if matches!(folder_ids, Some([])) {
            return Ok(false);
        }
        self.with_read_snapshot(|conn| Ok(count_eligible_chunks(conn, folder_ids)? > 0))
    }

    /// Returns `true` when at least one selected knowledge folder has stored
    /// semantic chunk vectors for `model_id`. `folder_ids` selects folders as in
    /// [`Store::query_knowledge`].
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
                vector_coverage: KnowledgeVectorCoverage::default(),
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
    /// semantic chunk vectors in the selected folders.
    pub fn query_knowledge_with_semantic_vector(
        &self,
        folder_ids: Option<&[String]>,
        query: &str,
        top_k: usize,
        semantic_query: Option<(&str, &[f32])>,
    ) -> StoreResult<KnowledgeSearchResult> {
        let started = Instant::now();
        if top_k == 0 || !query.chars().any(char::is_alphanumeric) {
            return Ok(KnowledgeSearchResult {
                passages: Vec::new(),
                elapsed_ms: elapsed_ms(started),
                retrieval_mode: KnowledgeRetrievalMode::LexicalHybrid,
                vector_coverage: KnowledgeVectorCoverage::default(),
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
                vector_coverage: KnowledgeVectorCoverage::default(),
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

        let (passages, retrieval_mode, vector_coverage) = self.with_vectors(|conn, turn| {
            let searched_folders = searched_folder_ids(conn, filtered_folders.as_deref())?;
            let semantic_vectors = match &normalized_semantic {
                Some((model_id, unit_vec)) => {
                    let kind = VectorKind::Semantic {
                        model_id: (*model_id).to_owned(),
                        dims: unit_vec.len(),
                    };
                    let Some(vectors) =
                        self.knowledge_vectors
                            .load(conn, &searched_folders, &kind, turn)?
                    else {
                        return Ok(None);
                    };
                    (vectors.rows > 0).then_some((*model_id, unit_vec.as_slice(), vectors))
                }
                None => None,
            };
            let active_semantic: Option<(&str, &[f32])> = semantic_vectors
                .as_ref()
                .map(|(model_id, unit_vec, _)| (*model_id, *unit_vec));
            let mut coverage = KnowledgeVectorCoverage::default();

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

            // Stage 2: Vector candidate augmentation.
            // When neural semantic embeddings are available for the active model,
            // compare them directly so paraphrased queries with zero lexical overlap
            // retrieve the right passages. Otherwise run the built-in lexical
            // feature-hashed vector scan. Vectors in memory cover every chunk. If
            // they do not fit there, a bounded scan of SQLite has to do.
            if let Some((model_id, unit_vec, vectors)) = &semantic_vectors {
                let (top_sem_rowids, compared) = match &vectors.sets {
                    Some(sets) => (
                        best_semantic(conn, sets, unit_vec, vec_limit)?,
                        vectors.rows,
                    ),
                    None => scan_semantic_vector_candidates(
                        conn,
                        unit_vec,
                        model_id,
                        filtered_folders.as_deref(),
                        vec_limit,
                        MAX_VECTOR_FALLBACK_SCAN,
                    )?,
                };
                coverage = KnowledgeVectorCoverage::new(compared, vectors.rows, vectors.over_limit);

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
            } else {
                let eligible_chunk_count =
                    count_eligible_chunks(conn, filtered_folders.as_deref())?;
                let need_vector_scan = eligible_chunk_count > 0
                    && (eligible_chunk_count <= VECTOR_FULL_SCAN_THRESHOLD
                        || fts_order.len() < (top_k.saturating_mul(3)).max(15));

                if need_vector_scan {
                    let Some(SearchVectors {
                        rows,
                        sets,
                        over_limit,
                    }) = self.knowledge_vectors.load(
                        conn,
                        &searched_folders,
                        &VectorKind::Hashed,
                        turn,
                    )?
                    else {
                        return Ok(None);
                    };
                    let (top_vec_rowids, compared) = match sets {
                        Some(sets) => (best_hashed(&sets, &query_vec, vec_limit), rows),
                        None => scan_vector_candidates(
                            conn,
                            &query_vec,
                            filtered_folders.as_deref(),
                            vec_limit,
                            MAX_VECTOR_FALLBACK_SCAN,
                        )?,
                    };
                    coverage = KnowledgeVectorCoverage::new(compared, rows, over_limit);

                    let missing_rowids: Vec<(i64, f32)> = top_vec_rowids
                        .into_iter()
                        .filter(|(rowid, _)| !candidates.contains_key(rowid))
                        .collect();

                    if !missing_rowids.is_empty() {
                        let query_evidence_terms = extract_lexical_evidence_terms(query);
                        if !query_evidence_terms.is_empty() {
                            let fetched = fetch_chunks_by_rowids(conn, &missing_rowids, false)?;
                            for (rowid, cand) in fetched {
                                if has_lexical_vector_evidence(
                                    &query_evidence_terms,
                                    &cand.relative_path,
                                    &cand.content,
                                ) {
                                    candidates.entry(rowid).or_insert(cand);
                                }
                            }
                        }
                    }
                }
            }

            // Stage 3: Weighted Reciprocal Rank Fusion.
            let distinctive_rowids = if active_semantic.is_some() && !fts_order.is_empty() {
                distinctive_match_rowids(
                    conn,
                    query,
                    strict_fts.as_deref(),
                    filtered_folders.as_deref(),
                )?
            } else {
                HashSet::new()
            };
            let mut scored =
                fuse_candidates(candidates, active_semantic.is_some(), &distinctive_rowids);
            truncate_keeping_best_semantic_match(&mut scored, top_k);

            let mut file_hash = conn.prepare_cached(
                "SELECT content_hash FROM knowledge_documents
                 WHERE folder_id = ?1 AND relative_path = ?2",
            )?;
            let passages = scored
                .into_iter()
                .enumerate()
                .map(|(idx, (score, cand))| {
                    let content_hash = file_hash
                        .query_row(params![cand.folder_id, cand.relative_path], |r| r.get(0))?;
                    // Stored chunks may be longer than an excerpt, so narrow the range to
                    // the lines that survive.
                    let kept = excerpt_prefix(&cand.content);
                    let (end_line, excerpt) = if kept.len() < cand.content.len() {
                        (
                            last_covered_line(cand.start_line, cand.end_line, kept),
                            format!("{kept}…"),
                        )
                    } else {
                        (cand.end_line, kept.to_owned())
                    };
                    Ok(CitedPassage {
                        citation_index: idx + 1,
                        folder_id: cand.folder_id,
                        relative_path: cand.relative_path,
                        start_line: cand.start_line,
                        end_line,
                        excerpt,
                        score,
                        content_hash,
                    })
                })
                .collect::<StoreResult<Vec<_>>>()?;

            let mode = match active_semantic {
                Some((model_id, _)) => KnowledgeRetrievalMode::SemanticHybrid {
                    model_id: model_id.to_owned(),
                },
                None => KnowledgeRetrievalMode::LexicalHybrid,
            };

            Ok(Some((passages, mode, coverage)))
        })?;
        if !vector_coverage.is_complete() {
            tracing::warn!(
                compared = vector_coverage.compared,
                total = vector_coverage.total,
                over_limit = vector_coverage.over_limit,
                "no room in memory for the vectors of the searched knowledge folders; only some chunks were compared by similarity"
            );
        }

        Ok(KnowledgeSearchResult {
            passages,
            elapsed_ms: elapsed_ms(started),
            retrieval_mode,
            vector_coverage,
        })
    }
}

/// Assigns 1-based ranks by descending cosine similarity to the candidates
/// whose similarity comes from the requested source.
///
/// Neural and feature-hashed cosines are on different scales, so each source
/// needs its own list: a value of 0.4 can be a strong match in one and noise in
/// the other.
fn similarity_ranks(
    candidates: &HashMap<i64, CandidateChunk>,
    is_semantic: bool,
) -> HashMap<i64, usize> {
    let mut ranked: Vec<(i64, f32)> = candidates
        .iter()
        .filter(|(_, cand)| {
            cand.is_semantic == is_semantic && cand.cosine_sim > MIN_RANKED_SIMILARITY
        })
        .map(|(&rowid, cand)| (rowid, cand.cosine_sim))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .enumerate()
        .map(|(idx, (rowid, _))| (rowid, idx + 1))
        .collect()
}

/// Fuses the BM25, neural and feature-hashed rankings with weighted Reciprocal
/// Rank Fusion and returns the surviving candidates, best first.
///
/// Raw cosine must never be added to the score: neighbouring RRF ranks differ
/// by less than 0.0003, so even a small multiple of a cosine would decide the
/// order on its own. It only breaks exact score ties.
///
/// In semantic mode only the chunks in `distinctive_rowids` add up their BM25
/// and similarity terms. Any other chunk shares just common words with the
/// query and gets the better of the two terms. Because the neural weight is the
/// larger one, no number of such chunks can outrank the best neural match.
pub(super) fn fuse_candidates(
    candidates: HashMap<i64, CandidateChunk>,
    semantic_active: bool,
    distinctive_rowids: &HashSet<i64>,
) -> Vec<(f32, CandidateChunk)> {
    let fts_weight = if semantic_active {
        SEMANTIC_MODE_FTS_WEIGHT
    } else {
        LEXICAL_MODE_FTS_WEIGHT
    };
    let semantic_ranks = similarity_ranks(&candidates, true);
    let hashed_ranks = similarity_ranks(&candidates, false);
    let reciprocal_rank =
        |rank: Option<usize>| rank.map_or(0.0_f32, |r| 1.0_f32 / (RRF_K + r as f32));

    let mut scored: Vec<(f32, CandidateChunk)> = candidates
        .into_iter()
        .filter_map(|(rowid, cand)| {
            let (min_similarity, similarity_weight, ranks) = if cand.is_semantic {
                (MIN_SEMANTIC_SIMILARITY, SEMANTIC_WEIGHT, &semantic_ranks)
            } else {
                (MIN_VECTOR_SIMILARITY, HASHED_WEIGHT, &hashed_ranks)
            };
            if cand.fts_rank.is_none() && cand.cosine_sim < min_similarity {
                return None;
            }
            let fts_term = fts_weight * reciprocal_rank(cand.fts_rank);
            let similarity_term = similarity_weight * reciprocal_rank(ranks.get(&rowid).copied());
            let score = if !semantic_active || distinctive_rowids.contains(&rowid) {
                fts_term + similarity_term
            } else {
                fts_term.max(similarity_term)
            };
            Some((score, cand))
        })
        .collect();

    scored.sort_by(|(score_a, a), (score_b, b)| {
        score_b
            .total_cmp(score_a)
            // Group by similarity source first: comparing a neural cosine with
            // a feature-hashed one is meaningless.
            .then_with(|| b.is_semantic.cmp(&a.is_semantic))
            .then_with(|| b.cosine_sim.total_cmp(&a.cosine_sim))
            .then_with(|| a.relative_path.cmp(&b.relative_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    scored
}

/// The part of a stored chunk that a passage shows: all of `content`, or a
/// prefix that leaves one character for the ellipsis.
fn excerpt_prefix(content: &str) -> &str {
    let kept = if content.chars().count() > MAX_EXCERPT_CHARS {
        truncate_chars(content, MAX_EXCERPT_CHARS - 1)
    } else {
        content
    };
    prefix_with_escaped_len(kept, MAX_ESCAPED_EXCERPT_CHARS)
}

/// Cuts `scored` to `top_k`, moving the closest neural match up if it would be
/// cut here or by the character budget of the prompt.
///
/// Many chunks can contain a name or rare word from the query and rightly rank
/// first, but together they must not hide the best answer by meaning. It keeps
/// the lowest place, second at the highest, where it fits in the prompt whole.
fn truncate_keeping_best_semantic_match(scored: &mut Vec<(f32, CandidateChunk)>, top_k: usize) {
    let best_match = scored
        .iter()
        .enumerate()
        .filter(|(_, (_, cand))| cand.is_semantic && cand.cosine_sim >= MIN_SEMANTIC_SIMILARITY)
        // `max_by` returns the last of equal items, so search from the end to
        // prefer the better-ranked chunk.
        .rev()
        .max_by(|(_, (_, a)), (_, (_, b))| a.cosine_sim.total_cmp(&b.cosine_sim))
        .map(|(index, _)| index);
    if let Some(index) = best_match
        && top_k >= 2
        && index >= 2
    {
        let prompt_chars = |(_, cand): &(f32, CandidateChunk)| {
            cited_block_chars(&cand.relative_path, excerpt_prefix(&cand.content))
        };
        let mut used_chars = prompt_chars(&scored[index]) + prompt_chars(&scored[0]);
        let mut place = 1;
        while place < index.min(top_k - 1) {
            used_chars += prompt_chars(&scored[place]);
            if used_chars > PROMPT_PASSAGE_CHARS {
                break;
            }
            place += 1;
        }
        scored[place..=index].rotate_right(1);
    }
    scored.truncate(top_k);
}
