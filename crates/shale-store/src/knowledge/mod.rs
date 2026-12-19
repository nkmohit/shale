//! Local folder knowledge base: safe file ingestion, line-aware chunking,
//! built-in lexical BM25 + feature-hashed vector retrieval, optional neural
//! semantic embeddings via external/local `/v1/embeddings` endpoints, and cited
//! prompt context formatting.
//!
//! By default, all indexing and retrieval run 100% offline inside Shale's local
//! SQLite database using FTS5 BM25 + 256-dimensional quantized `i8` **lexical
//! feature-hashed vectors** (hashed words, identifier sub-tokens, bigrams, and
//! character/CJK n-grams — not a learned neural embedding model). When an
//! optional [`KnowledgeEmbedder`] (such as Ollama or an OpenAI-compatible
//! `/v1/embeddings` endpoint) is configured, Shale also stores L2-normalized
//! `f32` neural semantic embeddings for paraphrased retrieval and automatically
//! falls back to the built-in lexical backend if the endpoint is disabled or
//! unavailable.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::{from_micros, to_micros};
use crate::search::sanitize_fts_query;

mod chunking;
mod citations;
mod embeddings;
mod ingestion;
mod retrieval;
mod security;

pub use crate::pdf::extract_pdf_text;
pub use chunking::chunk_document;
pub use citations::format_cited_context;
pub use embeddings::{
    cosine_similarity_f32_le, cosine_similarity_quantized, embed_text, encode_semantic_vector,
    normalize_f32_vector, quantize_embedding,
};
pub use security::{is_sensitive_file_name, redact_secrets};

use embeddings::{compute_semantic_chunk_blobs, content_hash_hex, embed_chunk};
#[cfg(test)]
use ingestion::walk_indexable_files_with_limits;
use ingestion::{
    ExistingDoc, PendingDoc, PreparedChunk, extract_utf8_text, metadata_modified_unix,
    normalize_relative_path, read_file_safely_within_root, stat_file_safely_within_root,
    walk_indexable_files,
};
use retrieval::{
    CandidateChunk, FtsHitRow, count_eligible_chunks, count_eligible_semantic_chunks,
    extract_cjk_query_terms, extract_lexical_evidence_terms, fetch_chunks_by_rowids,
    has_lexical_vector_evidence, run_cjk_substring_candidates, run_fts_candidates,
    sanitize_fts_or_query, scan_semantic_vector_candidates, scan_vector_candidates,
};

/// Dimensionality of the built-in 256-dim lexical feature-hashed vector
/// (signed FNV-1a token/n-gram hashing, not a learned neural embedding).
pub const EMBEDDING_DIM: usize = 256;

/// Maximum single-file size eligible for indexing (2 MiB).
pub const MAX_INDEXABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum directory nesting depth traversed beneath a registered knowledge folder root.
pub const MAX_WALK_DEPTH: usize = 32;

/// Maximum number of indexable files discovered per knowledge folder.
pub const MAX_INDEXABLE_FILES: usize = 10_000;

/// Maximum number of directories visited during a single folder walk.
const MAX_WALK_DIRS: usize = 20_000;

/// Maximum size in bytes of a `.gitignore` or `.shaleignore` file read during walking.
const MAX_IGNORE_FILE_BYTES: u64 = 256 * 1024;

/// Maximum number of ignore rules accumulated in a single traversal branch.
const MAX_IGNORE_RULES: usize = 4_096;

/// Replacement token for redacted inline API keys and credentials.
const REDACTED_SECRET_PLACEHOLDER: &str = "[REDACTED_SECRET]";

/// Replacement token for redacted bearer authorization credentials.
const REDACTED_TOKEN_PLACEHOLDER: &str = "[REDACTED_TOKEN]";

/// Replacement token for redacted PEM private key blocks.
const REDACTED_PRIVATE_KEY_PLACEHOLDER: &str = "[REDACTED_PRIVATE_KEY]";

/// Minimum preferred line count per chunk before searching for a split boundary.
const MIN_CHUNK_LINES: usize = 35;
/// Target line count per chunk.
const TARGET_CHUNK_LINES: usize = 45;
/// Maximum line count per chunk.
const MAX_CHUNK_LINES: usize = 60;
/// Line overlap between consecutive chunks from the same file.
const CHUNK_OVERLAP_LINES: usize = 8;
/// Maximum character budget for a single stored chunk (guards minified files).
const MAX_CHUNK_CHARS: usize = 8_000;
/// Maximum character length returned in a single passage excerpt.
const MAX_EXCERPT_CHARS: usize = 4_000;

