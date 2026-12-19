use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use tempfile::tempdir;

use crate::db::Store;

use super::ingestion::{read_file_safely_within_root, walk_indexable_files_with_limits};
use super::{
    KnowledgeEmbedder, KnowledgeRetrievalMode, MAX_VECTOR_CACHE_BYTES, MAX_VECTOR_SCAN_CHUNKS,
    MAX_WALK_DEPTH,
};

struct TagEmbedder;

impl KnowledgeEmbedder for TagEmbedder {
    fn model_id(&self) -> &str {
        "unit-test-tag-4d"
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        Ok(texts
            .iter()
            .map(|t| {
                if t.contains("sentinel_beacon") {
                    vec![0.0, 0.0, 0.0, 1.0]
                } else if t.contains("updated_beacon") {
                    vec![0.0, 0.0, 1.0, 0.0]
                } else {
                    vec![1.0, 0.0, 0.0, 0.0]
                }
            })
            .collect())
    }
}

struct HighDimFolderEmbedder {
    model_id: String,
    dim: usize,
    needle_token: String,
}

impl KnowledgeEmbedder for HighDimFolderEmbedder {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        Ok(texts
            .iter()
            .map(|t| {
                let mut vec = vec![0.0_f32; self.dim];
                if t.contains(&self.needle_token) {
                    vec[self.dim - 1] = 1.0;
                } else {
                    vec[0] = 1.0;
                }
                vec
            })
            .collect())
    }
}

struct RevisionEmbedder;

impl KnowledgeEmbedder for RevisionEmbedder {
    fn model_id(&self) -> &str {
        "unit-test-revision-4d"
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        Ok(texts
            .iter()
            .map(|t| {
                if t.contains("omega_v2_beacon") {
                    vec![0.0, 0.0, 0.0, 1.0]
                } else if t.contains("gamma_v3_beacon") {
                    vec![0.0, 0.0, 1.0, 0.0]
                } else {
                    vec![1.0, 0.0, 0.0, 0.0]
                }
            })
            .collect())
    }
}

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
fn read_file_safely_rejects_symlinks_and_outside_paths() -> Result<(), Box<dyn std::error::Error>> {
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

#[test]
fn vector_cache_reports_truncation_when_scan_bound_is_exceeded()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    fs::create_dir_all(&docs)?;
    for i in 0..30usize {
        let marker = if i == 25 {
            "sentinel_beacon"
        } else {
            "background_filler"
        };
        fs::write(
            docs.join(format!("doc_{i:02}.md")),
            format!("# Doc {i}\n{marker} payload number {i}\n"),
        )?;
    }

    let store = Store::open_in_memory(Arc::new(crate::MemorySecretStore::new()))?;
    let folder = store.add_knowledge_folder("Docs", &docs)?;
    let embedder = TagEmbedder;
    store.index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))?;

    // Full scan under default bounds finds the late chunk without truncation.
    let full_lex = store.query_knowledge(None, "sentinell beaconn", 5)?;
    assert!(!full_lex.vector_scan_truncated);
    assert_eq!(full_lex.scanned_chunks, 30);
    assert_eq!(full_lex.eligible_chunks, 30);
    assert_eq!(full_lex.passages[0].relative_path, "doc_25.md");

    let full_sem = store.query_knowledge_with_semantic_vector(
        None,
        "completely unrelated words",
        5,
        Some((embedder.model_id(), &[0.0, 0.0, 0.0, 1.0])),
    )?;
    assert!(!full_sem.vector_scan_truncated);
    assert_eq!(full_sem.scanned_chunks, 30);
    assert_eq!(full_sem.eligible_chunks, 30);
    assert_eq!(full_sem.passages[0].relative_path, "doc_25.md");

    // Tight hard scan cap surfaces explicit truncation telemetry for both modes.
    store
        .vector_cache()
        .set_limits_for_test(MAX_VECTOR_CACHE_BYTES, 10);

    let trunc_lex = store.query_knowledge(None, "sentinell beaconn", 5)?;
    assert!(trunc_lex.vector_scan_truncated);
    assert_eq!(trunc_lex.scanned_chunks, 10);
    assert_eq!(trunc_lex.eligible_chunks, 30);

    let trunc_sem = store.query_knowledge_with_semantic_vector(
        None,
        "completely unrelated words",
        5,
        Some((embedder.model_id(), &[0.0, 0.0, 0.0, 1.0])),
    )?;
    assert!(trunc_sem.vector_scan_truncated);
    assert_eq!(trunc_sem.scanned_chunks, 10);
    assert_eq!(trunc_sem.eligible_chunks, 30);

    Ok(())
}

