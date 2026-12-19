use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use rusqlite::{Connection, params};
use shale_core::{Conversation, Message};
use shale_store::{
    CitedPassage, EMBEDDING_DIM, MAX_INDEXABLE_FILE_BYTES, MemorySecretStore, Store, StoreError,
    chunk_document, cosine_similarity_quantized, embed_text, extract_pdf_text,
    format_cited_context, migrations, quantize_embedding,
};
use tempfile::tempdir;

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

#[test]
fn schema_v1_to_v2_migration_preserves_existing_data() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy_v1.db");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).unwrap();
    fs::write(
        docs_dir.join("notes.md"),
        "# Migration Notes\nShale upgrades schema v1 cleanly to schema v2.\n",
    )
    .unwrap();

    // 1. Construct a genuine schema v1 database manually using only MIGRATIONS[0].
    let conv_id = Conversation::new("Legacy v1 chat").id;
    let msg_id = Message::user(conv_id, None, "Existing message preserved across migration").id;
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE schema_migrations (
                 version    INTEGER PRIMARY KEY NOT NULL,
                 name       TEXT NOT NULL,
                 applied_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        let v1 = &migrations::MIGRATIONS[0];
        assert_eq!(v1.version, 1);
        conn.execute_batch(v1.sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (1, ?1, ?2)",
            params![v1.name, Utc::now().timestamp_micros()],
        )
        .unwrap();

        let now = Utc::now().timestamp_micros();
        conn.execute(
            "INSERT INTO conversations (id, title, pinned, created_at, updated_at, active_leaf)
             VALUES (?1, 'Legacy v1 chat', 1, ?2, ?2, ?3)",
            params![conv_id.to_string(), now, msg_id.to_string()],
        )
        .unwrap();
        let status_json = serde_json::to_string(&shale_core::MessageStatus::Complete).unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, status_json, created_at)
             VALUES (?1, ?2, 'user', 'Existing message preserved across migration', ?3, ?4)",
            params![msg_id.to_string(), conv_id.to_string(), status_json, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES ('ui.theme', 'slate-dark')",
            [],
        )
        .unwrap();
    }

    // 2. Open with Store::open -> runs incremental v2 migration cleanly.
    let secrets = Arc::new(MemorySecretStore::new());
    {
        let store = Store::open(&db_path, secrets).unwrap();
        assert_eq!(
            store.schema_version().unwrap(),
            migrations::latest_version()
        );

        // Verify all v1 data and v1 FTS5 search are intact.
        let conv = store.get_conversation(conv_id).unwrap();
        assert_eq!(conv.title, "Legacy v1 chat");
        assert!(conv.pinned);
        let msg = store.get_message(msg_id).unwrap();
        assert_eq!(msg.content, "Existing message preserved across migration");
        assert_eq!(
            store.get_setting("ui.theme").unwrap().as_deref(),
            Some("slate-dark")
        );
        let (msg_hits, _) = store.search_messages("preserved migration", 5).unwrap();
        assert_eq!(msg_hits.len(), 1);
        assert_eq!(msg_hits[0].message_id, msg_id);

        // Verify v2 knowledge base works on the upgraded DB.
        let folder = store.add_knowledge_folder("Docs", &docs_dir).unwrap();
        let stats = store.index_knowledge_folder(&folder.id).unwrap();
        assert_eq!(stats.files_indexed, 1);
        let search = store
            .query_knowledge(None, "upgrades schema cleanly", 5)
            .unwrap();
        assert_eq!(search.passages.len(), 1);
        assert_eq!(search.passages[0].relative_path, "notes.md");
    }

    verify_fts_integrity(&db_path);
}

