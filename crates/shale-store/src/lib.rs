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
pub mod import_chatgpt;
pub mod importers;
pub mod knowledge;
pub mod migrations;
pub mod pdf;
pub mod repo;
pub mod search;
pub mod secrets;

pub use db::{
    BackupReport, RestoreReport, Store, restore_database_from_backup, verify_backup_file,
    write_private_file, write_private_file_atomic,
};
pub use error::{StoreError, StoreResult};
pub use export::{export_conversation_json, export_conversation_markdown};
pub use import_chatgpt::{ImportReport, import_chatgpt_export, import_chatgpt_reader};
pub use importers::{
    FORMAT_SNIFF_PREFIX_BYTES, ImportInput, ImportOptions, ImportReport as UniversalImportReport,
    ImportSourceFormat, MAX_IMPORT_BYTES, MAX_IMPORT_JSON_DEPTH, MAX_IMPORT_MESSAGES,
    detect_import_format, import_auto, import_auto_file, import_auto_reader,
};
pub use knowledge::{
    CitedPassage, EMBEDDING_DIM, IndexStats, KnowledgeEmbedder, KnowledgeFolder,
    KnowledgeRetrievalMode, KnowledgeSearchResult, LineChunk, MAX_INDEXABLE_FILE_BYTES,
    chunk_document, cosine_similarity_f32_le, cosine_similarity_quantized, embed_text,
    encode_semantic_vector, extract_pdf_text, format_cited_context, normalize_f32_vector,
    quantize_embedding,
};
pub use search::{SNIPPET_CLOSE, SNIPPET_OPEN};
pub use secrets::{MemorySecretStore, default_secret_store};

#[cfg(feature = "system-keyring")]
pub use secrets::KeyringSecretStore;
