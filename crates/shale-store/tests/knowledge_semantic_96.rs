//! Retrieval quality and fallback tests for issue #96:
//! - Optional neural semantic embeddings (`KnowledgeEmbedder`) retrieve
//!   paraphrased queries with zero lexical overlap (e.g. "how do we authenticate
//!   users" -> "login flow with OAuth2").
//! - Built-in zero-dependency lexical BM25 + 256-dim feature-hashed vectors
//!   serve as an honest, automatic fallback whenever semantic embeddings are
//!   disabled, fail, or use a mismatched model identifier.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_store::{
    EmbedError, KnowledgeEmbedder, KnowledgeRetrievalMode, MemorySecretStore, Store,
    cosine_similarity_f32_le, encode_semantic_vector, normalize_f32_vector,
};
use tempfile::TempDir;

/// Deterministic concept-space embedder simulating a real neural embedding
/// model with 4 orthogonal semantic axes:
/// `[auth, billing, deploy, general]`.
struct ConceptEmbedder {
    model: String,
    fail: AtomicBool,
}

impl ConceptEmbedder {
    fn new(model: &str) -> Self {
        Self {
            model: model.to_owned(),
            fail: AtomicBool::new(false),
        }
    }

    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }

    fn embed_one(text: &str) -> Vec<f32> {
        let lower = text.to_ascii_lowercase();
        let mut v = [0.05_f32, 0.05, 0.05, 0.05];

        // Auth / identity concept (note: query & doc intentionally share no words)
        for kw in [
            "authenticate",
            "auth",
            "login",
            "oauth",
            "pkce",
            "session",
            "credential",
            "signin",
        ] {
            if lower.contains(kw) {
                v[0] += 1.0;
            }
        }
        // Billing / payments concept
        for kw in [
            "billing",
            "invoice",
            "payment",
            "receipt",
            "stripe",
            "subscription",
        ] {
            if lower.contains(kw) {
                v[1] += 1.0;
            }
        }
        // Deployment / infrastructure concept
        for kw in [
            "deploy",
            "shipping",
            "kubernetes",
            "container",
            "cluster",
            "rollout",
            "production",
        ] {
            if lower.contains(kw) {
                v[2] += 1.0;
            }
        }
        v.to_vec()
    }
}

impl KnowledgeEmbedder for ConceptEmbedder {
    fn model_id(&self) -> &str {
        &self.model
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(EmbedError::Unavailable(
                "simulated embedding server unreachable".into(),
            ));
        }
        Ok(texts.iter().map(|t| Self::embed_one(t)).collect())
    }
}

#[test]
fn semantic_vector_encoding_and_cosine_edge_cases() {
    assert!(normalize_f32_vector(&[]).is_none());
    assert!(normalize_f32_vector(&[0.0, 0.0, 0.0]).is_none());
    assert!(normalize_f32_vector(&[1.0, f32::NAN]).is_none());
    assert!(normalize_f32_vector(&[1.0, f32::INFINITY]).is_none());

    let blob_a = encode_semantic_vector(&[3.0, 4.0, 0.0]).expect("valid vector");
    assert_eq!(blob_a.len(), 12);

    let query_same = normalize_f32_vector(&[6.0, 8.0, 0.0]).expect("unit");
    let cos_same = cosine_similarity_f32_le(&query_same, &blob_a).expect("cosine");
    assert!(
        (cos_same - 1.0).abs() < 1e-5,
        "expected ~1.0, got {cos_same}"
    );

    let query_orth = normalize_f32_vector(&[0.0, 0.0, 1.0]).expect("unit");
    let cos_orth = cosine_similarity_f32_le(&query_orth, &blob_a).expect("cosine");
    assert!(cos_orth.abs() < 1e-5, "expected ~0.0, got {cos_orth}");

    // Mismatched dimension must return None rather than panicking or mis-scoring.
    let query_wrong_dim = normalize_f32_vector(&[1.0, 0.0]).expect("unit");
    assert!(cosine_similarity_f32_le(&query_wrong_dim, &blob_a).is_none());
}