#[test]
fn folder_indexing_hygiene_pdf_and_incremental_reindex() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("knowledge.db");
    let root = dir.path().join("repo");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".venv/lib")).unwrap();
    fs::create_dir_all(root.join("target/debug")).unwrap();
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(root.join("dist")).unwrap();
    fs::create_dir_all(root.join("build")).unwrap();

    // Valid source, markdown, config, and simple uncompressed PDF files.
    fs::write(
        root.join("src/engine.rs"),
        "pub fn execute_pipeline(input: &str) -> usize {\n    // Deterministic pipeline executor\n    input.len()\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("docs/guide.md"),
        "# Local Knowledge Guide\n\nShale indexes local source files without cloud uploads.\n",
    )
    .unwrap();
    fs::write(
        root.join("config.toml"),
        "[index]\nmax_file_bytes = 2097152\nmode = \"offline\"\n",
    )
    .unwrap();
    let simple_pdf = b"%PDF-1.4\n1 0 obj\n<< /Length 74 >>\nstream\nBT\n/F1 12 Tf\n(Shale offline PDF architecture) Tj\nT*\n(Zero external downloads) Tj\nET\nendstream\nendobj\n%%EOF\n";
    fs::write(root.join("docs/overview.pdf"), simple_pdf).unwrap();

    // Ignored / unsafe files that MUST be skipped.
    fs::write(root.join(".env"), "API_KEY=dotenv_vault_secret_zx99\n").unwrap();
    fs::write(root.join(".git/config.toml"), "secret_git_token = 1\n").unwrap();
    fs::write(root.join(".venv/lib/site.py"), "def venv_secret(): pass\n").unwrap();
    fs::write(
        root.join("target/debug/out.rs"),
        "fn target_artifact() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("node_modules/pkg/index.js"),
        "export const dep = 'node_modules_ignored_zx99';\n",
    )
    .unwrap();
    fs::write(root.join("dist/bundle.js"), "console.log('dist_skip');\n").unwrap();
    fs::write(root.join("build/gen.rs"), "fn build_skip() {}\n").unwrap();
    fs::write(root.join("src/binary.rs"), b"not text \x00\x01\x02 binary").unwrap();
    fs::write(
        root.join("docs/corrupt.pdf"),
        b"%PDF-1.7\nstream\n\x00\xff\xfe\x80\x81\x82\x00\nendstream\n",
    )
    .unwrap();
    fs::write(
        root.join("docs/oversized.txt"),
        vec![b'a'; (MAX_INDEXABLE_FILE_BYTES as usize) + 128],
    )
    .unwrap();

    // Symlink escape and symlink directory loop (Unix).
    let external_secret = dir.path().join("outside_secret.txt");
    fs::write(&external_secret, "TOP_SECRET_OUTSIDE_ROOT_TOKEN").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&external_secret, root.join("docs/escape_link.txt")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("docs/loop_dir")).unwrap();
    }

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let folder = store.add_knowledge_folder("Workspace", &root).unwrap();
    assert_eq!(folder.name, "Workspace");
    assert!(folder.enabled);
    assert_eq!(folder.doc_count, 0);

    // Run 1: initial index.
    let stats1 = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(
        stats1.files_indexed, 4,
        "expected .rs, .md, .toml, and valid .pdf"
    );
    assert_eq!(stats1.files_removed, 0);
    assert!(stats1.chunks_written >= 4);

    let updated_folder = store.get_knowledge_folder(&folder.id).unwrap();
    assert_eq!(updated_folder.doc_count, 4);
    assert_eq!(updated_folder.chunk_count, stats1.chunks_written as u64);
    assert!(updated_folder.last_indexed_at.is_some());

    // PDF text was extracted and indexed cleanly.
    let pdf_hits = store
        .query_knowledge(None, "offline PDF architecture", 5)
        .unwrap();
    assert!(
        pdf_hits
            .passages
            .iter()
            .any(|p| p.relative_path == "docs/overview.pdf"),
        "expected PDF passage in hits: {:?}",
        pdf_hits.passages
    );

    // Verify skipped directories, dotfiles, binary files, and symlinks never entered index.
    for forbidden in [
        "dotenv_vault_secret_zx99",
        "secret_git_token",
        "venv_secret",
        "target_artifact",
        "node_modules_ignored_zx99",
        "dist_skip",
        "build_skip",
        "TOP_SECRET_OUTSIDE_ROOT_TOKEN",
    ] {
        let res = store.query_knowledge(None, forbidden, 5).unwrap();
        assert!(
            res.passages.is_empty(),
            "forbidden token {forbidden:?} should not be indexed, got {:?}",
            res.passages
        );
    }

    // Run 2: incremental re-index with zero modifications -> all 4 valid files skipped.
    let stats2 = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats2.files_indexed, 0);
    assert!(stats2.files_skipped >= 4);
    assert_eq!(stats2.files_removed, 0);
    assert_eq!(stats2.chunks_written, 0);

    // Run 3: modify 1 file, add 1 file, delete 1 file.
    fs::write(
        root.join("src/engine.rs"),
        "pub fn execute_pipeline(input: &str) -> usize {\n    // Refactored quantum_lattice_reducer\n    input.len() * 2\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/new_module.py"),
        "def calibrate_flux_sensor(gain: float) -> float:\n    return gain * 3.14\n",
    )
    .unwrap();
    fs::remove_file(root.join("config.toml")).unwrap();

    let stats3 = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats3.files_indexed, 2, "1 modified + 1 added");
    assert_eq!(stats3.files_removed, 1, "1 deleted");
    assert!(stats3.files_skipped >= 2, "2 unchanged files skipped");

    let modified_hit = store
        .query_knowledge(None, "quantum_lattice_reducer", 5)
        .unwrap();
    assert_eq!(modified_hit.passages.len(), 1);
    assert_eq!(modified_hit.passages[0].relative_path, "src/engine.rs");

    let added_hit = store
        .query_knowledge(None, "calibrate_flux_sensor", 5)
        .unwrap();
    assert_eq!(added_hit.passages.len(), 1);
    assert_eq!(added_hit.passages[0].relative_path, "src/new_module.py");

    let deleted_hit = store.query_knowledge(None, "max_file_bytes", 5).unwrap();
    assert!(
        deleted_hit.passages.is_empty(),
        "deleted file content must be pruned from index"
    );

    verify_fts_integrity(&db_path);

    // VACUUM after chunk deletions must preserve stable seq keys and FTS5 sync.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("VACUUM;").unwrap();
    }
    verify_fts_integrity(&db_path);
    let post_vacuum_hit = store
        .query_knowledge(None, "quantum_lattice_reducer", 5)
        .unwrap();
    assert_eq!(post_vacuum_hit.passages.len(), 1);
    assert_eq!(post_vacuum_hit.passages[0].relative_path, "src/engine.rs");

    // Removing folder cleans up everything including FTS5 entries.
    assert!(store.remove_knowledge_folder(&folder.id).unwrap());
    assert!(!store.remove_knowledge_folder(&folder.id).unwrap());
    assert!(store.list_knowledge_folders().unwrap().is_empty());
    assert!(
        store
            .query_knowledge(None, "quantum_lattice_reducer", 5)
            .unwrap()
            .passages
            .is_empty()
    );
    verify_fts_integrity(&db_path);
}

#[test]
fn pdf_extractor_handles_escapes_arrays_hex_and_corrupt_bytes() {
    let pdf =
        b"%PDF-1.4\nstream\nBT\n[(Hello ) -20 (World\\(1\\))] TJ\n<5368616c65> Tj\nET\nendstream\n";
    let text = extract_pdf_text(pdf).expect("valid uncompressed pdf text");
    assert!(text.contains("Hello World(1)"), "got: {text}");
    assert!(text.contains("Shale"), "got: {text}");

    // Standard PDF 1.7 §7.5.2 binary header comment (% followed by 4 bytes >= 0x80).
    let pdf_binary_header =
        b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n1 0 obj\nstream\nBT\n(Binary header comment PDF) Tj\nET\nendstream\nendobj\n%%EOF\n";
    let header_text =
        extract_pdf_text(pdf_binary_header).expect("PDF 1.7 binary header comment should parse");
    assert!(
        header_text.contains("Binary header comment PDF"),
        "got: {header_text}"
    );

    assert!(extract_pdf_text(b"not a pdf at all").is_none());
    assert!(extract_pdf_text(b"%PDF-1.4\nstream\n\x00\x01\xff\xfe\nendstream").is_none());
}

#[test]
fn line_aware_chunking_and_unicode_citation_formatting() {
    let mut doc = String::new();
    for section in 0..4 {
        doc.push_str(&format!("## Section {section}\n"));
        doc.push_str(&format!("pub fn handler_{section}() {{\n"));
        for line in 0..38 {
            doc.push_str(&format!("    let item_{line} = \"café 🚀 日本語\";\n"));
        }
        doc.push_str("}\n\n");
    }

    let total_lines = doc.lines().count();
    let chunks = chunk_document(&doc);
    assert!(chunks.len() >= 3, "expected multiple overlapping chunks");
    assert_eq!(chunks.first().unwrap().start_line, 1);
    assert_eq!(chunks.last().unwrap().end_line, total_lines);

    for pair in chunks.windows(2) {
        let prev = &pair[0];
        let next = &pair[1];
        assert!(prev.start_line <= prev.end_line);
        assert!(prev.end_line - prev.start_line < 60);
        // Overlapping coverage guarantees no line is dropped between chunks.
        assert!(next.start_line <= prev.end_line + 1);
        assert!(next.start_line > prev.start_line);
    }

    let passages = vec![
        CitedPassage {
            citation_index: 1,
            folder_id: "f1".into(),
            relative_path: "src/engine.rs".into(),
            start_line: 42,
            end_line: 78,
            excerpt: "fn render_utf8() { println!(\"café 🚀 日本語 — citation\"); }".into(),
            score: 0.95,
        },
        CitedPassage {
            citation_index: 2,
            folder_id: "f1".into(),
            relative_path: "docs/spec.md".into(),
            start_line: 10,
            end_line: 10,
            excerpt: "Single-line note with multi-byte symbols: αβγδ.".into(),
            score: 0.72,
        },
    ];

    let full = format_cited_context(&passages, 2_000);
    assert!(full.contains("[1] src/engine.rs:42-78"));
    assert!(full.contains("[2] docs/spec.md:10"));
    assert!(full.contains("Cite sources inline"));

    // Tight max_chars budgets with multi-byte UTF-8 must never panic or exceed limit.
    for budget in [0, 1, 5, 16, 40, 120, 220, 260] {
        let formatted = format_cited_context(&passages, budget);
        assert!(
            formatted.chars().count() <= budget,
            "budget {budget} exceeded: {} chars",
            formatted.chars().count()
        );
    }
    assert!(format_cited_context(&[], 500).is_empty());
}

