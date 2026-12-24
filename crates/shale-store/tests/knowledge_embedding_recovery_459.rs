//! Regression tests for issue #459: one failing embedding request must not
//! disable semantic vectors for every file indexed after it.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_store::{EmbedError, IndexStats, KnowledgeEmbedder, MemorySecretStore, Store};
use tempfile::TempDir;

const MODEL: &str = "length-limited";
const MAX_INPUT_CHARS: usize = 6_000;

/// Rejects any request holding an input over [`MAX_INPUT_CHARS`], fails the
/// first `transient_failures` requests, and fails everything while `offline`, or
/// everything but short inputs such as the probe while `overloaded`.
#[derive(Default)]
struct LimitedEmbedder {
    offline: AtomicBool,
    overloaded: AtomicBool,
    transient_failures: Mutex<usize>,
    requests: Mutex<Vec<usize>>,
}

impl KnowledgeEmbedder for LimitedEmbedder {
    fn model_id(&self) -> &str {
        MODEL
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.requests.lock().expect("requests").push(texts.len());
        if self.offline.load(Ordering::SeqCst) {
            return Err(EmbedError::Unavailable("connection refused".into()));
        }
        if self.overloaded.load(Ordering::SeqCst) && texts.iter().any(|t| t.len() > 10) {
            return Err(EmbedError::Unavailable("request timed out".into()));
        }
        let mut remaining = self.transient_failures.lock().expect("failures");
        if *remaining > 0 {
            *remaining -= 1;
            return Err(EmbedError::Unavailable("request timed out".into()));
        }
        if texts.iter().any(|t| t.chars().count() > MAX_INPUT_CHARS) {
            return Err(EmbedError::Rejected(
                "HTTP 400: input exceeds the token limit".into(),
            ));
        }
        Ok(texts.iter().map(|_| vec![1.0, 0.5]).collect())
    }
}

struct Fixture {
    _dir: TempDir,
    store: Store,
    folder_id: String,
}

impl Fixture {
    fn new(write_files: impl FnOnce(&Path)) -> Self {
        let dir = TempDir::new().expect("tempdir");
        write_files(dir.path());
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store");
        let folder_id = store
            .add_knowledge_folder("Docs", dir.path())
            .expect("add folder")
            .id;
        Self {
            _dir: dir,
            store,
            folder_id,
        }
    }

    fn index(&self, embedder: &LimitedEmbedder) -> IndexStats {
        self.store
            .index_knowledge_folder_with_embedder(&self.folder_id, Some(embedder))
            .expect("indexing must succeed")
    }

    fn semantic_chunks(&self) -> u64 {
        self.store
            .semantic_chunk_counts(MODEL)
            .expect("counts")
            .get(&self.folder_id)
            .copied()
            .unwrap_or(0)
    }
}

fn write_short_long_short(root: &Path) {
    fs::write(root.join("a.md"), "# Alpha\nShort document.\n").expect("write");
    fs::write(root.join("b.json"), "x".repeat(7_000)).expect("write");
    fs::write(root.join("c.md"), "# Gamma\nShort document.\n").expect("write");
}

#[test]
fn rejected_chunk_does_not_disable_embeddings_for_later_files() {
    let fixture = Fixture::new(write_short_long_short);
    let embedder = LimitedEmbedder::default();

    let first = fixture.index(&embedder);
    assert_eq!(first.files_indexed, 3);
    assert_eq!(first.semantic_chunks_embedded, 2, "a.md and c.md");
    assert_eq!(first.semantic_chunks_failed, 1, "b.json");
    assert_eq!(fixture.semantic_chunks(), 2);

    // The second run only retries b.json and still reports it.
    let second = fixture.index(&embedder);
    assert_eq!(second.files_indexed, 0);
    assert_eq!(second.semantic_chunks_embedded, 0);
    assert_eq!(second.semantic_chunks_failed, 1);
    assert_eq!(fixture.semantic_chunks(), 2);
}