#[test]
fn paraphrased_queries_succeed_with_semantic_embedder_and_fall_back_honestly() {
    let dir = TempDir::new().expect("tempdir");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("mkdir");

    // Notice zero shared non-stop words or character trigrams between
    // "how do we verify visitor credentials" and the OAuth login document below.
    fs::write(
        docs_dir.join("sso_guide.md"),
        "# Sign-In Guide\nOur login flow relies on OAuth2 PKCE tokens and signed cookies.\n",
    )
    .expect("write auth doc");
    fs::write(
        docs_dir.join("finance_notes.md"),
        "# Quarterly Statements\nAutomated invoices are issued via Stripe every billing cycle.\n",
    )
    .expect("write billing doc");
    fs::write(
        docs_dir.join("infra_runbook.md"),
        "# Cluster Rollout\nContainers run inside Kubernetes pods with readiness probes.\n",
    )
    .expect("write deploy doc");

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store");
    let folder = store
        .add_knowledge_folder("Team Docs", &docs_dir)
        .expect("add folder");

    // 1. Index using default zero-dependency lexical mode (no semantic embedder).
    let lex_stats = store
        .index_knowledge_folder(&folder.id)
        .expect("lexical index");
    assert_eq!(lex_stats.files_indexed, 3);

    // Lexical search excels on exact terms and reports LexicalHybrid honestly.
    let exact_res = store
        .query_knowledge(None, "OAuth2 PKCE tokens", 3)
        .expect("exact lexical query");
    assert_eq!(
        exact_res.retrieval_mode,
        KnowledgeRetrievalMode::LexicalHybrid
    );
    assert_eq!(exact_res.passages[0].relative_path, "sso_guide.md");

    // Paraphrased query with zero shared tokens or trigrams is missed by lexical-only search.
    let lex_paraphrase = store
        .query_knowledge(None, "how do we verify visitor credentials", 3)
        .expect("lexical paraphrase query");
    assert_eq!(
        lex_paraphrase.retrieval_mode,
        KnowledgeRetrievalMode::LexicalHybrid
    );
    assert!(
        lex_paraphrase
            .passages
            .first()
            .is_none_or(|p| p.relative_path != "sso_guide.md"),
        "pure lexical search should not falsely match zero-overlap paraphrase"
    );

    // 2. Re-index with semantic embedder enabled. Even though files on disk did
    // not change, missing semantic vectors for the active model trigger re-indexing.
    let embedder = ConceptEmbedder::new("nomic-embed-text");
    let sem_stats = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))
        .expect("semantic index");
    assert_eq!(sem_stats.files_indexed, 3);

    // A second re-index with the same model and unchanged files is a fast no-op.
    let noop_stats = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))
        .expect("semantic noop");
    assert_eq!(noop_stats.files_indexed, 0);
    assert_eq!(noop_stats.files_skipped, 3);

    // 3. Paraphrased queries now retrieve the exact right document #1 in SemanticHybrid mode!
    let auth_res = store
        .query_knowledge_with_embedder(
            None,
            "how do we verify visitor credentials",
            3,
            Some(&embedder),
        )
        .expect("semantic auth query");
    assert_eq!(
        auth_res.retrieval_mode,
        KnowledgeRetrievalMode::SemanticHybrid {
            model_id: "nomic-embed-text".into()
        }
    );
    assert!(!auth_res.passages.is_empty());
    assert_eq!(auth_res.passages[0].relative_path, "sso_guide.md");

    let billing_res = store
        .query_knowledge_with_embedder(None, "monthly payment receipts", 3, Some(&embedder))
        .expect("semantic billing query");
    assert_eq!(billing_res.passages[0].relative_path, "finance_notes.md");

    let deploy_res = store
        .query_knowledge_with_embedder(None, "shipping services to production", 3, Some(&embedder))
        .expect("semantic deploy query");
    assert_eq!(deploy_res.passages[0].relative_path, "infra_runbook.md");

    // 4. Automatic fallback when semantic embedder fails at query time.
    embedder.set_fail(true);
    let fallback_res = store
        .query_knowledge_with_embedder(None, "OAuth2 PKCE", 3, Some(&embedder))
        .expect("fallback query must not error");
    assert_eq!(
        fallback_res.retrieval_mode,
        KnowledgeRetrievalMode::LexicalHybrid
    );
    assert_eq!(fallback_res.passages[0].relative_path, "sso_guide.md");

    // 5. Automatic fallback when querying with a different model_id (never mix vector spaces).
    let other_model = ConceptEmbedder::new("text-embedding-3-small");
    let mismatch_res = store
        .query_knowledge_with_embedder(None, "Stripe billing", 3, Some(&other_model))
        .expect("mismatched model falls back cleanly");
    assert_eq!(
        mismatch_res.retrieval_mode,
        KnowledgeRetrievalMode::LexicalHybrid
    );
    assert_eq!(mismatch_res.passages[0].relative_path, "finance_notes.md");
}

