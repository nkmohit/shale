use super::*;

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
        assert_eq!(msg_hits[0].message_id, Some(msg_id));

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
            content_hash: String::new(),
        },
        CitedPassage {
            citation_index: 2,
            folder_id: "f1".into(),
            relative_path: "docs/spec.md".into(),
            start_line: 10,
            end_line: 10,
            excerpt: "Single-line note with multi-byte symbols: αβγδ.".into(),
            score: 0.72,
            content_hash: String::new(),
        },
    ];

    let full = format_cited_context(&passages, 2_000).text;
    assert!(full.contains("[1] src/engine.rs:42-78"));
    assert!(full.contains("[2] docs/spec.md:10"));
    assert!(full.contains("Cite sources inline"));

    // Tight max_chars budgets with multi-byte UTF-8 must never panic or exceed limit.
    for budget in [0, 1, 5, 16, 40, 120, 220, 260] {
        let formatted = format_cited_context(&passages, budget).text;
        assert!(
            formatted.chars().count() <= budget,
            "budget {budget} exceeded: {} chars",
            formatted.chars().count()
        );
    }
    assert!(format_cited_context(&[], 500).text.is_empty());
}

/// `(citation_index, header line range)` for every passage header in a prompt block.
fn prompt_headers(text: &str) -> Vec<(usize, String)> {
    text.lines()
        .filter_map(|line| {
            let (index, location) = line.strip_prefix('[')?.split_once("] src/")?;
            let (_, range) = location.rsplit_once(':')?;
            Some((index.parse().ok()?, range.to_owned()))
        })
        .collect()
}

