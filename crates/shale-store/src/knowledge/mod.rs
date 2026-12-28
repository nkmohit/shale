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

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use shale_core::{KnowledgeIndexReport, KnowledgeIndexState, KnowledgeSkippedFile, fold_for_match};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::from_micros;
use crate::windows_path::{indexed_file_path, simplify_windows_path};

mod chunking;
mod citations;
mod embeddings;
mod evidence;
mod external;
pub mod extract;
mod indexing;
mod ingestion;
mod overrides;
mod preview;
mod query;
mod retrieval;
mod security;
mod source_status;
#[cfg(test)]
mod tests;
mod vector_memory;

pub use crate::pdf::{
    PdfInfo, PdfText, PdfTextError, extract_pdf_text, inspect_pdf, read_pdf_text,
};
pub use chunking::{ChunkLanguage, chunk_document, chunk_document_for_path};
pub use citations::{CitedContext, format_cited_context};
pub use embeddings::{
    cosine_similarity_f32_le, cosine_similarity_quantized, embed_text, encode_semantic_vector,
    normalize_f32_vector, quantize_embedding,
};
pub use external::{ExternalText, format_external_prompt, format_external_resource};
pub use extract::{
    ExtractError, MAX_ARCHIVE_INPUT_BYTES, MAX_EXTRACTED_TEXT_BYTES, MAX_XML_DEPTH, MAX_XML_NODES,
    MAX_ZIP_COMPRESSION_RATIO, MAX_ZIP_ENTRIES, MAX_ZIP_ENTRY_UNCOMPRESSED_BYTES,
    MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES, extract_csv_text, extract_docx_text, extract_epub_text,
    extract_tsv_text, extract_xml_text, strip_html_to_text, strip_html_to_text_bounded,
};
pub use preview::{BroadRoot, KnowledgeFolderPreview, broad_root, preview_knowledge_folder};
pub use security::{is_sensitive_file_name, redact_secrets};
pub use source_status::{KnowledgeSourceError, resolve_knowledge_source_within_root};
pub use vector_memory::{DEFAULT_KNOWLEDGE_VECTOR_MEMORY_BYTES, KnowledgeVectorMemory};

pub(crate) use overrides::copy_conversation_knowledge_overrides_tx;
pub(crate) use vector_memory::VectorMemory;

/// Dimensionality of the built-in 256-dim lexical feature-hashed vector
/// (signed FNV-1a token/n-gram hashing, not a learned neural embedding).
pub const EMBEDDING_DIM: usize = 256;

/// Maximum single-file size eligible for indexing (2 MiB).
pub const MAX_INDEXABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum directory nesting depth traversed beneath a registered knowledge folder root.
pub const MAX_WALK_DEPTH: usize = 32;

/// Maximum number of documents kept in the index per knowledge folder.
///
/// Applied to files that are actually indexed, so unusable files take no slot.
pub const MAX_INDEXABLE_FILES: usize = 10_000;

/// Documents buffered in memory before an indexing run commits them.
const WRITE_BATCH_DOCS: usize = 32;

/// Chunks buffered in memory before an indexing run commits them. Bounds the
/// batch when a folder holds large files that each split into many chunks.
const WRITE_BATCH_CHUNKS: usize = 512;

/// Maximum number of candidate files listed during a single folder walk. Well
/// above [`MAX_INDEXABLE_FILES`] so that the walk can tell how many files are
/// left out, while still bounding memory for enormous trees.
const MAX_WALK_FILES: usize = 100_000;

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

/// Every replacement that [`redact_secrets`] can insert.
pub(crate) const REDACTED_PLACEHOLDERS: [&str; 3] = [
    REDACTED_SECRET_PLACEHOLDER,
    REDACTED_TOKEN_PLACEHOLDER,
    REDACTED_PRIVATE_KEY_PLACEHOLDER,
];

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
/// Maximum characters of one excerpt once XML-escaped for the prompt. Markup can
/// grow several times over, and one passage must not fill the prompt alone.
const MAX_ESCAPED_EXCERPT_CHARS: usize = 5_500;
/// Prompt characters the passages can count on: the app's budget of 8,000 less
/// the preamble of [`format_cited_context`]. The closest neural match is placed
/// so that it fits in here.
const PROMPT_PASSAGE_CHARS: usize = 7_500;

