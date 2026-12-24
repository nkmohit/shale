//! Read-only folder inspection used to ask for consent before a folder is registered.

use std::fs;
use std::path::Path;

use crate::error::{StoreError, StoreResult};

use super::MAX_INDEXABLE_FILES;
use super::ingestion::walk_indexable_files;

/// What registering and indexing a folder would cover. Computing it neither
/// reads document contents nor touches the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeFolderPreview {
    /// Display name the folder would be registered under.
    pub name: String,
    /// Canonical path the folder would be registered with.
    pub root_path: String,
    /// Eligible files found. Indexing may still skip some of them, for example
    /// empty files or files over the size limit.
    pub file_count: usize,
    /// `true` when the walk stopped at [`MAX_INDEXABLE_FILES`], so the folder may
    /// hold more eligible files than would be indexed.
    pub file_limit_reached: bool,
}

/// Counts the files that indexing `root_path` would consider, using the same
/// walk and ignore rules as indexing itself.
pub fn preview_knowledge_folder(root_path: &Path) -> StoreResult<KnowledgeFolderPreview> {
    let canonical = fs::canonicalize(root_path)?;
    if !canonical.is_dir() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "knowledge folder root path is not a directory",
        )));
    }
    let walk = walk_indexable_files(&canonical, &|| false)?;
    if walk.files.is_empty()
        && let Some(file) = walk.skipped.first()
    {
        return Err(StoreError::Io(std::io::Error::other(format!(
            "{}: {}",
            file.relative_path,
            file.status_text()
        ))));
    }
    Ok(KnowledgeFolderPreview {
        name: canonical
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Knowledge Folder".into()),
        root_path: super::simplify_windows_path(&canonical.to_string_lossy()).into_owned(),
        file_count: walk.files.len().min(MAX_INDEXABLE_FILES),
        file_limit_reached: walk.truncated || walk.files.len() > MAX_INDEXABLE_FILES,
    })
}

/// Why a folder is too broad to be a deliberate knowledge source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadRoot {
    /// The home folder, or a folder that contains it.
    Home,
    /// The root of a filesystem, drive, network mount or btrfs subvolume.
    Volume,
}

/// Returns why `canonical` is too broad to be offered as a knowledge source, or
/// `None` when it is specific enough.
///
/// `canonical` must already be canonicalized. `home` is canonicalized here.
#[must_use]
pub fn broad_root(canonical: &Path, home: Option<&Path>) -> Option<BroadRoot> {
    if let Some(home) = home {
        let canonical_home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        if canonical_home.starts_with(canonical) {
            return Some(BroadRoot::Home);
        }
    }
    let is_volume_root = match canonical.parent() {
        Some(parent) => is_mount_root(canonical, parent),
        None => true,
    };
    is_volume_root.then_some(BroadRoot::Volume)
}

/// A mounted volume (such as an external drive) lives on another device than its
/// parent directory, and so does a btrfs subvolume. Windows drive roots have no
/// parent and are handled above.
#[cfg(unix)]
fn is_mount_root(path: &Path, parent: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(path), fs::metadata(parent)) {
        (Ok(path_meta), Ok(parent_meta)) => path_meta.dev() != parent_meta.dev(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_mount_root(_path: &Path, _parent: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broad_roots_are_the_filesystem_root_and_home_with_its_ancestors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(dir.path()).expect("canonical tempdir");
        let home = base.join("home").join("person");
        let documents = home.join("Documents");
        let sibling = base.join("projects");
        fs::create_dir_all(&documents).expect("create documents");
        fs::create_dir_all(&sibling).expect("create sibling");

        let filesystem_root = base.ancestors().last().expect("root");
        assert_eq!(broad_root(filesystem_root, None), Some(BroadRoot::Volume));
        for folder in [filesystem_root, &base.join("home"), &home] {
            assert_eq!(broad_root(folder, Some(&home)), Some(BroadRoot::Home));
        }

        assert_eq!(broad_root(&documents, Some(&home)), None);
        assert_eq!(broad_root(&sibling, Some(&home)), None);
        assert_eq!(broad_root(&home, None), None);
    }

    #[test]
    fn preview_counts_only_files_that_indexing_would_consider() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("Notes");
        fs::create_dir_all(root.join("node_modules")).expect("create folders");
        for file in ["a.md", "b.txt", "photo.png", "node_modules/dep.js"] {
            fs::write(root.join(file), "content").expect("write file");
        }

        let preview = preview_knowledge_folder(&root).expect("preview");
        assert_eq!(preview.name, "Notes");
        assert_eq!(preview.file_count, 2);
        assert!(!preview.file_limit_reached);
        assert!(preview_knowledge_folder(&root.join("a.md")).is_err());
    }
}