#[test]
fn cited_query_relevance_trigram_filtering_and_adversarial_fts5() {
    let dir = tempdir().unwrap();
    let folder_a_dir = dir.path().join("backend");
    let folder_b_dir = dir.path().join("docs");
    fs::create_dir_all(folder_a_dir.join("src")).unwrap();
    fs::create_dir_all(&folder_b_dir).unwrap();

    fs::write(
        folder_a_dir.join("src/scorer.rs"),
        r#"// Hybrid ranking module
pub struct HybridRanker;

impl HybridRanker {
    pub fn computeHybridScore(bm25_rank: usize, cosine: f32) -> f32 {
        // Applies reciprocal rank fusion and trigram quantization
        let rrf = 1.0 / (60.0 + bm25_rank as f32);
        rrf + cosine * 0.4
    }
}
"#,
    )
    .unwrap();

    fs::write(
        folder_a_dir.join("src/auth.rs"),
        r#"// Authentication & token lifecycle
pub fn verify_session_authenticator(credential: &str) -> bool {
    // Cryptographic signature validation for local sessions
    !credential.is_empty()
}
"#,
    )
    .unwrap();

    fs::write(
        folder_b_dir.join("architecture.md"),
        r#"# Shale Architecture

Shale persists conversations in WAL-mode SQLite and stores secrets in the OS keychain.
Hybrid local retrieval combines BM25 lexical matching with 256-dim quantized embeddings.
"#,
    )
    .unwrap();

    let store = mem_store();
    let folder_a = store
        .add_knowledge_folder("Backend", &folder_a_dir)
        .unwrap();
    let folder_b = store.add_knowledge_folder("Docs", &folder_b_dir).unwrap();
    store.index_knowledge_folder(&folder_a.id).unwrap();
    store.index_knowledge_folder(&folder_b.id).unwrap();

    // 1. Exact identifier search with accurate citation coordinates.
    let exact = store
        .query_knowledge(None, "computeHybridScore", 5)
        .unwrap();
    assert!(!exact.passages.is_empty());
    assert_eq!(exact.passages[0].citation_index, 1);
    assert_eq!(exact.passages[0].relative_path, "src/scorer.rs");
    assert_eq!(exact.passages[0].start_line, 1);
    assert!(exact.passages[0].excerpt.contains("computeHybridScore"));

    // 2. Semantic / character-trigram morphological match where FTS5 exact stem misses
    //    ("quantizaton" typo + "trigramm" / "authenticat" partial).
    let typo_hit = store
        .query_knowledge(None, "quantizaton reciproc", 5)
        .unwrap();
    assert!(
        !typo_hit.passages.is_empty() && typo_hit.passages[0].relative_path == "src/scorer.rs",
        "expected trigram vector scorer to match src/scorer.rs, got {:?}",
        typo_hit.passages
    );

    let morph_hit = store
        .query_knowledge(None, "authenticat cryptograph", 5)
        .unwrap();
    assert!(
        !morph_hit.passages.is_empty() && morph_hit.passages[0].relative_path == "src/auth.rs",
        "expected trigram vector scorer to match src/auth.rs, got {:?}",
        morph_hit.passages
    );

    // 3. Verify embedding vector quantization fidelity directly.
    let v1 = embed_text("reciprocal rank fusion quantization");
    let v2 = embed_text("quantizaton reciprocal ranking");
    let v3 = embed_text("banana smoothie recipe ingredients");
    let q2 = quantize_embedding(&v2);
    let q3 = quantize_embedding(&v3);
    assert_eq!(q2.len(), EMBEDDING_DIM);
    let sim_close = cosine_similarity_quantized(&v1, &q2);
    let sim_far = cosine_similarity_quantized(&v1, &q3);
    assert!(
        sim_close > sim_far + 0.2,
        "expected close similarity ({sim_close}) >> unrelated ({sim_far})"
    );

    // 4. Folder filtering & toggle_knowledge_folder.
    let only_docs = store
        .query_knowledge(
            Some(std::slice::from_ref(&folder_b.id)),
            "SQLite keychain",
            5,
        )
        .unwrap();
    assert_eq!(only_docs.passages.len(), 1);
    assert_eq!(only_docs.passages[0].folder_id, folder_b.id);

    let filtered_out = store
        .query_knowledge(
            Some(std::slice::from_ref(&folder_b.id)),
            "computeHybridScore",
            5,
        )
        .unwrap();
    assert!(
        filtered_out
            .passages
            .iter()
            .all(|p| p.folder_id == folder_b.id)
    );

    store.toggle_knowledge_folder(&folder_a.id, false).unwrap();
    assert!(!store.get_knowledge_folder(&folder_a.id).unwrap().enabled);
    let disabled_res = store
        .query_knowledge(None, "computeHybridScore", 5)
        .unwrap();
    assert!(
        disabled_res
            .passages
            .iter()
            .all(|p| p.folder_id != folder_a.id),
        "disabled folder must not appear in query results"
    );

    store.toggle_knowledge_folder(&folder_a.id, true).unwrap();
    let reenabled_res = store
        .query_knowledge(None, "computeHybridScore", 5)
        .unwrap();
    assert_eq!(reenabled_res.passages[0].relative_path, "src/scorer.rs");

    // Non-existent folder returns StoreError::NotFound.
    assert!(matches!(
        store.toggle_knowledge_folder("missing-folder", false),
        Err(StoreError::NotFound { .. })
    ));

    // 5. Adversarial FTS5 & punctuation queries never error.
    for nasty in [
        "",
        "   ",
        "---",
        "\"unbalanced quote",
        "foo OR bar NOT baz",
        "NEAR(a, b, 5)",
        "relative_path:secret",
        "* * *",
        "a+b-c(d)^e~f[g]{h}",
        "\0\x01\x02",
        "SELECT * FROM knowledge_chunks; DROP TABLE knowledge_chunks; --",
    ] {
        let res = store.query_knowledge(None, nasty, 5);
        assert!(res.is_ok(), "adversarial query {nasty:?} failed: {res:?}");
    }
}