#[test]
fn vector_cache_enforces_memory_bound_with_lru_eviction_and_streaming_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let store = Store::open_in_memory(Arc::new(crate::MemorySecretStore::new()))?;

    let mut folder_ids = Vec::new();
    for (idx, tag) in ["alpha", "bravo", "charlie"].iter().enumerate() {
        let root = dir.path().join(tag);
        fs::create_dir_all(&root)?;
        for i in 0..20usize {
            fs::write(
                root.join(format!("{tag}_{i:02}.md")),
                format!("# {tag} {i}\n{tag}_unique_signal_{idx} details for note {i}\n"),
            )?;
        }
        let folder = store.add_knowledge_folder(tag, &root)?;
        store.index_knowledge_folder(&folder.id)?;
        folder_ids.push(folder.id);
    }

    // Each 20-chunk lexical slab is ~5.5 KiB (including entry overhead); 12 KiB fits at most 2 folders.
    let lru_cap = 12 * 1024;
    store
        .vector_cache()
        .set_limits_for_test(lru_cap, MAX_VECTOR_SCAN_CHUNKS);

    let _ = store.query_knowledge(Some(&[folder_ids[0].clone()]), "alpha_unique_signal_0", 3)?;
    let _ = store.query_knowledge(Some(&[folder_ids[1].clone()]), "bravo_unique_signal_1", 3)?;
    let s2 = store.knowledge_vector_cache_stats();
    assert_eq!(s2.lexical_folders, 2);
    assert!(s2.approx_bytes <= lru_cap);
    assert!(s2.peak_live_bytes <= lru_cap);

    // Loading folder 2 must evict the LRU folder before allocating while staying under byte cap.
    let res_c =
        store.query_knowledge(Some(&[folder_ids[2].clone()]), "charlie_unique_signal_2", 3)?;
    assert!(!res_c.passages.is_empty());
    let s3 = store.knowledge_vector_cache_stats();
    assert!(s3.lexical_folders <= 2);
    assert!(s3.approx_bytes <= lru_cap);
    assert!(s3.peak_live_bytes <= lru_cap);

    // When a single folder exceeds the cache cap, streaming SQLite fallback
    // still scores every chunk accurately with zero silent truncation.
    store
        .vector_cache()
        .set_limits_for_test(512, MAX_VECTOR_SCAN_CHUNKS);
    let streamed = store.query_knowledge(Some(&[folder_ids[0].clone()]), "alpha_unq_signl_0", 3)?;
    assert!(!streamed.vector_scan_truncated);
    assert_eq!(streamed.scanned_chunks, 20);
    assert_eq!(streamed.eligible_chunks, 20);
    assert!(
        streamed
            .passages
            .iter()
            .any(|p| p.relative_path.starts_with("alpha_"))
    );
    let after_stream = store.knowledge_vector_cache_stats();
    assert!(after_stream.approx_bytes <= 512);
    assert!(after_stream.peak_live_bytes <= 512);

    Ok(())
}

