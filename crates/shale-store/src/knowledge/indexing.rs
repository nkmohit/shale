//! Incremental knowledge folder indexing with optional neural semantic embeddings.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use shale_core::{KnowledgeIndexReport, KnowledgeSkipReason, KnowledgeSkippedFile};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::to_micros;
use crate::windows_path::simplify_windows_path;

use super::chunking::chunk_document;
use super::embeddings::{
    EmbedRun, compute_semantic_chunk_blobs, content_hash_hex, embed_chunk, quantize_embedding,
};
use super::ingestion::{
    DirIdentity, ExistingDoc, PendingDoc, PreparedChunk, ancestor_dirs,
    check_indexable_without_reading, extract_plain_text, folder_created, is_missing,
    may_still_exist, metadata_modified_unix, parent_dir, read_file_safely_within_root,
    stat_file_safely_within_root, volume_id, walk_indexable_files,
};
use super::security::redact_secrets;
use super::{
    IndexControl, IndexStats, KnowledgeEmbedder, MAX_INDEXABLE_FILE_BYTES, MAX_INDEXABLE_FILES,
    WRITE_BATCH_CHUNKS, WRITE_BATCH_DOCS, elapsed_ms,
};
use crate::pdf::{PdfTextError, read_pdf_text};

/// Marks the stored content hash of a PDF with the extractor that read it.
///
/// Unchanged files are otherwise never read again, so an index built before fonts
/// were decoded would keep its garbled text. Change this whenever PDF extraction
/// changes enough that existing indexes should be rebuilt.
const PDF_HASH_PREFIX: &str = "pdf2-";

impl Store {
    /// Incrementally indexes all eligible files under a registered knowledge folder
    /// using the built-in zero-dependency lexical FTS5 BM25 + 256-dim feature-hashed
    /// vector backend.
    ///
    /// Unchanged files (matching deterministic 128-bit content hash) are skipped,
    /// modified files have their chunks atomically replaced, and files deleted
    /// from disk are pruned from SQLite and FTS5. If the folder itself disappears
    /// during the run, the run fails and writes nothing. Files that cannot be indexed are
    /// returned with a reason and stored as [`super::KnowledgeFolder::index_report`].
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

    /// Like [`Store::index_knowledge_folder_with_embedder`], for a run that can be stopped,
    /// reports its progress through `control`, or accepts a folder without its earlier files.
    ///
    /// Files are committed in bounded batches as the run proceeds, so memory use
    /// does not grow with the folder and other writers get the lock in between.
    /// A cancelled run returns `Ok` with [`IndexStats::cancelled`] set: files it
    /// already processed stay indexed, the rest keep their previous index, and
    /// nothing is pruned and no index report is stored. Every document is replaced
    /// atomically, so the index is consistent and the next run resumes by skipping
    /// the finished files.
    pub fn index_knowledge_folder_with_control(
        &self,
        folder_id: &str,
        embedder: Option<&dyn KnowledgeEmbedder>,
        control: &IndexControl<'_>,
    ) -> StoreResult<IndexStats> {
        self.index_knowledge_folder_with_max_documents(
            folder_id,
            embedder,
            control,
            MAX_INDEXABLE_FILES,
        )
    }