/// RRF smoothing constant (`1 / (RRF_K + rank)`).
const RRF_K: f32 = 60.0;
/// RRF weight of the BM25 list when neural semantic retrieval is active.
const SEMANTIC_MODE_FTS_WEIGHT: f32 = 0.45;
/// RRF weight of the BM25 list in the built-in lexical mode.
const LEXICAL_MODE_FTS_WEIGHT: f32 = 0.60;
/// RRF weight of the neural semantic similarity list.
const SEMANTIC_WEIGHT: f32 = 0.55;
/// RRF weight of the feature-hashed similarity list. In semantic mode this list
/// only holds chunks that have no vector for the active model yet.
const HASHED_WEIGHT: f32 = 0.40;
/// Cosine similarity a candidate must exceed to appear in a similarity list.
const MIN_RANKED_SIMILARITY: f32 = 0.05;
/// In semantic mode a query word is rare, and so counts as strong evidence, when
/// at most one in this many searched chunks contains it.
const RARE_MATCH_DIVISOR: i64 = 10;
/// Chunks that may share a rare word in a small knowledge base.
const MIN_RARE_MATCHES: i64 = 3;
/// Chunks that may share a rare word in a large knowledge base.
const MAX_RARE_MATCHES: i64 = 100;
/// Minimum cosine similarity required for a pure lexical-vector (non-FTS5) hit.
const MIN_VECTOR_SIMILARITY: f32 = 0.20;
/// Minimum cosine similarity required for a pure neural-semantic (non-FTS5) hit.
const MIN_SEMANTIC_SIMILARITY: f32 = 0.25;
/// Maximum number of chunk texts sent per [`KnowledgeEmbedder::embed_batch`] call.
const EMBED_BATCH_SIZE: usize = 32;
/// Short input used to tell an unavailable embedding endpoint from a rejected chunk.
const EMBED_PROBE_TEXT: &str = "ping";
/// Failed single-chunk requests in a row before the endpoint is probed again, and
/// [`EmbedError::Unavailable`] failures in a row before a run gives up on it.
const MAX_CONSECUTIVE_EMBED_FAILURES: usize = 4;
/// Failed embedding requests at least this slow count against
/// [`EMBED_STALL_BUDGET`]. Refusals such as HTTP 400 return well before this.
const EMBED_STALL_AFTER: Duration = Duration::from_secs(5);
/// Total time one indexing run may lose to slow failed embedding requests. At the
/// app's 30 s request timeout, the third timeout uses it up, so one chunk that times
/// out in its batch and again on its own does not.
const EMBED_STALL_BUDGET: Duration = Duration::from_secs(75);
/// Automatically scan all enabled vectors alongside FTS5 up to this chunk count.
const VECTOR_FULL_SCAN_THRESHOLD: i64 = 4_000;
/// Rows compared by the SQLite scan that replaces the vectors in memory when the
/// searched folders do not fit there.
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

/// Supported lowercase text/markup/tabular file extensions (container formats `.pdf`,
/// `.docx`, and `.epub` are handled via dedicated archive/stream extractors).
const TEXT_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "java", "c", "cpp", "h", "hpp",
    "sql", "sh", "css", "html", "htm", "xml", "csv", "tsv", "md", "markdown", "txt", "rst", "toml",
    "json", "yaml", "yml",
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
/// lexical BM25 + 256-dim feature-hashed vectors. While indexing, a failed batch
/// is retried chunk by chunk unless a short probe input fails as well, and a run
/// stops calling an endpoint whose requests keep timing out or losing connection.
pub trait KnowledgeEmbedder: Send + Sync {
    /// Stable model identifier stored alongside semantic vectors in SQLite so
    /// queries only compare vectors produced in the same embedding space.
    fn model_id(&self) -> &str;

    /// Computes one dense `f32` embedding vector per input text in order.
    ///
    /// # Errors
    /// Returns [`EmbedError::Rejected`] if the endpoint answered but refused the
    /// input, and [`EmbedError::Unavailable`] if it gave no usable answer.
    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError>;
}

/// Why a [`KnowledgeEmbedder`] request failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EmbedError {
    /// The endpoint answered and refused this input, for example because it is
    /// longer than the model's context window. Other inputs may still succeed.
    #[error("{0}")]
    Rejected(String),
    /// The request timed out, lost its connection, or found the service
    /// overloaded or down. Further requests are likely to fail as well.
    #[error("{0}")]
    Unavailable(String),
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
    /// What the last completed index run left out (`None` before the first run).
    #[serde(default)]
    pub index_report: Option<KnowledgeIndexReport>,
}

