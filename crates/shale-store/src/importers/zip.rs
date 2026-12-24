//! Minimal reader for untrusted ZIP archives.
//!
//! Entries are only ever decompressed into memory, never written to disk. The reader
//! covers what chat exports use (stored and deflated entries). It refuses ZIP64 archives,
//! and reports an encrypted or damaged entry on its own, so that others can still be read. Entry count, directory size, and decompressed size are capped,
//! and an archive holding an unsafe entry path is rejected as a whole.

use std::io::{ErrorKind, Read, Seek, SeekFrom};

use flate2::Crc;
use flate2::read::DeflateDecoder;

use crate::error::{StoreError, StoreResult};

/// Maximum number of entries accepted in one archive.
const MAX_ZIP_ENTRIES: usize = 20_000;
/// Maximum size of the central directory, which is read into memory at once.
const MAX_CENTRAL_DIRECTORY_BYTES: u32 = 16 * 1024 * 1024;

const LOCAL_HEADER_SIGNATURE: &[u8; 4] = b"PK\x03\x04";
const CENTRAL_HEADER_SIGNATURE: &[u8; 4] = b"PK\x01\x02";
const END_OF_DIRECTORY_SIGNATURE: &[u8; 4] = b"PK\x05\x06";

const LOCAL_HEADER_BYTES: usize = 30;
const CENTRAL_HEADER_BYTES: usize = 46;
const END_OF_DIRECTORY_BYTES: usize = 22;

const METHOD_STORED: u16 = 0;
const METHOD_DEFLATED: u16 = 8;
const FLAG_ENCRYPTED: u16 = 1;

/// Location and checks for one archive member, from the central directory.
pub(super) struct ZipEntry {
    /// Relative path with `/` separators, free of `..` and absolute components.
    pub(super) name: String,
    flags: u16,
    method: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
}

/// Why one entry could not be read.
pub(super) enum EntryError {
    /// Only this entry is affected, so the others can still be imported.
    Damaged {
        reason: String,
        /// Decompressed bytes until the damage was found. They count towards the byte
        /// limit, so that many damaged entries cannot keep the reader busy.
        bytes_read: usize,
    },
    /// A limit was reached or the archive itself cannot be read.
    Fatal(StoreError),
}

impl EntryError {
    fn damaged(reason: &str) -> Self {
        Self::Damaged {
            reason: reason.to_owned(),
            bytes_read: 0,
        }
    }

    /// Tells invalid data in the archive from a failure of the disk.
    fn from_read(err: std::io::Error, reason: &str, bytes_read: usize) -> Self {
        match err.kind() {
            ErrorKind::InvalidData | ErrorKind::InvalidInput | ErrorKind::UnexpectedEof => {
                Self::Damaged {
                    reason: reason.to_owned(),
                    bytes_read,
                }
            }
            _ => Self::Fatal(err.into()),
        }
    }
}

impl From<StoreError> for EntryError {
    fn from(err: StoreError) -> Self {
        Self::Fatal(err)
    }
}

pub(super) struct ZipReader<R> {
    reader: R,
}

/// Whether `bytes` starts like a ZIP archive, including an empty one.
pub(super) fn has_zip_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(LOCAL_HEADER_SIGNATURE) || bytes.starts_with(END_OF_DIRECTORY_SIGNATURE)
}

impl<R: Read + Seek> ZipReader<R> {
    /// Reads and validates the list of entries.
    pub(super) fn open(mut reader: R) -> StoreResult<(Self, Vec<ZipEntry>)> {
        let directory = read_central_directory(&mut reader)?;
        let mut entries = Vec::with_capacity(directory.entry_count);
        let mut rest = directory.bytes.as_slice();
        for _ in 0..directory.entry_count {
            let header = rest
                .get(..CENTRAL_HEADER_BYTES)
                .filter(|h| h.starts_with(CENTRAL_HEADER_SIGNATURE))
                .ok_or_else(|| malformed("invalid central directory"))?;
            let name_len = usize::from(u16_at(header, 28));
            let record_len = CENTRAL_HEADER_BYTES
                + name_len
                + usize::from(u16_at(header, 30))
                + usize::from(u16_at(header, 32));
            let record = rest
                .get(..record_len)
                .ok_or_else(|| malformed("truncated central directory"))?;
            let raw_name = &record[CENTRAL_HEADER_BYTES..CENTRAL_HEADER_BYTES + name_len];
            entries.push(ZipEntry {
                name: safe_entry_name(raw_name)?,
                flags: u16_at(header, 8),
                method: u16_at(header, 10),
                crc32: u32_at(header, 16),
                compressed_size: u32_at(header, 20),
                uncompressed_size: u32_at(header, 24),
                local_header_offset: u32_at(header, 42),
            });
            rest = &rest[record_len..];
        }
        // ZIP64 marks sizes that it stores elsewhere with the highest value, so this check
        // has to come before anything that adds the sizes up.
        if entries.iter().any(|entry| {
            [
                entry.compressed_size,
                entry.uncompressed_size,
                entry.local_header_offset,
            ]
            .contains(&u32::MAX)
        }) {
            return Err(zip64_unsupported());
        }
        // Entries never share data in a real archive. In a crafted one, thousands of them
        // can point at the same data and keep the reader busy without producing output.
        let compressed: u64 = entries.iter().map(|e| u64::from(e.compressed_size)).sum();
        if compressed > directory.file_len {
            return Err(malformed("its entries are larger than the file"));
        }
        Ok((Self { reader }, entries))
    }

