use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Mutex;
use std::time::Duration;

use tempfile::tempdir;

use super::embeddings::{EmbedRun, compute_semantic_chunk_blobs};
#[cfg(unix)]
use super::ingestion::read_file_safely_within_root;
use super::ingestion::{
    macos_flags_are_online_only, walk_indexable_files_with_limits,
    windows_attributes_are_online_only,
};
use super::query::fuse_candidates;
use super::retrieval::CandidateChunk;
use super::{EmbedError, IndexControl, KnowledgeEmbedder, LineChunk, MAX_WALK_DEPTH};
use crate::{MemorySecretStore, Store};
use shale_core::{KnowledgeIndexState, KnowledgeSkipReason, KnowledgeSkippedFile};
use std::path::Path;
use std::sync::Arc;

fn candidate(
    path: &str,
    fts_rank: Option<usize>,
    cosine_sim: f32,
    is_semantic: bool,
) -> CandidateChunk {
    CandidateChunk {
        folder_id: "folder".into(),
        relative_path: path.into(),
        start_line: 1,
        end_line: 1,
        content: String::new(),
        fts_rank,
        cosine_sim,
        is_semantic,
    }
}

/// Fuses `chunks` in semantic mode and returns `(path, score)`, best first.
/// Every BM25 hit counts as a distinctive match.
fn fuse_semantic(chunks: Vec<CandidateChunk>) -> Vec<(String, f32)> {
    let candidates: HashMap<i64, CandidateChunk> = (1_i64..).zip(chunks).collect();
    let distinctive_rowids: HashSet<i64> = candidates
        .iter()
        .filter(|(_, chunk)| chunk.fts_rank.is_some())
        .map(|(&rowid, _)| rowid)
        .collect();
    fuse_candidates(candidates, true, &distinctive_rowids)
        .into_iter()
        .map(|(score, chunk)| (chunk.relative_path, score))
        .collect()
}

/// The worked example from #458: BM25 rank 1 with semantic rank 3 must beat
/// semantic rank 1 with no BM25 match, however large the cosine gap.
#[test]
fn exact_bm25_hit_outranks_closer_semantic_chunk_without_lexical_match() {
    let fused = fuse_semantic(vec![
        candidate("exact.rs", Some(1), 0.55, true),
        candidate("paraphrase.md", None, 0.70, true),
        candidate("other.md", None, 0.60, true),
    ]);
    let order: Vec<&str> = fused.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(order, ["exact.rs", "paraphrase.md", "other.md"]);
}

/// A chunk without a neural vector is scored by its feature-hashed cosine. A
/// high value there must not push neural hits down the semantic list.
#[test]
fn feature_hashed_similarity_does_not_displace_semantic_ranks() {
    let semantic = || {
        vec![
            candidate("first.md", None, 0.50, true),
            candidate("second.md", None, 0.40, true),
        ]
    };
    let without_hashed = fuse_semantic(semantic());

    let mut mixed = semantic();
    mixed.push(candidate("not_embedded.md", Some(9), 0.95, false));
    let mut with_hashed = fuse_semantic(mixed);
    with_hashed.retain(|(path, _)| path != "not_embedded.md");

    assert_eq!(with_hashed, without_hashed);
}

#[test]
fn walk_enforces_file_count_and_depth_limits() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let root = fs::canonicalize(dir.path())?;

    for i in 0..25usize {
        fs::write(root.join(format!("file_{i:02}.txt")), "hello\n")?;
    }
    let capped = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 10, &|| false)?;
    assert_eq!(capped.files.len(), 10);
    // Deterministic ordering: first 10 sorted filenames.
    assert!(capped.files[0].path.ends_with("file_00.txt"));
    assert!(capped.files[9].path.ends_with("file_09.txt"));
    assert!(capped.truncated);
    assert!(capped.is_below_unlisted_dir("file_10.txt"));

    let deep = root.join("a/b/c/d");
    fs::create_dir_all(&deep)?;
    fs::write(root.join("a/b/ok.txt"), "depth 2\n")?;
    fs::write(deep.join("too_deep.txt"), "depth 4\n")?;

    let depth_capped = walk_indexable_files_with_limits(&root, 2, 100, &|| false)?;
    assert!(
        depth_capped
            .files
            .iter()
            .any(|f| f.path.ends_with("ok.txt"))
    );
    assert!(
        !depth_capped
            .files
            .iter()
            .any(|f| f.path.ends_with("too_deep.txt"))
    );
    assert_eq!(
        skipped(&depth_capped.skipped),
        [("a/b/c/", KnowledgeSkipReason::TooDeep, false)]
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

    let read_ok = read_file_safely_within_root(&root, &ok_file, 32).ok();
    assert!(read_ok.is_some());
    assert_eq!(
        read_ok.map(|(b, _)| b),
        Some(b"legitimate payload".to_vec())
    );

    assert!(read_file_safely_within_root(&root, &empty_file, 32).is_err());
    assert!(read_file_safely_within_root(&root, &big_file, 32).is_err());
    assert!(read_file_safely_within_root(&root, &ext_file, 32).is_err());
    assert!(read_file_safely_within_root(&root, &file_link, 32).is_err());
    assert!(read_file_safely_within_root(&root, &dir_link.join("secret.txt"), 32).is_err());
    Ok(())
}