impl KnowledgeFolder {
    /// What the database knows about the index. An interrupted first run counts as
    /// `Never` or `Stopped`, because only a completed run sets `last_indexed_at`.
    #[must_use]
    pub fn index_state(&self) -> KnowledgeIndexState {
        if self.index_report.as_ref().is_some_and(|r| r.unreachable) {
            KnowledgeIndexState::Unreachable
        } else if self.last_indexed_at.is_some() {
            KnowledgeIndexState::Ready
        } else if self.index_report.as_ref().is_some_and(|r| r.resume_tried) {
            KnowledgeIndexState::Stopped
        } else {
            KnowledgeIndexState::Never
        }
    }
}

/// Summary metrics returned by [`Store::index_knowledge_folder`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStats {
    /// New or modified files parsed and written in this run.
    pub files_indexed: usize,
    /// Files not written in this run: `files_unchanged` plus `skipped_files`.
    pub files_skipped: usize,
    /// Files whose stored index was already up to date.
    #[serde(default)]
    pub files_unchanged: usize,
    /// Every file that could not be indexed in this run, with the reason.
    #[serde(default)]
    pub skipped_files: Vec<KnowledgeSkippedFile>,
    /// Relative paths of files indexed in this run whose encoding was guessed or
    /// whose text is damaged, so their passages may contain wrong characters.
    #[serde(default)]
    pub doubtful_files: Vec<String>,
    /// Whether files were left out because the folder is over a size limit.
    #[serde(default)]
    pub truncated: bool,
    /// Eligible files found: the indexed ones plus those over the limit, which are
    /// judged by their metadata alone. A lower bound when `scan_incomplete` is set.
    #[serde(default)]
    pub eligible_files: usize,
    /// Whether the scan stopped before it had visited the whole folder.
    #[serde(default)]
    pub scan_incomplete: bool,
    /// Previously indexed files pruned because they were deleted from disk or
    /// can no longer be indexed (the latter are also in `skipped_files`).
    pub files_removed: usize,
    /// PDFs read in this run whose text is absent from the index, or partly so,
    /// because they are encrypted, use fonts that cannot be decoded, or unpack to
    /// more data than the size limits allow.
    pub pdfs_unreadable: usize,
    /// Total chunks inserted into SQLite in this run.
    pub chunks_written: usize,
    /// Chunks stored with a new semantic vector in this run.
    #[serde(default)]
    pub semantic_chunks_embedded: usize,
    /// Chunks that needed a semantic vector in this run but still have none for
    /// the requested model. Always zero when indexing without an embedder.
    #[serde(default)]
    pub semantic_chunks_failed: usize,
    /// Documents in the index after this run.
    #[serde(default)]
    pub total_documents: u64,
    /// Chunks in the index after this run.
    #[serde(default)]
    pub total_chunks: u64,
    /// Wall-clock duration of the indexing run in milliseconds.
    pub elapsed_ms: u64,
    /// `true` if the run was cancelled before every file was processed. The
    /// other counters then describe the part that was committed.
    #[serde(default)]
    pub cancelled: bool,
}

/// Cancellation and progress hooks for one indexing run
/// ([`Store::index_knowledge_folder_with_control`]).
pub struct IndexControl<'a> {
    /// Polled per visited directory, per file, and per embedding batch. Once it
    /// returns `true` the run stops, keeping every batch it already committed.
    pub is_cancelled: &'a dyn Fn() -> bool,
    /// Called with `(done, total)` once the folder has been scanned and again
    /// after each file. May be called thousands of times in a run, so callers
    /// that forward it elsewhere should throttle.
    pub on_progress: &'a dyn Fn(usize, usize),
    /// Called after each batch committed while the run is going, once its files are
    /// searchable and counted in [`KnowledgeFolder::doc_count`].
    pub on_commit: &'a dyn Fn(),
    /// Accept that the folder is empty or holds other files than before. Without this,
    /// such a folder counts as not reachable and its index is kept.
    pub accept_missing_files: bool,
}

impl Default for IndexControl<'_> {
    /// A run that is never cancelled and reports no progress.
    fn default() -> Self {
        Self {
            is_cancelled: &|| false,
            on_progress: &|_, _| {},
            on_commit: &|| {},
            accept_missing_files: false,
        }
    }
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
    /// Hash of the whole file as it was indexed.
    pub content_hash: String,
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
    /// How many of the stored vectors the query was compared with.
    #[serde(default)]
    pub vector_coverage: KnowledgeVectorCoverage,
}

/// Part of the searched folders that was compared with the query by similarity.
/// Matching words are always looked up in all chunks.
///
/// Both numbers are zero if matching words alone gave enough results.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeVectorCoverage {
    /// Vectors compared with the query.
    pub compared: u64,
    /// Vectors stored for the searched folders.
    pub total: u64,
    /// Why some chunks were left out: `true` if the folders need more memory than
    /// Shale may use for vectors, `false` if other searches were using it at that
    /// moment. Always `false` if all were compared.
    #[serde(default)]
    pub over_limit: bool,
}