#[test]
fn cited_context_reports_only_emitted_passages_with_their_real_ranges() {
    // Forty 50-character lines per passage, with characters that grow when escaped.
    let excerpt = (0..40)
        .map(|n| format!("line {n:02} <T> && {}", "x".repeat(35)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(excerpt.chars().count() >= 2_000);
    let passages: Vec<CitedPassage> = (1..=6)
        .map(|index| CitedPassage {
            citation_index: index,
            folder_id: "f1".into(),
            relative_path: format!("src/file{index}.rs"),
            start_line: 101,
            end_line: 140,
            excerpt: excerpt.clone(),
            score: 0.5,
            content_hash: String::new(),
        })
        .collect();

    for budget in [1_000, 3_000, 5_500, 8_000] {
        let cited = format_cited_context(&passages, budget);
        assert!(cited.text.chars().count() <= budget);
        assert!(!cited.passages.is_empty() && cited.passages.len() < passages.len());

        let reported: Vec<(usize, String)> = cited
            .passages
            .iter()
            .map(|p| (p.citation_index, format!("{}-{}", p.start_line, p.end_line)))
            .collect();
        assert_eq!(prompt_headers(&cited.text), reported, "budget {budget}");

        let (last, whole) = cited.passages.split_last().unwrap();
        assert_eq!(whole, &passages[..whole.len()]);
        if last.excerpt != excerpt {
            assert!(last.excerpt.ends_with('…'));
            assert_eq!(
                last.end_line,
                101 + last.excerpt.lines().count() - 1,
                "range must match the shortened excerpt"
            );
            // The text cut never leaves a partial entity such as `&am` behind.
            let body = cited.text.split("…\n</retrieved_document>").next().unwrap();
            let tail = &body[body.rfind('&').unwrap()..];
            assert!(tail.contains(';'), "split entity: {tail}");
        }
    }

    // A small budget holds only the first few lines of the first passage.
    assert!(format_cited_context(&passages, 1_000).passages[0].end_line < 115);

    let all = format_cited_context(&passages, 100_000);
    assert_eq!(all.passages, passages);
}

#[test]
fn query_narrows_line_range_when_a_stored_chunk_exceeds_the_excerpt_cap() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("wide");
    fs::create_dir_all(&root).unwrap();
    // 30 lines of about 200 characters: one 6,000-character chunk, over the 4,000 cap.
    let doc = (1..=30)
        .map(|n| format!("L{n:02} zirconium {}", "y".repeat(185)))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("wide.md"), &doc).unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("Wide", &root).unwrap();
    assert_eq!(
        store
            .index_knowledge_folder(&folder.id)
            .unwrap()
            .chunks_written,
        1
    );

    let result = store.query_knowledge(None, "zirconium", 5).unwrap();
    let passage = &result.passages[0];
    let last_line = passage.excerpt.lines().last().unwrap();
    assert_eq!(passage.start_line, 1);
    assert!(passage.end_line < 30);
    assert!(
        last_line.starts_with(&format!("L{:02} ", passage.end_line)),
        "end_line {} does not match last excerpt line {last_line}",
        passage.end_line
    );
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

#[test]
fn cancelled_index_keeps_committed_files_and_prunes_nothing()
-> Result<(), Box<dyn std::error::Error>> {
    let db = tempdir()?;
    let docs = tempdir()?;
    let db_path = db.path().join("k.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new()))?;
    let folder = store.add_knowledge_folder("Docs", docs.path())?;
    fs::write(docs.path().join("zz_deleted.md"), "Obsolete appendix.\n")?;
    store.index_knowledge_folder(&folder.id)?;
    fs::remove_file(docs.path().join("zz_deleted.md"))?;
    for i in 0..100 {
        fs::write(
            docs.path().join(format!("doc_{i:03}.md")),
            format!("Chapter {i}.\n"),
        )?;
    }

    // Cancel after 50 files, recording how many documents were already visible
    // to other connections: batches are committed while the run is going.
    let done = std::cell::Cell::new(0);
    let committed_midway = std::cell::Cell::new(0);
    let stats = store.index_knowledge_folder_with_control(
        &folder.id,
        None,
        &shale_store::IndexControl {
            is_cancelled: &|| done.get() >= 50,
            on_progress: &|files_done, total| {
                assert_eq!(total, 100);
                done.set(files_done);
                if files_done == 49 {
                    let visible = store
                        .list_indexed_files("doc_0", 200)
                        .map_or(0, |f| f.len());
                    committed_midway.set(visible);
                }
            },
            ..Default::default()
        },
    )?;
    assert!(stats.cancelled);
    assert_eq!(stats.files_removed, 0);
    assert_eq!(committed_midway.get(), 32);

    let after_cancel = store.get_knowledge_folder(&folder.id)?;
    let listed = store.list_indexed_files("", 200)?;
    assert_eq!(stats.files_indexed + 1, listed.len());
    assert_eq!(after_cancel.doc_count, listed.len() as u64);
    assert_eq!(after_cancel.chunk_count, listed.len() as u64);
    assert!(listed.iter().any(|f| f.relative_path == "zz_deleted.md"));
    verify_fts_integrity(&db_path);

    let resumed = store.index_knowledge_folder(&folder.id)?;
    assert!(!resumed.cancelled);
    assert_eq!(resumed.files_indexed, 100 - stats.files_indexed);
    assert_eq!(resumed.files_removed, 1);
    assert_eq!(store.get_knowledge_folder(&folder.id)?.doc_count, 100);
    Ok(())
}

/// A run that stops halfway without reaching its end, as in a crash, must not leave
/// searchable files in a folder that claims to have none (#461).
#[test]
fn folder_counts_match_the_stored_files_after_every_batch() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    let (root, away) = (dir.path().join("docs"), dir.path().join("away"));
    fs::create_dir_all(&root)?;
    for i in 0..80 {
        fs::write(root.join(format!("doc_{i:03}.md")), format!("Part {i}.\n"))?;
    }
    let store = mem_store();
    let folder = store.add_knowledge_folder("Docs", &root)?;
    let counts = || {
        let folder = store.get_knowledge_folder(&folder.id).unwrap();
        (folder.doc_count, folder.chunk_count)
    };

    let seen = std::cell::RefCell::new(Vec::new());
    let result = store.index_knowledge_folder_with_control(
        &folder.id,
        None,
        &shale_store::IndexControl {
            on_commit: &|| {
                seen.borrow_mut().push(counts());
                if seen.borrow().len() == 2 {
                    fs::rename(&root, &away).unwrap();
                }
            },
            ..Default::default()
        },
    );
    assert!(result.is_err(), "the folder disappeared during the run");
    assert_eq!(*seen.borrow(), [(32, 32), (64, 64)]);
    assert_eq!(counts(), (64, 64));
    assert_eq!(store.list_indexed_files("", 200)?.len(), 64);
    let folder = store.get_knowledge_folder(&folder.id)?;
    assert_eq!(folder.last_indexed_at, None);
    assert_eq!(folder.index_report, None);
    Ok(())
}

#[test]
fn files_that_cannot_be_indexed_are_reported_with_reasons() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("docs");
    fs::create_dir_all(&root).unwrap();
    let oversized = vec![b'x'; MAX_INDEXABLE_FILE_BYTES as usize + 1];
    fs::write(root.join("a.md"), "the zanzibar passage\n").unwrap();
    fs::write(root.join("unchanged.md"), "stays the same\n").unwrap();
    fs::write(root.join("big.md"), &oversized).unwrap();
    fs::write(root.join("blank.md"), " \n").unwrap();
    fs::write(root.join("data.txt"), b"\x00\x01\x02\xff").unwrap();
    fs::write(root.join("scan.pdf"), b"%PDF-1.4\nno text here\n%%EOF\n").unwrap();
    fs::write(root.join("zero.md"), "").unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("docs", &root).unwrap();
    assert!(folder.index_report.is_none());
    let reasons = |files: &[shale_core::KnowledgeSkippedFile]| -> Vec<(String, _)> {
        files
            .iter()
            .map(|f| (f.relative_path.clone(), f.reason))
            .collect()
    };

    let first = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!((first.files_indexed, first.files_unchanged), (2, 0));
    let expected: Vec<(String, _)> = [
        ("big.md", KnowledgeSkipReason::TooLarge),
        ("data.txt", KnowledgeSkipReason::Binary),
        ("scan.pdf", KnowledgeSkipReason::ExtractFailed),
        ("blank.md", KnowledgeSkipReason::Empty),
        ("zero.md", KnowledgeSkipReason::Empty),
    ]
    .map(|(path, reason)| (path.to_owned(), reason))
    .to_vec();
    assert_eq!(reasons(&first.skipped_files), expected);

    // An indexed file that outgrows the cap loses its passages, but not silently.
    fs::write(root.join("a.md"), &oversized).unwrap();
    let second = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!((second.files_unchanged, second.files_removed), (1, 1));
    assert_eq!(second.files_skipped, 1 + second.skipped_files.len());
    assert!(
        second
            .skipped_files
            .iter()
            .any(|f| { f.relative_path == "a.md" && f.reason == KnowledgeSkipReason::TooLarge })
    );
    assert!(
        second
            .skipped_files
            .iter()
            .all(|f| f.relative_path != "unchanged.md")
    );
    let hits = store.query_knowledge(None, "zanzibar", 5).unwrap();
    assert!(hits.passages.is_empty());

    // The report survives for the folder list.
    let report = store.list_knowledge_folders().unwrap()[0]
        .index_report
        .clone()
        .unwrap();
    assert_eq!(report.failed_count, 6);
    assert_eq!(report.online_only_count, 0);
    assert!(!report.truncated);
    assert_eq!(report.skipped_files, second.skipped_files);
}