#[test]
fn failing_embedder_during_indexing_falls_back_to_lexical_without_failing() {
    let dir = TempDir::new().expect("tempdir");
    let docs_dir = dir.path().join("notes");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(
        docs_dir.join("notes.md"),
        "SQLite WAL mode enables concurrent readers alongside a single writer.\n",
    )
    .expect("write");

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store");
    let folder = store.add_knowledge_folder("Notes", &docs_dir).expect("add");

    let failing = ConceptEmbedder::new("broken-embedder");
    failing.set_fail(true);

    let stats = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&failing))
        .expect("indexing must succeed via lexical fallback");
    assert_eq!(stats.files_indexed, 1);
    assert_eq!(stats.chunks_written, 1);

    let res = store
        .query_knowledge(None, "SQLite WAL concurrent readers", 3)
        .expect("lexical query");
    assert_eq!(res.retrieval_mode, KnowledgeRetrievalMode::LexicalHybrid);
    assert_eq!(res.passages[0].relative_path, "notes.md");
}

#[test]
fn failing_embedder_trips_per_run_circuit_breaker_across_multiple_files() {
    use std::sync::atomic::AtomicUsize;

    struct CountingFailingEmbedder {
        calls: AtomicUsize,
    }

    impl KnowledgeEmbedder for CountingFailingEmbedder {
        fn model_id(&self) -> &str {
            "broken-embedder"
        }

        fn embed_batch(&self, _texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(EmbedError::Unavailable("simulated timeout".into()))
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let docs_dir = dir.path().join("many");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    for i in 0..5 {
        fs::write(
            docs_dir.join(format!("doc_{i}.md")),
            format!("# Doc {i}\nContent for document number {i} with searchable keywords.\n"),
        )
        .expect("write doc");
    }

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store");
    let folder = store
        .add_knowledge_folder("Many Docs", &docs_dir)
        .expect("add");

    let embedder = CountingFailingEmbedder {
        calls: AtomicUsize::new(0),
    };
    let stats = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))
        .expect("indexing must complete via lexical fallback");

    assert_eq!(stats.files_indexed, 5);
    assert_eq!(
        embedder.calls.load(Ordering::SeqCst),
        2,
        "circuit breaker must stop after one failed batch and one failed probe"
    );
    assert_eq!(stats.semantic_chunks_embedded, 0);
    assert_eq!(stats.semantic_chunks_failed, 5);
}