#[test]
fn vector_cache_invalidates_on_reindex_toggle_and_remove() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    fs::create_dir_all(&docs)?;
    let file = docs.join("note.md");
    fs::write(&file, "# Note\nsentinel_beacon original_lattice_token\n")?;

    let store = Store::open_in_memory(Arc::new(crate::MemorySecretStore::new()))?;
    let folder = store.add_knowledge_folder("Docs", &docs)?;
    let embedder = TagEmbedder;
    store.index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))?;

    // Cold query populates both lexical and semantic caches lazily.
    let r1 = store.query_knowledge(None, "original_lattice_tokn", 3)?;
    assert_eq!(r1.passages.len(), 1);
    let stats_cold = store.knowledge_vector_cache_stats();
    assert_eq!(stats_cold.lexical_folders, 1);
    assert_eq!(stats_cold.misses, 1);

    // Warm query hits the in-memory slab without reloading from SQLite.
    let r2 = store.query_knowledge(None, "original_lattice_tokn", 3)?;
    assert_eq!(r2.passages.len(), 1);
    let stats_warm = store.knowledge_vector_cache_stats();
    assert_eq!(stats_warm.hits, 1);
    assert_eq!(stats_warm.misses, 1);

    // Warm semantic slab as well.
    let s1 = store.query_knowledge_with_semantic_vector(
        None,
        "unrelated query",
        3,
        Some((embedder.model_id(), &[0.0, 0.0, 0.0, 1.0])),
    )?;
    assert_eq!(s1.passages.len(), 1);
    assert_eq!(store.knowledge_vector_cache_stats().semantic_folders, 1);

    // Re-indexing after edit invalidates both lexical and semantic slabs.
    fs::write(&file, "# Note\nupdated_beacon refreshed_quantum_token\n")?;
    store.index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))?;
    let after_reindex = store.knowledge_vector_cache_stats();
    assert_eq!(after_reindex.lexical_folders, 0);
    assert_eq!(after_reindex.semantic_folders, 0);
    assert_eq!(after_reindex.approx_bytes, 0);
    assert_eq!(after_reindex.live_bytes, 0);

    let r_new = store.query_knowledge(None, "refreshed_quantum_tokn", 3)?;
    assert_eq!(r_new.passages.len(), 1);
    assert!(
        r_new.passages[0]
            .excerpt
            .contains("refreshed_quantum_token")
    );
    let s_new = store.query_knowledge_with_semantic_vector(
        None,
        "unrelated query",
        3,
        Some((embedder.model_id(), &[0.0, 0.0, 1.0, 0.0])),
    )?;
    assert_eq!(s_new.passages.len(), 1);
    assert!(s_new.passages[0].excerpt.contains("updated_beacon"));

    // Disabling folder invalidates cache and hides passages.
    store.toggle_knowledge_folder(&folder.id, false)?;
    let after_disable = store.knowledge_vector_cache_stats();
    assert_eq!(after_disable.lexical_folders, 0);
    assert_eq!(after_disable.semantic_folders, 0);
    assert!(
        store
            .query_knowledge(None, "refreshed_quantum_tokn", 3)?
            .passages
            .is_empty()
    );

    // Re-enabling folder allows lazy reload; removing folder evicts cache cleanly.
    store.toggle_knowledge_folder(&folder.id, true)?;
    assert_eq!(
        store
            .query_knowledge(None, "refreshed_quantum_tokn", 3)?
            .passages
            .len(),
        1
    );
    assert_eq!(store.knowledge_vector_cache_stats().lexical_folders, 1);

    assert!(store.remove_knowledge_folder(&folder.id)?);
    let after_remove = store.knowledge_vector_cache_stats();
    assert_eq!(after_remove.lexical_folders, 0);
    assert_eq!(after_remove.semantic_folders, 0);
    assert_eq!(after_remove.approx_bytes, 0);
    assert_eq!(after_remove.live_bytes, 0);
    assert!(
        store
            .query_knowledge(None, "refreshed_quantum_tokn", 3)?
            .passages
            .is_empty()
    );

    Ok(())
}

