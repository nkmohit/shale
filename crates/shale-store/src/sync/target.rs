//! Storage locations that can carry the encrypted change log.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use super::error::SyncError;
use super::vault::{BLOB_HEADER_LEN, MAX_PLAINTEXT_BYTES, is_blob_id};
use crate::db::replace_private_file;
use crate::error::{StoreError, StoreResult};

/// Directory created inside the folder the user picks.
pub(crate) const ROOT_DIR: &str = "shale-sync";
const MANIFEST_FILE: &str = "vault.json";
const DEVICES_DIR: &str = "devices";
const SEGMENT_EXTENSION: &str = "shalesync";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Number and file id of every segment on the target, per device id. Includes
/// files that a cloud client has announced but not downloaded yet; reading those
/// gives `None`.
pub(crate) type SegmentListing = BTreeMap<String, BTreeSet<(i64, String)>>;

/// A dumb file store. Calls block, so run them on a worker thread.
///
/// The name of a segment contains its random id, so two different segments never
/// have the same name. That is why no locking is needed and why a file-syncing
/// tool never has to choose between two versions of one file.
pub(crate) trait SyncTarget {
    fn read_manifest(&self) -> StoreResult<Option<Vec<u8>>>;
    fn write_manifest(&self, bytes: &[u8]) -> StoreResult<()>;
    /// Whether anything of a sync setup is there, even if only part of it.
    fn is_in_use(&self) -> StoreResult<bool>;
    fn list_segments(&self) -> StoreResult<SegmentListing>;
    /// Returns `None` when the segment does not exist.
    fn read_segment(
        &self,
        device_id: &str,
        seq: i64,
        file_id: &str,
    ) -> StoreResult<Option<Vec<u8>>>;
    /// Like [`Self::read_segment`], but only the first [`BLOB_HEADER_LEN`] bytes.
    fn read_segment_header(
        &self,
        device_id: &str,
        seq: i64,
        file_id: &str,
    ) -> StoreResult<Option<Vec<u8>>>;
    fn write_segment(
        &self,
        device_id: &str,
        seq: i64,
        file_id: &str,
        bytes: &[u8],
    ) -> StoreResult<()>;
}

/// Name used for a segment in messages to the user.
pub(crate) fn segment_name(device_id: &str, seq: i64, file_id: &str) -> String {
    format!("{DEVICES_DIR}/{device_id}/{seq:016}-{file_id}.{SEGMENT_EXTENSION}")
}

/// A local directory, possibly mirrored by Dropbox, iCloud Drive or Syncthing.
pub(crate) struct FolderTarget {
    root: PathBuf,
}

impl FolderTarget {
    /// Opens `folder`, which must already exist. It is never created here: a
    /// missing folder usually means an unmounted drive, and creating it would
    /// silently start a second, unsynced log.
    pub(crate) fn open(folder: &Path) -> StoreResult<Self> {
        if !folder.is_absolute() {
            return Err(SyncError::TargetUnavailable("enter an absolute path".into()).into());
        }
        match std::fs::metadata(folder) {
            Ok(meta) if meta.is_dir() => Ok(Self {
                root: folder.join(ROOT_DIR),
            }),
            Ok(_) => Err(SyncError::TargetUnavailable(format!(
                "{} is not a folder",
                folder.display()
            ))
            .into()),
            Err(err) => {
                Err(SyncError::TargetUnavailable(format!("{}: {err}", folder.display())).into())
            }
        }
    }
}

fn corrupt(path: &Path, reason: &str) -> StoreError {
    SyncError::CorruptFile {
        file: path.display().to_string(),
        reason: reason.to_owned(),
    }
    .into()
}