fn skipped(files: &[KnowledgeSkippedFile]) -> Vec<(&str, KnowledgeSkipReason, bool)> {
    files
        .iter()
        .map(|f| (f.relative_path.as_str(), f.reason, f.earlier_passages_kept))
        .collect()
}

fn indexed_paths(store: &Store) -> Vec<String> {
    store
        .list_indexed_files("", 200)
        .expect("list indexed files")
        .into_iter()
        .map(|f| f.relative_path)
        .collect()
}

#[test]
fn walk_past_its_limit_marks_only_unvisited_directories() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    let root = fs::canonicalize(dir.path())?;
    for sub in ["a", "m", "z/deep"] {
        fs::create_dir_all(root.join(sub))?;
        fs::write(root.join(sub).join("1.md"), "one\n")?;
        fs::write(root.join(sub).join("2.md"), "two\n")?;
    }

    let walk = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 3, &|| false)?;
    assert_eq!(walk.files.len(), 3);
    assert!(walk.truncated);
    assert!(!walk.is_below_unlisted_dir("a/gone.md"));
    assert!(walk.is_below_unlisted_dir("m/2.md"));
    assert!(walk.is_below_unlisted_dir("z/deep/1.md"));

    let complete = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 6, &|| false)?;
    assert_eq!(complete.files.len(), 6);
    assert!(!complete.truncated);
    assert!(!complete.is_below_unlisted_dir("z/deep/1.md"));
    Ok(())
}

#[test]
fn document_limit_is_reported_and_never_evicts_indexed_files()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    fs::create_dir_all(docs.join("a"))?;
    fs::create_dir_all(docs.join("z"))?;
    for name in ["a/2.md", "a/3.md", "z/1.md"] {
        fs::write(docs.join(name), format!("content of {name}\n"))?;
    }
    // Sorts first, but must not use up one of the three slots.
    fs::write(docs.join("a/0.txt"), b"bin\0ary")?;
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))?;
    let folder = store.add_knowledge_folder("docs", &docs)?;

    let first = store.index_knowledge_folder_with_max_documents(
        &folder.id,
        None,
        &IndexControl::default(),
        3,
    )?;
    assert_eq!(first.files_indexed, 3);
    assert!(!first.truncated);
    assert_eq!(first.eligible_files, 3);

    fs::write(docs.join("a/1.md"), "an early newcomer\n")?;
    let second = store.index_knowledge_folder_with_max_documents(
        &folder.id,
        None,
        &IndexControl::default(),
        3,
    )?;
    assert_eq!(second.files_removed, 0);
    assert_eq!(second.files_indexed, 0);
    assert!(second.truncated);
    assert!(!second.scan_incomplete);
    // Files over the limit are not read, so the binary one counts as eligible.
    assert_eq!(second.eligible_files, 5);
    assert_eq!(indexed_paths(&store), ["a/2.md", "a/3.md", "z/1.md"]);
    let report = store
        .get_knowledge_folder(&folder.id)?
        .index_report
        .expect("report is stored");
    assert!(report.truncated);
    assert_eq!(report.eligible_files, 5);

    // A deleted file frees its slot for the newcomer.
    fs::remove_file(docs.join("z/1.md"))?;
    let third = store.index_knowledge_folder_with_max_documents(
        &folder.id,
        None,
        &IndexControl::default(),
        3,
    )?;
    assert_eq!((third.files_removed, third.files_indexed), (1, 1));
    assert!(!third.truncated);
    assert_eq!(indexed_paths(&store), ["a/1.md", "a/2.md", "a/3.md"]);
    Ok(())
}