#[test]
fn trimmed_model_id_and_dimension_mismatch_and_enabled_chunk_checks() {
    let dir = TempDir::new().expect("tempdir");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(
        docs_dir.join("sso.md"),
        "# Sign-In\nOAuth2 PKCE tokens and signed session cookies.\n",
    )
    .expect("write");

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store");
    assert!(!store.has_enabled_knowledge_chunks(None).expect("check"));
    assert!(
        !store
            .has_enabled_semantic_chunks(None, "nomic-embed-text")
            .expect("check")
    );

    let folder = store.add_knowledge_folder("Docs", &docs_dir).expect("add");
    store
        .index_knowledge_folder(&folder.id)
        .expect("lexical index");
    assert!(store.has_enabled_knowledge_chunks(None).expect("check"));
    assert!(
        !store
            .has_enabled_semantic_chunks(None, "nomic-embed-text")
            .expect("check")
    );

    // Custom embedder with leading/trailing whitespace in model_id must not
    // cause redundant re-indexing on the second run.
    let padded = ConceptEmbedder::new("  nomic-embed-text  ");
    let first = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&padded))
        .expect("first semantic index");
    assert_eq!(first.files_indexed, 1);

    let second = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&padded))
        .expect("second semantic index should be a no-op");
    assert_eq!(second.files_indexed, 0);
    assert_eq!(second.files_skipped, 1);

    assert!(
        store
            .has_enabled_semantic_chunks(None, "nomic-embed-text")
            .expect("check")
    );

    // Querying with a vector of a different dimensionality under the same
    // model_id must fall back honestly to LexicalHybrid.
    let wrong_dim_res = store
        .query_knowledge_with_semantic_vector(
            None,
            "OAuth2 PKCE",
            3,
            Some(("nomic-embed-text", &[1.0, 0.0])),
        )
        .expect("wrong dim fallback");
    assert_eq!(
        wrong_dim_res.retrieval_mode,
        KnowledgeRetrievalMode::LexicalHybrid
    );
    assert_eq!(wrong_dim_res.passages[0].relative_path, "sso.md");
}

#[test]
fn pure_semantic_threshold_rejects_below_and_accepts_above_cutoff() {
    struct FixedVectorEmbedder;

    impl KnowledgeEmbedder for FixedVectorEmbedder {
        fn model_id(&self) -> &str {
            "fixed-unit-2d"
        }

        fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
            Ok(texts.iter().map(|_| vec![1.0_f32, 0.0_f32]).collect())
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(
        docs_dir.join("astronomy.md"),
        "# Radio Astronomy\nPulsar timing arrays observe millisecond spin stability.\n",
    )
    .expect("write doc");

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store");
    let folder = store.add_knowledge_folder("Astro", &docs_dir).expect("add");
    let stats = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&FixedVectorEmbedder))
        .expect("semantic index");
    assert_eq!(stats.files_indexed, 1);

    // Query has zero FTS5 overlap with the document so admission depends solely
    // on MIN_SEMANTIC_SIMILARITY (0.25).
    let disjoint_query = "xylophone origami";

    // Fixed unit vectors strictly below 0.25 (including 0.22 and 0.24 which
    // would have passed the prior 0.20 cutoff) must be rejected.
    for cos in [0.22_f32, 0.24_f32] {
        let query_vec = [cos, (1.0_f32 - cos * cos).sqrt()];
        let res = store
            .query_knowledge_with_semantic_vector(
                None,
                disjoint_query,
                5,
                Some(("fixed-unit-2d", &query_vec)),
            )
            .expect("below-threshold query");
        assert_eq!(
            res.retrieval_mode,
            KnowledgeRetrievalMode::SemanticHybrid {
                model_id: "fixed-unit-2d".into()
            }
        );
        assert!(
            res.passages.is_empty(),
            "expected pure-semantic hit at cosine {cos} < 0.25 to be rejected, got {:?}",
            res.passages
        );
    }

    // Fixed unit vector just above 0.25 (0.26) must be accepted.
    let cos_above = 0.26_f32;
    let query_above = [cos_above, (1.0_f32 - cos_above * cos_above).sqrt()];
    let accepted = store
        .query_knowledge_with_semantic_vector(
            None,
            disjoint_query,
            5,
            Some(("fixed-unit-2d", &query_above)),
        )
        .expect("above-threshold query");
    assert_eq!(
        accepted.retrieval_mode,
        KnowledgeRetrievalMode::SemanticHybrid {
            model_id: "fixed-unit-2d".into()
        }
    );
    assert_eq!(accepted.passages.len(), 1);
    assert_eq!(accepted.passages[0].relative_path, "astronomy.md");
}