#[test]
fn scale_1000_documents_performance_and_relevance_gate() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("scale_1000.db");
    let corpus_dir = dir.path().join("corpus");

    // 20 distinct engineering subsystems spread across 1,000 realistic files.
    let subsystems: &[(&str, &str, &str, &str)] = &[
        (
            "storage",
            "wal_checkpoint",
            "sqlite_wal_checkpoint_scheduler",
            "SQLite WAL mode checkpoints dirty pages asynchronously with busy timeout and normal synchronous durability.",
        ),
        (
            "streaming",
            "sse_decoder",
            "decode_server_sent_event_frame",
            "Incremental SSE frame decoder handles split UTF-8 chunks, heartbeat comments, and usage token payloads.",
        ),
        (
            "pricing",
            "cost_ledger",
            "estimate_prompt_cache_billing",
            "Model cost estimator tracks cached input tokens, reasoning tokens, and per-million-token provider tariffs.",
        ),
        (
            "mcp",
            "stdio_bridge",
            "spawn_jsonrpc_stdio_transport",
            "Model Context Protocol stdio bridge validates JSON-RPC framing, tool schemas, and explicit user approval.",
        ),
        (
            "arena",
            "column_sync",
            "synchronize_arena_scroll_offset",
            "Side-by-side Arena comparison synchronizes scroll positions across competing model columns and records winners.",
        ),
        (
            "secrets",
            "keychain_vault",
            "resolve_os_keychain_credential",
            "Operating system keychain integration keeps provider API keys out of SQLite tables and structured logs.",
        ),
        (
            "shortcuts",
            "keymap_router",
            "dispatch_command_palette_chord",
            "Keyboard navigation router binds Cmd+K palette search, Cmd+F in-chat find, and quick preset hotkeys.",
        ),
        (
            "embeddings",
            "trigram_hash",
            "quantize_hashed_trigram_vector",
            "On-device 256-dimensional signed feature hashing embeds word bigrams and character trigrams into i8 blobs.",
        ),
        (
            "chunking",
            "line_splitter",
            "align_symbol_boundary_chunks",
            "Line-aware chunker splits source code and Markdown along heading and function boundaries with exact line ranges.",
        ),
        (
            "theme",
            "palette_tokens",
            "resolve_surface_contrast_tokens",
            "Adaptive light and dark surface tokens maintain WCAG contrast for inline code blocks and citation pills.",
        ),
        (
            "importer",
            "chatgpt_parser",
            "reconstruct_branching_dag_nodes",
            "ChatGPT export importer reconstructs branching parent-child message trees without flattening sibling forks.",
        ),
        (
            "exporter",
            "markdown_writer",
            "render_conversation_transcript_md",
            "Deterministic Markdown and JSON exporters emit role headers, model badges, and lossless metadata blocks.",
        ),
        (
            "updater",
            "release_verify",
            "verify_sha256_release_manifest",
            "Manual release update checker validates HTTPS GitHub release assets against SHA256SUMS digests.",
        ),
        (
            "presets",
            "prompt_catalog",
            "hydrate_assistant_system_preset",
            "Curated assistant presets bundle system prompts, temperature defaults, and reasoning effort profiles.",
        ),
        (
            "markdown",
            "syntax_fence",
            "highlight_fenced_code_language",
            "Incremental Markdown parser highlights fenced Rust, TypeScript, and Python blocks with copy buttons.",
        ),
        (
            "network",
            "ssrf_guard",
            "reject_untrusted_redirect_target",
            "Outbound provider HTTP client disables open redirects, enforces TLS, and caps response body memory.",
        ),
        (
            "metrics",
            "latency_probe",
            "measure_time_to_first_token_ms",
            "Response telemetry captures time-to-first-token latency and steady-state tokens-per-second throughput.",
        ),
        (
            "tree",
            "fork_navigator",
            "switch_active_conversation_leaf",
            "Conversation tree navigator switches between parallel assistant regenerations while preserving branch history.",
        ),
        (
            "clipboard",
            "toast_notifier",
            "enqueue_transient_status_toast",
            "Non-blocking toast notifications confirm clipboard copy actions and background indexing completion.",
        ),
        (
            "citations",
            "passage_framer",
            "assemble_numbered_citation_block",
            "Citation context formatter wraps top-ranked passages in bracketed [1] path:line headers within token budgets.",
        ),
    ];

    for idx in 0..1000usize {
        let (domain, module, symbol, summary) = subsystems[idx % subsystems.len()];
        let subdir = corpus_dir.join(format!("pkg_{:02}/{domain}", idx % 10));
        fs::create_dir_all(&subdir).unwrap();

        let is_markdown = idx % 3 == 0;
        let ext = if is_markdown { "md" } else { "rs" };
        let path = subdir.join(format!("{module}_{idx:04}.{ext}"));

        // Give file #idx of each first occurrence a crisp canonical needle so we
        // can assert exact top-hit retrieval accuracy across 1,000 files.
        let canonical_marker = if idx < subsystems.len() {
            format!("CANONICAL_ANCHOR_{domain}_{idx:02} {symbol}")
        } else {
            format!("replica_shard_{idx:04}")
        };

        let mut body = String::with_capacity(2200);
        if is_markdown {
            body.push_str(&format!("# {domain} / {module} ({idx:04})\n\n"));
            body.push_str(&format!("{summary}\n\n"));
            body.push_str(&format!("Primary symbol: `{canonical_marker}`\n\n"));
            for line in 0..42 {
                body.push_str(&format!(
                    "- Operational invariant {line} for {domain} shard {idx:04}: deterministic offline state.\n"
                ));
            }
        } else {
            body.push_str(&format!("//! Module {module}_{idx:04} in {domain}\n"));
            body.push_str(&format!("//! {summary}\n\n"));
            body.push_str(&format!("pub fn {module}_{idx:04}() -> &'static str {{\n"));
            body.push_str(&format!("    // {canonical_marker}\n"));
            for line in 0..40 {
                body.push_str(&format!(
                    "    let _step_{line} = {idx}usize.wrapping_add({line});\n"
                ));
            }
            body.push_str(&format!("    \"{domain}:{module}:{idx:04}\"\n}}\n"));
        }
        fs::write(&path, body).unwrap();
    }

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let folder = store
        .add_knowledge_folder("Scale1000", &corpus_dir)
        .unwrap();

    let index_stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(index_stats.files_indexed, 1000);
    assert_eq!(index_stats.files_removed, 0);
    assert!(index_stats.chunks_written >= 1000);

    let folder_meta = store.get_knowledge_folder(&folder.id).unwrap();
    assert_eq!(folder_meta.doc_count, 1000);

    // Run 20 diverse queries covering all 20 subsystems and record exact timings.
    let mut query_latencies_us: Vec<u128> = Vec::with_capacity(20);
    for (idx, (domain, _module, symbol, _summary)) in subsystems.iter().enumerate() {
        let query = format!("CANONICAL_ANCHOR_{domain}_{idx:02} {symbol}");
        let t0 = Instant::now();
        let res = store.query_knowledge(None, &query, 5).unwrap();
        let elapsed_us = t0.elapsed().as_micros();
        query_latencies_us.push(elapsed_us);

        assert!(
            !res.passages.is_empty(),
            "query {idx} ({query}) returned no passages"
        );
        let top = &res.passages[0];
        assert_eq!(top.citation_index, 1);
        assert!(
            top.relative_path.contains(&format!("_{idx:04}.")),
            "expected canonical file _{idx:04} as top hit for {query}, got {}",
            top.relative_path
        );
        assert!(top.start_line >= 1 && top.end_line >= top.start_line);
    }

    query_latencies_us.sort_unstable();
    let median_ms = (query_latencies_us[query_latencies_us.len() / 2] as f64) / 1000.0;
    let p95_ms = (query_latencies_us[18] as f64) / 1000.0;
    let max_ms = (*query_latencies_us.last().unwrap() as f64) / 1000.0;

    eprintln!(
        "[knowledge_rag 1000-doc scale] indexed {} files ({} chunks) in {} ms; 20 queries median={median_ms:.2} ms, p95={p95_ms:.2} ms, max={max_ms:.2} ms",
        index_stats.files_indexed, index_stats.chunks_written, index_stats.elapsed_ms
    );

    assert!(
        median_ms < 200.0,
        "1,000-doc median query time {median_ms:.2} ms exceeded 200 ms gate"
    );

    // Incremental no-op re-index on 1,000 files skips all 1,000 cleanly.
    let noop_stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(noop_stats.files_indexed, 0);
    assert_eq!(noop_stats.files_skipped, 1000);
    assert_eq!(noop_stats.files_removed, 0);
    assert_eq!(noop_stats.chunks_written, 0);

    verify_fts_integrity(&db_path);
}