#[test]
fn online_only_predicates_match_cloud_placeholders_only() {
    // FILE_ATTRIBUTE_OFFLINE, _RECALL_ON_OPEN and _RECALL_ON_DATA_ACCESS, alone
    // and with the ARCHIVE, SPARSE_FILE and REPARSE_POINT bits OneDrive sets.
    for attributes in [0x1000, 0x4_0000, 0x40_0000, 0x40_0620] {
        assert!(windows_attributes_are_online_only(attributes));
    }
    // NORMAL, READONLY | ARCHIVE, a downloaded OneDrive file (REPARSE_POINT),
    // and PINNED ("Always keep on this device").
    for attributes in [0, 0x80, 0x21, 0x420, 0x8_0020] {
        assert!(!windows_attributes_are_online_only(attributes));
    }

    assert!(macos_flags_are_online_only(0x4000_0000));
    assert!(macos_flags_are_online_only(0x4000_0020));
    // UF_HIDDEN and SF_RESTRICTED.
    assert!(!macos_flags_are_online_only(0x8000));
    assert!(!macos_flags_are_online_only(0x8_0000));
}

/// `attrib +O` sets the same attribute that cloud placeholders carry, so this
/// covers the path from the file system to the report without a OneDrive account.
#[cfg(windows)]
#[test]
fn offline_attribute_skips_the_file_and_keeps_its_index() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    fs::create_dir_all(&docs)?;
    fs::write(docs.join("known.md"), "first version\n")?;
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))?;
    let folder = store.add_knowledge_folder("docs", &docs)?;
    assert_eq!(store.index_knowledge_folder(&folder.id)?.files_indexed, 1);

    fs::write(docs.join("known.md"), "second, longer version\n")?;
    fs::write(docs.join("new.md"), "never indexed\n")?;
    // Its rule is unknown while the file is online-only, so nothing here is indexed.
    fs::create_dir(docs.join("sub"))?;
    fs::write(docs.join("sub/.shaleignore"), "private.md\n")?;
    fs::write(docs.join("sub/private.md"), "excluded by the user\n")?;
    for name in ["known.md", "new.md", "sub/.shaleignore"] {
        let status = std::process::Command::new("attrib")
            .arg("+O")
            .arg(docs.join(name))
            .status()?;
        assert!(status.success());
    }

    let stats = store.index_knowledge_folder(&folder.id)?;
    assert_eq!((stats.files_indexed, stats.files_removed), (0, 0));
    assert_eq!(
        skipped(&stats.skipped_files),
        [
            (
                "sub/.shaleignore",
                KnowledgeSkipReason::IgnoreFileUnavailable,
                false
            ),
            ("known.md", KnowledgeSkipReason::OnlineOnly, true),
            ("new.md", KnowledgeSkipReason::OnlineOnly, false),
        ]
    );
    assert_eq!(indexed_paths(&store), ["known.md"]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreadable_files_and_directories_are_reported_and_keep_their_index()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    fs::create_dir_all(docs.join("private"))?;
    fs::write(docs.join("locked.md"), "first version\n")?;
    fs::write(docs.join("private/inner.md"), "inner\n")?;
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))?;
    let folder = store.add_knowledge_folder("docs", &docs)?;
    assert_eq!(store.index_knowledge_folder(&folder.id)?.files_indexed, 2);

    let set_mode = |path: &str, mode: u32| {
        fs::set_permissions(docs.join(path), fs::Permissions::from_mode(mode))
    };
    fs::write(docs.join("locked.md"), "second, longer version\n")?;
    set_mode("locked.md", 0o000)?;
    set_mode("private", 0o000)?;
    // Root ignores permission bits, so there is nothing to test in that case.
    let permissions_apply = fs::read(docs.join("locked.md")).is_err();
    let result = store.index_knowledge_folder(&folder.id);
    set_mode("private", 0o755)?;
    if !permissions_apply {
        return Ok(());
    }

    let stats = result?;
    assert_eq!(stats.files_removed, 0);
    assert_eq!(
        skipped(&stats.skipped_files),
        [
            ("locked.md", KnowledgeSkipReason::Unreadable, true),
            ("private/", KnowledgeSkipReason::Unreadable, true),
        ]
    );
    assert_eq!(indexed_paths(&store), ["locked.md", "private/inner.md"]);

    // Once the directory can be listed again, a deletion inside it counts.
    fs::remove_file(docs.join("private/inner.md"))?;
    assert_eq!(store.index_knowledge_folder(&folder.id)?.files_removed, 1);

    set_mode("", 0o000)?;
    let unreadable_root = store.index_knowledge_folder(&folder.id);
    set_mode("", 0o755)?;
    assert!(unreadable_root.is_err());
    assert_eq!(indexed_paths(&store), ["locked.md"]);
    Ok(())
}