#[test]
fn vector_cache_multi_folder_semantic_query_bounds_peak_live_bytes_and_enforces_scan_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let store = Store::open_in_memory(Arc::new(crate::MemorySecretStore::new()))?;

    let dim = 128usize;
    let folder_count = 8usize;
    let docs_per_folder = 20usize;
    let embedder = HighDimFolderEmbedder {
        model_id: "multi-folder-128d".to_owned(),
        dim,
        needle_token: "deep_last_folder_needle".to_owned(),
    };

    // Each folder holds 20 chunks * (128 * 4 + 8) = 10,400 bytes (+ overhead ~= 10.6 KiB).
    // All 8 folders together are ~85 KiB (> 5x the 16 KiB single-folder cap).
    for f_idx in 0..folder_count {
        let root = dir.path().join(format!("folder_{f_idx:02}"));
        fs::create_dir_all(&root)?;
        for d_idx in 0..docs_per_folder {
            let body = if f_idx == folder_count - 1 && d_idx == docs_per_folder - 1 {
                "# Target\ndeep_last_folder_needle unique semantic target\n".to_owned()
            } else {
                format!("# Note {f_idx}-{d_idx}\nroutine filler text for folder {f_idx}\n")
            };
            fs::write(root.join(format!("doc_{d_idx:02}.md")), body)?;
        }
        let folder = store.add_knowledge_folder(&format!("F{f_idx:02}"), &root)?;
        store.index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))?;
    }

    // Cap fits ONE semantic folder (~10.6 KiB) at a time, NEVER all 8 (~85 KiB).
    let per_folder_cap = 16 * 1024;
    store
        .vector_cache()
        .set_limits_for_test(per_folder_cap, MAX_VECTOR_SCAN_CHUNKS);

    let mut query_vec = vec![0.0_f32; dim];
    query_vec[dim - 1] = 1.0;

    let res = store.query_knowledge_with_semantic_vector(
        None,
        "totally unrelated lexical terms",
        5,
        Some((embedder.model_id(), &query_vec)),
    )?;
    assert_eq!(
        res.retrieval_mode,
        KnowledgeRetrievalMode::SemanticHybrid {
            model_id: embedder.model_id().to_owned(),
        }
    );
    assert!(!res.vector_scan_truncated);
    assert_eq!(res.scanned_chunks, folder_count * docs_per_folder);
    assert_eq!(res.eligible_chunks, folder_count * docs_per_folder);
    assert_eq!(res.passages[0].relative_path, "doc_19.md");
    assert!(res.passages[0].excerpt.contains("deep_last_folder_needle"));

    // Peak live bytes across all 8 folders must stay strictly within the 16 KiB budget
    // (proving slabs are scored & released one folder at a time, not retained simultaneously).
    let stats = store.knowledge_vector_cache_stats();
    assert!(
        stats.approx_bytes <= per_folder_cap,
        "resident cache bytes {} exceeded cap {}",
        stats.approx_bytes,
        per_folder_cap
    );
    assert!(
        stats.live_bytes <= per_folder_cap,
        "live bytes {} exceeded cap {}",
        stats.live_bytes,
        per_folder_cap
    );
    assert!(
        stats.peak_live_bytes <= per_folder_cap,
        "peak live bytes {} exceeded cap {} across {} folders",
        stats.peak_live_bytes,
        per_folder_cap,
        folder_count
    );
    assert!(stats.semantic_folders <= 1);

    // Verify scan limit is enforced BEFORE loading slabs for folders beyond the limit:
    // with max_scan_chunks = 25 across 8 folders of 20 chunks each, only the first 2
    // folders may be loaded while folders 2..7 are counted without slab allocation.
    store.clear_knowledge_vector_cache();
    store
        .vector_cache()
        .set_limits_for_test(MAX_VECTOR_CACHE_BYTES, 25);
    let misses_before = store.knowledge_vector_cache_stats().misses;

    let trunc = store.query_knowledge_with_semantic_vector(
        None,
        "totally unrelated lexical terms",
        5,
        Some((embedder.model_id(), &query_vec)),
    )?;
    assert!(trunc.vector_scan_truncated);
    assert_eq!(trunc.scanned_chunks, 25);
    assert_eq!(trunc.eligible_chunks, folder_count * docs_per_folder);
    let trunc_stats = store.knowledge_vector_cache_stats();
    assert!(
        trunc_stats.misses - misses_before <= 2,
        "expected at most 2 folder slab loads for 25-chunk budget, observed {}",
        trunc_stats.misses - misses_before
    );
    assert!(
        trunc_stats.semantic_folders <= 2,
        "expected at most 2 resident semantic folders, observed {}",
        trunc_stats.semantic_folders
    );

    Ok(())
}

