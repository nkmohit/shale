use std::fs;
use std::sync::Mutex;
use std::time::Duration;

use tempfile::tempdir;

use super::embeddings::{EmbedRun, compute_semantic_chunk_blobs};
#[cfg(unix)]
use super::ingestion::read_file_safely_within_root;
use super::ingestion::walk_indexable_files_with_limits;
use super::{EmbedError, KnowledgeEmbedder, LineChunk, MAX_WALK_DEPTH};

#[test]
fn walk_enforces_file_count_and_depth_limits() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let root = fs::canonicalize(dir.path())?;

    for i in 0..25usize {
        fs::write(root.join(format!("file_{i:02}.txt")), "hello\n")?;
    }
    let capped = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 10, &|| false)?;
    assert_eq!(capped.len(), 10);
    // Deterministic ordering: first 10 sorted filenames.
    assert!(capped[0].path.ends_with("file_00.txt"));
    assert!(capped[9].path.ends_with("file_09.txt"));

    let deep = root.join("a/b/c/d");
    fs::create_dir_all(&deep)?;
    fs::write(root.join("a/b/ok.txt"), "depth 2\n")?;
    fs::write(deep.join("too_deep.txt"), "depth 4\n")?;

    let depth_capped = walk_indexable_files_with_limits(&root, 2, 100, &|| false)?;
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

fn timed_out() -> EmbedError {
    EmbedError::Unavailable("request timed out".into())
}

#[test]
fn slow_failures_trip_the_breaker_even_between_successes() {
    let request_timeout = Duration::from_secs(30);
    let mut run = EmbedRun::default();
    // One chunk that times out in its batch and again on its own.
    run.record_failure(&timed_out(), 32, request_timeout);
    run.record_failure(&timed_out(), 1, request_timeout);
    assert!(!run.endpoint_unavailable());
    // A refusal proves that the endpoint answers, but the lost time still counts.
    run.record_failure(
        &EmbedError::Rejected("HTTP 400".into()),
        1,
        Duration::from_millis(20),
    );
    assert!(!run.endpoint_unavailable());
    run.record_failure(&timed_out(), 1, request_timeout);
    assert!(run.endpoint_unavailable());
}

#[test]
fn quick_refusals_never_trip_the_breaker() {
    let mut run = EmbedRun::default();
    for _ in 0..10_000 {
        run.record_failure(
            &EmbedError::Rejected("HTTP 400".into()),
            1,
            Duration::from_millis(300),
        );
    }
    assert!(!run.endpoint_unavailable());
}

#[test]
fn full_batches_stop_after_one_of_them_timed_out() {
    #[derive(Default)]
    struct RecordingEmbedder(Mutex<Vec<usize>>);

    impl KnowledgeEmbedder for RecordingEmbedder {
        fn model_id(&self) -> &str {
            "recording"
        }

        fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
            self.0.lock().expect("requests").push(texts.len());
            Ok(vec![vec![1.0, 0.5]; texts.len()])
        }
    }

    let chunks: Vec<LineChunk> = (1..=3)
        .map(|line| LineChunk {
            start_line: line,
            end_line: line,
            content: format!("Line {line}"),
        })
        .collect();
    let embedder = RecordingEmbedder::default();
    let mut run = EmbedRun::default();
    let embedded = |run: &mut EmbedRun| {
        compute_semantic_chunk_blobs("a.md", &chunks, Some(&embedder), run, &|| false)
            .iter()
            .flatten()
            .count()
    };

    assert_eq!(embedded(&mut run), 3);
    run.record_failure(&timed_out(), 32, Duration::from_secs(30));
    assert_eq!(embedded(&mut run), 3);
    assert_eq!(*embedder.0.lock().expect("requests"), [3, 1, 1, 1]);
}