#[test]
fn utf16_bom_and_legacy_encoded_files_are_indexed_as_clean_text() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let text = "# Turbine manual\nCalibrate the turbine “quoted” valve.\n";
    let utf16 = |bom: [u8; 2], to_bytes: fn(u16) -> [u8; 2]| -> Vec<u8> {
        bom.into_iter()
            .chain(text.encode_utf16().flat_map(to_bytes))
            .collect()
    };
    let fixtures = [
        ("utf16le.txt", utf16([0xFF, 0xFE], u16::to_le_bytes)),
        ("utf16be.txt", utf16([0xFE, 0xFF], u16::to_be_bytes)),
        ("utf8bom.md", [b"\xEF\xBB\xBF", text.as_bytes()].concat()),
        (
            "windows1252.md",
            b"# Turbine manual\nCalibrate the turbine \x93quoted\x94 valve.\n".to_vec(),
        ),
    ];
    for (name, bytes) in &fixtures {
        fs::write(root.join(name), bytes).unwrap();
    }
    // Neither the NUL pattern nor a leading byte-order mark makes these text.
    fs::write(root.join("binary.txt"), b"turbine\0\x01\x02\xFFvalve").unwrap();
    fs::write(root.join("marked_binary.txt"), b"\xFF\xFE\x01\0\0\0\x02\0").unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("Manuals", root).unwrap();
    let stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats.files_indexed, fixtures.len());
    assert_eq!(stats.files_skipped, 2);
    // Only the legacy encoding is a guess; the others are announced by a mark.
    assert_eq!(stats.doubtful_files, ["windows1252.md"]);

    let hits = store
        .query_knowledge(None, "calibrate turbine valve", 10)
        .unwrap();
    for (name, _) in &fixtures {
        let passage = hits
            .passages
            .iter()
            .find(|p| p.relative_path == *name)
            .unwrap_or_else(|| panic!("no passage for {name}: {:?}", hits.passages));
        assert!(
            passage.excerpt.starts_with("# Turbine manual") && passage.excerpt.contains("“quoted”"),
            "{name}: {:?}",
            passage.excerpt
        );
    }
}
