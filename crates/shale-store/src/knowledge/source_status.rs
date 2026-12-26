//! Compares cited files with the versions that saved replies were based on.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use rusqlite::{OptionalExtension, params};
use shale_core::{KnowledgeCitation, KnowledgeFileStatus, is_safe_knowledge_relative_path};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::MAX_INDEXABLE_FILE_BYTES;
use super::embeddings::content_hash_hex;
use super::ingestion::{read_file_safely_within_root, stat_file_safely_within_root};

/// Reason a cited knowledge file path could not be resolved safely for opening.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KnowledgeSourceError {
    #[error("The knowledge folder is no longer registered in Local Knowledge.")]
    FolderRemoved,
    #[error("The cited file path is invalid or points outside the knowledge folder.")]
    InvalidPath,
    #[error("The cited path points through a symbolic link or outside the knowledge folder.")]
    OutsideRoot,
    #[error("The cited file could not be found. It may have been moved or deleted.")]
    Missing,
    #[error("The cited path is not a regular file.")]
    NotAFile,
    #[error("Could not access the cited file: {0}")]
    Io(String),
}

/// Joins a validated forward-slash relative path onto `canonical_root` component by component.
///
/// Joining component by component works with Windows `\\?\` roots (which reject `/`) and
/// refuses empty paths, `.`/`..`, backslashes, drive prefixes, and control characters.
fn join_relative_within_root(canonical_root: &Path, relative_path: &str) -> Option<PathBuf> {
    if !is_safe_knowledge_relative_path(relative_path) {
        return None;
    }
    let mut path = canonical_root.to_path_buf();
    for part in Path::new(relative_path).components() {
        match part {
            // Joining a drive such as `C:` would replace the whole path. No Windows
            // file name contains a colon.
            Component::Normal(name) if !(cfg!(windows) && name.to_string_lossy().contains(':')) => {
                path.push(name);
            }
            _ => return None,
        }
    }
    (path != canonical_root).then_some(path)
}

/// Resolves `relative_path` to a regular file strictly inside `root` without
/// following symbolic links at any path component.
pub fn resolve_knowledge_source_within_root(
    root: &Path,
    relative_path: &str,
) -> Result<PathBuf, KnowledgeSourceError> {
    if !is_safe_knowledge_relative_path(relative_path) {
        return Err(KnowledgeSourceError::InvalidPath);
    }
    let canonical_root = match fs::canonicalize(root) {
        Ok(root) if root.is_dir() => root,
        Ok(_) => return Err(KnowledgeSourceError::Missing),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Err(KnowledgeSourceError::Missing);
        }
        Err(err) => return Err(KnowledgeSourceError::Io(err.to_string())),
    };
    let candidate = join_relative_within_root(&canonical_root, relative_path)
        .ok_or(KnowledgeSourceError::InvalidPath)?;
    let Ok(rel) = candidate.strip_prefix(&canonical_root) else {
        return Err(KnowledgeSourceError::OutsideRoot);
    };
    let parts: Vec<_> = rel.components().collect();
    if parts.is_empty() {
        return Err(KnowledgeSourceError::InvalidPath);
    }

    // Walk every ancestor and the leaf via `symlink_metadata` before calling
    // `canonicalize`, so a dangling symlink escaping the root is refused as
    // `OutsideRoot` rather than reported as `Missing`.
    let mut current = canonical_root.clone();
    for (idx, part) in parts.iter().enumerate() {
        let is_last = idx + 1 == parts.len();
        current.push(part);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Err(KnowledgeSourceError::Missing);
            }
            Err(err) => return Err(KnowledgeSourceError::Io(err.to_string())),
        };
        if metadata.file_type().is_symlink() {
            return Err(KnowledgeSourceError::OutsideRoot);
        }
        if !is_last && !metadata.is_dir() {
            return Err(KnowledgeSourceError::Missing);
        }
        if is_last && !metadata.is_file() {
            return Err(KnowledgeSourceError::NotAFile);
        }
    }

    let canonical_file = match fs::canonicalize(&current) {
        Ok(file) => file,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Err(KnowledgeSourceError::Missing);
        }
        Err(err) => return Err(KnowledgeSourceError::Io(err.to_string())),
    };
    if !canonical_file.starts_with(&canonical_root) || canonical_file != current {
        return Err(KnowledgeSourceError::OutsideRoot);
    }
    Ok(canonical_file)
}

/// What is now at the place of a cited file.
enum FileNow {
    Missing,
    Unreadable,
    /// Empty, too large to index, or not a regular file, so certainly not the
    /// version that was indexed.
    NotIndexable,
    Hash(String),
}