impl KnowledgeVectorCoverage {
    fn new(compared: i64, total: i64, over_limit: bool) -> Self {
        Self {
            compared: u64::try_from(compared).unwrap_or(0),
            total: u64::try_from(total).unwrap_or(0),
            over_limit: over_limit && compared < total,
        }
    }

    /// `false` if there was no room in memory for the vectors of the folders, and
    /// some chunks were left out.
    #[must_use]
    pub const fn is_complete(self) -> bool {
        self.compared >= self.total
    }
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
// Store knowledge folder CRUD
// ---------------------------------------------------------------------------

/// Canonical path of an existing directory that may become a knowledge folder root.
///
/// This touches the file system only, never the database. It can block for minutes
/// if the path is on a drive or network share that does not answer.
pub fn resolve_knowledge_root(root_path: impl AsRef<Path>) -> StoreResult<PathBuf> {
    let canonical = fs::canonicalize(root_path.as_ref())?;
    if !canonical.is_dir() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "knowledge folder root path is not a directory",
        )));
    }
    Ok(canonical)
}

impl Store {
    /// Registers a local directory as a knowledge folder.
    ///
    /// The path must exist and refer to a directory. It is canonicalized before
    /// being stored so incremental re-indexing has a stable root, and stored without
    /// the Windows `\\?\` prefix where possible. Registering a directory whose
    /// canonical path is already present returns the existing folder idempotently.
    pub fn add_knowledge_folder(
        &self,
        name: &str,
        root_path: impl AsRef<Path>,
    ) -> StoreResult<KnowledgeFolder> {
        self.register_knowledge_root(name, &resolve_knowledge_root(root_path)?)
    }

