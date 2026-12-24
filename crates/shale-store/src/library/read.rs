//! Reads a library file line by line. The file is untrusted.

use std::fs::File;
use std::io::{BufRead, BufReader, Read as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::library::clean_name;

use crate::error::{StoreError, StoreResult};

use super::format::{
    HeaderProbe, LIBRARY_FORMAT, LIBRARY_VERSION, MAX_RECORD_BYTES, Record, SetupSize, check_line,
};

/// Most bytes on the first line, which only names the format.
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Buffers above this size are not kept for the next line.
const KEPT_BUFFER_BYTES: usize = 1024 * 1024;

/// A record and what [`super::format::ChatSize`] needs to know about its line.
pub(super) struct ReadRecord {
    pub(super) record: Record,
    pub(super) bytes: usize,
    pub(super) structure: usize,
}

pub(super) struct LibraryReader<'a> {
    input: BufReader<File>,
    line: Vec<u8>,
    line_number: u64,
    position: u8,
    setup_size: SetupSize,
    cancel: &'a AtomicBool,
}

impl<'a> LibraryReader<'a> {
    /// Opens the file at `path` and checks that this version of Shale can read it.
    pub(super) fn open(path: &Path, cancel: &'a AtomicBool) -> StoreResult<Self> {
        let mut reader = Self {
            input: BufReader::with_capacity(256 * 1024, File::open(path)?),
            line: Vec::new(),
            line_number: 0,
            position: 0,
            setup_size: SetupSize::default(),
            cancel,
        };
        let is_complete = reader.read_line(MAX_HEADER_BYTES)?;
        let version = is_complete
            .then(|| library_version(&reader.line))
            .flatten()
            .ok_or_else(|| {
                StoreError::Import(
                    "this is not a Shale library file. Chats from other apps, and single chats from Shale, are imported under Universal Chat Import".to_owned(),
                )
            })?;
        if version > u64::from(LIBRARY_VERSION) {
            return Err(StoreError::Import(format!(
                "this library file was written by a newer version of Shale (file version {version}, this Shale reads up to {LIBRARY_VERSION}). Update Shale and import the file again"
            )));
        }
        if version == 0 {
            return Err(reader.damaged("the file version is 0"));
        }
        Ok(reader)
    }

    /// Reads the next record. The caller stops at [`Record::End`], so the end of the file
    /// before that is an error.
    pub(super) fn next(&mut self) -> StoreResult<ReadRecord> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(StoreError::Stopped);
        }
        if !self.read_line(MAX_RECORD_BYTES)? {
            return Err(if self.line.is_empty() {
                StoreError::Import(
                    "the end of the library file is missing, so it was not written or copied completely"
                        .to_owned(),
                )
            } else if self.line.len() > MAX_RECORD_BYTES {
                self.damaged("the line is too long")
            } else {
                self.damaged("the line is cut off")
            });
        }
        let bytes = self.line.len();
        // Before parsing, because small nested lists take many times their size in memory.
        let structure = check_line(&self.line).map_err(|reason| self.damaged(&reason))?;
        let record: Record =
            serde_json::from_slice(&self.line).map_err(|err| self.damaged(&err.to_string()))?;
        record
            .check_size(bytes)
            .and_then(|()| self.setup_size.add(&record, bytes))
            .map_err(|reason| self.damaged(&reason))?;
        if record.position() < self.position {
            return Err(self.damaged("its place in the file is wrong"));
        }
        self.position = record.position();
        Ok(ReadRecord {
            record,
            bytes,
            structure,
        })
    }

    /// Fails if anything follows the last record.
    pub(super) fn expect_end(&mut self) -> StoreResult<()> {
        if self.input.fill_buf()?.is_empty() {
            Ok(())
        } else {
            self.line_number += 1;
            Err(self.damaged("it comes after the end of the library"))
        }
    }

    pub(super) fn damaged(&self, reason: &str) -> StoreError {
        // The reason can quote the file.
        StoreError::Import(format!(
            "line {} of the library file cannot be used: {}. The file is damaged or was changed",
            self.line_number,
            clean_name(reason, 200)
        ))
    }

    /// Reads a line without its line break. Returns `false` if it is longer than `limit`
    /// or has no line break.
    fn read_line(&mut self, limit: usize) -> StoreResult<bool> {
        self.line.clear();
        if self.line.capacity() > KEPT_BUFFER_BYTES {
            self.line = Vec::new();
        }
        self.line_number += 1;
        // One byte for the line break, and one that shows that the line is too long.
        self.input
            .by_ref()
            .take(limit as u64 + 2)
            .read_until(b'\n', &mut self.line)?;
        if self.line.last() != Some(&b'\n') {
            return Ok(false);
        }
        self.line.pop();
        Ok(self.line.len() <= limit)
    }
}

/// Returns the version if `line` is the first line of a library file.
fn library_version(line: &[u8]) -> Option<u64> {
    let header: HeaderProbe = serde_json::from_slice(line).ok()?;
    (header.format == LIBRARY_FORMAT).then_some(header.version)
}

/// Refuses content that starts like a library file, for the import of single chats.
pub(crate) fn refuse_library_file(start: &[u8]) -> StoreResult<()> {
    let first_line = start
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    if first_line.len() <= MAX_HEADER_BYTES && library_version(first_line).is_some() {
        return Err(StoreError::Import(
            "this is a Shale library file. Use Import Library in Settings → Data instead"
                .to_owned(),
        ));
    }
    Ok(())
}
