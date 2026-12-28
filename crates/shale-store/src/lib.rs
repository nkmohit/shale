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

// Platform system calls (`fsync`, `GetProfileType`, and Windows DACL FFI) carry an `allow`, each with its reason.
#![deny(unsafe_code)]

mod attachments;
pub mod backup;
pub mod db;
mod embedded_document;
pub mod error;
pub mod export;
pub mod export_html;
mod fts_text;
pub mod import_chatgpt;
pub mod importers;
pub mod integrity;
pub mod knowledge;
mod library;
pub mod maintenance;
pub mod migrations;
pub mod pdf;
mod profile;
#[cfg(test)]
mod query_plans;
mod redaction;
pub mod relocate;
pub mod repo;
pub mod salvage;
pub mod search;
mod search_matches;
pub mod secrets;
#[cfg(all(
    feature = "system-keyring",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
mod split_secrets;
pub mod sync;
pub mod windows_acl;
mod windows_path;

pub use backup::{
    BackupReport, ExistingFile, PendingRestore, RestoreReport, backup_database_file,
    cancel_pending_restore, finish_pending_restore, is_restore_prepared, prepare_restore,
    restore_database_from_backup, validate_existing_shale_database_readonly, verify_backup_file,
};
pub use db::{
    PermittedWrite, Store, permission_for_existing_file, write_permitted_file, write_private_file,
    write_private_file_unique, write_untrusted_file_unique,
};
pub use error::{StoreError, StoreResult};
pub use export::{export_conversation_json, export_conversation_markdown};
pub use export_html::{CleanPicture, HtmlExport, export_conversation_html, html_export_title};
pub use import_chatgpt::{ImportReport, import_chatgpt_export, import_chatgpt_reader};
pub use importers::{
    FORMAT_SNIFF_PREFIX_BYTES, ImportInput, ImportOptions, ImportReport as UniversalImportReport,
    ImportSourceFormat, MAX_IMPORT_BYTES, MAX_IMPORT_JSON_DEPTH, MAX_IMPORT_MESSAGES,
    MAX_SHALE_JSON_IMPORT_BYTES, detect_import_format, import_auto, import_auto_file,
    import_auto_reader,
};
pub use integrity::{
    AttachmentBlobAuditReport, AttachmentBlobGcReport, DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
    IntegrityCheckCancel, IntegrityCheckOutcome, LAST_INTEGRITY_CHECK_SETTING_KEY,
    WalCheckpointReport, audit_attachment_blobs, audit_attachment_blobs_readonly_path,
    checkpoint_store_wal, gc_attachment_blobs, is_corrupt_store_error, is_interrupted_store_error,
    is_locked_store_error, quick_check_readonly_path, quick_check_store, repair_store_indexes,
    run_throttled_integrity_check, run_throttled_integrity_check_weak,
};
pub use knowledge::{
    BroadRoot, ChunkLanguage, CitedContext, CitedPassage, DEFAULT_KNOWLEDGE_VECTOR_MEMORY_BYTES,
    EMBEDDING_DIM, EmbedError, ExternalText, ExtractError, IndexControl, IndexStats,
    KnowledgeEmbedder, KnowledgeFolder, KnowledgeFolderPreview, KnowledgeRetrievalMode,
    KnowledgeSearchResult, KnowledgeSourceError, KnowledgeVectorCoverage, KnowledgeVectorMemory,
    LineChunk, MAX_INDEXABLE_FILE_BYTES, PdfInfo, PdfText, PdfTextError, broad_root,
    chunk_document, chunk_document_for_path, cosine_similarity_f32_le, cosine_similarity_quantized,
    embed_text, encode_semantic_vector, extract_csv_text, extract_docx_text, extract_epub_text,
    extract_pdf_text, extract_tsv_text, extract_xml_text, format_cited_context,
    format_external_prompt, format_external_resource, inspect_pdf, normalize_f32_vector,
    preview_knowledge_folder, quantize_embedding, read_pdf_text, resolve_knowledge_root,
    resolve_knowledge_source_within_root, strip_html_to_text,
};
pub use library::{
    LIBRARY_FORMAT, LIBRARY_VERSION, LibraryExportOutcome, LibraryImportOutcome,
    LibraryImportPreview,
};
pub use maintenance::{
    COMPACTION_SPACE_MARGIN, CompactionOutcome, CompactionSpaceRequirement,
    DatabaseCompactionStatus, MAX_COMPACTION_BYTES, MaintenanceReport, ManualCompactionReport,
    RemainingData, StorageMaintenance, compact_database, compact_database_with_space_probe,
    database_compaction_status, required_compaction_space,
};
pub use relocate::{
    DefaultDatabase, DefaultDatabaseStatus, PreparedDatabase, is_windows_network_path,
    prepare_default_database, record_former_location_check,
};
pub use salvage::{MissingRows, SalvageReport, SalvagedDatabase, salvage_database};
pub use search::{ReindexBatch, SNIPPET_CLOSE, SNIPPET_OPEN};
pub use secrets::{MemorySecretStore, default_secret_store};
pub use windows_path::{simplify_windows_path, strip_verbatim_prefix};

pub use sync::{MIN_PASSPHRASE_CHARS, SyncConflict, SyncError, SyncReport, SyncSetup};

#[cfg(feature = "system-keyring")]
pub use secrets::KeyringSecretStore;