/// Reads up to `limit` bytes of a regular file. Symlinks are refused because
/// other parties can write to the folder.
fn read_start(path: &Path, limit: u64) -> StoreResult<Option<Vec<u8>>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !meta.file_type().is_file() {
        return Err(corrupt(path, "not a regular file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit)
        .read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Reads a whole regular file of at most `limit` bytes.
fn read_bounded(path: &Path, limit: u64) -> StoreResult<Option<Vec<u8>>> {
    let bytes = read_start(path, limit + 1)?;
    if bytes.as_ref().is_some_and(|b| b.len() as u64 > limit) {
        return Err(corrupt(path, "file is too large"));
    }
    Ok(bytes)
}

/// Parses exactly the names this module writes. Everything else, such as
/// "conflicted copy" files, temporary files and placeholders, is ignored.
fn parse_segment_name(name: &str) -> Option<(i64, String)> {
    let stem = name.strip_suffix(SEGMENT_EXTENSION)?.strip_suffix('.')?;
    let (seq, file_id) = stem.split_once('-')?;
    if seq.len() != 16 || !seq.bytes().all(|b| b.is_ascii_digit()) || !is_blob_id(file_id) {
        return None;
    }
    let seq = seq.parse().ok().filter(|seq| *seq > 0)?;
    Some((seq, file_id.to_owned()))
}

/// Parses the hidden stand-in that iCloud Drive leaves for a file it has not
/// downloaded. Such a file exists, so it must not look like a missing one.
fn parse_placeholder_name(name: &str) -> Option<(i64, String)> {
    parse_segment_name(name.strip_prefix('.')?.strip_suffix(".icloud")?)
}

impl SyncTarget for FolderTarget {
    fn read_manifest(&self) -> StoreResult<Option<Vec<u8>>> {
        read_bounded(&self.root.join(MANIFEST_FILE), MAX_MANIFEST_BYTES)
    }

    fn write_manifest(&self, bytes: &[u8]) -> StoreResult<()> {
        replace_private_file(&self.root.join(MANIFEST_FILE), bytes)
    }

    fn is_in_use(&self) -> StoreResult<bool> {
        Ok(self.root.try_exists()?)
    }

    fn list_segments(&self) -> StoreResult<SegmentListing> {
        let mut listing = SegmentListing::new();
        let devices = match std::fs::read_dir(self.root.join(DEVICES_DIR)) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(listing),
            Err(err) => return Err(err.into()),
        };
        for device in devices {
            let device = device?;
            let Ok(name) = device.file_name().into_string() else {
                continue;
            };
            let canonical = uuid::Uuid::parse_str(&name).is_ok_and(|id| id.to_string() == name);
            if !canonical || !device.file_type()?.is_dir() {
                continue;
            }
            let mut segments = BTreeSet::new();
            for file in std::fs::read_dir(device.path())? {
                let name = file?.file_name();
                let seq = name.to_str().and_then(|name| {
                    parse_segment_name(name).or_else(|| parse_placeholder_name(name))
                });
                segments.extend(seq);
            }
            listing.insert(name, segments);
        }
        Ok(listing)
    }

    fn read_segment(
        &self,
        device_id: &str,
        seq: i64,
        file_id: &str,
    ) -> StoreResult<Option<Vec<u8>>> {
        // Compression keeps sealed files below the plaintext cap in practice;
        // the slack covers incompressible data plus framing.
        let limit = MAX_PLAINTEXT_BYTES as u64 + 1024 * 1024;
        read_bounded(
            &self.root.join(segment_name(device_id, seq, file_id)),
            limit,
        )
    }

    fn read_segment_header(
        &self,
        device_id: &str,
        seq: i64,
        file_id: &str,
    ) -> StoreResult<Option<Vec<u8>>> {
        read_start(
            &self.root.join(segment_name(device_id, seq, file_id)),
            BLOB_HEADER_LEN as u64,
        )
    }

    fn write_segment(
        &self,
        device_id: &str,
        seq: i64,
        file_id: &str,
        bytes: &[u8],
    ) -> StoreResult<()> {
        replace_private_file(
            &self.root.join(segment_name(device_id, seq, file_id)),
            bytes,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_segment_names_are_listed() {
        let id = "00112233445566778899aabb";
        let name = format!("0000000000000007-{id}.shalesync");
        let parsed = Some((7, id.to_owned()));
        assert_eq!(parse_segment_name(&name), parsed);
        let placeholder = format!(".{name}.icloud");
        for name in [
            &format!("0000000000000007-{id} (conflicted copy).shalesync"),
            &placeholder,
            &format!("7-{id}.shalesync"),
            &format!("0000000000000000-{id}.shalesync"),
            &format!("+000000000000007-{id}.shalesync"),
            &format!("0000000000000007-{id}shalesync"),
            "0000000000000007.shalesync",
            "0000000000000007-00112233445566778899AABB.shalesync",
        ] {
            assert_eq!(parse_segment_name(name), None, "{name}");
        }
        assert_eq!(parse_placeholder_name(&placeholder), parsed);
        assert_eq!(parse_placeholder_name(&name), None);
    }
}