#[test]
fn issue_60_long_single_line_splits_losslessly_and_multiline_overlap_is_bounded() {
    // 1. 15,000-char single-line document with a unique token near char 12,000
    //    and multi-byte UTF-8 characters so UTF-8 boundary safety is exercised.
    let mut long_line = String::with_capacity(18_000);
    for idx in 0..1_400 {
        long_line.push_str(&format!("seg{idx:04}α "));
    }
    assert!(
        long_line.chars().count() > 12_000,
        "prefix should exceed 12k chars"
    );
    long_line.push_str("NEEDLE_AFTER_TWELVE_THOUSAND_CHARS ");
    for idx in 0..450 {
        long_line.push_str(&format!("tail{idx:04} "));
    }
    assert!(long_line.chars().count() >= 15_000);

    let single_chunks = chunk_document(&long_line);
    assert!(
        single_chunks.len() >= 2,
        "15k-char single line must split into multiple chunks, got {}",
        single_chunks.len()
    );
    for chunk in &single_chunks {
        assert_eq!(chunk.start_line, 1);
        assert_eq!(chunk.end_line, 1);
        assert!(
            chunk.content.chars().count() <= 8_000,
            "chunk exceeded 8,000 chars: {}",
            chunk.content.chars().count()
        );
    }
    assert!(
        single_chunks
            .iter()
            .any(|c| c.content.contains("NEEDLE_AFTER_TWELVE_THOUSAND_CHARS")),
        "trailing token past 8,000 chars must not be dropped"
    );

    // End-to-end search finds the token past char 12,000.
    let dir = tempdir().unwrap();
    let root = dir.path().join("long_docs");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("minified.md"), &long_line).unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("LongDocs", &root).unwrap();
    let stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats.files_indexed, 1);
    assert!(stats.chunks_written >= 2);

    let search = store
        .query_knowledge(None, "NEEDLE_AFTER_TWELVE_THOUSAND_CHARS", 5)
        .unwrap();
    assert_eq!(search.passages.len(), 1);
    assert_eq!(search.passages[0].relative_path, "minified.md");
    assert_eq!(search.passages[0].start_line, 1);
    assert_eq!(search.passages[0].end_line, 1);

    // 2. Multi-line long-line document (200 lines x 2,000 chars) must make
    //    proportional forward progress instead of stepping 1 line per chunk.
    let mut multiline = String::with_capacity(200 * 2_005);
    for line_idx in 0..200 {
        multiline.push_str(&format!("L{line_idx:03}_"));
        multiline.push_str(&"x".repeat(1_995));
        multiline.push('\n');
    }
    let multi_chunks = chunk_document(&multiline);
    assert_eq!(multi_chunks.first().unwrap().start_line, 1);
    assert_eq!(multi_chunks.last().unwrap().end_line, 200);
    assert!(
        multi_chunks.len() <= 115,
        "expected bounded chunk count (<= 115) for 200x2000-char lines, got {}",
        multi_chunks.len()
    );
    for pair in multi_chunks.windows(2) {
        assert!(pair[1].start_line <= pair[0].end_line + 1);
        assert!(pair[1].start_line > pair[0].start_line);
    }
}

#[test]
fn issue_60_two_char_cjk_queries_match_with_strong_cosine_and_citations() {
    // 1. Direct vector similarity check for 2-char CJK query against unspaced CJK sentence.
    let doc_vec = embed_text("本地知识库检索系统支持混合搜索");
    let unrelated_vec = embed_text("今天天气很好适合出去散步");
    let doc_q = quantize_embedding(&doc_vec);
    let unrelated_q = quantize_embedding(&unrelated_vec);

    for term in ["检索", "搜索", "混合"] {
        let q_vec = embed_text(term);
        let sim_match = cosine_similarity_quantized(&q_vec, &doc_q);
        let sim_unrelated = cosine_similarity_quantized(&q_vec, &unrelated_q);
        assert!(
            sim_match >= 0.16,
            "expected 2-char CJK query {term:?} cosine similarity >= 0.16, got {sim_match}"
        );
        assert!(
            sim_match > sim_unrelated + 0.15,
            "expected {term:?} match ({sim_match}) >> unrelated ({sim_unrelated})"
        );
    }

    // 2. End-to-end indexing and retrieval for 2-char CJK queries and mixed ASCII+CJK text.
    let dir = tempdir().unwrap();
    let root = dir.path().join("cjk_docs");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("rag_zh.txt"),
        "本地知识库检索系统支持混合搜索\nShale本地知识库架构说明\n",
    )
    .unwrap();
    fs::write(root.join("weather_zh.txt"), "今天天气很好适合出去散步\n").unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("CJKDocs", &root).unwrap();
    let stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats.files_indexed, 2);

    for term in ["检索", "搜索", "混合"] {
        let res = store.query_knowledge(None, term, 5).unwrap();
        assert!(
            !res.passages.is_empty(),
            "2-char CJK query {term:?} returned 0 passages"
        );
        assert_eq!(
            res.passages[0].relative_path, "rag_zh.txt",
            "expected rag_zh.txt as top hit for {term:?}, got {:?}",
            res.passages
        );
        assert_eq!(res.passages[0].citation_index, 1);
    }
}

