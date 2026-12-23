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
    let file_count = walk_indexable_files(&canonical)?.len();
    Ok(KnowledgeFolderPreview {
        name: canonical
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Knowledge Folder".into()),
        root_path: canonical.to_string_lossy().into_owned(),
        file_count,
        file_limit_reached: file_count >= MAX_INDEXABLE_FILES,
    })
}

/// Returns `true` for folders too broad to be a deliberate knowledge source: a
/// filesystem or drive root, the root of a mounted volume, the home folder, or
/// any folder that contains the home folder.
///
/// `canonical` must already be canonicalized. `home` is canonicalized here.
#[must_use]
pub fn is_broad_root(canonical: &Path, home: Option<&Path>) -> bool {
    let Some(parent) = canonical.parent() else {
        return true;
    };
    if let Some(home) = home {
        let canonical_home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        if canonical_home.starts_with(canonical) {
            return true;
        }
    }
    is_mount_root(canonical, parent)
}

/// A mounted volume (such as an external drive) lives on another device than its
/// parent directory. Windows drive roots have no parent and are handled above.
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
        assert!(is_broad_root(filesystem_root, None));
        assert!(is_broad_root(&home, Some(&home)));
        assert!(is_broad_root(&base.join("home"), Some(&home)));

        assert!(!is_broad_root(&documents, Some(&home)));
        assert!(!is_broad_root(&sibling, Some(&home)));
        assert!(!is_broad_root(&home, None));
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