/// Runs `disconnect` when the first passage is embedded, which is after the walk
/// and while files are still being read.
struct DisconnectingEmbedder<F: Fn() + Send + Sync> {
    disconnect: F,
    done: std::sync::Once,
}

impl<F: Fn() + Send + Sync> KnowledgeEmbedder for DisconnectingEmbedder<F> {
    fn model_id(&self) -> &str {
        "test-model"
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.done.call_once(|| (self.disconnect)());
        Ok(vec![vec![1.0, 0.0]; texts.len()])
    }
}

fn reindex_while(
    store: &Store,
    folder_id: &str,
    disconnect: impl Fn() + Send + Sync,
) -> crate::StoreResult<super::IndexStats> {
    let embedder = DisconnectingEmbedder {
        disconnect,
        done: std::sync::Once::new(),
    };
    let result = store.index_knowledge_folder_with_embedder(folder_id, Some(&embedder));
    assert!(
        embedder.done.is_completed(),
        "the folder must vanish midway"
    );
    result
}

fn store_with_indexed_folder(docs: &Path) -> Result<(Store, String), Box<dyn std::error::Error>> {
    fs::create_dir_all(docs.join("share"))?;
    for name in ["a.md", "b.md", "share/1.md", "share/2.md"] {
        fs::write(docs.join(name), format!("content of {name}\n"))?;
    }
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))?;
    let folder = store.add_knowledge_folder("docs", docs)?;
    assert_eq!(store.index_knowledge_folder(&folder.id)?.files_indexed, 4);
    Ok((store, folder.id))
}

const ALL_INDEXED: [&str; 4] = ["a.md", "b.md", "share/1.md", "share/2.md"];

#[test]
fn folder_that_vanishes_during_the_run_keeps_its_index() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let (docs, away) = (dir.path().join("docs"), dir.path().join("away"));
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    let before = store.get_knowledge_folder(&folder_id)?;

    let result = reindex_while(&store, &folder_id, || fs::rename(&docs, &away).unwrap());
    let message = result.expect_err("a lost folder is an error").to_string();
    assert!(message.contains("became unavailable"), "{message}");
    assert_eq!(indexed_paths(&store), ALL_INDEXED);
    assert_eq!(store.get_knowledge_folder(&folder_id)?, before);
    fs::rename(&away, &docs)?;

    // An unmounted drive leaves its empty mount point behind.
    #[cfg(unix)]
    {
        let result = reindex_while(&store, &folder_id, || {
            fs::rename(&docs, &away).unwrap();
            fs::create_dir(&docs).unwrap();
        });
        assert!(result.is_err());
        assert_eq!(indexed_paths(&store), ALL_INDEXED);
        fs::remove_dir(&docs)?;
        fs::rename(&away, &docs)?;
    }

    // Once it is back, a run works again, and real deletions count.
    fs::remove_file(docs.join("b.md"))?;
    assert_eq!(store.index_knowledge_folder(&folder_id)?.files_removed, 1);
    Ok(())
}

#[test]
fn subfolder_that_vanishes_during_the_run_is_kept_and_reported()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    let (share, away) = (docs.join("share"), dir.path().join("away"));
    let (store, folder_id) = store_with_indexed_folder(&docs)?;

    // `b.md` is deleted at the same time, in a folder that can still be read.
    let stats = reindex_while(&store, &folder_id, || {
        fs::rename(&share, &away).unwrap();
        fs::remove_file(docs.join("b.md")).unwrap();
    })?;
    assert_eq!(stats.files_removed, 1);
    assert_eq!(
        skipped(&stats.skipped_files),
        [
            ("share/1.md", KnowledgeSkipReason::Unreadable, true),
            ("share/2.md", KnowledgeSkipReason::Unreadable, true),
        ]
    );
    assert_eq!(indexed_paths(&store), ["a.md", "share/1.md", "share/2.md"]);

    // Still gone when the next run starts: now it counts as deleted.
    let stats = store.index_knowledge_folder(&folder_id)?;
    assert_eq!(stats.files_removed, 2);
    assert!(stats.skipped_files.is_empty());
    Ok(())
}

