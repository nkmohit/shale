#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;

use std::path::Path;

use std::sync::Arc;

use std::time::Instant;

use chrono::Utc;

use rusqlite::{Connection, params};

use shale_core::{Conversation, KnowledgeSkipReason, Message};

use shale_store::{
    CitedPassage, EMBEDDING_DIM, MAX_INDEXABLE_FILE_BYTES, MemorySecretStore, Store, StoreError,
    chunk_document, cosine_similarity_quantized, embed_text, extract_pdf_text,
    format_cited_context, migrations, quantize_embedding,
};

use tempfile::tempdir;

mod conversation_folders;
mod document_formats_and_chunking;
mod indexing_and_search;
mod pdf_extraction;
mod scale_and_edge_cases;
mod unicode_file_names;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store")
}

fn verify_fts_integrity(db_path: &Path) {
    let conn = Connection::open(db_path).expect("open sqlite for integrity check");
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .expect("pragma integrity_check");
    assert_eq!(integrity, "ok");

    // SQLite FTS5 external-content integrity-check verifies every entry in
    // knowledge_chunks_fts matches knowledge_chunks cleanly.
    conn.execute(
        "INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES('integrity-check')",
        [],
    )
    .expect("fts5 integrity-check must pass");
}