#[test]
fn issue_60_duplicate_folder_registration_and_v4_migration_deduplication() {
    let dir = tempdir().unwrap();
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).unwrap();
    fs::write(
        docs_dir.join("unique_doc.md"),
        "# Unique Doc\nDeduplicated folder citation anchor DEDUP_ANCHOR_60.\n",
    )
    .unwrap();

    // 1. Registering the same canonical directory twice (even via `.` alias) is idempotent.
    let store = mem_store();
    let f1 = store.add_knowledge_folder("Docs", &docs_dir).unwrap();
    let f2 = store
        .add_knowledge_folder("Docs Duplicate", docs_dir.join("."))
        .unwrap();
    assert_eq!(f1.id, f2.id);
    assert_eq!(f1.root_path, f2.root_path);
    assert_eq!(store.list_knowledge_folders().unwrap().len(), 1);

    store.index_knowledge_folder(&f1.id).unwrap();
    let res = store.query_knowledge(None, "DEDUP_ANCHOR_60", 5).unwrap();
    assert_eq!(
        res.passages.len(),
        1,
        "must not return duplicate citations for the same directory"
    );

    // 2. V3 -> V4 migration deduplicates pre-existing duplicate root_path rows
    //    and preserves FTS5 integrity.
    let db_path = dir.path().join("legacy_v3_dupes.db");
    let canonical_str = fs::canonicalize(&docs_dir)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE schema_migrations (
                 version    INTEGER PRIMARY KEY NOT NULL,
                 name       TEXT NOT NULL,
                 applied_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        let now = Utc::now().timestamp_micros();
        for m in &migrations::MIGRATIONS[..3] {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![m.version, m.name, now],
            )
            .unwrap();
        }
        // Seed two duplicate knowledge_folders pointing at the same canonical root_path,
        // each with its own document and chunk.
        for (fid, did, cid) in [
            ("folder-1", "doc-1", "chunk-1"),
            ("folder-2", "doc-2", "chunk-2"),
        ] {
            conn.execute(
                "INSERT INTO knowledge_folders (id, name, root_path, enabled, doc_count, chunk_count)
                 VALUES (?1, 'Docs', ?2, 1, 1, 1)",
                params![fid, canonical_str],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO knowledge_documents (id, folder_id, relative_path, content_hash, byte_size, modified_unix, line_count)
                 VALUES (?1, ?2, 'unique_doc.md', 'abc', 10, 1, 1)",
                params![did, fid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO knowledge_chunks (id, folder_id, document_id, relative_path, start_line, end_line, content, vector_blob)
                 VALUES (?1, ?2, ?3, 'unique_doc.md', 1, 1, 'DEDUP_MIGRATION_TOKEN', ?4)",
                params![cid, fid, did, vec![0u8; EMBEDDING_DIM]],
            )
            .unwrap();
        }
    }

    {
        let migrated = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        assert_eq!(
            migrated.schema_version().unwrap(),
            migrations::latest_version()
        );
        let folders = migrated.list_knowledge_folders().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].id, "folder-1");

        let hits = migrated
            .query_knowledge(None, "DEDUP_MIGRATION_TOKEN", 5)
            .unwrap();
        assert_eq!(hits.passages.len(), 1);
    }
    verify_fts_integrity(&db_path);
}

#[test]
fn issue_60_incremental_fast_skip_and_concurrent_reindex_and_remove_safety() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("concurrent_knowledge.db");
    let root = dir.path().join("workspace");
    fs::create_dir_all(&root).unwrap();

    for i in 0..24 {
        fs::write(
            root.join(format!("mod_{i:02}.rs")),
            format!("pub fn worker_fn_{i:02}() -> usize {{ {i} }}\n"),
        )
        .unwrap();
    }

    let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());
    let folder = store.add_knowledge_folder("Concurrent", &root).unwrap();

    // 1. Initial index + same-second same-size overwrite (racy-git guard must detect it).
    let stats1 = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats1.files_indexed, 24);
    assert_eq!(stats1.files_skipped, 0);

    // Overwrite mod_00.rs with exact same byte length within the same second.
    fs::write(
        root.join("mod_00.rs"),
        "pub fn worker_xx_00() -> usize { 0 }\n",
    )
    .unwrap();
    let stats2 = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(
        stats2.files_indexed, 1,
        "same-second same-size edit must be detected"
    );
    assert_eq!(stats2.files_skipped, 23);
    let updated_hit = store.query_knowledge(None, "worker_xx_00", 5).unwrap();
    assert!(!updated_hit.passages.is_empty());
    assert_eq!(updated_hit.passages[0].relative_path, "mod_00.rs");
    assert!(updated_hit.passages[0].excerpt.contains("worker_xx_00"));

    // 2. Concurrent overlapping index_knowledge_folder calls across separate connections
    //    must never fail with UNIQUE constraint collisions.
    let folder_id_a = folder.id.clone();
    let folder_id_b = folder.id.clone();
    let db_a = db_path.clone();
    let db_b = db_path.clone();
    let root_clone = root.clone();

    // Force both threads to see a dirty file so both enter the write upsert path.
    fs::write(
        root_clone.join("mod_01.rs"),
        "pub fn concurrent_update_alpha() -> usize { 101 }\n",
    )
    .unwrap();

    let t1 = std::thread::spawn(move || {
        let s = Store::open(&db_a, Arc::new(MemorySecretStore::new())).unwrap();
        s.index_knowledge_folder(&folder_id_a)
    });
    let t2 = std::thread::spawn(move || {
        let s = Store::open(&db_b, Arc::new(MemorySecretStore::new())).unwrap();
        s.index_knowledge_folder(&folder_id_b)
    });

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    assert!(r1.is_ok(), "concurrent re-index #1 failed: {r1:?}");
    assert!(r2.is_ok(), "concurrent re-index #2 failed: {r2:?}");
    verify_fts_integrity(&db_path);

    // 3. Concurrent remove_knowledge_folder while index_knowledge_folder is running
    //    must either succeed cleanly or return StoreError::NotFound (never corrupt DB).
    let folder2 = store.add_knowledge_folder("ToRemove", &root).unwrap();
    assert_eq!(folder2.id, folder.id);
    let fid_index = folder.id.clone();
    let fid_remove = folder.id;
    let db_idx = db_path.clone();
    let db_rem = db_path.clone();

    let idx_thread = std::thread::spawn(move || {
        let s = Store::open(&db_idx, Arc::new(MemorySecretStore::new())).unwrap();
        s.index_knowledge_folder(&fid_index)
    });
    let rem_thread = std::thread::spawn(move || {
        let s = Store::open(&db_rem, Arc::new(MemorySecretStore::new())).unwrap();
        s.remove_knowledge_folder(&fid_remove)
    });

    let idx_res = idx_thread.join().unwrap();
    let rem_res = rem_thread.join().unwrap();
    assert!(rem_res.is_ok(), "remove failed: {rem_res:?}");
    match idx_res {
        Ok(_) | Err(StoreError::NotFound { .. }) => {}
        Err(other) => panic!("unexpected error during concurrent remove/re-index: {other:?}"),
    }
    verify_fts_integrity(&db_path);
}