/// Before macOS 14, iCloud Drive replaces an evicted `name` with `.name.icloud`.
#[test]
fn evicted_icloud_files_are_reported_and_their_ignore_rules_are_not_guessed()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    let (store, folder_id) = store_with_indexed_folder(&docs)?;

    fs::rename(docs.join("a.md"), docs.join(".a.md.icloud"))?;
    fs::write(docs.join("share/..shaleignore.icloud"), "placeholder")?;
    fs::write(docs.join("share/private.md"), "excluded by the user\n")?;
    let stats = store.index_knowledge_folder(&folder_id)?;
    assert_eq!((stats.files_indexed, stats.files_removed), (0, 0));
    assert_eq!(
        skipped(&stats.skipped_files),
        [
            (
                "share/.shaleignore",
                KnowledgeSkipReason::IgnoreFileUnavailable,
                true
            ),
            ("a.md", KnowledgeSkipReason::OnlineOnly, true),
        ]
    );
    assert_eq!(indexed_paths(&store), ALL_INDEXED);
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreadable_ignore_file_stops_the_scan_of_its_folder() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    let ignore_file = docs.join("share/.gitignore");
    fs::write(&ignore_file, "private.md\n")?;
    fs::write(docs.join("share/private.md"), "excluded by the user\n")?;
    fs::set_permissions(&ignore_file, fs::Permissions::from_mode(0o000))?;
    // Root ignores permission bits, so there is nothing to test in that case.
    if fs::read(&ignore_file).is_ok() {
        return Ok(());
    }

    let stats = store.index_knowledge_folder(&folder_id)?;
    assert_eq!(
        skipped(&stats.skipped_files),
        [(
            "share/.gitignore",
            KnowledgeSkipReason::IgnoreFileUnavailable,
            true
        )]
    );
    assert_eq!(indexed_paths(&store), ALL_INDEXED);
    Ok(())
}

/// Only Linux file systems accept names that are not valid UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn names_that_are_not_unicode_are_reported() -> Result<(), Box<dyn std::error::Error>> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempdir()?;
    let root = fs::canonicalize(dir.path())?;
    fs::write(root.join(OsStr::from_bytes(b"caf\xe9.md")), "text\n")?;
    fs::write(
        root.join(OsStr::from_bytes(b"caf\xe9.png")),
        "not a document\n",
    )?;
    fs::create_dir(root.join(OsStr::from_bytes(b"dir\xe9")))?;

    let walk = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 10, &|| false)?;
    assert!(walk.files.is_empty());
    let mut reported = skipped(&walk.skipped);
    reported.sort_by_key(|(path, ..)| *path);
    assert_eq!(
        reported,
        [
            (
                "caf\u{fffd}.md",
                KnowledgeSkipReason::UnsupportedName,
                false
            ),
            ("dir\u{fffd}/", KnowledgeSkipReason::UnsupportedName, false),
        ]
    );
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

#[test]
fn ignore_file_with_other_capitals_does_not_stop_the_scan() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    fs::write(docs.join("share/.GitIgnore"), "1.md\n")?;
    fs::write(docs.join("share/3.md"), "new\n")?;
    let file_system_ignores_case = docs.join("share/.gitignore").exists();

    let stats = store.index_knowledge_folder(&folder_id)?;
    assert!(stats.skipped_files.is_empty(), "{:?}", stats.skipped_files);
    assert_eq!(stats.files_indexed, 1);
    // Like Git, the rules apply where the name opens the file.
    let expected: &[&str] = if file_system_ignores_case {
        &["a.md", "b.md", "share/2.md", "share/3.md"]
    } else {
        &["a.md", "b.md", "share/1.md", "share/2.md", "share/3.md"]
    };
    assert_eq!(indexed_paths(&store), expected);
    Ok(())
}