#[test]
fn vector_cache_skips_empty_slabs_and_accounts_for_key_overhead()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let lex_only_dir = dir.path().join("lex_only");
    fs::create_dir_all(&lex_only_dir)?;
    fs::write(
        lex_only_dir.join("note.md"),
        "# Lexical Only\nordinary_lexical_signal content without neural embeddings\n",
    )?;

    let store = Store::open_in_memory(Arc::new(crate::MemorySecretStore::new()))?;
    let lex_folder = store.add_knowledge_folder("LexOnly", &lex_only_dir)?;
    store.index_knowledge_folder(&lex_folder.id)?;

    // Warm the lexical slab first.
    let _ = store.query_knowledge(None, "ordinary_lexical_signl", 3)?;
    let baseline = store.knowledge_vector_cache_stats();
    assert_eq!(baseline.lexical_folders, 1);
    assert_eq!(baseline.semantic_folders, 0);
    assert!(baseline.approx_bytes > 0);

    // Probe the lexical-only folder with 200 distinct long model IDs:
    // empty semantic slabs must NOT accumulate entries or consume/evict cache budget.
    for i in 0..200usize {
        let model_id = format!("nonexistent-model-{i:04}-{}", "m".repeat(120));
        let res = store.query_knowledge_with_semantic_vector(
            Some(std::slice::from_ref(&lex_folder.id)),
            "ordinary_lexical_signl",
            3,
            Some((&model_id, &[1.0, 0.0, 0.0, 0.0])),
        )?;
        assert_eq!(res.retrieval_mode, KnowledgeRetrievalMode::LexicalHybrid);
    }

    let after_probes = store.knowledge_vector_cache_stats();
    assert_eq!(
        after_probes.semantic_folders, 0,
        "empty semantic probes must not retain resident entries"
    );
    assert_eq!(after_probes.semantic_chunks, 0);
    assert_eq!(
        after_probes.lexical_folders, 1,
        "empty semantic probes must not evict hot lexical slabs"
    );
    assert_eq!(after_probes.approx_bytes, baseline.approx_bytes);

    // Now verify key + entry overhead is included in byte accounting for non-empty
    // semantic slabs: 12 folders * 1 tiny 4-dim chunk (24 raw bytes each = 288 raw bytes),
    // queried with a 300-byte model ID under a 1,536-byte cap.
    store.clear_knowledge_vector_cache();
    let long_model_id = format!("long-semantic-model-{}", "k".repeat(280));
    let tiny_embedder = HighDimFolderEmbedder {
        model_id: long_model_id.clone(),
        dim: 4,
        needle_token: "tiny_target".to_owned(),
    };
    let mut sem_folder_ids = Vec::new();
    for i in 0..12usize {
        let root = dir.path().join(format!("tiny_sem_{i:02}"));
        fs::create_dir_all(&root)?;
        fs::write(
            root.join(format!("tiny_{i:02}.md")),
            format!("# Tiny {i}\ntiny_target payload {i}\n"),
        )?;
        let folder = store.add_knowledge_folder(&format!("TinySem{i:02}"), &root)?;
        store.index_knowledge_folder_with_embedder(&folder.id, Some(&tiny_embedder))?;
        sem_folder_ids.push(folder.id);
    }

    let tight_cap = 1_536usize;
    store
        .vector_cache()
        .set_limits_for_test(tight_cap, MAX_VECTOR_SCAN_CHUNKS);

    let res = store.query_knowledge_with_semantic_vector(
        Some(&sem_folder_ids),
        "unrelated query",
        5,
        Some((&long_model_id, &[0.0, 0.0, 0.0, 1.0])),
    )?;
    assert_eq!(
        res.retrieval_mode,
        KnowledgeRetrievalMode::SemanticHybrid {
            model_id: long_model_id,
        }
    );
    assert_eq!(res.scanned_chunks, 12);
    assert_eq!(res.eligible_chunks, 12);

    let bounded = store.knowledge_vector_cache_stats();
    let raw_payload_bytes = bounded.semantic_chunks * (4 * std::mem::size_of::<f32>() + 8);
    assert!(
        bounded.approx_bytes > raw_payload_bytes,
        "approx_bytes ({}) must include key and entry overhead above raw payload ({})",
        bounded.approx_bytes,
        raw_payload_bytes
    );
    assert!(
        bounded.approx_bytes <= tight_cap,
        "approx_bytes ({}) exceeded tight cap ({})",
        bounded.approx_bytes,
        tight_cap
    );
    assert!(
        bounded.peak_live_bytes <= tight_cap,
        "peak_live_bytes ({}) exceeded tight cap ({})",
        bounded.peak_live_bytes,
        tight_cap
    );
    assert!(
        bounded.semantic_folders > 0 && bounded.semantic_folders <= 4,
        "expected entry count bounded by key overhead under 1.5 KiB cap, got {}",
        bounded.semantic_folders
    );

    Ok(())
}