    /// The database half of [`Store::add_knowledge_folder`], for a root that
    /// [`resolve_knowledge_root`] returned. It does not touch the file system.
    pub fn register_knowledge_root(
        &self,
        name: &str,
        canonical: &Path,
    ) -> StoreResult<KnowledgeFolder> {
        let canonical_str = canonical.to_string_lossy();
        let root_str = simplify_windows_path(&canonical_str).into_owned();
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
                    "SELECT id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at, index_report_json
                     FROM knowledge_folders
                     WHERE root_path IN (?1, ?2)",
                    // Older versions stored the canonical form as it is.
                    params![root_str, canonical_str],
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
                index_report: None,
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
                "SELECT id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at, index_report_json
                 FROM knowledge_folders
                 ORDER BY name COLLATE NOCASE ASC, id ASC",
            )?;
            let rows = stmt
                .query_map([], read_folder_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(FolderRow::into_folder).collect()
        })
    }

    /// Counts chunks holding a semantic vector for `model_id`, keyed by knowledge
    /// folder id. Folders without any such chunk are absent from the map.
    pub fn semantic_chunk_counts(&self, model_id: &str) -> StoreResult<HashMap<String, u64>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT folder_id, COUNT(*)
                 FROM knowledge_chunks
                 WHERE semantic_model = ?1 AND semantic_vector_blob IS NOT NULL
                 GROUP BY folder_id",
            )?;
            let rows = stmt
                .query_map(params![model_id.trim()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows
                .into_iter()
                .map(|(folder_id, count)| (folder_id, u64::try_from(count).unwrap_or(0)))
                .collect())
        })
    }

    /// Lists indexed documents across registered knowledge folders for `@file`
    /// composer autocomplete, optionally filtered by a substring match against
    /// `relative_path` or `folder.name` that ignores case and Unicode normalization form.
    pub fn list_indexed_files(
        &self,
        query: &str,
        limit: usize,
    ) -> StoreResult<Vec<shale_core::IndexedFileEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped = limit.min(200);
        let needle = fold_for_match(query.trim());
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT f.id, f.name, f.root_path, d.relative_path, d.byte_size
                 FROM knowledge_documents d
                 JOIN knowledge_folders f ON f.id = d.folder_id
                 ORDER BY d.relative_path COLLATE NOCASE ASC",
            )?;
            // SQLite's LOWER and LIKE only fold ASCII, so rows are matched here. They are
            // read lazily, and `take` stops the scan as soon as the limit is reached.
            let rows = stmt
                .query_map([], |row| {
                    let folder_id: String = row.get(0)?;
                    let folder_name: String = row.get(1)?;
                    let root_path: String = row.get(2)?;
                    let relative_path: String = row.get(3)?;
                    let byte_size: i64 = row.get(4)?;
                    Ok(shale_core::IndexedFileEntry {
                        folder_id,
                        folder_name,
                        absolute_path: indexed_file_path(&root_path, &relative_path),
                        relative_path,
                        size_bytes: u64::try_from(byte_size).unwrap_or(0),
                    })
                })?
                .filter(|entry| {
                    entry.as_ref().map_or(true, |file| {
                        needle.is_empty()
                            || fold_for_match(&file.relative_path).contains(&needle)
                            || fold_for_match(&file.folder_name).contains(&needle)
                    })
                })
                .take(capped)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Fetches a single knowledge folder by id.
    pub fn get_knowledge_folder(&self, folder_id: &str) -> StoreResult<KnowledgeFolder> {
        self.with_read_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at, index_report_json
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
        .inspect(|_| self.knowledge_vectors.forget_folder(folder_id))
    }

    /// Records whether the first index of a folder must not start by itself again. Does
    /// nothing for a folder whose index is complete or that was removed.
    pub fn set_first_index_resume_tried(&self, folder_id: &str, tried: bool) -> StoreResult<()> {
        self.update_index_report(folder_id, |last_indexed_at, report| {
            if last_indexed_at.is_none() {
                report.resume_tried = tried;
            }
        })
    }

    /// Changes the stored report of a folder in one transaction, so that no change of
    /// another task is lost. Does nothing if the folder was removed.
    fn update_index_report(
        &self,
        folder_id: &str,
        update: impl FnOnce(Option<DateTime<Utc>>, &mut KnowledgeIndexReport),
    ) -> StoreResult<()> {
        self.with_tx(|tx| {
            let row = tx
                .query_row(
                    "SELECT id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at, index_report_json
                     FROM knowledge_folders
                     WHERE id = ?1",
                    params![folder_id],
                    read_folder_row,
                )
                .optional()?;
            let Some(row) = row else {
                return Ok(());
            };
            let folder = row.into_folder()?;
            let earlier = folder.index_report.unwrap_or_default();
            let mut report = earlier.clone();
            update(folder.last_indexed_at, &mut report);
            if report != earlier {
                tx.execute(
                    "UPDATE knowledge_folders SET index_report_json = ?1 WHERE id = ?2",
                    params![serde_json::to_string(&report)?, folder_id],
                )?;
            }
            Ok(())
        })
    }

    /// Sets whether a knowledge folder is used by default. Conversations with
    /// their own override for the folder are unaffected.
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
        })?;
        if !enabled {
            self.knowledge_vectors.forget_folder(folder_id);
        }
        Ok(())
    }

    /// Frees the vectors that no search has used for `idle_for`. A later search
    /// loads them again.
    pub fn release_idle_knowledge_vectors(&self, idle_for: Duration) {
        self.knowledge_vectors.release_idle(idle_for);
    }

    /// Memory that vectors of knowledge folders take in this store.
    #[must_use]
    pub fn knowledge_vector_memory(&self) -> KnowledgeVectorMemory {
        self.knowledge_vectors.usage()
    }

    /// Changes how many bytes those vectors may take, and frees all of them. With
    /// `0`, every search scans SQLite.
    pub fn set_knowledge_vector_memory_limit(&self, bytes: usize) {
        self.knowledge_vectors.set_limit(bytes);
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
    index_report_json: Option<String>,
}

impl FolderRow {
    fn into_folder(self) -> StoreResult<KnowledgeFolder> {
        // The report is informational, so a damaged one must not hide the folder.
        let index_report = self.index_report_json.as_deref().and_then(|json| {
            serde_json::from_str(json)
                .inspect_err(|err| {
                    tracing::warn!(error = %err, "ignoring unreadable knowledge index report");
                })
                .ok()
        });
        Ok(KnowledgeFolder {
            id: self.id,
            name: self.name,
            // Older versions stored paths with the Windows `\\?\` prefix.
            root_path: simplify_windows_path(&self.root_path).into_owned(),
            enabled: self.enabled,
            doc_count: u64::try_from(self.doc_count).unwrap_or(0),
            chunk_count: u64::try_from(self.chunk_count).unwrap_or(0),
            last_indexed_at: self
                .last_indexed_at
                .map(|m| from_micros("knowledge folder last_indexed_at", m))
                .transpose()?,
            index_report,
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
        index_report_json: r.get(7)?,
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

/// Last source line reached by `kept`, a leading part of the text of
/// `start_line..=end_line`. A partly kept line counts; trailing blank text does not.
fn last_covered_line(start_line: usize, end_line: usize, kept: &str) -> usize {
    let kept_lines = kept.trim_end().lines().count().max(1);
    start_line.saturating_add(kept_lines - 1).min(end_line)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
