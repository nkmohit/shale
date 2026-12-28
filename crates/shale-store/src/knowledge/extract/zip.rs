//! Pure-Rust, zero-unsafe, bounded ZIP central-directory reader for `.docx` and `.epub`.
//!
//! Enforces strict archive safety limits before and during decompression:
//! - Caps compressed input size ([`MAX_ARCHIVE_INPUT_BYTES`]),
//! - Caps archive entry count ([`MAX_ZIP_ENTRIES`]),
//! - Caps per-entry uncompressed size ([`MAX_ZIP_ENTRY_UNCOMPRESSED_BYTES`]),
//! - Caps cumulative uncompressed size across all extracted entries
//!   ([`MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES`]),
//! - Enforces a streaming compression-ratio guard ([`MAX_ZIP_COMPRESSION_RATIO`] above
//!   [`ZIP_RATIO_FLOOR_BYTES`]) inside the inflate loop (never trusting declared sizes),
//! - Rejects path traversal (`..`, `.`, leading `/`, backslashes, drive prefixes, NUL/control),
//! - Rejects Unix symlink entries (`S_IFLNK`), encrypted entries, multi-disk archives,
//!   duplicate entry names, overlapping local-header/data ranges, and CRC32 mismatches.

use std::collections::HashMap;
use std::io::Read;

use flate2::Crc;
use flate2::read::DeflateDecoder;

use super::{
    ExtractError, MAX_ARCHIVE_INPUT_BYTES, MAX_ZIP_COMPRESSION_RATIO, MAX_ZIP_ENTRIES,
    MAX_ZIP_ENTRY_UNCOMPRESSED_BYTES, MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES, ZIP_RATIO_FLOOR_BYTES,
};

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CDFH_SIGNATURE: u32 = 0x0201_4b50;
const LFH_SIGNATURE: u32 = 0x0403_4b50;

const EOCD_MIN_LEN: usize = 22;
const EOCD_MAX_COMMENT_LEN: usize = 65_535;
const CDFH_FIXED_LEN: usize = 46;
const LFH_FIXED_LEN: usize = 30;
const MAX_ENTRY_NAME_BYTES: usize = 1_024;
const INFLATE_CHUNK_BYTES: usize = 8 * 1024;

const COMPRESSION_STORED: u16 = 0;
const COMPRESSION_DEFLATE: u16 = 8;

/// Unix `S_IFMT` mask and `S_IFLNK` symlink mode stored in the upper 16 bits of `external_attr`.
const UNIX_FILE_TYPE_MASK: u32 = 0o170_000;
const UNIX_SYMLINK_MODE: u32 = 0o120_000;

#[derive(Debug, Clone)]
pub(super) struct ZipEntryMeta {
    pub(super) name: String,
    is_dir: bool,
    compression_method: u16,
    crc32: u32,
    compressed_size: usize,
    uncompressed_size: usize,
    data_start: usize,
    data_end: usize,
}

/// Validated, in-memory ZIP archive with a shared cumulative decompression budget.
pub(super) struct ZipArchive<'a> {
    bytes: &'a [u8],
    entries: Vec<ZipEntryMeta>,
    by_name: HashMap<String, usize>,
    remaining_budget: usize,
}

