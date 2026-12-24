use std::fs;

use tempfile::tempdir;

use super::MAX_WALK_DEPTH;
#[cfg(unix)]
use super::ingestion::read_file_safely_within_root;
use super::ingestion::walk_indexable_files_with_limits;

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
