use std::fs;

use tempfile::tempdir;

use super::MAX_WALK_DEPTH;
#[cfg(unix)]
use super::ingestion::read_file_safely_within_root;
use super::ingestion::{
    macos_flags_are_online_only, walk_indexable_files_with_limits,
    windows_attributes_are_online_only,
};
use crate::{MemorySecretStore, Store};
use shale_core::KnowledgeSkipReason;
use std::sync::Arc;

#[test]
fn walk_enforces_file_count_and_depth_limits() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let root = fs::canonicalize(dir.path())?;

    for i in 0..25usize {
        fs::write(root.join(format!("file_{i:02}.txt")), "hello\n")?;
    }
    let capped = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 10)?;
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

    let depth_capped = walk_indexable_files_with_limits(&root, 2, 100)?;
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

    let walk = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 3)?;
    assert_eq!(walk.files.len(), 3);
    assert!(walk.truncated);
    assert!(!walk.is_below_unlisted_dir("a/gone.md"));
    assert!(walk.is_below_unlisted_dir("m/2.md"));
    assert!(walk.is_below_unlisted_dir("z/deep/1.md"));

    let complete = walk_indexable_files_with_limits(&root, MAX_WALK_DEPTH, 6)?;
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

    let first = store.index_knowledge_folder_with_max_documents(&folder.id, None, 3)?;
    assert_eq!(first.files_indexed, 3);
    assert!(!first.truncated);
    assert_eq!(first.eligible_files, 3);

    fs::write(docs.join("a/1.md"), "an early newcomer\n")?;
    let second = store.index_knowledge_folder_with_max_documents(&folder.id, None, 3)?;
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
    let third = store.index_knowledge_folder_with_max_documents(&folder.id, None, 3)?;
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
    for name in ["known.md", "new.md"] {
        let status = std::process::Command::new("attrib")
            .arg("+O")
            .arg(docs.join(name))
            .status()?;
        assert!(status.success());
    }

    let stats = store.index_knowledge_folder(&folder.id)?;
    assert_eq!((stats.files_indexed, stats.files_removed), (0, 0));
    let skipped: Vec<_> = stats
        .skipped_files
        .iter()
        .map(|f| (f.relative_path.as_str(), f.reason))
        .collect();
    assert_eq!(
        skipped,
        [
            ("known.md", KnowledgeSkipReason::OnlineOnly),
            ("new.md", KnowledgeSkipReason::OnlineOnly),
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
    let skipped: Vec<_> = stats
        .skipped_files
        .iter()
        .map(|f| (f.relative_path.as_str(), f.reason))
        .collect();
    assert_eq!(
        skipped,
        [
            ("locked.md", KnowledgeSkipReason::Unreadable),
            ("private/", KnowledgeSkipReason::Unreadable),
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