/// The hash of the file itself. A stored PDF hash also names the text extractor.
fn file_part(content_hash: &str) -> &str {
    content_hash
        .rsplit_once('-')
        .map_or(content_hash, |(_, hash)| hash)
}

impl Store {
    /// Resolves a cited `relative_path` against the registered knowledge folder `folder_id`
    /// with the same containment and symlink checks used during indexing.
    pub fn resolve_knowledge_source_path(
        &self,
        folder_id: &str,
        relative_path: &str,
    ) -> Result<PathBuf, KnowledgeSourceError> {
        let folder = match self.get_knowledge_folder(folder_id) {
            Ok(folder) => folder,
            Err(StoreError::NotFound { .. }) => return Err(KnowledgeSourceError::FolderRemoved),
            Err(err) => return Err(KnowledgeSourceError::Io(err.to_string())),
        };
        resolve_knowledge_source_within_root(Path::new(&folder.root_path), relative_path)
    }

    /// Sets [`KnowledgeCitation::file_status`] of each citation of a file. Every file is
    /// looked at once, however many citations name it, and is read only when its
    /// size or time differs from the index.
    ///
    /// Citations can come from an imported file, so their paths are not trusted:
    /// nothing outside a registered folder is read.
    pub fn check_citation_files<'a>(
        &self,
        citations: impl IntoIterator<Item = &'a mut KnowledgeCitation>,
    ) -> StoreResult<()> {
        let roots: HashMap<String, String> = self
            .list_knowledge_folders()?
            .into_iter()
            .map(|folder| (folder.id, folder.root_path))
            .collect();
        let mut files: HashMap<(String, String), FileNow> = HashMap::new();
        for citation in citations {
            if citation.url.is_some() {
                // A web page, not a file.
                continue;
            }
            let Some(root) = roots.get(&citation.folder_id) else {
                citation.file_status = KnowledgeFileStatus::FolderRemoved;
                continue;
            };
            let key = (citation.folder_id.clone(), citation.relative_path.clone());
            let file: &FileNow = match files.entry(key) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let (folder_id, relative_path) = entry.key();
                    let file = self.cited_file_now(Path::new(root), folder_id, relative_path)?;
                    entry.insert(file)
                }
            };
            citation.file_status = match (file, &citation.file_hash) {
                (FileNow::Missing, _) => KnowledgeFileStatus::Missing,
                (FileNow::Unreadable, _) | (_, None) => KnowledgeFileStatus::Unknown,
                (FileNow::Hash(now), Some(then)) if file_part(now) == file_part(then) => {
                    KnowledgeFileStatus::Unchanged
                }
                (FileNow::Hash(_) | FileNow::NotIndexable, Some(_)) => KnowledgeFileStatus::Changed,
            };
        }
        Ok(())
    }

    fn cited_file_now(
        &self,
        root: &Path,
        folder_id: &str,
        relative_path: &str,
    ) -> StoreResult<FileNow> {
        // The functions that read files expect the canonical form of the root.
        let root = &match fs::canonicalize(root) {
            Ok(root) => root,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(FileNow::Missing);
            }
            Err(_) => return Ok(FileNow::Unreadable),
        };
        let Some(path) = join_relative_within_root(root, relative_path) else {
            return Ok(FileNow::Missing);
        };
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(FileNow::Missing);
            }
            Err(_) => return Ok(FileNow::Unreadable),
        };
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_INDEXABLE_FILE_BYTES {
            return Ok(FileNow::NotIndexable);
        }

        // Same rule as indexing: a stored time of 0 means that the file could have been
        // written again in the second in which it was indexed.
        let indexed: Option<(String, i64, i64)> = self.with_read_conn(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT content_hash, byte_size, modified_unix FROM knowledge_documents
                     WHERE folder_id = ?1 AND relative_path = ?2",
                )?
                .query_row(params![folder_id, relative_path], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?)
        })?;
        if let Some((hash, byte_size, modified_unix)) = indexed
            && modified_unix > 0
            && stat_file_safely_within_root(root, &path, MAX_INDEXABLE_FILE_BYTES)
                == Some((byte_size, modified_unix))
        {
            return Ok(FileNow::Hash(hash));
        }
        Ok(
            match read_file_safely_within_root(root, &path, MAX_INDEXABLE_FILE_BYTES) {
                Ok((bytes, _)) => FileNow::Hash(content_hash_hex(&bytes)),
                Err(_) => FileNow::Unreadable,
            },
        )
    }
}