    /// Indexing with an explicit document cap, so tests can reach it cheaply.
    pub(super) fn index_knowledge_folder_with_max_documents(
        &self,
        folder_id: &str,
        embedder: Option<&dyn KnowledgeEmbedder>,
        control: &IndexControl<'_>,
        max_documents: usize,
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
            Ok((PathBuf::from(&*simplify_windows_path(&root)), map))
        })?;

        let root_meta = match fs::symlink_metadata(&root_path) {
            Err(err) if is_missing(&err) => {
                return Err(self.mark_folder_unreachable(folder_id, &root_path)?);
            }
            other => other?,
        };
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
        // On Windows the canonical form has a `\\?\` prefix that the stored root lacks.
        // `canonical_root` keeps it, and every containment check below uses that form.
        let is_registered_root = canonical_root == root_path
            || canonical_root.to_str().is_some_and(|canonical| {
                Path::new(&*simplify_windows_path(canonical)) == root_path
            });
        if !is_registered_root {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "knowledge folder root path changed unexpectedly: {}",
                    root_path.display()
                ),
            )));
        }

        // Taken before the check below. If the drive goes away after it, the comparison
        // at the end of the run fails and nothing is written.
        let root_identity = DirIdentity::of(&canonical_root)?;
        // A drive or share that was disconnected before this run can leave an empty
        // mount point behind, or another volume can sit at the same path. Volume ids
        // may change at a restart, so a different one only counts if the folder was not
        // created at the same moment as before and no indexed file is left.
        let current_volume = volume_id(&canonical_root);
        let current_created = folder_created(&canonical_root);
        let last_report = self
            .get_knowledge_folder(folder_id)?
            .index_report
            .unwrap_or_default();
        if !existing_docs.is_empty() && !control.accept_missing_files {
            let is_empty = fs::read_dir(&canonical_root)?.next().is_none();
            let is_same_folder =
                current_created.is_some() && last_report.folder_created == current_created;
            let is_other_volume = last_report.volume_id.is_some()
                && last_report.volume_id != current_volume
                && !is_same_folder
                && !existing_docs
                    .keys()
                    .any(|rel_path| may_still_exist(&canonical_root.join(rel_path)));
            if is_empty || is_other_volume {
                return Err(self.mark_folder_unreachable(folder_id, &root_path)?);
            }
        }

        if (control.is_cancelled)() {
            return Ok(cancelled_run(started));
        }
        if last_report.unreachable {
            // Found again, so another problem in this run must not hide behind the mark.
            self.update_index_report(folder_id, |_, report| report.unreachable = false)?;
        }
        // A drive or network share that disconnects makes every file "not found".
        let ensure_same_root = || -> StoreResult<()> {
            if DirIdentity::of(&canonical_root).is_ok_and(|now| now == root_identity) {
                return Ok(());
            }
            Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "the folder became unavailable while it was being indexed, so nothing \
                     was removed from its index: {}",
                    root_path.display()
                ),
            )))
        };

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

        let folder_counts_tx = |tx: &rusqlite::Transaction<'_>| -> StoreResult<(u64, u64)> {
            let (documents, chunks): (i64, i64) = tx.query_row(
                "SELECT doc_count, chunk_count FROM knowledge_folders WHERE id = ?1",
                params![folder_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((
                u64::try_from(documents).unwrap_or(0),
                u64::try_from(chunks).unwrap_or(0),
            ))
        };

        // The cached counts change together with the rows they count, so they are right
        // during a run and stay right if it never finishes.
        let commit_docs_tx =
            |tx: &rusqlite::Transaction<'_>, docs: &[PendingDoc]| -> StoreResult<usize> {
                ensure_folder_exists_tx(tx)?;
                let written = upsert_docs_tx(tx, docs)?;
                refresh_folder_counts_tx(tx)?;
                Ok(written)
            };

        // Walk disk, fast-skip unchanged files, hash before parsing, redact, chunk,
        // and embed outside the write lock, which is only taken to commit a batch.
        let walk = walk_indexable_files(&canonical_root, control.is_cancelled)?;
        let total_files = walk.files.len();
        let mut cancelled = (control.is_cancelled)();
        if !cancelled {
            (control.on_progress)(0, total_files);
        }
        let mut skipped_files: Vec<KnowledgeSkippedFile> = walk.skipped.clone();
        let evicted_paths: HashSet<&str> = walk
            .skipped
            .iter()
            .filter(|file| file.reason == KnowledgeSkipReason::OnlineOnly)
            .map(|file| file.relative_path.as_str())
            .collect();
        // Every document that stays in the index after this run, old or new.
        // Start with those the walk could not look for: they are not known to be
        // deleted, so they must not be pruned.
        let mut seen_paths: HashSet<String> = existing_docs
            .keys()
            .filter(|rel_path| {
                evicted_paths.contains(rel_path.as_str())
                    || (walk.is_below_unlisted_dir(rel_path)
                        && may_still_exist(&canonical_root.join(rel_path)))
            })
            .cloned()
            .collect();
        let scan_incomplete = walk.truncated;
        // Visit indexed files before new ones, so that at the document cap a new
        // file never takes the place of one that is already indexed.
        let mut discovered: Vec<_> = walk.files.iter().collect();
        discovered.sort_by_key(|file| !existing_docs.contains_key(&file.relative_path));
        // Files the walk listed that answered "not found" afterwards.
        let mut vanished_paths: HashSet<String> = HashSet::new();
        let mut pending_writes: Vec<PendingDoc> = Vec::new();
        let mut pending_stat_updates: Vec<(String, String, i64, i64)> = Vec::new();
        let mut pending_chunks: usize = 0;
        let mut files_indexed: usize = 0;
        let mut chunks_written: usize = 0;
        let mut files_unchanged: usize = 0;
        let mut files_beyond_limit: usize = 0;
        let mut pdfs_unreadable: usize = 0;
        let mut doubtful_files: Vec<String> = Vec::new();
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

            let rel_path = file.relative_path.clone();

            if seen_paths.len() >= max_documents && !existing_docs.contains_key(&rel_path) {
                match check_indexable_without_reading(&file.path, MAX_INDEXABLE_FILE_BYTES) {
                    Ok(()) => files_beyond_limit += 1,
                    Err(reason) => skipped_files.push(KnowledgeSkippedFile {
                        relative_path: rel_path,
                        reason,
                        earlier_passages_kept: false,
                    }),
                }
                continue;
            }

            // The walk did see this file, so what follows decides whether it stays.
            seen_paths.remove(&rel_path);

            // Fast-path unchanged files using stored (byte_size, modified_unix).
            // Files written during the same second as the run that indexed them are
            // stored with modified_unix = 0 (racy-git guard), so modified_unix > 0
            // guarantees the previous run observed a strictly older mtime.
            // If semantic embeddings are enabled and this document lacks matching
            // semantic vectors, re-index it so semantic vectors are populated —
            // unless the embedder already failed during this run (circuit breaker).
            if let Some(prev) = existing_docs.get(&rel_path)
                && (prev.has_matching_semantic || embed_run.endpoint_unavailable())
                && (!file.is_pdf || prev.content_hash.starts_with(PDF_HASH_PREFIX))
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
                files_unchanged += 1;
                continue;
            }

            let (bytes, meta) = match read_file_safely_within_root(
                &canonical_root,
                &file.path,
                MAX_INDEXABLE_FILE_BYTES,
            ) {
                Ok(read) => read,
                Err(reason) => {
                    let mut earlier_passages_kept = false;
                    if reason.is_temporary() {
                        // Deleted since the walk, or its drive is gone. Stop at once
                        // if the whole folder is gone, and otherwise decide below.
                        if !may_still_exist(&file.path) {
                            ensure_same_root()?;
                            vanished_paths.insert(rel_path);
                            continue;
                        }
                        if existing_docs.contains_key(&rel_path) {
                            seen_paths.insert(rel_path.clone());
                            earlier_passages_kept = true;
                        }
                    }
                    skipped_files.push(KnowledgeSkippedFile {
                        relative_path: rel_path,
                        reason,
                        earlier_passages_kept,
                    });
                    continue;
                }
            };

            // Compute content hash before text decoding/PDF parsing so unchanged files
            // inside the same-second window or with touched mtime skip parsing.
            let mut content_hash = content_hash_hex(&bytes);
            if file.is_pdf {
                content_hash.insert_str(0, PDF_HASH_PREFIX);
            }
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
                files_unchanged += 1;
                continue;
            }

            let extracted = if file.is_pdf {
                match read_pdf_text(&bytes) {
                    Ok(pdf) => {
                        if pdf.is_incomplete {
                            pdfs_unreadable += 1;
                            tracing::warn!(
                                file = %rel_path,
                                undecodable_chars = pdf.undecodable_chars,
                                exceeds_limits = pdf.exceeds_limits,
                                "PDF text indexed only in part"
                            );
                        }
                        Ok((pdf.text, None))
                    }
                    Err(err) => {
                        if matches!(
                            err,
                            PdfTextError::Encrypted
                                | PdfTextError::UndecodableFonts
                                | PdfTextError::TooLarge
                        ) {
                            pdfs_unreadable += 1;
                            tracing::warn!(file = %rel_path, error = %err, "PDF not indexed");
                        }
                        Err(KnowledgeSkipReason::ExtractFailed)
                    }
                }
            } else {
                extract_plain_text(&bytes).map(|decoded| (decoded.text, decoded.doubt))
            };
            let (text, doubt) = match extracted {
                Ok(extracted) => extracted,
                Err(reason) => {
                    skipped_files.push(KnowledgeSkippedFile {
                        relative_path: rel_path,
                        reason,
                        earlier_passages_kept: false,
                    });
                    continue;
                }
            };

            // Redact high-confidence secrets before chunking, embedding, or persisting to SQLite.
            let redacted_text = redact_secrets(&text);
            let line_count = redacted_text.lines().count();
            let raw_chunks = chunk_document(&redacted_text);
            if raw_chunks.is_empty() {
                skipped_files.push(KnowledgeSkippedFile {
                    relative_path: rel_path,
                    reason: KnowledgeSkipReason::Empty,
                    earlier_passages_kept: false,
                });
                continue;
            }
            seen_paths.insert(rel_path.clone());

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
                    files_unchanged += 1;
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

            if doubt.is_some() {
                doubtful_files.push(rel_path.clone());
            }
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
                chunks_written += self.with_tx(|tx| commit_docs_tx(tx, &pending_writes))?;
                pending_writes.clear();
                pending_chunks = 0;
                (control.on_commit)();
            }
        }

        if cancelled {
            // Keep the work already done. `last_indexed_at` and the stored report
            // still describe the last full run.
            let (written, (total_documents, total_chunks)) = self.with_tx(|tx| {
                let written = commit_docs_tx(tx, &pending_writes)?;
                refresh_stats_tx(tx, &pending_stat_updates)?;
                Ok((written, folder_counts_tx(tx)?))
            })?;
            chunks_written += written;
            if chunks_written > 0 {
                self.knowledge_vectors.forget_folder(folder_id);
            }
            return Ok(IndexStats {
                files_indexed,
                files_skipped: files_unchanged + skipped_files.len(),
                files_unchanged,
                skipped_files,
                doubtful_files,
                pdfs_unreadable,
                truncated: scan_incomplete || files_beyond_limit > 0,
                eligible_files: seen_paths.len() + files_beyond_limit,
                scan_incomplete,
                files_removed: 0,
                chunks_written,
                semantic_chunks_embedded,
                semantic_chunks_failed,
                total_documents,
                total_chunks,
                elapsed_ms: elapsed_ms(started),
                cancelled: true,
            });
        }
        (control.on_progress)(total_files, total_files);

        // What is left is either excluded, unusable (both removed), or not found. "Not
        // found" removes a file only if its directory can be listed before and after
        // the lookup. Otherwise its drive may be gone, so keep and report the file.
        let unusable_paths: HashSet<&str> = skipped_files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        let mut undecided_by_dir: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
        for rel_path in existing_docs
            .keys()
            .filter(|rel_path| {
                !seen_paths.contains(*rel_path) && !unusable_paths.contains(rel_path.as_str())
            })
            .chain(
                vanished_paths
                    .iter()
                    .filter(|rel_path| !existing_docs.contains_key(*rel_path)),
            )
        {
            undecided_by_dir
                .entry(parent_dir(rel_path))
                .or_default()
                .push(rel_path);
        }
        let mut unavailable_files: Vec<KnowledgeSkippedFile> = Vec::new();
        for (dir_rel, rel_paths) in undecided_by_dir {
            let provable_before = walk.absence_proves_deletion(&canonical_root, dir_rel);
            let lookups: Vec<_> = rel_paths
                .into_iter()
                .map(|rel_path| {
                    (
                        rel_path,
                        fs::symlink_metadata(canonical_root.join(rel_path)),
                    )
                })
                .collect();
            let provable =
                provable_before && walk.absence_proves_deletion(&canonical_root, dir_rel);
            for (rel_path, lookup) in lookups {
                let is_gone = match lookup {
                    Err(err) if is_missing(&err) => provable,
                    Ok(meta) if !meta.is_file() => true,
                    // It is there. Unless it vanished for a moment during this run,
                    // the walk left it out on purpose.
                    _ => {
                        !vanished_paths.contains(rel_path) && !walk.is_below_vanished_dir(rel_path)
                    }
                };
                if !is_gone {
                    unavailable_files.push(KnowledgeSkippedFile {
                        relative_path: rel_path.clone(),
                        reason: KnowledgeSkipReason::Unreadable,
                        earlier_passages_kept: existing_docs.contains_key(rel_path),
                    });
                }
            }
        }
        ensure_same_root()?;

        // Say where answers can still quote passages from below a skipped directory.
        let kept_scopes: HashSet<&str> = seen_paths
            .iter()
            .filter(|rel_path| {
                evicted_paths.contains(rel_path.as_str()) || walk.is_below_unlisted_dir(rel_path)
            })
            .flat_map(|rel_path| ancestor_dirs(rel_path).chain([rel_path.as_str()]))
            .collect();
        for file in &mut skipped_files {
            let scope = match file.reason {
                KnowledgeSkipReason::IgnoreFileUnavailable => parent_dir(&file.relative_path),
                _ if file.relative_path == "./" => "",
                _ => file.relative_path.trim_end_matches('/'),
            };
            file.earlier_passages_kept |= file.reason.is_temporary() && kept_scopes.contains(scope);
        }
        seen_paths.extend(
            unavailable_files
                .iter()
                .filter(|file| file.earlier_passages_kept)
                .map(|file| file.relative_path.clone()),
        );
        skipped_files.append(&mut unavailable_files);

        let removed_doc_ids: Vec<String> = existing_docs
            .iter()
            .filter(|(rel_path, _)| !seen_paths.contains(*rel_path))
            .map(|(_, doc)| doc.id.clone())
            .collect();

        // Real failures first: online-only and empty files can be numerous, and must
        // not push the failures out of the bounded report.
        skipped_files.sort_by(|a, b| {
            let rank = |reason| match reason {
                KnowledgeSkipReason::Empty => 2,
                KnowledgeSkipReason::OnlineOnly => 1,
                _ => 0,
            };
            (rank(a.reason), &a.relative_path).cmp(&(rank(b.reason), &b.relative_path))
        });
        let online_only_count = skipped_files
            .iter()
            .filter(|file| file.reason == KnowledgeSkipReason::OnlineOnly)
            .count();
        let mut report = KnowledgeIndexReport {
            skipped_files: skipped_files
                .iter()
                .take(KnowledgeIndexReport::MAX_LISTED_FILES)
                .cloned()
                .collect(),
            failed_count: skipped_files.len() - online_only_count,
            online_only_count,
            truncated: scan_incomplete || files_beyond_limit > 0,
            eligible_files: seen_paths.len() + files_beyond_limit,
            scan_incomplete,
            storage_bytes: None,
            volume_id: current_volume,
            unreachable: false,
            folder_created: current_created,
            resume_tried: false,
        };

        let files_removed = removed_doc_ids.len();

        // Returns the document and chunk counts after the run.
        let mut finalize_folder_tx = |tx: &rusqlite::Transaction<'_>,
                                      total_chunks_written: usize|
         -> StoreResult<(u64, u64)> {
            refresh_folder_counts_tx(tx)?;
            if total_chunks_written >= 64 || files_removed >= 32 {
                tx.execute(
                    "INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES('optimize')",
                    [],
                )?;
            }
            report.storage_bytes = Some(index_storage_bytes(tx, folder_id)?);
            let report_json = serde_json::to_string(&report)?;
            tx.execute(
                "UPDATE knowledge_folders
                 SET last_indexed_at = ?1, index_report_json = ?2
                 WHERE id = ?3",
                params![to_micros(Utc::now()), report_json, folder_id],
            )?;
            folder_counts_tx(tx)
        };

        let fits_single_tx = removed_doc_ids.len() <= DELETE_BATCH_DOCS
            && pending_stat_updates.len() <= STAT_BATCH_DOCS;

        let (total_documents, total_chunks) = if fits_single_tx {
            self.with_tx(|tx| {
                ensure_folder_exists_tx(tx)?;
                prune_removed_tx(tx, &removed_doc_ids)?;
                chunks_written += upsert_docs_tx(tx, &pending_writes)?;
                refresh_stats_tx(tx, &pending_stat_updates)?;
                finalize_folder_tx(tx, chunks_written)
            })?
        } else {
            // Chunk large indexing jobs into bounded transactions so the writer
            // lock is released periodically for streaming checkpoints and UI writes.
            for batch in removed_doc_ids.chunks(DELETE_BATCH_DOCS) {
                self.with_tx(|tx| {
                    ensure_folder_exists_tx(tx)?;
                    prune_removed_tx(tx, batch)?;
                    refresh_folder_counts_tx(tx)
                })?;
            }
            // `pending_writes` never exceeds one batch here: the loop above commits
            // it whenever it fills.
            chunks_written += self.with_tx(|tx| commit_docs_tx(tx, &pending_writes))?;
            for batch in pending_stat_updates.chunks(STAT_BATCH_DOCS) {
                self.with_tx(|tx| {
                    ensure_folder_exists_tx(tx)?;
                    refresh_stats_tx(tx, batch)
                })?;
            }
            self.with_tx(|tx| {
                ensure_folder_exists_tx(tx)?;
                finalize_folder_tx(tx, chunks_written)
            })?
        };

        if chunks_written > 0 || files_removed > 0 {
            self.knowledge_vectors.forget_folder(folder_id);
        }

        Ok(IndexStats {
            files_indexed,
            files_skipped: files_unchanged + skipped_files.len(),
            files_unchanged,
            skipped_files,
            doubtful_files,
            pdfs_unreadable,
            truncated: report.truncated,
            eligible_files: report.eligible_files,
            scan_incomplete,
            files_removed,
            chunks_written,
            semantic_chunks_embedded,
            semantic_chunks_failed,
            total_documents,
            total_chunks,
            elapsed_ms: elapsed_ms(started),
            cancelled: false,
        })
    }

    /// Records that the files of a folder are not at its path, without touching its
    /// index, and returns the error that ends the run.
    fn mark_folder_unreachable(
        &self,
        folder_id: &str,
        root_path: &Path,
    ) -> StoreResult<StoreError> {
        self.update_index_report(folder_id, |_, report| report.unreachable = true)?;
        Ok(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "the folder is not reachable or is empty, so its index was left unchanged. \
                 Reconnect its drive or share, or remove the folder from Shale: {}",
                root_path.display()
            ),
        )))
    }
}

fn cancelled_run(started: Instant) -> IndexStats {
    IndexStats {
        cancelled: true,
        elapsed_ms: elapsed_ms(started),
        ..Default::default()
    }
}

/// Approximate database space used by the index of a folder: its passages, their
/// vectors, and its share of the full-text index.
///
/// All folders share one full-text index, so its size is divided by chunk count.
fn index_storage_bytes(conn: &rusqlite::Connection, folder_id: &str) -> StoreResult<u64> {
    let bytes: i64 = conn.query_row(
        "SELECT COALESCE(SUM(
                    OCTET_LENGTH(content) + LENGTH(vector_blob)
                    + COALESCE(LENGTH(semantic_vector_blob), 0)
                ), 0)
                + COALESCE(
                    (SELECT SUM(LENGTH(block)) FROM knowledge_chunks_fts_data)
                    * COUNT(*) / (SELECT COUNT(*) FROM knowledge_chunks),
                    0
                )
         FROM knowledge_chunks
         WHERE folder_id = ?1",
        params![folder_id],
        |r| r.get(0),
    )?;
    Ok(u64::try_from(bytes).unwrap_or(0))
}