impl<'a> ZipArchive<'a> {
    /// Parses and validates a ZIP archive central directory and local headers.
    pub(super) fn open(bytes: &'a [u8]) -> Result<Self, ExtractError> {
        if bytes.len() > MAX_ARCHIVE_INPUT_BYTES {
            return Err(ExtractError::TooLarge);
        }
        if bytes.len() < EOCD_MIN_LEN {
            return Err(ExtractError::Malformed);
        }

        let eocd_pos = find_eocd(bytes).ok_or(ExtractError::Malformed)?;
        let disk_num = read_u16_le(bytes, eocd_pos + 4)?;
        let cd_start_disk = read_u16_le(bytes, eocd_pos + 6)?;
        let entries_on_disk = read_u16_le(bytes, eocd_pos + 8)?;
        let total_entries = read_u16_le(bytes, eocd_pos + 10)?;
        let cd_size = read_u32_le(bytes, eocd_pos + 12)? as usize;
        let cd_offset = read_u32_le(bytes, eocd_pos + 16)? as usize;

        if disk_num != 0 || cd_start_disk != 0 || entries_on_disk != total_entries {
            return Err(ExtractError::Malformed);
        }
        if total_entries == u16::MAX
            || cd_size == u32::MAX as usize
            || cd_offset == u32::MAX as usize
        {
            // Archives under MAX_ARCHIVE_INPUT_BYTES never need ZIP64 sentinels.
            return Err(ExtractError::TooLarge);
        }

        let entry_count = usize::from(total_entries);
        if entry_count > MAX_ZIP_ENTRIES {
            return Err(ExtractError::BombDetected);
        }

        let cd_end = cd_offset
            .checked_add(cd_size)
            .ok_or(ExtractError::Malformed)?;
        if cd_end > eocd_pos {
            return Err(ExtractError::Malformed);
        }

        let mut entries = Vec::with_capacity(entry_count);
        let mut by_name = HashMap::with_capacity(entry_count);
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(entry_count);
        let mut declared_total_uncompressed = 0usize;
        let mut cursor = cd_offset;

        for _ in 0..entry_count {
            let header_end = cursor
                .checked_add(CDFH_FIXED_LEN)
                .ok_or(ExtractError::Malformed)?;
            if header_end > cd_end {
                return Err(ExtractError::Malformed);
            }
            if read_u32_le(bytes, cursor)? != CDFH_SIGNATURE {
                return Err(ExtractError::Malformed);
            }

            let flags = read_u16_le(bytes, cursor + 8)?;
            let compression_method = read_u16_le(bytes, cursor + 10)?;
            let crc32 = read_u32_le(bytes, cursor + 16)?;
            let compressed_size = read_u32_le(bytes, cursor + 20)? as usize;
            let uncompressed_size = read_u32_le(bytes, cursor + 24)? as usize;
            let name_len = usize::from(read_u16_le(bytes, cursor + 28)?);
            let extra_len = usize::from(read_u16_le(bytes, cursor + 30)?);
            let comment_len = usize::from(read_u16_le(bytes, cursor + 32)?);
            let disk_start = read_u16_le(bytes, cursor + 34)?;
            let external_attr = read_u32_le(bytes, cursor + 38)?;
            let local_header_offset = read_u32_le(bytes, cursor + 42)? as usize;

            if disk_start != 0 || (flags & 0x0001) != 0 {
                return Err(ExtractError::Malformed);
            }

            // Reject Unix symlinks stored in ZIP external attributes.
            if ((external_attr >> 16) & UNIX_FILE_TYPE_MASK) == UNIX_SYMLINK_MODE {
                return Err(ExtractError::UnsafeArchive);
            }

            let name_end = header_end
                .checked_add(name_len)
                .ok_or(ExtractError::Malformed)?;
            let next_cursor = name_end
                .checked_add(extra_len)
                .and_then(|v| v.checked_add(comment_len))
                .ok_or(ExtractError::Malformed)?;
            if next_cursor > cd_end {
                return Err(ExtractError::Malformed);
            }

            let raw_name = bytes
                .get(header_end..name_end)
                .ok_or(ExtractError::Malformed)?;
            let (name, is_dir) = validate_zip_entry_name(raw_name)?;

            if by_name.contains_key(&name) {
                return Err(ExtractError::UnsafeArchive);
            }

            if uncompressed_size > MAX_ZIP_ENTRY_UNCOMPRESSED_BYTES {
                return Err(ExtractError::BombDetected);
            }
            if uncompressed_size > ZIP_RATIO_FLOOR_BYTES
                && uncompressed_size
                    > compressed_size
                        .max(1)
                        .saturating_mul(MAX_ZIP_COMPRESSION_RATIO)
            {
                return Err(ExtractError::BombDetected);
            }
            declared_total_uncompressed =
                declared_total_uncompressed.saturating_add(uncompressed_size);
            if declared_total_uncompressed > MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES {
                return Err(ExtractError::BombDetected);
            }

            // Validate the corresponding Local File Header and compute the exact payload range.
            let lfh_fixed_end = local_header_offset
                .checked_add(LFH_FIXED_LEN)
                .ok_or(ExtractError::Malformed)?;
            if lfh_fixed_end > cd_offset {
                return Err(ExtractError::Malformed);
            }
            if read_u32_le(bytes, local_header_offset)? != LFH_SIGNATURE {
                return Err(ExtractError::Malformed);
            }
            let lfh_flags = read_u16_le(bytes, local_header_offset + 6)?;
            let lfh_method = read_u16_le(bytes, local_header_offset + 8)?;
            if (lfh_flags & 0x0001) != 0 || lfh_method != compression_method {
                return Err(ExtractError::Malformed);
            }
            let lfh_name_len = usize::from(read_u16_le(bytes, local_header_offset + 26)?);
            let lfh_extra_len = usize::from(read_u16_le(bytes, local_header_offset + 28)?);
            let data_start = lfh_fixed_end
                .checked_add(lfh_name_len)
                .and_then(|v| v.checked_add(lfh_extra_len))
                .ok_or(ExtractError::Malformed)?;
            let data_end = data_start
                .checked_add(compressed_size)
                .ok_or(ExtractError::Malformed)?;
            if data_end > cd_offset {
                return Err(ExtractError::Malformed);
            }

            spans.push((local_header_offset, data_end));

            let idx = entries.len();
            by_name.insert(name.clone(), idx);
            entries.push(ZipEntryMeta {
                name,
                is_dir,
                compression_method,
                crc32,
                compressed_size,
                uncompressed_size,
                data_start,
                data_end,
            });
            cursor = next_cursor;
        }

        // Defeat overlapping-entry ZIP bombs (e.g. multiple central-directory headers
        // pointing at the same or overlapping local payloads).
        spans.sort_unstable_by_key(|&(start, end)| (start, end));
        for pair in spans.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(ExtractError::UnsafeArchive);
            }
        }

        Ok(Self {
            bytes,
            entries,
            by_name,
            remaining_budget: MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES,
        })
    }

    /// Returns metadata for every non-directory entry in archive order.
    pub(super) fn file_names(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.name.as_str())
    }

    /// Returns `true` if the archive contains a non-directory entry with exact `name`.
    pub(super) fn contains(&self, name: &str) -> bool {
        self.by_name
            .get(name)
            .and_then(|&idx| self.entries.get(idx))
            .is_some_and(|e| !e.is_dir)
    }

    /// Decompresses and verifies entry `name`, charging its output against the shared
    /// archive decompression budget and enforcing per-entry size and ratio guards.
    pub(super) fn read_entry(&mut self, name: &str) -> Result<Vec<u8>, ExtractError> {
        let Some(&idx) = self.by_name.get(name) else {
            return Err(ExtractError::Malformed);
        };
        let entry = self
            .entries
            .get(idx)
            .ok_or(ExtractError::Malformed)?
            .clone();
        if entry.is_dir {
            return Err(ExtractError::Malformed);
        }

        let payload = self
            .bytes
            .get(entry.data_start..entry.data_end)
            .ok_or(ExtractError::Malformed)?;

        match entry.compression_method {
            COMPRESSION_STORED => {
                if payload.len() != entry.uncompressed_size {
                    return Err(ExtractError::Malformed);
                }
                if payload.len() > MAX_ZIP_ENTRY_UNCOMPRESSED_BYTES
                    || payload.len() > self.remaining_budget
                {
                    self.remaining_budget = 0;
                    return Err(ExtractError::BombDetected);
                }
                self.remaining_budget -= payload.len();
                let mut crc = Crc::new();
                crc.update(payload);
                if crc.sum() != entry.crc32 {
                    return Err(ExtractError::Malformed);
                }
                Ok(payload.to_vec())
            }
            COMPRESSION_DEFLATE => {
                let mut decoder = DeflateDecoder::new(payload);
                let mut out = Vec::with_capacity(entry.uncompressed_size.min(64 * 1024));
                let mut buf = [0u8; INFLATE_CHUNK_BYTES];
                let mut crc = Crc::new();
                let ratio_cap = entry
                    .compressed_size
                    .max(1)
                    .saturating_mul(MAX_ZIP_COMPRESSION_RATIO);

                loop {
                    let n = match decoder.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => return Err(ExtractError::Malformed),
                    };
                    let next_len = out.len().saturating_add(n);
                    if n > self.remaining_budget
                        || next_len > MAX_ZIP_ENTRY_UNCOMPRESSED_BYTES
                        || (next_len > ZIP_RATIO_FLOOR_BYTES && next_len > ratio_cap)
                    {
                        self.remaining_budget = 0;
                        return Err(ExtractError::BombDetected);
                    }
                    self.remaining_budget -= n;
                    crc.update(&buf[..n]);
                    out.extend_from_slice(&buf[..n]);
                }

                if out.len() != entry.uncompressed_size || crc.sum() != entry.crc32 {
                    return Err(ExtractError::Malformed);
                }
                Ok(out)
            }
            _ => Err(ExtractError::Malformed),
        }
    }
}