#[test]
fn folder_that_was_gone_before_the_run_keeps_its_index() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let (docs, away) = (dir.path().join("docs"), dir.path().join("away"));
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    let before = store.get_knowledge_folder(&folder_id)?;
    fs::rename(&docs, &away)?;

    let assert_kept = || -> Result<(), Box<dyn std::error::Error>> {
        let message = store
            .index_knowledge_folder(&folder_id)
            .expect_err("nothing to index")
            .to_string();
        assert!(message.contains("not reachable"), "{message}");
        assert_eq!(indexed_paths(&store), ALL_INDEXED);
        let folder = store.get_knowledge_folder(&folder_id)?;
        assert_eq!(folder.index_state(), KnowledgeIndexState::Unreachable);
        assert_eq!(folder.doc_count, 4);
        assert_eq!(folder.last_indexed_at, before.last_indexed_at);
        Ok(())
    };
    assert_kept()?;
    // An unmounted drive can leave its empty mount point behind.
    fs::create_dir(&docs)?;
    assert_kept()?;

    // Another volume at the same path, recognized by its id and by the missing files.
    let set_volume = |volume_id: u64| -> crate::StoreResult<()> {
        let mut report = store
            .get_knowledge_folder(&folder_id)?
            .index_report
            .unwrap_or_default();
        report.volume_id = Some(volume_id);
        report.folder_created = Some(1);
        let json = serde_json::to_string(&report)?;
        store.with_conn(|conn| {
            conn.execute(
                "UPDATE knowledge_folders SET index_report_json = ?1",
                [json],
            )?;
            Ok(())
        })
    };
    fs::write(docs.join("other.md"), "from another drive\n")?;
    set_volume(u64::MAX)?;
    assert_kept()?;

    // Volume ids can change at a restart, so the files decide once they are back.
    fs::remove_dir_all(&docs)?;
    fs::rename(&away, &docs)?;
    set_volume(u64::MAX)?;
    assert_eq!(store.index_knowledge_folder(&folder_id)?.files_unchanged, 4);
    let folder = store.get_knowledge_folder(&folder_id)?;
    assert_eq!(folder.index_state(), KnowledgeIndexState::Ready);

    // The user can always remove a folder that does not come back.
    fs::remove_dir_all(&docs)?;
    assert!(store.index_knowledge_folder(&folder_id).is_err());
    assert!(store.remove_knowledge_folder(&folder_id)?);
    assert!(indexed_paths(&store).is_empty());
    Ok(())
}

/// A volume id can change at a restart. If all files were renamed as well, only the
/// creation time shows that it is still the same folder.
#[test]
fn renamed_files_on_a_volume_with_a_new_id_are_indexed() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    fs::remove_dir_all(docs.join("share"))?;
    fs::remove_file(docs.join("b.md"))?;
    fs::rename(docs.join("a.md"), docs.join("renamed.md"))?;
    let mut created = None;
    store.update_index_report(&folder_id, |_, report| {
        report.volume_id = Some(u64::MAX);
        created = report.folder_created;
    })?;
    if created.is_none() {
        return Ok(()); // This file system does not record creation times.
    }
    let stats = store.index_knowledge_folder(&folder_id)?;
    assert_eq!((stats.files_indexed, stats.files_removed), (1, 4));
    assert_eq!(indexed_paths(&store), ["renamed.md"]);
    Ok(())
}

#[test]
fn emptied_folder_loses_its_index_only_after_the_user_confirms()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    fs::remove_dir_all(docs.join("share"))?;
    fs::remove_file(docs.join("a.md"))?;
    fs::remove_file(docs.join("b.md"))?;
    let state =
        || -> crate::StoreResult<_> { Ok(store.get_knowledge_folder(&folder_id)?.index_state()) };

    assert!(store.index_knowledge_folder(&folder_id).is_err());
    assert_eq!(indexed_paths(&store), ALL_INDEXED);
    assert_eq!(state()?, KnowledgeIndexState::Unreachable);

    let confirmed = IndexControl {
        accept_missing_files: true,
        ..Default::default()
    };
    let stats = store.index_knowledge_folder_with_control(&folder_id, None, &confirmed)?;
    assert_eq!(stats.files_removed, 4);
    assert!(indexed_paths(&store).is_empty());
    assert_eq!(state()?, KnowledgeIndexState::Ready);

    // Confirming does not help if there is no folder at all.
    fs::write(docs.join("a.md"), "back\n")?;
    store.index_knowledge_folder(&folder_id)?;
    fs::remove_dir_all(&docs)?;
    let missing = store.index_knowledge_folder_with_control(&folder_id, None, &confirmed);
    assert!(missing.is_err());
    assert_eq!(indexed_paths(&store), ["a.md"]);
    Ok(())
}