#[test]
fn vector_cache_paused_wal_reader_cannot_publish_stale_vectors_during_batched_reindex()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let db_path = dir.path().join("wal_paused_reader.db");
    let docs = dir.path().join("docs");
    fs::create_dir_all(&docs)?;

    // 40 files exceeds WRITE_BATCH_DOCS (32), forcing multi-batch reindexing.
    for i in 0..40usize {
        fs::write(
            docs.join(format!("doc_{i:02}.md")),
            format!("# Doc {i}\nalpha_v1_signal initial body {i}\n"),
        )?;
    }

    let store = Arc::new(Store::open(
        &db_path,
        Arc::new(crate::MemorySecretStore::new()),
    )?);
    assert!(
        store.read_pool_size() >= 2,
        "file-backed WAL store must have dedicated read-pool connections"
    );
    let folder = store.add_knowledge_folder("BatchDocs", &docs)?;
    let embedder = RevisionEmbedder;
    store.index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))?;

    // --- Round 1: Semantic paused WAL reader vs in-progress batched reindex ---
    store.clear_knowledge_vector_cache();
    for i in 0..40usize {
        fs::write(
            docs.join(format!("doc_{i:02}.md")),
            format!("# Doc {i}\nomega_v2_beacon updated semantic body {i}\n"),
        )?;
    }

    let (pinned_tx, pinned_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let (reader_done_tx, reader_done_rx) = mpsc::channel();

    let reader_store = Arc::clone(&store);
    let reader_handle = thread::spawn(move || {
        let mut hook = || {
            pinned_tx.send(()).expect("signal WAL snapshot pinned");
            resume_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("wait for batch 1 commit + invalidation");
        };
        let res = reader_store
            .query_knowledge_with_semantic_vector_hook(
                None,
                "completely unrelated query",
                5,
                Some(("unit-test-revision-4d", &[1.0, 0.0, 0.0, 0.0])),
                &mut hook,
            )
            .expect("paused semantic reader query succeeds on its WAL snapshot");
        reader_done_tx.send(res).expect("send paused reader result");
    });

    // Wait until the reader has established its pre-batch WAL snapshot at list_enabled_folders.
    pinned_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("reader pinned WAL snapshot S0");

    let mut verified_mid_reindex = false;
    let mid_reindex_store = Arc::clone(&store);
    let mut after_first_batch = || {
        // Batch 1 (32 docs) has committed with bumped chunk_revision and invalidated
        // the cache, while Batch 2 and finalization have NOT yet run.
        // Release the paused reader so it finishes loading pre-batch vectors from S0
        // and attempts to publish them to the cache.
        resume_tx.send(()).expect("release paused reader");
        let paused_res = reader_done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("paused reader completes");
        assert!(
            paused_res
                .passages
                .iter()
                .all(|p| p.excerpt.contains("alpha_v1_signal")),
            "paused reader should observe its own consistent S0 snapshot"
        );

        // Stale S0 slab must NOT have been published into the cache.
        let after_paused = mid_reindex_store.knowledge_vector_cache_stats();
        assert_eq!(
            after_paused.semantic_folders, 0,
            "paused WAL reader must not publish stale pre-batch semantic slab"
        );

        // Subsequent fresh query (STILL mid-reindex, BEFORE finalization!) must
        // observe the newly committed Batch 1 v2 semantic vectors, not stale v1.
        let fresh_v2 = mid_reindex_store
            .query_knowledge_with_semantic_vector(
                None,
                "completely unrelated query",
                5,
                Some(("unit-test-revision-4d", &[0.0, 0.0, 0.0, 1.0])),
            )
            .expect("fresh mid-reindex semantic query succeeds");
        assert!(
            !fresh_v2.passages.is_empty(),
            "fresh mid-reindex query must retrieve Batch 1 v2 semantic passages"
        );
        assert!(
            fresh_v2
                .passages
                .iter()
                .all(|p| p.excerpt.contains("omega_v2_beacon")),
            "fresh mid-reindex query must not return stale v1 passages: {:?}",
            fresh_v2.passages
        );
        verified_mid_reindex = true;
    };

    store.index_knowledge_folder_with_batch_hook(
        &folder.id,
        Some(&embedder),
        &mut after_first_batch,
    )?;
    reader_handle.join().expect("semantic reader thread joined");
    assert!(
        verified_mid_reindex,
        "batched reindex must have triggered after_first_write_batch hook"
    );

    // After full reindex completes, all 40 v2 docs are visible and stale v1 returns nothing.
    let final_v2 = store.query_knowledge_with_semantic_vector(
        None,
        "completely unrelated query",
        5,
        Some((embedder.model_id(), &[0.0, 0.0, 0.0, 1.0])),
    )?;
    assert_eq!(final_v2.scanned_chunks, 40);
    assert!(
        final_v2
            .passages
            .iter()
            .all(|p| p.excerpt.contains("omega_v2_beacon"))
    );

    // --- Round 2: Lexical paused WAL reader vs in-progress batched reindex ---
    store.clear_knowledge_vector_cache();
    for i in 0..40usize {
        fs::write(
            docs.join(format!("doc_{i:02}.md")),
            format!("# Doc {i}\ngamma_v3_beacon refreshed lexical token_{i:02}\n"),
        )?;
    }

    let (pinned_tx2, pinned_rx2) = mpsc::channel();
    let (resume_tx2, resume_rx2) = mpsc::channel();
    let (reader_done_tx2, reader_done_rx2) = mpsc::channel();

    let reader_store2 = Arc::clone(&store);
    let reader_handle2 = thread::spawn(move || {
        let mut hook = || {
            pinned_tx2
                .send(())
                .expect("signal lexical WAL snapshot pinned");
            resume_rx2
                .recv_timeout(Duration::from_secs(10))
                .expect("wait for lexical batch 1 commit");
        };
        let res = reader_store2
            .query_knowledge_with_semantic_vector_hook(None, "omegaa_v2_beacn", 5, None, &mut hook)
            .expect("paused lexical reader query succeeds");
        reader_done_tx2
            .send(res)
            .expect("send paused lexical reader result");
    });

    pinned_rx2
        .recv_timeout(Duration::from_secs(10))
        .expect("lexical reader pinned WAL snapshot");

    let mut verified_lex_mid_reindex = false;
    let mid_lex_store = Arc::clone(&store);
    let mut after_first_lex_batch = || {
        resume_tx2.send(()).expect("release paused lexical reader");
        let paused_res = reader_done_rx2
            .recv_timeout(Duration::from_secs(10))
            .expect("paused lexical reader completes");
        assert!(
            paused_res
                .passages
                .iter()
                .all(|p| p.excerpt.contains("omega_v2_beacon")),
            "paused lexical reader should observe its own pre-batch snapshot"
        );
        assert_eq!(
            mid_lex_store.knowledge_vector_cache_stats().lexical_folders,
            0,
            "paused WAL reader must not publish stale pre-batch lexical slab"
        );

        // Fresh pure-vector lexical query mid-reindex must see newly committed Batch 1 v3 chunks.
        let fresh_v3 = mid_lex_store
            .query_knowledge(None, "gammaa_v3_beacn", 5)
            .expect("fresh mid-reindex lexical query succeeds");
        assert!(
            !fresh_v3.passages.is_empty(),
            "fresh mid-reindex lexical query must retrieve Batch 1 v3 passages"
        );
        assert!(
            fresh_v3
                .passages
                .iter()
                .all(|p| p.excerpt.contains("gamma_v3_beacon")),
            "fresh mid-reindex lexical query must not return stale v2 passages: {:?}",
            fresh_v3.passages
        );
        verified_lex_mid_reindex = true;
    };

    store.index_knowledge_folder_with_batch_hook(
        &folder.id,
        Some(&embedder),
        &mut after_first_lex_batch,
    )?;
    reader_handle2.join().expect("lexical reader thread joined");
    assert!(verified_lex_mid_reindex);

    let final_v3 = store.query_knowledge(None, "gammaa_v3_beacn", 5)?;
    assert_eq!(final_v3.scanned_chunks, 40);
    assert!(
        final_v3
            .passages
            .iter()
            .all(|p| p.excerpt.contains("gamma_v3_beacon"))
    );

    Ok(())
}