/// RRF smoothing constant (`1 / (RRF_K + rank)`).
const RRF_K: f32 = 60.0;
/// Minimum cosine similarity required for a pure lexical-vector (non-FTS5) hit.
const MIN_VECTOR_SIMILARITY: f32 = 0.20;
/// Minimum cosine similarity required for a pure neural-semantic (non-FTS5) hit.
const MIN_SEMANTIC_SIMILARITY: f32 = 0.25;
/// Maximum number of chunk texts sent per [`KnowledgeEmbedder::embed_batch`] call.
const EMBED_BATCH_SIZE: usize = 32;
/// Automatically scan all enabled vectors alongside FTS5 up to this chunk count.
const VECTOR_FULL_SCAN_THRESHOLD: i64 = 4_000;
/// Upper bound on rows scanned during pure-vector fallback for very large indexes.
const MAX_VECTOR_FALLBACK_SCAN: i64 = 12_000;
/// Maximum terms included in the disjunctive FTS5 fallback query.
const MAX_OR_TERMS: usize = 12;

/// Directories always skipped during recursive folder traversal.
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".venv",
    "target",
    "node_modules",
    "dist",
    "build",
    "vendor",
    "__pycache__",
];

/// Supported lowercase file extensions (excluding `.pdf`, handled separately).
const TEXT_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "py", "go", "java", "c", "cpp", "h", "hpp", "sql", "sh", "css",
    "html", "md", "markdown", "txt", "rst", "toml", "json", "yaml", "yml",
];

/// Common English stop words de-emphasized in lexical vector hashing and OR-fallback FTS5.
const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "can", "do", "does", "for", "from",
    "has", "have", "how", "in", "into", "is", "it", "its", "of", "on", "or", "that", "the",
    "their", "then", "there", "these", "they", "this", "to", "was", "were", "what", "when",
    "where", "which", "who", "why", "will", "with", "you", "your",
];

/// Synchronous backend interface for optional neural semantic embeddings
/// (e.g. backed by an Ollama or OpenAI-compatible `/v1/embeddings` endpoint).
///
/// Errors returned by [`KnowledgeEmbedder::embed_batch`] never abort indexing or
/// retrieval: [`Store`] logs a warning and falls back cleanly to its built-in
/// lexical BM25 + 256-dim feature-hashed vectors.
pub trait KnowledgeEmbedder: Send + Sync {
    /// Stable model identifier stored alongside semantic vectors in SQLite so
    /// queries only compare vectors produced in the same embedding space.
    fn model_id(&self) -> &str;

    /// Computes one dense `f32` embedding vector per input text in order.
    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String>;
}

/// Retrieval backend actually used to score a [`KnowledgeSearchResult`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum KnowledgeRetrievalMode {
    /// Built-in zero-dependency lexical FTS5 BM25 + 256-dim feature-hashed vectors
    /// (not neural semantic embeddings).
    #[default]
    LexicalHybrid,
    /// FTS5 BM25 fused with neural semantic cosine similarity from `model_id`
    /// (falling back to lexical vectors for chunks lacking matching semantic vectors).
    SemanticHybrid { model_id: String },
}

/// A registered local directory indexed into Shale's knowledge base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeFolder {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub enabled: bool,
    pub doc_count: u64,
    pub chunk_count: u64,
    pub last_indexed_at: Option<DateTime<Utc>>,
}

/// Summary metrics returned by [`Store::index_knowledge_folder`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStats {
    /// New or modified files parsed and written in this run.
    pub files_indexed: usize,
    /// Unchanged, binary, empty, or oversized eligible files skipped in this run.
    pub files_skipped: usize,
    /// Previously indexed files deleted from disk and pruned from the index.
    pub files_removed: usize,
    /// Total chunks inserted into SQLite in this run.
    pub chunks_written: usize,
    /// Wall-clock duration of the indexing run in milliseconds.
    pub elapsed_ms: u64,
}

