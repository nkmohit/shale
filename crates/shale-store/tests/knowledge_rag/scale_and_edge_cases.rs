use super::*;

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

#[test]
fn issue_300_retrieves_chunks_past_legacy_12k_limit_without_truncation() {
    use shale_store::{KnowledgeEmbedder, KnowledgeRetrievalMode, MAX_VECTOR_CACHE_BYTES};
    use std::fmt::Write as _;

    struct TailNeedleEmbedder;

    impl KnowledgeEmbedder for TailNeedleEmbedder {
        fn model_id(&self) -> &str {
            "issue-300-tail-4d"
        }

        fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
            Ok(texts
                .iter()
                .map(|t| {
                    if t.contains("hyperbolic_quasar_gyroscope") {
                        vec![0.0, 0.0, 0.0, 1.0]
                    } else {
                        vec![1.0, 0.0, 0.0, 0.0]
                    }
                })
                .collect())
        }
    }

    let dir = tempdir().unwrap();
    let docs_dir = dir.path().join("corpus");
    fs::create_dir_all(&docs_dir).unwrap();

    // Build 260 multi-section files (~50 chunks each => >12,500 chunks, strictly
    // beyond the legacy 12,000-row MAX_VECTOR_FALLBACK_SCAN SQL LIMIT).
    let mut filler_body = String::with_capacity(6_000);
    for section in 0..50usize {
        let _ = writeln!(filler_body, "# s{section}");
        for _ in 0..35 {
            filler_body.push_str("x\n");
        }
        filler_body.push('\n');
    }
    for file_idx in 0..260usize {
        fs::write(
            docs_dir.join(format!("a_filler_{file_idx:03}.md")),
            filler_body.as_bytes(),
        )
        .unwrap();
    }

    // Place the target document alphabetically last so its chunk seq sits past 12,500.
    fs::write(
        docs_dir.join("zzz_tail_needle.md"),
        "# Deep Tail Needle\n\nThe hyperbolic_quasar_gyroscope stabilizes the obsidian_chronometer.\n",
    )
    .unwrap();

    let store = mem_store();
    let folder = store
        .add_knowledge_folder("Large Corpus", &docs_dir)
        .unwrap();
    let embedder = TailNeedleEmbedder;
    let stats = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))
        .unwrap();
    assert!(
        stats.chunks_written > 12_500,
        "expected >12,500 indexed chunks to exceed legacy 12,000 SQL scan cap, got {}",
        stats.chunks_written
    );

    // 1. Pure-vector lexical query (deliberately misspelled so FTS5 returns 0 hits):
    //    must retrieve the tail chunk past row 12,500 without truncation.
    let lex_cold = store
        .query_knowledge(None, "hyperbolc quasr gyroscop", 5)
        .unwrap();
    assert!(
        !lex_cold.vector_scan_truncated,
        "12.5k+ corpus should scan completely without truncation"
    );
    assert_eq!(lex_cold.scanned_chunks, stats.chunks_written);
    assert_eq!(lex_cold.eligible_chunks, stats.chunks_written);
    assert!(
        lex_cold
            .passages
            .first()
            .is_some_and(|p| p.relative_path == "zzz_tail_needle.md"),
        "expected tail needle ranked #1 via lexical vector cache, got {:?}",
        lex_cold.passages
    );

    // Second lexical query should hit the resident in-memory slab without reloading.
    let lex_warm = store
        .query_knowledge(None, "obsidiann chronometerr", 5)
        .unwrap();
    assert!(
        lex_warm
            .passages
            .first()
            .is_some_and(|p| p.relative_path == "zzz_tail_needle.md"),
        "expected tail needle on warm lexical query, got {:?}",
        lex_warm.passages
    );
    let cache_stats = store.knowledge_vector_cache_stats();
    assert_eq!(cache_stats.lexical_folders, 1);
    assert_eq!(cache_stats.lexical_chunks, stats.chunks_written);
    assert!(cache_stats.hits >= 1);
    assert!(cache_stats.approx_bytes > 0 && cache_stats.approx_bytes <= MAX_VECTOR_CACHE_BYTES);
    assert!(cache_stats.peak_live_bytes <= MAX_VECTOR_CACHE_BYTES);

    // 2. Semantic query with zero lexical overlap must also retrieve the tail chunk past 12,500.
    let sem_res = store
        .query_knowledge_with_semantic_vector(
            None,
            "completely unrelated query terms",
            5,
            Some((embedder.model_id(), &[0.0, 0.0, 0.0, 1.0])),
        )
        .unwrap();
    assert_eq!(
        sem_res.retrieval_mode,
        KnowledgeRetrievalMode::SemanticHybrid {
            model_id: embedder.model_id().to_owned(),
        }
    );
    assert!(!sem_res.vector_scan_truncated);
    assert_eq!(sem_res.scanned_chunks, stats.chunks_written);
    assert_eq!(sem_res.eligible_chunks, stats.chunks_written);
    assert_eq!(sem_res.passages[0].relative_path, "zzz_tail_needle.md");
    let sem_stats = store.knowledge_vector_cache_stats();
    assert!(sem_stats.peak_live_bytes <= MAX_VECTOR_CACHE_BYTES);
}