#[test]
fn vector_cache_concurrent_readers_and_batched_reindex_stay_consistent_and_bounded()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let db_path = dir.path().join("wal_concurrent.db");
    let store = Arc::new(Store::open(
        &db_path,
        Arc::new(crate::MemorySecretStore::new()),
    )?);
    assert!(store.read_pool_size() >= 2);

    let embedder = Arc::new(RevisionEmbedder);
    let mut folder_dirs = Vec::new();
    let mut folder_ids = Vec::new();
    for (idx, count) in [40usize, 16, 16].iter().enumerate() {
        let root = dir.path().join(format!("concurrent_f{idx}"));
        fs::create_dir_all(&root)?;
        for d in 0..*count {
            fs::write(
                root.join(format!("f{idx}_doc_{d:02}.md")),
                format!("# F{idx} Doc {d}\nalpha_v1_signal initial content {d}\n"),
            )?;
        }
        let folder = store.add_knowledge_folder(&format!("ConcF{idx}"), &root)?;
        store.index_knowledge_folder_with_embedder(&folder.id, Some(embedder.as_ref()))?;
        folder_dirs.push(root);
        folder_ids.push(folder.id);
    }

    // Tight cap forces ongoing LRU evictions across the 3 folders under concurrent load.
    let cache_cap = 16 * 1024;
    store
        .vector_cache()
        .set_limits_for_test(cache_cap, MAX_VECTOR_SCAN_CHUNKS);

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for tid in 0..4usize {
        let s = Arc::clone(&store);
        let stop_flag = Arc::clone(&stop);
        let model_id = embedder.model_id().to_owned();
        readers.push(thread::spawn(move || {
            let mut iters = 0usize;
            while !stop_flag.load(Ordering::Relaxed) || iters < 10 {
                let lex = s
                    .query_knowledge(None, "gammaa_v3_beacn omegaa_v2_beacn alphaa_v1_signl", 5)
                    .expect("concurrent lexical query must not fail");
                assert!(!lex.vector_scan_truncated);

                let sem_vec = if tid % 2 == 0 {
                    [0.0_f32, 0.0, 0.0, 1.0]
                } else {
                    [0.0_f32, 0.0, 1.0, 0.0]
                };
                let sem = s
                    .query_knowledge_with_semantic_vector(
                        None,
                        "unrelated concurrent prompt",
                        5,
                        Some((&model_id, &sem_vec)),
                    )
                    .expect("concurrent semantic query must not fail");
                assert!(!sem.vector_scan_truncated);

                let stats = s.knowledge_vector_cache_stats();
                assert!(
                    stats.approx_bytes <= cache_cap,
                    "concurrent cache resident bytes {} exceeded cap {}",
                    stats.approx_bytes,
                    cache_cap
                );
                iters += 1;
            }
        }));
    }

    // Perform two multi-batch reindex waves + folder toggle while 4 readers are querying.
    for (token, root) in [("omega_v2_beacon", &folder_dirs[0])] {
        for d in 0..40usize {
            fs::write(
                root.join(format!("f0_doc_{d:02}.md")),
                format!("# F0 Doc {d}\n{token} wave one body {d}\n"),
            )?;
        }
        store.index_knowledge_folder_with_embedder(&folder_ids[0], Some(embedder.as_ref()))?;
    }
    store.toggle_knowledge_folder(&folder_ids[1], false)?;
    store.toggle_knowledge_folder(&folder_ids[1], true)?;

    for d in 0..40usize {
        fs::write(
            folder_dirs[0].join(format!("f0_doc_{d:02}.md")),
            format!("# F0 Doc {d}\ngamma_v3_beacon final wave body {d}\n"),
        )?;
    }
    store.index_knowledge_folder_with_embedder(&folder_ids[0], Some(embedder.as_ref()))?;

    stop.store(true, Ordering::Relaxed);
    for handle in readers {
        handle.join().expect("reader thread panicked");
    }

    // After all concurrent activity finishes, fresh queries must see final v3 state cleanly.
    let final_sem = store.query_knowledge_with_semantic_vector(
        Some(&[folder_ids[0].clone()]),
        "completely unrelated query",
        5,
        Some((embedder.model_id(), &[0.0, 0.0, 1.0, 0.0])),
    )?;
    assert_eq!(final_sem.scanned_chunks, 40);
    assert!(
        final_sem
            .passages
            .iter()
            .all(|p| p.excerpt.contains("gamma_v3_beacon"))
    );
    let final_stats = store.knowledge_vector_cache_stats();
    assert!(final_stats.approx_bytes <= cache_cap);

    Ok(())
}
