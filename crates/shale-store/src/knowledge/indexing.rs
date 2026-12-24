//! Incremental knowledge folder indexing with optional neural semantic embeddings.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::to_micros;

use super::chunking::chunk_document;
use super::embeddings::{
    EmbedRun, compute_semantic_chunk_blobs, content_hash_hex, embed_chunk, quantize_embedding,
};
use super::ingestion::{
    ExistingDoc, PendingDoc, PreparedChunk, extract_utf8_text, metadata_modified_unix,
    normalize_relative_path, read_file_safely_within_root, stat_file_safely_within_root,
    walk_indexable_files,
};
use super::security::redact_secrets;
use super::{
    IndexControl, IndexStats, KnowledgeEmbedder, MAX_INDEXABLE_FILE_BYTES, WRITE_BATCH_CHUNKS,
    WRITE_BATCH_DOCS, elapsed_ms, extract_pdf_text,
};

impl Store {
    /// Incrementally indexes all eligible files under a registered knowledge folder
    /// using the built-in zero-dependency lexical FTS5 BM25 + 256-dim feature-hashed
    /// vector backend.
    ///
    /// Unchanged files (matching deterministic 128-bit content hash) are skipped,
    /// modified files have their chunks atomically replaced, and files deleted
    /// from disk are pruned from SQLite and FTS5.
    pub fn index_knowledge_folder(&self, folder_id: &str) -> StoreResult<IndexStats> {
        self.index_knowledge_folder_with_embedder(folder_id, None)
    }

    /// Incrementally indexes all eligible files under a registered knowledge folder,
    /// optionally computing neural semantic embeddings via `embedder` alongside the
    /// built-in lexical FTS5 BM25 + 256-dim feature-hashed vectors.
    ///
    /// Embedder failures never fail the run. A failed batch is retried chunk by
    /// chunk, so only chunks the endpoint rejects fall back to the built-in lexical
    /// vectors. If the endpoint is unavailable or its requests keep timing out, the
    /// rest of the run is lexical-only.
    /// [`IndexStats`] reports how many chunks were embedded and how many failed.
    pub fn index_knowledge_folder_with_embedder(
        &self,
        folder_id: &str,
        embedder: Option<&dyn KnowledgeEmbedder>,
    ) -> StoreResult<IndexStats> {
        self.index_knowledge_folder_with_control(folder_id, embedder, &IndexControl::default())
    }