#[test]
fn rejected_chunk_only_loses_its_own_vector_within_a_batch() {
    let fixture = Fixture::new(|root| {
        // The long line becomes a chunk of its own between ordinary chunks.
        let short = "ordinary line of text\n".repeat(60);
        let body = format!("{short}{}\n{short}", "x".repeat(7_900));
        fs::write(root.join("mixed.md"), body).expect("write");
    });
    let stats = fixture.index(&LimitedEmbedder::default());
    assert!(stats.chunks_written >= 3, "{stats:?}");
    assert!(stats.semantic_chunks_failed >= 1, "{stats:?}");
    assert!(stats.semantic_chunks_embedded >= 2, "{stats:?}");
    assert_eq!(
        stats.semantic_chunks_embedded + stats.semantic_chunks_failed,
        stats.chunks_written
    );
}

#[test]
fn single_transient_failure_loses_no_vectors() {
    let fixture = Fixture::new(write_short_long_short);
    let embedder = LimitedEmbedder {
        transient_failures: Mutex::new(1),
        ..LimitedEmbedder::default()
    };
    let stats = fixture.index(&embedder);
    assert_eq!(stats.semantic_chunks_embedded, 2);
    assert_eq!(stats.semantic_chunks_failed, 1);
}

#[test]
fn many_rejected_chunks_in_one_file_do_not_trip_the_breaker() {
    let fixture = Fixture::new(|root| {
        fs::write(root.join("a.json"), "x".repeat(7_900 * 10)).expect("write");
        fs::write(root.join("b.md"), "# Beta\nShort document.\n").expect("write");
    });
    let stats = fixture.index(&LimitedEmbedder::default());
    assert!(stats.semantic_chunks_failed > 4, "{stats:?}");
    assert!(stats.semantic_chunks_embedded >= 1, "{stats:?}");
    assert!(fixture.semantic_chunks() >= 1);
}

#[test]
fn outage_trips_breaker_keeps_stored_vectors_and_recovers() {
    let fixture = Fixture::new(|root| {
        let short = "ordinary line of text\n".repeat(60);
        let body = format!("{short}{}\n{short}", "x".repeat(7_900));
        fs::write(root.join("a.md"), body).expect("write");
        fs::write(root.join("b.json"), "y".repeat(7_000)).expect("write");
    });
    let embedder = LimitedEmbedder::default();
    let online = fixture.index(&embedder);
    let stored = fixture.semantic_chunks();
    assert!(stored >= 2);

    embedder.offline.store(true, Ordering::SeqCst);
    embedder.requests.lock().expect("requests").clear();
    let offline = fixture.index(&embedder);
    assert_eq!(
        embedder.requests.lock().expect("requests").len(),
        2,
        "one batch and one probe, then the endpoint is left alone"
    );
    assert_eq!(fixture.semantic_chunks(), stored, "vectors must survive");
    assert_eq!(offline.semantic_chunks_embedded, 0);
    assert_eq!(
        offline.semantic_chunks_failed, online.semantic_chunks_failed,
        "files skipped by the breaker still count as lacking vectors"
    );

    embedder.offline.store(false, Ordering::SeqCst);
    fs::write(fixture._dir.path().join("c.md"), "# New\nShort document.\n").expect("write");
    let recovered = fixture.index(&embedder);
    assert_eq!(recovered.files_indexed, 1);
    assert_eq!(fixture.semantic_chunks(), stored + 1);
}

#[test]
fn real_chunks_that_keep_timing_out_trip_the_breaker_although_probes_succeed() {
    let fixture = Fixture::new(|root| {
        for i in 0..100 {
            fs::write(
                root.join(format!("doc_{i:03}.md")),
                format!("Document {i}.\n"),
            )
            .expect("write");
        }
    });
    let embedder = LimitedEmbedder::default();
    embedder.overloaded.store(true, Ordering::SeqCst);

    let stats = fixture.index(&embedder);
    assert_eq!(stats.files_indexed, 100, "all files stay searchable");
    assert_eq!(stats.semantic_chunks_failed, 100);
    assert_eq!(
        embedder.requests.lock().expect("requests").len(),
        6,
        "two files with a batch, a probe and a retry each, then no more requests"
    );

    embedder.overloaded.store(false, Ordering::SeqCst);
    let recovered = fixture.index(&embedder);
    assert_eq!(recovered.semantic_chunks_embedded, 100);
}