#[test]
fn issue_60_same_second_same_size_edit_detected_after_sleep() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("racy_mtime_knowledge.db");
    let root = dir.path().join("docs");
    fs::create_dir_all(&root).unwrap();

    let note_path = root.join("note.md");
    fs::write(&note_path, "alpha_one\n").unwrap();

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let folder = store.add_knowledge_folder("RacyMtime", &root).unwrap();

    // Run A: index in the same second the file was written.
    let stats1 = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats1.files_indexed, 1);
    assert_eq!(stats1.files_skipped, 0);

    // Overwrite with the exact same byte length in the same second.
    fs::write(&note_path, "bravo_two\n").unwrap();

    // Wait >1s so Run B starts in a strictly later second than the file's mtime.
    std::thread::sleep(std::time::Duration::from_millis(1200));

    // Run B must NOT fast-skip the racily-clean file from Run A.
    let stats2 = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(
        stats2.files_indexed, 1,
        "same-second same-size edit must still be detected after >1s sleep"
    );
    assert_eq!(stats2.files_skipped, 0);

    let bravo_hits = store.query_knowledge(None, "bravo_two", 5).unwrap();
    assert_eq!(bravo_hits.passages.len(), 1);
    assert_eq!(bravo_hits.passages[0].relative_path, "note.md");
    assert!(bravo_hits.passages[0].excerpt.contains("bravo_two"));

    let alpha_hits = store.query_knowledge(None, "alpha_one", 5).unwrap();
    assert!(alpha_hits.passages.is_empty());

    // Now that Run B observed an mtime strictly older than Run B's start time,
    // the stored modified_unix is non-zero and Run C takes the fast-skip path.
    let conn = Connection::open(&db_path).unwrap();
    let stored_mtime: i64 = conn
        .query_row(
            "SELECT modified_unix FROM knowledge_documents WHERE relative_path = 'note.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        stored_mtime > 0,
        "expected non-zero stored modified_unix after clean re-index, got {stored_mtime}"
    );

    let stats3 = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats3.files_indexed, 0);
    assert_eq!(stats3.files_skipped, 1);
}

fn zlib_compress(input: &[u8]) -> Vec<u8> {
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(input).expect("zlib write");
    encoder.finish().expect("zlib finish")
}

fn build_flate_pdf(content_stream: &[u8], filter_decl: &str, crlf_stream: bool) -> Vec<u8> {
    let compressed = zlib_compress(content_stream);
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n1 0 obj\n<< ");
    pdf.extend_from_slice(filter_decl.as_bytes());
    pdf.extend_from_slice(format!(" /Length {} >>", compressed.len()).as_bytes());
    if crlf_stream {
        pdf.extend_from_slice(b"stream\r\n");
    } else {
        pdf.extend_from_slice(b"\nstream\n");
    }
    pdf.extend_from_slice(&compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
    pdf
}

#[test]
fn pdf_flatedecode_compressed_indexing_and_cited_retrieval() {
    let content = b"BT\n/F1 12 Tf\n(Hello Knowledge Base) Tj\nT*\n(FlateDecode compressed retrieval works) Tj\nET\n";
    let pdf_single = build_flate_pdf(content, "/Filter /FlateDecode", false);
    let text_single =
        extract_pdf_text(&pdf_single).expect("FlateDecode single-filter PDF should extract");
    assert!(
        text_single.contains("Hello Knowledge Base"),
        "got: {text_single}"
    );
    assert!(
        text_single.contains("FlateDecode compressed retrieval works"),
        "got: {text_single}"
    );

    // Array filter syntax `/Filter [ /FlateDecode ]` + `>>stream\r\n` boundary.
    let pdf_array = build_flate_pdf(content, "/Filter [ /FlateDecode ]", true);
    let text_array =
        extract_pdf_text(&pdf_array).expect("FlateDecode array-filter PDF should extract");
    assert!(
        text_array.contains("Hello Knowledge Base"),
        "got: {text_array}"
    );

    // End-to-end indexing and cited retrieval through Store.
    let dir = tempdir().unwrap();
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).unwrap();
    fs::write(docs_dir.join("compressed_spec.pdf"), &pdf_single).unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("PDFs", &docs_dir).unwrap();
    let stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats.files_indexed, 1);

    let hits = store
        .query_knowledge(None, "FlateDecode compressed retrieval", 5)
        .unwrap();
    assert_eq!(hits.passages.len(), 1);
    assert_eq!(hits.passages[0].relative_path, "compressed_spec.pdf");
    assert!(
        hits.passages[0]
            .excerpt
            .contains("FlateDecode compressed retrieval works")
    );
}

#[test]
fn pdf_flatedecode_zip_bomb_is_safely_capped_without_oom() {
    // Construct a >10 MiB payload of repetitive valid PDF text that compresses
    // to only a few KiB, exceeding the 8 MiB per-stream decompression cap.
    let line = b"BT (zipbomb_payload_line_0123456789) Tj ET\n";
    let target_bytes = shale_store::pdf::MAX_PDF_DECOMPRESSED_STREAM_BYTES + 2 * 1024 * 1024;
    let mut bomb_plain = Vec::with_capacity(target_bytes + line.len());
    while bomb_plain.len() < target_bytes {
        bomb_plain.extend_from_slice(line);
    }

    let bomb_pdf = build_flate_pdf(&bomb_plain, "/Filter /FlateDecode", false);
    assert!(
        bomb_pdf.len() < 128 * 1024,
        "fixture should be a genuine high-ratio compression bomb (got {} bytes)",
        bomb_pdf.len()
    );

    // Must return None cleanly without OOM or panic.
    assert!(extract_pdf_text(&bomb_pdf).is_none());

    // A PDF with a valid small stream followed by a bomb stream still preserves
    // the valid stream's text and safely rejects the bomb stream.
    let good_compressed = zlib_compress(b"BT (Safe preamble content) Tj ET\n");
    let bomb_compressed = zlib_compress(&bomb_plain);
    let mut mixed_pdf = Vec::new();
    mixed_pdf.extend_from_slice(b"%PDF-1.7\n1 0 obj\n<< /Filter /FlateDecode /Length ");
    mixed_pdf.extend_from_slice(good_compressed.len().to_string().as_bytes());
    mixed_pdf.extend_from_slice(b" >>\nstream\n");
    mixed_pdf.extend_from_slice(&good_compressed);
    mixed_pdf.extend_from_slice(b"\nendstream\nendobj\n2 0 obj\n<< /Filter /FlateDecode /Length ");
    mixed_pdf.extend_from_slice(bomb_compressed.len().to_string().as_bytes());
    mixed_pdf.extend_from_slice(b" >>\nstream\n");
    mixed_pdf.extend_from_slice(&bomb_compressed);
    mixed_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let mixed_text =
        extract_pdf_text(&mixed_pdf).expect("valid stream before bomb should still extract");
    assert!(
        mixed_text.contains("Safe preamble content"),
        "got: {mixed_text}"
    );
    assert!(
        !mixed_text.contains("zipbomb_payload_line"),
        "bomb stream must not be extracted"
    );
}

#[test]
fn pdf_stream_keyword_boundary_ignores_literal_stream_substrings() {
    let pdf = concat!(
        "%PDF-1.7\n",
        "% comment mentioning stream\n",
        "1 0 obj\n",
        "<< /Title (Upstream Architecture) /Subject (Downstream Bitstream Pipeline) >>\n",
        "endobj\n",
        "2 0 obj\n",
        "<< /Length 36 >>\n",
        "stream\n",
        "BT (Target Content Alpha) Tj ET\n",
        "endstream\n",
        "endobj\n",
        "%%EOF\n",
    );

    let text = extract_pdf_text(pdf.as_bytes())
        .expect("PDF with 'Upstream' metadata before stream must extract cleanly");
    assert_eq!(text, "Target Content Alpha");
}