/// A single retrieved passage with exact 1-indexed source citation coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CitedPassage {
    /// 1-indexed citation number (`[1]`, `[2]`, …).
    pub citation_index: usize,
    /// Owning [`KnowledgeFolder::id`].
    pub folder_id: String,
    /// Forward-slash-normalized path relative to the knowledge folder root.
    pub relative_path: String,
    /// 1-indexed inclusive starting line number.
    pub start_line: usize,
    /// 1-indexed inclusive ending line number.
    pub end_line: usize,
    /// Retrieved passage text corresponding to `start_line..=end_line`.
    pub excerpt: String,
    /// Combined hybrid retrieval score (higher is more relevant).
    pub score: f32,
}

/// Result of [`Store::query_knowledge`] and semantic query variants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeSearchResult {
    pub passages: Vec<CitedPassage>,
    pub elapsed_ms: u64,
    /// Indicates whether retrieval used neural semantic embeddings or the
    /// built-in lexical BM25 + feature-hashed fallback.
    #[serde(default)]
    pub retrieval_mode: KnowledgeRetrievalMode,
}

/// One line-accurate chunk produced by [`chunk_document`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineChunk {
    /// 1-indexed inclusive starting line number.
    pub start_line: usize,
    /// 1-indexed inclusive ending line number.
    pub end_line: usize,
    /// Chunk text.
    pub content: String,
}

// ---------------------------------------------------------------------------
// Store CRUD, indexing, and hybrid query methods
// ---------------------------------------------------------------------------