/// The first `is_cancelled` call comes right after the check for an empty folder.
#[test]
fn drive_that_goes_away_right_after_the_check_keeps_the_index()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let (docs, away) = (dir.path().join("docs"), dir.path().join("away"));
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    let unmounted = std::cell::Cell::new(false);
    let unmount = || {
        if !unmounted.replace(true) {
            fs::rename(&docs, &away).unwrap();
            fs::create_dir(&docs).unwrap();
        }
        false
    };
    let control = IndexControl {
        is_cancelled: &unmount,
        ..Default::default()
    };
    let result = store.index_knowledge_folder_with_control(&folder_id, None, &control);
    assert!(unmounted.get());
    assert!(result.is_err());
    assert_eq!(indexed_paths(&store), ALL_INDEXED);
    Ok(())
}

#[test]
fn stopped_run_removes_nothing_and_keeps_the_counts_right() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    fs::remove_file(docs.join("a.md"))?;
    for i in 0..100 {
        fs::write(docs.join(format!("new{i:03}.md")), format!("text {i}\n"))?;
    }
    let calls = std::cell::Cell::new(0_usize);
    let run_until = |stop_after: usize| {
        calls.set(0);
        let is_cancelled = || calls.replace(calls.get() + 1) >= stop_after;
        let control = IndexControl {
            is_cancelled: &is_cancelled,
            ..Default::default()
        };
        store.index_knowledge_folder_with_control(&folder_id, None, &control)
    };
    // At the start and during the scan.
    for stop_after in [0, 1, 2] {
        assert!(run_until(stop_after)?.cancelled, "{stop_after}");
        assert_eq!(indexed_paths(&store), ALL_INDEXED);
    }
    assert!(!run_until(usize::MAX)?.cancelled);
    assert_eq!(store.get_knowledge_folder(&folder_id)?.doc_count, 103);
    Ok(())
}

#[test]
fn first_index_that_was_cut_off_again_counts_as_stopped() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    fs::write(dir.path().join("a.md"), "text\n")?;
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))?;
    let id = store.add_knowledge_folder("docs", dir.path())?.id;
    let state = || -> crate::StoreResult<_> { Ok(store.get_knowledge_folder(&id)?.index_state()) };

    store.set_first_index_resume_tried(&id, true)?;
    assert_eq!(state()?, KnowledgeIndexState::Stopped);
    store.set_first_index_resume_tried(&id, false)?;
    assert_eq!(state()?, KnowledgeIndexState::Never);
    store.set_first_index_resume_tried(&id, true)?;
    store.index_knowledge_folder(&id)?;
    assert_eq!(state()?, KnowledgeIndexState::Ready);
    // Only the first index can be interrupted in this sense.
    store.set_first_index_resume_tried(&id, true)?;
    assert_eq!(state()?, KnowledgeIndexState::Ready);
    // A folder that was removed in the meantime is not an error.
    store.remove_knowledge_folder(&id)?;
    store.set_first_index_resume_tried(&id, true)?;
    Ok(())
}

#[test]
fn folder_reports_its_index_state_and_size() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    fs::write(dir.path().join("a.md"), "some text\n".repeat(500))?;
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))?;
    // Registered, but the app stopped before the first index was complete.
    let folder = store.add_knowledge_folder("docs", dir.path())?;
    assert_eq!(folder.index_state(), KnowledgeIndexState::Never);
    assert_eq!(
        store.list_knowledge_folders()?[0].index_state(),
        KnowledgeIndexState::Never
    );

    let stats = store.index_knowledge_folder(&folder.id)?;
    assert_eq!(stats.total_documents, 1);
    assert_eq!(stats.total_chunks, stats.chunks_written as u64);
    let folder = store.get_knowledge_folder(&folder.id)?;
    assert_eq!(folder.index_state(), KnowledgeIndexState::Ready);
    let size = folder.index_report.and_then(|r| r.storage_bytes);
    assert!(size.is_some_and(|bytes| bytes >= 5_000), "{size:?}");

    // A run without changes still knows the totals.
    let stats = store.index_knowledge_folder(&folder.id)?;
    assert_eq!((stats.files_indexed, stats.total_documents), (0, 1));
    Ok(())
}