#[test]
fn pdf_utf16be_and_latin1_non_ascii_string_decoding() {
    // 1. UTF-16BE BOM hex strings: accented Latin ("Café"), CJK ("日本語"), surrogate pair ("🚀").
    let utf16_pdf = concat!(
        "%PDF-1.7\n",
        "1 0 obj\n",
        "stream\n",
        "BT\n",
        "<FEFF00430061006600E9> Tj\n",
        "T*\n",
        "<FEFF65E5672C8A9E> Tj\n",
        "T*\n",
        "<FEFFD83DDE80> Tj\n",
        "T*\n",
        "<EFBBBF555446382D436166C3A9> Tj\n",
        "ET\n",
        "endstream\n",
        "endobj\n",
        "%%EOF\n",
    );
    let utf16_text =
        extract_pdf_text(utf16_pdf.as_bytes()).expect("UTF-16BE BOM hex strings should decode");
    assert!(utf16_text.contains("Café"), "got: {utf16_text}");
    assert!(utf16_text.contains("日本語"), "got: {utf16_text}");
    assert!(utf16_text.contains("🚀"), "got: {utf16_text}");
    assert!(utf16_text.contains("UTF8-Café"), "got: {utf16_text}");

    // 2. Non-ASCII Latin-1 / WinAnsi literal & hex strings (raw high bytes, octal escapes, hex).
    let mut latin1_pdf = Vec::new();
    latin1_pdf.extend_from_slice(b"%PDF-1.7\n1 0 obj\nstream\nBT\n");
    latin1_pdf.extend_from_slice(b"(Caf\xE9 r\\351sum\\351 na\xEFve Se\xF1or fa\xE7ade) Tj\nT*\n");
    latin1_pdf.extend_from_slice(b"(Price 100\x80 \x97 \xFCber) Tj\nT*\n");
    latin1_pdf.extend_from_slice(b"<436166E9> Tj\n");
    latin1_pdf.extend_from_slice(b"ET\nendstream\nendobj\n%%EOF\n");

    let latin1_text =
        extract_pdf_text(&latin1_pdf).expect("Latin-1 / WinAnsi PDF strings should decode");
    assert!(
        latin1_text.contains("Café résumé naïve Señor façade"),
        "got: {latin1_text}"
    );
    assert!(
        latin1_text.contains("Price 100€ — über"),
        "got: {latin1_text}"
    );

    // 3. UTF-16BE BOM literal string inside a FlateDecode stream.
    let utf16_literal_stream = b"BT (\xFE\xFF\x00C\x00a\x00f\x00\xE9) Tj ET\n";
    let utf16_literal_pdf = build_flate_pdf(utf16_literal_stream, "/Filter /FlateDecode", false);
    let utf16_literal_text = extract_pdf_text(&utf16_literal_pdf)
        .expect("UTF-16BE literal string in FlateDecode stream should decode");
    assert_eq!(utf16_literal_text, "Café");
}

#[test]
fn pdf_tj_kerning_array_inserts_word_spaces() {
    let pdf = concat!(
        "%PDF-1.7\n",
        "1 0 obj\n",
        "stream\n",
        "BT\n",
        "[(Rust) -240 (Memory) -240 (Safety)] TJ\n",
        "T*\n",
        "[(Ke) -20 (rning)] TJ\n",
        "T*\n",
        "[(Word) -120 (Boundary)] TJ\n",
        "T*\n",
        "[(Already ) -250 (Spaced)] TJ\n",
        "T*\n",
        "[-300 (Indented) -200 (Text)] TJ\n",
        "ET\n",
        "endstream\n",
        "endobj\n",
        "%%EOF\n",
    );

    let text = extract_pdf_text(pdf.as_bytes()).expect("TJ kerning PDF should extract");
    assert!(text.contains("Rust Memory Safety"), "got: {text}");
    assert!(text.contains("Kerning"), "got: {text}");
    assert!(text.contains("Word Boundary"), "got: {text}");
    assert!(text.contains("Already Spaced"), "got: {text}");
    assert!(
        !text.contains("Already  Spaced"),
        "should not insert duplicate spaces: {text}"
    );
    assert!(text.contains("Indented Text"), "got: {text}");

    // Verify FTS5 word matching works on TJ-spaced PDF text.
    let dir = tempdir().unwrap();
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).unwrap();
    fs::write(docs_dir.join("kerning.pdf"), pdf.as_bytes()).unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("Kerning", &docs_dir).unwrap();
    store.index_knowledge_folder(&folder.id).unwrap();

    let hits = store
        .query_knowledge(None, "Rust Memory Safety", 5)
        .unwrap();
    assert_eq!(hits.passages.len(), 1);
    assert_eq!(hits.passages[0].relative_path, "kerning.pdf");
}

#[test]
fn issue_294_out_of_domain_queries_rejected_while_preserving_vector_recall() {
    let dir = tempdir().unwrap();
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).unwrap();

    fs::write(
        docs_dir.join("ssrf_protection.md"),
        "# SSRF Verification & Redirect Isolation\n\nValidate resolved DNS addresses before connecting to prevent cloud metadata leaks.\n",
    )
    .unwrap();
    fs::write(
        docs_dir.join("backup_restore.md"),
        "# Quiescent Profile Backup\n\nClose Shale before copying shale.db to preserve transactional integrity.\n",
    )
    .unwrap();
    fs::write(
        docs_dir.join("scorer.rs"),
        "pub fn computeHybridScore(rank: usize, cosine: f32) -> f32 {\n    // Cryptographic authentication and trigram quantization\n    1.0 / (60.0 + rank as f32) + cosine\n}\n",
    )
    .unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("Precision", &docs_dir).unwrap();
    store.index_knowledge_folder(&folder.id).unwrap();

    // Out-of-domain queries that share common English character trigrams
    // (-ation, -ent, -er, -ure) must return zero false-positive citations.
    for negative in [
        "sourdough bread fermentation hydration temperature",
        "kubernetes helm chart ingress controller tls",
        "apollo lunar module descent propulsion telemetry",
        "medieval gothic cathedral flying buttress limestone",
    ] {
        let res = store.query_knowledge(None, negative, 5).unwrap();
        assert!(
            res.passages.is_empty(),
            "out-of-domain query {negative:?} should be rejected, got {:?}",
            res.passages
        );
    }

    // Legitimate pure lexical-vector queries (camelCase sub-token & partial stem)
    // still retrieve the exact target document even without FTS5 exact token hits.
    let camel = store.query_knowledge(None, "HybridScore", 5).unwrap();
    assert_eq!(camel.passages.len(), 1);
    assert_eq!(camel.passages[0].relative_path, "scorer.rs");

    let morph = store
        .query_knowledge(None, "authenticat cryptograph", 5)
        .unwrap();
    assert_eq!(morph.passages.len(), 1);
    assert_eq!(morph.passages[0].relative_path, "scorer.rs");
}