    /// Decompresses one entry into memory, refusing to produce more than `max_bytes`.
    pub(super) fn read_entry(
        &mut self,
        entry: &ZipEntry,
        max_bytes: usize,
    ) -> Result<Vec<u8>, EntryError> {
        if entry.flags & FLAG_ENCRYPTED != 0 {
            return Err(EntryError::damaged("encrypted entries are not supported"));
        }
        let expected_len = entry.uncompressed_size as usize;
        if expected_len > max_bytes {
            return Err(EntryError::Fatal(StoreError::Import(format!(
                "decompressed zip content exceeds maximum allowed limit ({max_bytes} bytes left)"
            ))));
        }

        self.reader
            .seek(SeekFrom::Start(u64::from(entry.local_header_offset)))
            .map_err(StoreError::from)?;
        let mut header = [0u8; LOCAL_HEADER_BYTES];
        self.reader
            .read_exact(&mut header)
            .map_err(|err| EntryError::from_read(err, "truncated entry header", 0))?;
        if !header.starts_with(LOCAL_HEADER_SIGNATURE) {
            return Err(EntryError::damaged("invalid entry header"));
        }
        // Name and extra field lengths can differ from the central directory copy.
        let skip = i64::from(u16_at(&header, 26)) + i64::from(u16_at(&header, 28));
        self.reader
            .seek(SeekFrom::Current(skip))
            .map_err(StoreError::from)?;

        let compressed = self.reader.by_ref().take(u64::from(entry.compressed_size));
        // The declared size is untrusted, so stop one byte past it instead of
        // inflating whatever the stream contains.
        let read_limit = u64::from(entry.uncompressed_size) + 1;
        let mut out = Vec::new();
        let result = match entry.method {
            METHOD_STORED => compressed.take(read_limit).read_to_end(&mut out),
            METHOD_DEFLATED => DeflateDecoder::new(compressed)
                .take(read_limit)
                .read_to_end(&mut out),
            other => {
                return Err(EntryError::damaged(&format!(
                    "unsupported compression method {other}"
                )));
            }
        };
        result.map_err(|err| EntryError::from_read(err, "corrupt entry data", out.len()))?;

        let mut crc = Crc::new();
        crc.update(&out);
        if out.len() != expected_len || crc.sum() != entry.crc32 {
            return Err(EntryError::Damaged {
                reason: "its data does not match its size or checksum".to_owned(),
                bytes_read: out.len(),
            });
        }
        Ok(out)
    }
}

struct CentralDirectory {
    bytes: Vec<u8>,
    /// Size of the whole archive.
    file_len: u64,
    entry_count: usize,
}

fn read_central_directory<R: Read + Seek>(reader: &mut R) -> StoreResult<CentralDirectory> {
    // The end record is last in the file, followed only by a comment of up to 64 KiB.
    let file_len = reader.seek(SeekFrom::End(0))?;
    let tail_len = file_len.min((END_OF_DIRECTORY_BYTES + usize::from(u16::MAX)) as u64);
    reader.seek(SeekFrom::Start(file_len - tail_len))?;
    let mut tail = Vec::new();
    reader.by_ref().take(tail_len).read_to_end(&mut tail)?;

    let end_pos = (0..=tail.len().saturating_sub(END_OF_DIRECTORY_BYTES))
        .rev()
        .find(|&pos| {
            tail[pos..].starts_with(END_OF_DIRECTORY_SIGNATURE)
                && tail.len() >= pos + END_OF_DIRECTORY_BYTES
                && pos + END_OF_DIRECTORY_BYTES + usize::from(u16_at(&tail[pos..], 20))
                    <= tail.len()
        })
        .ok_or_else(|| malformed("missing end of central directory"))?;
    let end = &tail[end_pos..];
    let entry_count = u16_at(end, 10);
    let directory_size = u32_at(end, 12);
    let directory_offset = u32_at(end, 16);

    if entry_count == u16::MAX || directory_size == u32::MAX || directory_offset == u32::MAX {
        return Err(zip64_unsupported());
    }
    // Disk numbers and the per-disk entry count only differ in split archives.
    if u16_at(end, 4) != 0 || u16_at(end, 6) != 0 || u16_at(end, 8) != entry_count {
        return Err(malformed("split archives are not supported"));
    }
    let entry_count = usize::from(entry_count);
    if entry_count > MAX_ZIP_ENTRIES {
        return Err(StoreError::Import(format!(
            "zip archive has {entry_count} entries, more than the maximum of {MAX_ZIP_ENTRIES}"
        )));
    }
    if directory_size > MAX_CENTRAL_DIRECTORY_BYTES {
        return Err(malformed("central directory is too large"));
    }

    reader.seek(SeekFrom::Start(u64::from(directory_offset)))?;
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(u64::from(directory_size))
        .read_to_end(&mut bytes)?;
    Ok(CentralDirectory {
        bytes,
        file_len,
        entry_count,
    })
}

/// Normalizes an entry path, rejecting anything that could leave the archive root.
fn safe_entry_name(raw: &[u8]) -> StoreResult<String> {
    // Some Windows tools write backslashes, which are separators there.
    let name = String::from_utf8_lossy(raw).replace('\\', "/");
    let is_unsafe = name.is_empty()
        || name.starts_with('/')
        || name.contains('\0')
        || name.split('/').any(|part| part == "..")
        || name.as_bytes().get(1) == Some(&b':');
    if is_unsafe {
        return Err(malformed("unsafe entry path"));
    }
    Ok(name)
}

fn malformed(reason: &str) -> StoreError {
    StoreError::Import(format!("cannot read zip archive: {reason}"))
}

fn zip64_unsupported() -> StoreError {
    malformed("ZIP64 is not supported; extract the archive and import the extracted folder")
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}