/// Validates a ZIP entry path and rejects traversal, absolute paths, backslashes,
/// Windows drive prefixes, empty segments, and control characters.
fn validate_zip_entry_name(raw: &[u8]) -> Result<(String, bool), ExtractError> {
    if raw.is_empty() || raw.len() > MAX_ENTRY_NAME_BYTES {
        return Err(ExtractError::UnsafeArchive);
    }
    let name = std::str::from_utf8(raw).map_err(|_| ExtractError::UnsafeArchive)?;
    if name.chars().any(char::is_control) || name.starts_with('/') || name.contains('\\') {
        return Err(ExtractError::UnsafeArchive);
    }
    let (trimmed, is_dir) = match name.strip_suffix('/') {
        Some(stripped) => (stripped, true),
        None => (name, false),
    };
    if trimmed.is_empty() {
        return Err(ExtractError::UnsafeArchive);
    }
    for (idx, seg) in trimmed.split('/').enumerate() {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ExtractError::UnsafeArchive);
        }
        if idx == 0 && seg.contains(':') {
            return Err(ExtractError::UnsafeArchive);
        }
    }
    Ok((trimmed.to_owned(), is_dir))
}

fn find_eocd(bytes: &[u8]) -> Option<usize> {
    let min_pos = bytes
        .len()
        .saturating_sub(EOCD_MIN_LEN + EOCD_MAX_COMMENT_LEN);
    let max_pos = bytes.len().checked_sub(EOCD_MIN_LEN)?;
    for pos in (min_pos..=max_pos).rev() {
        if read_u32_le(bytes, pos).ok() == Some(EOCD_SIGNATURE) {
            let comment_len = usize::from(read_u16_le(bytes, pos + 20).ok()?);
            if pos + EOCD_MIN_LEN + comment_len == bytes.len() {
                return Some(pos);
            }
        }
    }
    None
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, ExtractError> {
    let slice = bytes
        .get(offset..offset.checked_add(2).ok_or(ExtractError::Malformed)?)
        .ok_or(ExtractError::Malformed)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, ExtractError> {
    let slice = bytes
        .get(offset..offset.checked_add(4).ok_or(ExtractError::Malformed)?)
        .ok_or(ExtractError::Malformed)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[cfg(test)]
pub(super) mod test_helpers {
    use std::io::Write;

    use flate2::write::DeflateEncoder;
    use flate2::{Compression, Crc};

    /// Test builder for synthetic ZIP archives (both valid and adversarial).
    pub(crate) struct ZipBuilder {
        entries: Vec<BuiltEntry>,
    }

    struct BuiltEntry {
        name: Vec<u8>,
        method: u16,
        flags: u16,
        crc32: u32,
        compressed: Vec<u8>,
        uncompressed_size: u32,
        external_attr: u32,
        forced_local_offset: Option<u32>,
    }

    impl ZipBuilder {
        pub(crate) fn new() -> Self {
            Self {
                entries: Vec::new(),
            }
        }

        pub(crate) fn add_stored(mut self, name: &str, data: &[u8]) -> Self {
            let mut crc = Crc::new();
            crc.update(data);
            self.entries.push(BuiltEntry {
                name: name.as_bytes().to_vec(),
                method: 0,
                flags: 0,
                crc32: crc.sum(),
                compressed: data.to_vec(),
                uncompressed_size: u32::try_from(data.len()).expect("entry fits u32"),
                external_attr: 0o100_644 << 16,
                forced_local_offset: None,
            });
            self
        }

        pub(crate) fn add_deflated(mut self, name: &str, data: &[u8]) -> Self {
            let mut crc = Crc::new();
            crc.update(data);
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(data).expect("deflate write");
            let compressed = enc.finish().expect("deflate finish");
            self.entries.push(BuiltEntry {
                name: name.as_bytes().to_vec(),
                method: 8,
                flags: 0,
                crc32: crc.sum(),
                compressed,
                uncompressed_size: u32::try_from(data.len()).expect("entry fits u32"),
                external_attr: 0o100_644 << 16,
                forced_local_offset: None,
            });
            self
        }

        #[allow(clippy::too_many_arguments)]
        pub(crate) fn add_raw(
            mut self,
            name: &str,
            method: u16,
            flags: u16,
            crc32: u32,
            compressed: Vec<u8>,
            uncompressed_size: u32,
            external_attr: u32,
            forced_local_offset: Option<u32>,
        ) -> Self {
            self.entries.push(BuiltEntry {
                name: name.as_bytes().to_vec(),
                method,
                flags,
                crc32,
                compressed,
                uncompressed_size,
                external_attr,
                forced_local_offset,
            });
            self
        }

        pub(crate) fn finish(self) -> Vec<u8> {
            let mut out = Vec::new();
            let mut offsets = Vec::with_capacity(self.entries.len());

            for entry in &self.entries {
                if let Some(forced) = entry.forced_local_offset {
                    offsets.push(forced);
                    continue;
                }
                let local_offset = u32::try_from(out.len()).expect("offset fits u32");
                offsets.push(local_offset);
                // Local File Header (30 bytes)
                out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
                out.extend_from_slice(&20_u16.to_le_bytes());
                out.extend_from_slice(&entry.flags.to_le_bytes());
                out.extend_from_slice(&entry.method.to_le_bytes());
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&entry.crc32.to_le_bytes());
                out.extend_from_slice(
                    &u32::try_from(entry.compressed.len())
                        .expect("compressed fits u32")
                        .to_le_bytes(),
                );
                out.extend_from_slice(&entry.uncompressed_size.to_le_bytes());
                out.extend_from_slice(
                    &u16::try_from(entry.name.len())
                        .expect("name fits u16")
                        .to_le_bytes(),
                );
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&entry.name);
                out.extend_from_slice(&entry.compressed);
            }

            let cd_offset = u32::try_from(out.len()).expect("cd_offset fits u32");
            for (entry, &local_offset) in self.entries.iter().zip(&offsets) {
                // Central Directory File Header (46 bytes)
                out.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
                out.extend_from_slice(&((3_u16 << 8) | 20).to_le_bytes()); // Unix
                out.extend_from_slice(&20_u16.to_le_bytes());
                out.extend_from_slice(&entry.flags.to_le_bytes());
                out.extend_from_slice(&entry.method.to_le_bytes());
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&entry.crc32.to_le_bytes());
                out.extend_from_slice(
                    &u32::try_from(entry.compressed.len())
                        .expect("compressed fits u32")
                        .to_le_bytes(),
                );
                out.extend_from_slice(&entry.uncompressed_size.to_le_bytes());
                out.extend_from_slice(
                    &u16::try_from(entry.name.len())
                        .expect("name fits u16")
                        .to_le_bytes(),
                );
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&0_u16.to_le_bytes());
                out.extend_from_slice(&entry.external_attr.to_le_bytes());
                out.extend_from_slice(&local_offset.to_le_bytes());
                out.extend_from_slice(&entry.name);
            }

            let cd_size = u32::try_from(out.len()).expect("len") - cd_offset;
            let count = u16::try_from(self.entries.len()).expect("count fits u16");
            // End of Central Directory (22 bytes)
            out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::DeflateEncoder;
    use flate2::{Compression, Crc};

    use super::test_helpers::ZipBuilder;
    use super::*;

    #[test]
    fn reads_valid_stored_and_deflated_entries() {
        let zip = ZipBuilder::new()
            .add_stored("a.txt", b"hello stored")
            .add_deflated("dir/b.txt", b"hello deflated world")
            .finish();
        let mut archive = ZipArchive::open(&zip).expect("valid zip");
        assert_eq!(archive.read_entry("a.txt").expect("a"), b"hello stored");
        assert_eq!(
            archive.read_entry("dir/b.txt").expect("b"),
            b"hello deflated world"
        );
    }

    #[test]
    fn rejects_path_traversal_symlinks_duplicates_and_overlaps() {
        for bad_path in [
            "../evil.xml",
            "word/../../secret.xml",
            "/etc/passwd",
            "word\\document.xml",
            "C:secret.xml",
            "word//document.xml",
            "word/./document.xml",
        ] {
            let zip = ZipBuilder::new().add_stored(bad_path, b"x").finish();
            assert_eq!(
                ZipArchive::open(&zip).err(),
                Some(ExtractError::UnsafeArchive),
                "path {bad_path:?} must be rejected"
            );
        }

        // Unix symlink inside ZIP (S_IFLNK = 0o120000).
        let mut crc = Crc::new();
        crc.update(b"/etc/passwd");
        let symlink_zip = ZipBuilder::new()
            .add_raw(
                "word/document.xml",
                0,
                0,
                crc.sum(),
                b"/etc/passwd".to_vec(),
                11,
                0o120_777 << 16,
                None,
            )
            .finish();
        assert_eq!(
            ZipArchive::open(&symlink_zip).err(),
            Some(ExtractError::UnsafeArchive)
        );

        // Duplicate entry names.
        let dup_zip = ZipBuilder::new()
            .add_stored("word/document.xml", b"first")
            .add_stored("word/document.xml", b"second")
            .finish();
        assert_eq!(
            ZipArchive::open(&dup_zip).err(),
            Some(ExtractError::UnsafeArchive)
        );

        // Overlapping local header offsets (zbsm-style bomb).
        let mut crc2 = Crc::new();
        crc2.update(b"payload");
        let overlap_zip = ZipBuilder::new()
            .add_stored("a.xml", b"payload")
            .add_raw(
                "b.xml",
                0,
                0,
                crc2.sum(),
                b"payload".to_vec(),
                7,
                0o100_644 << 16,
                Some(0),
            )
            .finish();
        assert_eq!(
            ZipArchive::open(&overlap_zip).err(),
            Some(ExtractError::UnsafeArchive)
        );
    }

    #[test]
    fn rejects_zip_bombs_entry_count_ratio_forged_size_and_total_budget() {
        // 1. Excessive entry count (> MAX_ZIP_ENTRIES).
        let mut many = ZipBuilder::new();
        for i in 0..=(MAX_ZIP_ENTRIES) {
            many = many.add_stored(&format!("f{i}.txt"), b"x");
        }
        assert_eq!(
            ZipArchive::open(&many.finish()).err(),
            Some(ExtractError::BombDetected)
        );

        // 2. High compression ratio (> 100:1 above 64 KiB).
        let repetitive = vec![b'A'; 256 * 1024];
        let ratio_zip = ZipBuilder::new()
            .add_deflated("bomb.xml", &repetitive)
            .finish();
        assert_eq!(
            ZipArchive::open(&ratio_zip).err(),
            Some(ExtractError::BombDetected)
        );

        // 3. Forged header claiming small uncompressed_size while deflate stream expands > 64 KiB at > 100:1.
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&repetitive).expect("deflate");
        let compressed = enc.finish().expect("finish");
        let mut crc = Crc::new();
        crc.update(&repetitive);
        let forged_zip = ZipBuilder::new()
            .add_raw(
                "forged.xml",
                8,
                0,
                crc.sum(),
                compressed,
                128, // lie about uncompressed size!
                0o100_644 << 16,
                None,
            )
            .finish();
        let mut archive = ZipArchive::open(&forged_zip).expect("opens with forged header");
        assert_eq!(
            archive.read_entry("forged.xml"),
            Err(ExtractError::BombDetected)
        );

        // 4. Oversized compressed archive (> MAX_ARCHIVE_INPUT_BYTES) rejected as TooLarge.
        let chunk = vec![b'x'; 3 * 1024 * 1024];
        let total_zip = ZipBuilder::new()
            .add_stored("e1.txt", &chunk)
            .add_stored("e2.txt", &chunk)
            .add_stored("e3.txt", &chunk)
            .finish();
        assert_eq!(
            ZipArchive::open(&total_zip).err(),
            Some(ExtractError::TooLarge)
        );

        // 5. Cumulative uncompressed size exceeding MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES across
        //    low-ratio deflated entries (each < 4 MiB, ratio < 100:1, compressed < 8 MiB).
        let mut pseudo_random = Vec::with_capacity(3 * 1024 * 1024);
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..(3 * 1024 * 1024) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            pseudo_random.push((state & 0x0F) as u8);
        }
        let multi_declared_bomb = ZipBuilder::new()
            .add_deflated("e1.xml", &pseudo_random)
            .add_deflated("e2.xml", &pseudo_random)
            .add_deflated("e3.xml", &pseudo_random)
            .finish();
        assert!(multi_declared_bomb.len() < MAX_ARCHIVE_INPUT_BYTES);
        assert_eq!(
            ZipArchive::open(&multi_declared_bomb).err(),
            Some(ExtractError::BombDetected)
        );

        // 6. Forged third entry claiming 1 MiB uncompressed (declared total 7 MiB <= 8 MiB)
        //    hits the live streaming budget during read_entry.
        let mut enc3 = DeflateEncoder::new(Vec::new(), Compression::fast());
        enc3.write_all(&pseudo_random).expect("deflate");
        let comp3 = enc3.finish().expect("finish");
        let mut crc3 = Crc::new();
        crc3.update(&pseudo_random);
        let multi_forged_bomb = ZipBuilder::new()
            .add_deflated("e1.xml", &pseudo_random)
            .add_deflated("e2.xml", &pseudo_random)
            .add_raw(
                "e3.xml",
                8,
                0,
                crc3.sum(),
                comp3,
                1024 * 1024, // forged: actual is 3 MiB
                0o100_644 << 16,
                None,
            )
            .finish();
        let mut archive = ZipArchive::open(&multi_forged_bomb).expect("declared total under cap");
        assert_eq!(
            archive.read_entry("e1.xml").expect("e1").len(),
            3 * 1024 * 1024
        );
        assert_eq!(
            archive.read_entry("e2.xml").expect("e2").len(),
            3 * 1024 * 1024
        );
        assert_eq!(
            archive.read_entry("e3.xml"),
            Err(ExtractError::BombDetected)
        );
    }

    #[test]
    fn rejects_corrupt_crc_and_truncated_archives() {
        let mut zip = ZipBuilder::new()
            .add_stored("doc.xml", b"hello world")
            .finish();
        // Flip a byte inside the stored payload.
        let pos = zip
            .windows(b"hello world".len())
            .position(|w| w == b"hello world")
            .expect("payload");
        zip[pos] ^= 0xFF;
        let mut archive = ZipArchive::open(&zip).expect("header intact");
        assert_eq!(archive.read_entry("doc.xml"), Err(ExtractError::Malformed));

        // Truncated archive.
        assert_eq!(
            ZipArchive::open(&zip[..zip.len() / 2]).err(),
            Some(ExtractError::Malformed)
        );
    }
}
