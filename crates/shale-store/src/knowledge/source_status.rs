//! Compares cited files with the versions that saved replies were based on.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path};

use rusqlite::{OptionalExtension, params};
use shale_core::{KnowledgeCitation, KnowledgeFileStatus};

use crate::db::Store;
use crate::error::StoreResult;

use super::MAX_INDEXABLE_FILE_BYTES;
use super::embeddings::content_hash_hex;
use super::ingestion::{read_file_safely_within_root, stat_file_safely_within_root};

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
        // Joined part by part: Windows roots are `\\?\` paths, which do not accept `/`.
        let mut path = root.clone();
        for part in Path::new(relative_path).components() {
            match part {
                // Joining a drive such as `C:` would replace the whole path. No Windows
                // file name contains a colon.
                Component::Normal(name)
                    if !(cfg!(windows) && name.to_string_lossy().contains(':')) =>
                {
                    path.push(name);
                }
                _ => return Ok(FileNow::Missing),
            }
        }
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