/// Older versions stored `\\?\C:\...`. Such a row must be shown and found by its normal
/// path. The row is written by hand, so this runs on every platform.
#[test]
fn folders_stored_with_a_verbatim_path_are_shown_without_it()
-> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))?;
    store.with_conn(|conn| {
        conn.execute_batch(
            r"INSERT INTO knowledge_folders (id, name, root_path, enabled, doc_count, chunk_count)
              VALUES ('old', 'Notes', '\\?\C:\Notes', 1, 1, 0);
              INSERT INTO knowledge_documents
                  (id, folder_id, relative_path, content_hash, byte_size, modified_unix, line_count)
              VALUES ('doc', 'old', 'sub/a.md', 'h', 1, 1, 1);",
        )?;
        Ok(())
    })?;
    assert_eq!(store.get_knowledge_folder("old")?.root_path, r"C:\Notes");
    assert_eq!(store.list_knowledge_folders()?[0].root_path, r"C:\Notes");
    assert_eq!(
        store.list_indexed_files("", 10)?[0].absolute_path,
        r"C:\Notes\sub\a.md"
    );
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_folders_are_stored_without_the_verbatim_prefix() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    let (store, folder_id) = store_with_indexed_folder(&docs)?;
    let folder = store.get_knowledge_folder(&folder_id)?;
    assert!(
        !folder.root_path.starts_with(r"\\?\"),
        "{}",
        folder.root_path
    );

    // A row of an older version is found again, and its index still works.
    let verbatim = fs::canonicalize(&docs)?.to_string_lossy().into_owned();
    assert!(verbatim.starts_with(r"\\?\"));
    store.with_conn(|conn| {
        conn.execute("UPDATE knowledge_folders SET root_path = ?1", [verbatim])?;
        Ok(())
    })?;
    assert_eq!(store.add_knowledge_folder("docs", &docs)?.id, folder_id);
    assert_eq!(store.list_knowledge_folders()?.len(), 1);
    assert_eq!(store.index_knowledge_folder(&folder_id)?.files_unchanged, 4);
    for file in store.list_indexed_files("", 10)? {
        assert!(!file.absolute_path.starts_with(r"\\?\"));
        assert!(Path::new(&file.absolute_path).is_file());
    }
    Ok(())
}

/// A cancelled run must not take its own aborted requests for an endpoint failure, nor
/// send a probe or a retry afterwards (#461).
#[test]
fn cancelling_stops_embedding_requests_without_blaming_the_endpoint() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Fails every request, and is cancelled while serving number `cancel_at`.
    struct AbortedEmbedder {
        calls: AtomicUsize,
        cancel_at: usize,
    }
    impl AbortedEmbedder {
        fn is_cancelled(&self) -> bool {
            self.calls.load(Ordering::SeqCst) >= self.cancel_at
        }
    }
    impl KnowledgeEmbedder for AbortedEmbedder {
        fn model_id(&self) -> &str {
            "test-model"
        }
        fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.is_cancelled() && texts == ["ping"] {
                return Ok(vec![vec![1.0, 0.0]]);
            }
            Err(EmbedError::Unavailable("aborted".into()))
        }
    }

    let chunks: Vec<LineChunk> = (1..=8)
        .map(|line| LineChunk {
            start_line: line,
            end_line: line,
            content: format!("chunk {line}"),
        })
        .collect();
    // 1 is the batch, 2 the probe, 3 and later the chunk by chunk retry.
    for cancel_at in 1..=4 {
        let embedder = AbortedEmbedder {
            calls: AtomicUsize::new(0),
            cancel_at,
        };
        let mut run = EmbedRun::default();
        compute_semantic_chunk_blobs("a.md", &chunks, Some(&embedder), &mut run, &|| {
            embedder.is_cancelled()
        });
        assert_eq!(embedder.calls.load(Ordering::SeqCst), cancel_at);
        assert!(!run.endpoint_unavailable(), "cancelled at {cancel_at}");
    }
}