impl Store {
    /// Registers a local directory as a knowledge folder.
    ///
    /// The path must exist and refer to a directory. It is canonicalized before
    /// being stored so incremental re-indexing has a stable root. Registering a
    /// directory whose canonical path is already present returns the existing
    /// folder idempotently.
    pub fn add_knowledge_folder(
        &self,
        name: &str,
        root_path: impl AsRef<Path>,
    ) -> StoreResult<KnowledgeFolder> {
        let canonical = fs::canonicalize(root_path.as_ref())?;
        if !canonical.is_dir() {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "knowledge folder root path is not a directory",
            )));
        }
        let root_str = canonical.to_string_lossy().into_owned();
        let trimmed_name = name.trim();
        let final_name = if trimmed_name.is_empty() {
            canonical
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Knowledge Folder")
                .to_owned()
        } else {
            trimmed_name.to_owned()
        };

        self.with_tx(|tx| {
            let existing = tx
                .query_row(
                    "SELECT id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at
                     FROM knowledge_folders
                     WHERE root_path = ?1",
                    params![root_str],
                    read_folder_row,
                )
                .optional()?;
            if let Some(row) = existing {
                return row.into_folder();
            }

            let folder = KnowledgeFolder {
                id: Uuid::now_v7().to_string(),
                name: final_name,
                root_path: root_str,
                enabled: true,
                doc_count: 0,
                chunk_count: 0,
                last_indexed_at: None,
            };

            tx.execute(
                "INSERT INTO knowledge_folders
                    (id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at)
                 VALUES (?1, ?2, ?3, ?4, 0, 0, NULL)",
                params![folder.id, folder.name, folder.root_path, 1_i64],
            )?;
            Ok(folder)
        })
    }

    /// Lists all registered knowledge folders ordered by name then id.
    pub fn list_knowledge_folders(&self) -> StoreResult<Vec<KnowledgeFolder>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at
                 FROM knowledge_folders
                 ORDER BY name COLLATE NOCASE ASC, id ASC",
            )?;
            let rows = stmt
                .query_map([], read_folder_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(FolderRow::into_folder).collect()
        })
    }

    /// Lists indexed documents across registered knowledge folders for `@file`
    /// composer autocomplete, optionally filtered by a case-insensitive substring
    /// match against `relative_path` or `folder.name`.
    pub fn list_indexed_files(
        &self,
        query: &str,
        limit: usize,
    ) -> StoreResult<Vec<shale_core::IndexedFileEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped = i64::try_from(limit.min(200)).unwrap_or(200);
        let needle = query.trim().to_ascii_lowercase();
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT f.id, f.name, f.root_path, d.relative_path, d.byte_size
                 FROM knowledge_documents d
                 JOIN knowledge_folders f ON f.id = d.folder_id
                 WHERE (?1 = '' OR LOWER(d.relative_path) LIKE '%' || ?1 || '%' OR LOWER(f.name) LIKE '%' || ?1 || '%')
                 ORDER BY d.relative_path COLLATE NOCASE ASC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![needle, capped], |row| {
                    let folder_id: String = row.get(0)?;
                    let folder_name: String = row.get(1)?;
                    let root_path: String = row.get(2)?;
                    let relative_path: String = row.get(3)?;
                    let byte_size: i64 = row.get(4)?;
                    let abs = Path::new(&root_path).join(&relative_path);
                    Ok(shale_core::IndexedFileEntry {
                        folder_id,
                        folder_name,
                        relative_path,
                        absolute_path: abs.to_string_lossy().into_owned(),
                        size_bytes: u64::try_from(byte_size).unwrap_or(0),
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Fetches a single knowledge folder by id.
    pub fn get_knowledge_folder(&self, folder_id: &str) -> StoreResult<KnowledgeFolder> {
        self.with_read_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at
                     FROM knowledge_folders
                     WHERE id = ?1",
                    params![folder_id],
                    read_folder_row,
                )
                .optional()?
                .ok_or_else(|| StoreError::not_found("knowledge folder", folder_id))?;
            row.into_folder()
        })
    }

    /// Removes a knowledge folder along with all of its indexed documents,
    /// chunks, and FTS5 entries.
    ///
    /// Returns `Ok(true)` if the folder existed and was deleted.
    pub fn remove_knowledge_folder(&self, folder_id: &str) -> StoreResult<bool> {
        self.with_tx(|tx| {
            // Explicitly delete chunks before parents so external-content FTS5
            // DELETE triggers always run cleanly regardless of cascade behavior.
            tx.execute(
                "DELETE FROM knowledge_chunks WHERE folder_id = ?1",
                params![folder_id],
            )?;
            tx.execute(
                "DELETE FROM knowledge_documents WHERE folder_id = ?1",
                params![folder_id],
            )?;
            let deleted = tx.execute(
                "DELETE FROM knowledge_folders WHERE id = ?1",
                params![folder_id],
            )?;
            Ok(deleted > 0)
        })
    }

    /// Enables or disables a knowledge folder for search queries.
    pub fn toggle_knowledge_folder(&self, folder_id: &str, enabled: bool) -> StoreResult<()> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE knowledge_folders SET enabled = ?1 WHERE id = ?2",
                params![i64::from(enabled), folder_id],
            )?;
            if changed == 0 {
                return Err(StoreError::not_found("knowledge folder", folder_id));
            }
            Ok(())
        })
    }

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
    /// If `embedder` fails on any batch, indexing logs a warning and falls back
    /// cleanly to the built-in lexical vectors without failing the run.
    pub fn index_knowledge_folder_with_embedder(
        &self,
        folder_id: &str,
        embedder: Option<&dyn KnowledgeEmbedder>,
    ) -> StoreResult<IndexStats> {
        const DELETE_BATCH_DOCS: usize = 64;
        const WRITE_BATCH_DOCS: usize = 32;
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

            let mut docs_with_matching_semantic: HashSet<String> = HashSet::new();
            if let Some(model_id) = requested_semantic_model {
                let mut sem_stmt = conn.prepare(
                    "SELECT document_id
                     FROM knowledge_chunks
                     WHERE folder_id = ?1
                     GROUP BY document_id
                     HAVING COUNT(*) > 0
                        AND SUM(CASE WHEN semantic_model = ?2 AND semantic_vector_blob IS NOT NULL THEN 1 ELSE 0 END) = COUNT(*)",
                )?;
                let sem_rows = sem_stmt
                    .query_map(params![folder_id, model_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                docs_with_matching_semantic.extend(sem_rows);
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
                let has_matching_semantic = requested_semantic_model
                    .is_none_or(|_| docs_with_matching_semantic.contains(&doc_id));
                map.insert(
                    rel_path,
                    ExistingDoc {
                        id: doc_id,
                        content_hash,
                        byte_size,
                        modified_unix,
                        has_matching_semantic,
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

        // Walk disk, fast-skip unchanged files, hash before parsing, redact, chunk,
        // and embed outside the write lock.
        let discovered = walk_indexable_files(&canonical_root)?;
        let mut seen_paths: HashSet<String> = HashSet::with_capacity(discovered.len());
        let mut pending_writes: Vec<PendingDoc> = Vec::new();
        let mut pending_stat_updates: Vec<(String, String, i64, i64)> = Vec::new();
        let mut files_skipped: usize = 0;
        let mut embedder_failed = false;

        for file in discovered {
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
                && (prev.has_matching_semantic || embedder_failed)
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
                && (prev.has_matching_semantic || embedder_failed)
                && prev.content_hash == content_hash
            {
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
                &mut embedder_failed,
            );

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

            pending_writes.push(PendingDoc {
                id: doc_id,
                relative_path: rel_path,
                content_hash,
                byte_size: i64::try_from(bytes.len()).unwrap_or(i64::MAX),
                modified_unix,
                line_count: i64::try_from(line_count).unwrap_or(i64::MAX),
                chunks: prepared_chunks,
            });
        }

        let removed_doc_ids: Vec<String> = existing_docs
            .iter()
            .filter(|(rel_path, _)| !seen_paths.contains(*rel_path))
            .map(|(_, doc)| doc.id.clone())
            .collect();

        let files_indexed = pending_writes.len();
        let files_removed = removed_doc_ids.len();
        let mut chunks_written: usize = 0;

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

        let finalize_folder_tx =
            |tx: &rusqlite::Transaction<'_>, total_chunks_written: usize| -> StoreResult<()> {
                let doc_count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM knowledge_documents WHERE folder_id = ?1",
                    params![folder_id],
                    |r| r.get(0),
                )?;
                let chunk_count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM knowledge_chunks WHERE folder_id = ?1",
                    params![folder_id],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "UPDATE knowledge_folders
                 SET doc_count = ?1, chunk_count = ?2, last_indexed_at = ?3
                 WHERE id = ?4",
                    params![doc_count, chunk_count, to_micros(Utc::now()), folder_id],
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
            && pending_writes.len() <= WRITE_BATCH_DOCS
            && pending_stat_updates.len() <= STAT_BATCH_DOCS;

        if fits_single_tx {
            self.with_tx(|tx| {
                ensure_folder_exists_tx(tx)?;
                prune_removed_tx(tx, &removed_doc_ids)?;
                chunks_written = upsert_docs_tx(tx, &pending_writes)?;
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
            for batch in pending_writes.chunks(WRITE_BATCH_DOCS) {
                chunks_written += self.with_tx(|tx| {
                    ensure_folder_exists_tx(tx)?;
                    upsert_docs_tx(tx, batch)
                })?;
            }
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
            elapsed_ms: elapsed_ms(started),
        })
    }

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
        let started = Instant::now();
        if top_k == 0 || !query.chars().any(char::is_alphanumeric) {
            return Ok(KnowledgeSearchResult {
                passages: Vec::new(),
                elapsed_ms: elapsed_ms(started),
                retrieval_mode: KnowledgeRetrievalMode::LexicalHybrid,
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

        let (passages, retrieval_mode) = self.with_read_snapshot(|conn| {
            let active_semantic: Option<(&str, &[f32])> = if let Some((model_id, ref unit_vec)) =
                normalized_semantic
            {
                let expected_blob_len = unit_vec.len().saturating_mul(std::mem::size_of::<f32>());
                let semantic_chunks = count_eligible_semantic_chunks(
                    conn,
                    filtered_folders.as_deref(),
                    model_id,
                    Some(expected_blob_len),
                )?;
                if semantic_chunks > 0 {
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

            // Stage 2: Vector candidate augmentation.
            // When neural semantic embeddings are available for the active model,
            // scan them directly so paraphrased queries with zero lexical overlap
            // retrieve the right passages. Otherwise run the built-in lexical
            // feature-hashed vector scan.
            if let Some((model_id, unit_vec)) = active_semantic {
                let top_sem_rowids = scan_semantic_vector_candidates(
                    conn,
                    unit_vec,
                    model_id,
                    filtered_folders.as_deref(),
                    vec_limit,
                    MAX_VECTOR_FALLBACK_SCAN,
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
            } else {
                let eligible_chunk_count =
                    count_eligible_chunks(conn, filtered_folders.as_deref())?;
                let need_vector_scan = eligible_chunk_count > 0
                    && (eligible_chunk_count <= VECTOR_FULL_SCAN_THRESHOLD
                        || fts_order.len() < (top_k.saturating_mul(3)).max(15));

                if need_vector_scan {
                    let top_vec_rowids = scan_vector_candidates(
                        conn,
                        &query_vec,
                        filtered_folders.as_deref(),
                        vec_limit,
                        MAX_VECTOR_FALLBACK_SCAN,
                    )?;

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

            Ok((passages, mode))
        })?;

        Ok(KnowledgeSearchResult {
            passages,
            elapsed_ms: elapsed_ms(started),
            retrieval_mode,
        })
    }
}

// ---------------------------------------------------------------------------
// Row decoding & UTF-8 safe utilities
// ---------------------------------------------------------------------------

struct FolderRow {
    id: String,
    name: String,
    root_path: String,
    enabled: bool,
    doc_count: i64,
    chunk_count: i64,
    last_indexed_at: Option<i64>,
}

impl FolderRow {
    fn into_folder(self) -> StoreResult<KnowledgeFolder> {
        Ok(KnowledgeFolder {
            id: self.id,
            name: self.name,
            root_path: self.root_path,
            enabled: self.enabled,
            doc_count: u64::try_from(self.doc_count).unwrap_or(0),
            chunk_count: u64::try_from(self.chunk_count).unwrap_or(0),
            last_indexed_at: self
                .last_indexed_at
                .map(|m| from_micros("knowledge folder last_indexed_at", m))
                .transpose()?,
        })
    }
}

fn read_folder_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FolderRow> {
    Ok(FolderRow {
        id: r.get(0)?,
        name: r.get(1)?,
        root_path: r.get(2)?,
        enabled: r.get(3)?,
        doc_count: r.get(4)?,
        chunk_count: r.get(5)?,
        last_indexed_at: r.get(6)?,
    })
}

fn truncate_chars(s: &str, max_chars: usize) -> &str {
    s.char_indices()
        .nth(max_chars)
        .map_or(s, |(byte_idx, _)| &s[..byte_idx])
}

fn truncate_with_ellipsis(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let prefix = truncate_chars(s, max_chars - 1);
    let mut out = String::with_capacity(prefix.len() + 3);
    out.push_str(prefix);
    out.push('…');
    out
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn walk_enforces_file_count_and_depth_limits() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let root = fs::canonicalize(dir.path())?;

        for i in 0..25usize {
            fs::write(root.join(format!("file_{i:02}.txt")), "hello\n")?;
        }
        let capped = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 10)?;
        assert_eq!(capped.len(), 10);
        // Deterministic ordering: first 10 sorted filenames.
        assert!(capped[0].path.ends_with("file_00.txt"));
        assert!(capped[9].path.ends_with("file_09.txt"));

        let deep = root.join("a/b/c/d");
        fs::create_dir_all(&deep)?;
        fs::write(root.join("a/b/ok.txt"), "depth 2\n")?;
        fs::write(deep.join("too_deep.txt"), "depth 4\n")?;

        let depth_capped = walk_indexable_files_with_limits(&root, 2, 100)?;
        assert!(depth_capped.iter().any(|f| f.path.ends_with("ok.txt")));
        assert!(
            !depth_capped
                .iter()
                .any(|f| f.path.ends_with("too_deep.txt"))
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn read_file_safely_rejects_symlinks_and_outside_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let dir = tempdir()?;
        let base = fs::canonicalize(dir.path())?;
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("sub"))?;
        fs::create_dir_all(&outside)?;

        let ok_file = root.join("sub/ok.txt");
        fs::write(&ok_file, "legitimate payload")?;
        let empty_file = root.join("sub/empty.txt");
        fs::write(&empty_file, "")?;
        let big_file = root.join("sub/big.txt");
        fs::write(&big_file, vec![b'x'; 64])?;

        let ext_file = outside.join("secret.txt");
        fs::write(&ext_file, "external secret")?;
        let file_link = root.join("sub/link.txt");
        symlink(&ext_file, &file_link)?;
        let dir_link = root.join("dir_link");
        symlink(&outside, &dir_link)?;

        let read_ok = read_file_safely_within_root(&root, &ok_file, 32);
        assert!(read_ok.is_some());
        assert_eq!(
            read_ok.map(|(b, _)| b),
            Some(b"legitimate payload".to_vec())
        );

        assert!(read_file_safely_within_root(&root, &empty_file, 32).is_none());
        assert!(read_file_safely_within_root(&root, &big_file, 32).is_none());
        assert!(read_file_safely_within_root(&root, &ext_file, 32).is_none());
        assert!(read_file_safely_within_root(&root, &file_link, 32).is_none());
        assert!(read_file_safely_within_root(&root, &dir_link.join("secret.txt"), 32).is_none());
        Ok(())
    }
}
