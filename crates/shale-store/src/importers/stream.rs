//! Streaming input readers enforcing byte size, UTF-8 validity, and JSON nesting depth.

use std::io::Read;

use crate::error::{StoreError, StoreResult};

pub(super) fn read_prefix_up_to<R: Read>(reader: &mut R, limit: usize) -> StoreResult<Vec<u8>> {
    let mut buf = Vec::with_capacity(limit.min(64 * 1024));
    read_append_up_to(reader, &mut buf, limit)?;
    Ok(buf)
}

pub(super) fn read_append_up_to<R: Read>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> StoreResult<usize> {
    if limit == 0 {
        return Ok(0);
    }
    let before = buf.len();
    let mut limited = reader.take(limit as u64);
    limited.read_to_end(buf)?;
    Ok(buf.len() - before)
}

fn utf8_char_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if (0xC2..=0xDF).contains(&first) {
        2
    } else if (0xE0..=0xEF).contains(&first) {
        3
    } else if (0xF0..=0xF4).contains(&first) {
        4
    } else {
        1
    }
}

/// Streaming [`Read`] adapter that incrementally enforces byte-size limits,
/// UTF-8 validity, and JSON container nesting depth without buffering the full
/// export in RAM.
pub(super) struct BoundedJsonReader<R> {
    inner: R,
    bytes_read: usize,
    max_bytes: usize,
    max_depth: Option<usize>,
    in_string: bool,
    escaped: bool,
    depth: usize,
    validate_utf8: bool,
    utf8_pending: [u8; 4],
    utf8_pending_len: usize,
    error: Option<StoreError>,
}

impl<R> BoundedJsonReader<R> {
    pub(super) fn new(
        inner: R,
        initial_bytes_read: usize,
        max_bytes: usize,
        max_depth: Option<usize>,
        validate_utf8: bool,
    ) -> Self {
        Self {
            inner,
            bytes_read: initial_bytes_read,
            max_bytes,
            max_depth,
            in_string: false,
            escaped: false,
            depth: 0,
            validate_utf8,
            utf8_pending: [0; 4],
            utf8_pending_len: 0,
            error: None,
        }
    }

    pub(super) fn take_error(&mut self) -> Option<StoreError> {
        self.error.take()
    }

    fn check_utf8_chunk(&mut self, chunk: &[u8]) -> Result<(), ()> {
        let mut offset = 0usize;
        if self.utf8_pending_len > 0 {
            let expected = utf8_char_width(self.utf8_pending[0]);
            let needed = expected.saturating_sub(self.utf8_pending_len);
            let take = needed.min(chunk.len());
            self.utf8_pending[self.utf8_pending_len..self.utf8_pending_len + take]
                .copy_from_slice(&chunk[..take]);
            self.utf8_pending_len += take;
            offset = take;

            if take < needed {
                if let Err(e) = std::str::from_utf8(&self.utf8_pending[..self.utf8_pending_len])
                    && e.error_len().is_some()
                {
                    self.error = Some(StoreError::Import(format!(
                        "import input is not valid UTF-8: {e}"
                    )));
                    return Err(());
                }
                return Ok(());
            }

            if let Err(e) = std::str::from_utf8(&self.utf8_pending[..self.utf8_pending_len]) {
                self.error = Some(StoreError::Import(format!(
                    "import input is not valid UTF-8: {e}"
                )));
                return Err(());
            }
            self.utf8_pending_len = 0;
        }

        let rest = &chunk[offset..];
        if let Err(e) = std::str::from_utf8(rest) {
            if e.error_len().is_none() {
                let rem = &rest[e.valid_up_to()..];
                self.utf8_pending[..rem.len()].copy_from_slice(rem);
                self.utf8_pending_len = rem.len();
            } else {
                self.error = Some(StoreError::Import(format!(
                    "import input is not valid UTF-8: {e}"
                )));
                return Err(());
            }
        }
        Ok(())
    }

    fn check_depth_chunk(&mut self, chunk: &[u8], max_depth: usize) -> Result<(), ()> {
        for &b in chunk {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if b == b'\\' {
                    self.escaped = true;
                } else if b == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            match b {
                b'"' => self.in_string = true,
                b'{' | b'[' => {
                    self.depth = self.depth.saturating_add(1);
                    if self.depth > max_depth {
                        self.error = Some(StoreError::Import(format!(
                            "JSON nesting depth exceeds maximum allowed limit of {max_depth}"
                        )));
                        return Err(());
                    }
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for BoundedJsonReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.error.is_some() {
            return Err(std::io::Error::other("import stream aborted"));
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            if self.validate_utf8 && self.utf8_pending_len > 0 {
                self.error = Some(StoreError::Import(
                    "import input is not valid UTF-8: unexpected end of input".to_owned(),
                ));
                return Err(std::io::Error::other("invalid utf-8"));
            }
            return Ok(0);
        }

        self.bytes_read = self.bytes_read.saturating_add(n);
        if self.bytes_read > self.max_bytes {
            self.error = Some(StoreError::Import(format!(
                "input stream exceeds maximum allowed limit of {} bytes",
                self.max_bytes
            )));
            return Err(std::io::Error::other("max bytes exceeded"));
        }

        let chunk = &buf[..n];
        if self.validate_utf8 && self.check_utf8_chunk(chunk).is_err() {
            return Err(std::io::Error::other("invalid utf-8"));
        }
        if let Some(max_depth) = self.max_depth
            && self.check_depth_chunk(chunk, max_depth).is_err()
        {
            return Err(std::io::Error::other("max json depth exceeded"));
        }
        Ok(n)
    }
}