    /// Like [`Store::index_knowledge_folder_with_embedder`], with cooperative
    /// cancellation and progress reporting through `control`.
    ///
    /// Files are committed in bounded batches as the run proceeds, so memory use
    /// does not grow with the folder and other writers get the lock in between.
    /// A cancelled run returns `Ok` with [`IndexStats::cancelled`] set: files it
    /// already processed stay indexed, the rest keep their previous index, and
    /// nothing is pruned. Every document is replaced atomically, so the index is
    /// consistent and the next run resumes by skipping the finished files.
    pub fn index_knowledge_folder_with_control(
        &self,
        folder_id: &str,
        embedder: Option<&dyn KnowledgeEmbedder>,
        control: &IndexControl<'_>,
    ) -> StoreResult<IndexStats> {
        const DELETE_BATCH_DOCS: usize = 64;
        const STAT_BATCH_DOCS: usize = 64;

        let started = Instant::now();
        let started_unix = Utc::now().timestamp();
        let persistable_modified_unix = |raw_modified_unix: i64| -> i64 {
            if raw_modified_unix >= started_unix {
                0
            } else {
                raw_modified_unix
            }
        };
        let requested_semantic_model = embedder
            .map(|e| e.model_id().trim())
            .filter(|m| !m.is_empty());

        let (root_path, existing_docs) = self.with_read_snapshot(|conn| {
            let root: String = conn
                .query_row(
                    "SELECT root_path FROM knowledge_folders WHERE id = ?1",
                    params![folder_id],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::not_found("knowledge folder", folder_id))?;

            // Document id -> (chunks with a vector for the requested model, all chunks).
            let mut semantic_coverage: HashMap<String, (usize, usize)> = HashMap::new();
            if let Some(model_id) = requested_semantic_model {
                let mut sem_stmt = conn.prepare(
                    "SELECT document_id,
                            SUM(CASE WHEN semantic_model = ?2 AND semantic_vector_blob IS NOT NULL THEN 1 ELSE 0 END),
                            COUNT(*)
                     FROM knowledge_chunks
                     WHERE folder_id = ?1
                     GROUP BY document_id",
                )?;
                let sem_rows = sem_stmt
                    .query_map(params![folder_id, model_id], |r| {
                        let embedded = usize::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
                        let total = usize::try_from(r.get::<_, i64>(2)?).unwrap_or(0);
                        Ok((r.get::<_, String>(0)?, (embedded, total)))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                semantic_coverage.extend(sem_rows);
            }

            let mut stmt = conn.prepare(
                "SELECT id, relative_path, content_hash, byte_size, modified_unix
                 FROM knowledge_documents
                 WHERE folder_id = ?1",
            )?;
            let rows = stmt
                .query_map(params![folder_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;

            let mut map = HashMap::with_capacity(rows.len());
            for (doc_id, rel_path, content_hash, byte_size, modified_unix) in rows {
                let coverage = semantic_coverage.get(&doc_id).copied();
                let (semantic_chunks, total_chunks) = coverage.unwrap_or((0, 0));
                let has_matching_semantic = requested_semantic_model.is_none()
                    || (total_chunks > 0 && semantic_chunks == total_chunks);
                map.insert(
                    rel_path,
                    ExistingDoc {
                        id: doc_id,
                        content_hash,
                        byte_size,
                        modified_unix,
                        has_matching_semantic,
                        semantic_chunks,
                        missing_semantic_chunks: total_chunks.saturating_sub(semantic_chunks),
                    },
                );
            }
            Ok((PathBuf::from(root), map))
        })?;

        let root_meta = fs::symlink_metadata(&root_path)?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "knowledge folder root is not a valid directory: {}",
                    root_path.display()
                ),
            )));
        }
        let canonical_root = fs::canonicalize(&root_path)?;
        if canonical_root != root_path {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "knowledge folder root path changed unexpectedly: {}",
                    root_path.display()
                ),
            )));
        }

        let ensure_folder_exists_tx = |tx: &rusqlite::Transaction<'_>| -> StoreResult<()> {
            let folder_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM knowledge_folders WHERE id = ?1)",
                params![folder_id],
                |r| r.get(0),
            )?;
            if !folder_exists {
                return Err(StoreError::not_found("knowledge folder", folder_id));
            }
            Ok(())
        };

        let prune_removed_tx = |tx: &rusqlite::Transaction<'_>,
                                doc_ids: &[String]|
         -> StoreResult<()> {
            if doc_ids.is_empty() {
                return Ok(());
            }
            let mut del_chunks =
                tx.prepare_cached("DELETE FROM knowledge_chunks WHERE document_id = ?1")?;
            let mut del_doc = tx.prepare_cached("DELETE FROM knowledge_documents WHERE id = ?1")?;
            for doc_id in doc_ids {
                del_chunks.execute(params![doc_id])?;
                del_doc.execute(params![doc_id])?;
            }
            Ok(())
        };

        let upsert_docs_tx = |tx: &rusqlite::Transaction<'_>,
                              docs: &[PendingDoc]|
         -> StoreResult<usize> {
            if docs.is_empty() {
                return Ok(0);
            }
            let mut find_doc = tx.prepare_cached(
                "SELECT id FROM knowledge_documents
                     WHERE folder_id = ?1 AND relative_path = ?2",
            )?;
            let mut del_chunks =
                tx.prepare_cached("DELETE FROM knowledge_chunks WHERE document_id = ?1")?;
            let mut insert_doc = tx.prepare_cached(
                    "INSERT INTO knowledge_documents
                        (id, folder_id, relative_path, content_hash, byte_size, modified_unix, line_count)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?;
            let mut update_doc = tx.prepare_cached(
                "UPDATE knowledge_documents
                     SET content_hash = ?1, byte_size = ?2, modified_unix = ?3, line_count = ?4
                     WHERE id = ?5",
            )?;
            let mut insert_chunk = tx.prepare_cached(
                    "INSERT INTO knowledge_chunks
                        (id, folder_id, document_id, relative_path, start_line, end_line, content, vector_blob, semantic_vector_blob, semantic_model)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )?;

            let mut written = 0usize;
            for doc in docs {
                let existing_id: Option<String> = find_doc
                    .query_row(params![folder_id, doc.relative_path], |r| r.get(0))
                    .optional()?;

                let target_doc_id = if let Some(live_id) = existing_id {
                    del_chunks.execute(params![live_id])?;
                    update_doc.execute(params![
                        doc.content_hash,
                        doc.byte_size,
                        doc.modified_unix,
                        doc.line_count,
                        live_id,
                    ])?;
                    live_id
                } else {
                    insert_doc.execute(params![
                        doc.id,
                        folder_id,
                        doc.relative_path,
                        doc.content_hash,
                        doc.byte_size,
                        doc.modified_unix,
                        doc.line_count,
                    ])?;
                    doc.id.clone()
                };

                for chunk in &doc.chunks {
                    insert_chunk.execute(params![
                        chunk.id,
                        folder_id,
                        target_doc_id,
                        doc.relative_path,
                        i64::try_from(chunk.start_line).unwrap_or(i64::MAX),
                        i64::try_from(chunk.end_line).unwrap_or(i64::MAX),
                        chunk.content,
                        chunk.vector_blob,
                        chunk.semantic_vector_blob,
                        chunk.semantic_model,
                    ])?;
                    written += 1;
                }
            }
            Ok(written)
        };

        let refresh_stats_tx = |tx: &rusqlite::Transaction<'_>,
                                updates: &[(String, String, i64, i64)]|
         -> StoreResult<()> {
            if updates.is_empty() {
                return Ok(());
            }
            let mut refresh_stat = tx.prepare_cached(
                "UPDATE knowledge_documents
                 SET byte_size = ?1, modified_unix = ?2
                 WHERE folder_id = ?3 AND relative_path = ?4 AND content_hash = ?5",
            )?;
            for (rel_path, content_hash, byte_size, modified_unix) in updates {
                refresh_stat.execute(params![
                    byte_size,
                    modified_unix,
                    folder_id,
                    rel_path,
                    content_hash,
                ])?;
            }
            Ok(())
        };

        let refresh_folder_counts_tx = |tx: &rusqlite::Transaction<'_>| -> StoreResult<()> {
            tx.execute(
                "UPDATE knowledge_folders
                 SET doc_count = (SELECT COUNT(*) FROM knowledge_documents WHERE folder_id = ?1),
                     chunk_count = (SELECT COUNT(*) FROM knowledge_chunks WHERE folder_id = ?1)
                 WHERE id = ?1",
                params![folder_id],
            )?;
            Ok(())
        };

        // Walk disk, fast-skip unchanged files, hash before parsing, redact, chunk,
        // and embed outside the write lock, which is only taken to commit a batch.
        let discovered = walk_indexable_files(&canonical_root, control.is_cancelled)?;
        let total_files = discovered.len();
        let mut cancelled = (control.is_cancelled)();
        if !cancelled {
            (control.on_progress)(0, total_files);
        }
        let mut seen_paths: HashSet<String> = HashSet::with_capacity(discovered.len());
        let mut pending_writes: Vec<PendingDoc> = Vec::new();
        let mut pending_stat_updates: Vec<(String, String, i64, i64)> = Vec::new();
        let mut pending_chunks: usize = 0;
        let mut files_indexed: usize = 0;
        let mut chunks_written: usize = 0;
        let mut files_skipped: usize = 0;
        let mut embed_run = EmbedRun::default();
        let mut semantic_chunks_embedded: usize = 0;
        let mut semantic_chunks_failed: usize = 0;

        for (files_done, file) in discovered.into_iter().enumerate() {
            if cancelled || (control.is_cancelled)() {
                cancelled = true;
                break;
            }
            // Files before this one are finished, whichever path they took below.
            if files_done > 0 {
                (control.on_progress)(files_done, total_files);
            }

            let Some(rel_path) = normalize_relative_path(&canonical_root, &file.path) else {
                files_skipped += 1;
                continue;
            };

            // Fast-path unchanged files using stored (byte_size, modified_unix).
            // Files written during the same second as the run that indexed them are
            // stored with modified_unix = 0 (racy-git guard), so modified_unix > 0
            // guarantees the previous run observed a strictly older mtime.
            // If semantic embeddings are enabled and this document lacks matching
            // semantic vectors, re-index it so semantic vectors are populated —
            // unless the embedder already failed during this run (circuit breaker).
            if let Some(prev) = existing_docs.get(&rel_path)
                && (prev.has_matching_semantic || embed_run.endpoint_unavailable())
                && let Some((byte_size, modified_unix)) = stat_file_safely_within_root(
                    &canonical_root,
                    &file.path,
                    MAX_INDEXABLE_FILE_BYTES,
                )
                && prev.byte_size == byte_size
                && prev.modified_unix == modified_unix
                && modified_unix > 0
                && modified_unix < started_unix
            {
                semantic_chunks_failed += prev.missing_semantic_chunks;
                seen_paths.insert(rel_path);
                files_skipped += 1;
                continue;
            }

            let Some((bytes, meta)) =
                read_file_safely_within_root(&canonical_root, &file.path, MAX_INDEXABLE_FILE_BYTES)
            else {
                files_skipped += 1;
                continue;
            };

            // Compute content hash before UTF-8/PDF parsing so unchanged files
            // inside the same-second window or with touched mtime skip parsing.
            let content_hash = content_hash_hex(&bytes);
            if let Some(prev) = existing_docs.get(&rel_path)
                && (prev.has_matching_semantic || embed_run.endpoint_unavailable())
                && prev.content_hash == content_hash
            {
                semantic_chunks_failed += prev.missing_semantic_chunks;
                let byte_size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
                let modified_unix = persistable_modified_unix(metadata_modified_unix(&meta));
                if prev.byte_size != byte_size || prev.modified_unix != modified_unix {
                    pending_stat_updates.push((
                        rel_path.clone(),
                        content_hash,
                        byte_size,
                        modified_unix,
                    ));
                }
                seen_paths.insert(rel_path);
                files_skipped += 1;
                continue;
            }

            let content_opt = if file.is_pdf {
                extract_pdf_text(&bytes)
            } else {
                extract_utf8_text(&bytes)
            };
            let Some(text) = content_opt else {
                files_skipped += 1;
                continue;
            };

            seen_paths.insert(rel_path.clone());

            // Redact high-confidence secrets before chunking, embedding, or persisting to SQLite.
            let redacted_text = redact_secrets(&text);
            let line_count = redacted_text.lines().count();
            let raw_chunks = chunk_document(&redacted_text);
            if raw_chunks.is_empty() {
                files_skipped += 1;
                continue;
            }

            let semantic_blobs = compute_semantic_chunk_blobs(
                &rel_path,
                &raw_chunks,
                embedder,
                &mut embed_run,
                control.is_cancelled,
            );
            // Embedding may have stopped partway through this file; leave its
            // previous index untouched instead of storing partial vectors.
            if (control.is_cancelled)() {
                cancelled = true;
                break;
            }

            if requested_semantic_model.is_some() {
                let embedded = semantic_blobs.iter().flatten().count();
                // An unchanged file was only revisited for its missing vectors. If
                // this attempt gained none, keep the stored chunks: rewriting them
                // could replace good vectors with nothing during an outage.
                if let Some(prev) = existing_docs.get(&rel_path)
                    && prev.content_hash == content_hash
                    && prev.missing_semantic_chunks > 0
                    && embedded <= prev.semantic_chunks
                {
                    semantic_chunks_failed += prev.missing_semantic_chunks;
                    files_skipped += 1;
                    continue;
                }
                semantic_chunks_embedded += embedded;
                semantic_chunks_failed += semantic_blobs.len() - embedded;
            }

            let mut prepared_chunks = Vec::with_capacity(raw_chunks.len());
            for (chunk, semantic_entry) in raw_chunks.into_iter().zip(semantic_blobs) {
                let vector = embed_chunk(&rel_path, &chunk.content);
                let quantized = quantize_embedding(&vector);
                let (semantic_vector_blob, semantic_model) = match semantic_entry {
                    Some((blob, model)) => (Some(blob), Some(model)),
                    None => (None, None),
                };
                prepared_chunks.push(PreparedChunk {
                    id: Uuid::now_v7().to_string(),
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    content: chunk.content,
                    vector_blob: quantized.to_vec(),
                    semantic_vector_blob,
                    semantic_model,
                });
            }

            let modified_unix = persistable_modified_unix(metadata_modified_unix(&meta));

            let doc_id = existing_docs
                .get(&rel_path)
                .map_or_else(|| Uuid::now_v7().to_string(), |prev| prev.id.clone());

            pending_chunks += prepared_chunks.len();
            files_indexed += 1;
            pending_writes.push(PendingDoc {
                id: doc_id,
                relative_path: rel_path,
                content_hash,
                byte_size: i64::try_from(bytes.len()).unwrap_or(i64::MAX),
                modified_unix,
                line_count: i64::try_from(line_count).unwrap_or(i64::MAX),
                chunks: prepared_chunks,
            });

            if pending_writes.len() >= WRITE_BATCH_DOCS || pending_chunks >= WRITE_BATCH_CHUNKS {
                chunks_written += self.with_tx(|tx| {
                    ensure_folder_exists_tx(tx)?;
                    upsert_docs_tx(tx, &pending_writes)
                })?;
                pending_writes.clear();
                pending_chunks = 0;
            }
        }

        if cancelled {
            // Keep the work already done and refresh the cached counts to match
            // the stored rows. `last_indexed_at` still names the last full run.
            chunks_written += self.with_tx(|tx| {
                ensure_folder_exists_tx(tx)?;
                let written = upsert_docs_tx(tx, &pending_writes)?;
                refresh_stats_tx(tx, &pending_stat_updates)?;
                refresh_folder_counts_tx(tx)?;
                Ok(written)
            })?;
            return Ok(IndexStats {
                files_indexed,
                files_skipped,
                files_removed: 0,
                chunks_written,
                semantic_chunks_embedded,
                semantic_chunks_failed,
                elapsed_ms: elapsed_ms(started),
                cancelled: true,
            });
        }
        (control.on_progress)(total_files, total_files);

        let removed_doc_ids: Vec<String> = existing_docs
            .iter()
            .filter(|(rel_path, _)| !seen_paths.contains(*rel_path))
            .map(|(_, doc)| doc.id.clone())
            .collect();

        let files_removed = removed_doc_ids.len();

        let finalize_folder_tx =
            |tx: &rusqlite::Transaction<'_>, total_chunks_written: usize| -> StoreResult<()> {
                refresh_folder_counts_tx(tx)?;
                tx.execute(
                    "UPDATE knowledge_folders SET last_indexed_at = ?1 WHERE id = ?2",
                    params![to_micros(Utc::now()), folder_id],
                )?;

                if total_chunks_written >= 64 || files_removed >= 32 {
                    tx.execute(
                        "INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES('optimize')",
                        [],
                    )?;
                }
                Ok(())
            };

        let fits_single_tx = removed_doc_ids.len() <= DELETE_BATCH_DOCS
            && pending_stat_updates.len() <= STAT_BATCH_DOCS;

        if fits_single_tx {
            self.with_tx(|tx| {
                ensure_folder_exists_tx(tx)?;
                prune_removed_tx(tx, &removed_doc_ids)?;
                chunks_written += upsert_docs_tx(tx, &pending_writes)?;
                refresh_stats_tx(tx, &pending_stat_updates)?;
                finalize_folder_tx(tx, chunks_written)
            })?;
        } else {
            // Chunk large indexing jobs into bounded transactions so the writer
            // lock is released periodically for streaming checkpoints and UI writes.
            for batch in removed_doc_ids.chunks(DELETE_BATCH_DOCS) {
                self.with_tx(|tx| {
                    ensure_folder_exists_tx(tx)?;
                    prune_removed_tx(tx, batch)
                })?;
            }
            // `pending_writes` never exceeds one batch here: the loop above commits
            // it whenever it fills.
            chunks_written += self.with_tx(|tx| {
                ensure_folder_exists_tx(tx)?;
                upsert_docs_tx(tx, &pending_writes)
            })?;
            for batch in pending_stat_updates.chunks(STAT_BATCH_DOCS) {
                self.with_tx(|tx| {
                    ensure_folder_exists_tx(tx)?;
                    refresh_stats_tx(tx, batch)
                })?;
            }
            self.with_tx(|tx| {
                ensure_folder_exists_tx(tx)?;
                finalize_folder_tx(tx, chunks_written)
            })?;
        }

        Ok(IndexStats {
            files_indexed,
            files_skipped,
            files_removed,
            chunks_written,
            semantic_chunks_embedded,
            semantic_chunks_failed,
            elapsed_ms: elapsed_ms(started),
            cancelled: false,
        })
    }
}
