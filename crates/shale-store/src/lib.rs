//! Local SQLite + FTS5 persistence, OS keychain secret storage, and
//! import/export for Shale.
//!
//! The crate exposes a single [`Store`] handle backed by one SQLite file
//! (WAL mode). Conversations, messages, presets, provider and MCP server
//! configuration, arena sessions, and application settings all live in that
//! file. API keys and MCP secret values never do: they are routed through a
//! [`shale_core::SecretStore`] (see [`secrets`]).
//!
//! All operations are synchronous. Callers on async executors or UI threads
//! must run them on a blocking worker.

pub mod db;
pub mod error;
pub mod export;
mod fts_text;
pub mod import_chatgpt;
pub mod importers;
pub mod integrity;
pub mod knowledge;
mod library;
pub mod migrations;
pub mod pdf;
mod profile;
pub mod relocate;
pub mod repo;
pub mod search;
pub mod secrets;
#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
mod split_secrets;

pub use db::{
    PermittedWrite, Store, permission_for_existing_file, write_permitted_file, write_private_file,
    write_private_file_unique,
};
pub use error::{StoreError, StoreResult};
pub use export::{export_conversation_json, export_conversation_markdown};
pub use import_chatgpt::{ImportReport, import_chatgpt_export, import_chatgpt_reader};
pub use importers::{
    FORMAT_SNIFF_PREFIX_BYTES, ImportInput, ImportOptions, ImportReport as UniversalImportReport,
    ImportSourceFormat, MAX_IMPORT_BYTES, MAX_IMPORT_JSON_DEPTH, MAX_IMPORT_MESSAGES,
    MAX_SHALE_JSON_IMPORT_BYTES, detect_import_format, import_auto, import_auto_file,
    import_auto_reader,
};
pub use integrity::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, IntegrityCheckCancel, IntegrityCheckOutcome,
    LAST_INTEGRITY_CHECK_SETTING_KEY, WalCheckpointReport, checkpoint_store_wal,
    is_corrupt_store_error, is_interrupted_store_error, is_locked_store_error,
    quick_check_readonly_path, quick_check_store, repair_store_indexes,
    run_throttled_integrity_check, run_throttled_integrity_check_weak,
};
pub use knowledge::{
    BroadRoot, CitedContext, CitedPassage, EMBEDDING_DIM, EmbedError, ExternalText, IndexStats,
    KnowledgeEmbedder, KnowledgeFolder, KnowledgeFolderPreview, KnowledgeRetrievalMode,
    KnowledgeSearchResult, LineChunk, MAX_INDEXABLE_FILE_BYTES, broad_root, chunk_document,
    cosine_similarity_f32_le, cosine_similarity_quantized, embed_text, encode_semantic_vector,
    extract_pdf_text, format_cited_context, format_external_prompt, format_external_resource,
    normalize_f32_vector, preview_knowledge_folder, quantize_embedding,
};
pub use library::{
    LIBRARY_FORMAT, LIBRARY_VERSION, LibraryExportOutcome, LibraryImportOutcome,
    LibraryImportPreview,
};
pub use relocate::{
    DefaultDatabase, DefaultDatabaseStatus, PreparedDatabase, is_windows_network_path,
    prepare_default_database, record_former_location_check,
};
pub use search::{ReindexBatch, SNIPPET_CLOSE, SNIPPET_OPEN};
pub use secrets::{MemorySecretStore, default_secret_store};

#[cfg(feature = "system-keyring")]
pub use secrets::KeyringSecretStore;
