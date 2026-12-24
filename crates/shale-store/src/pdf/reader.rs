//! The one way PDF code looks at the bytes of an untrusted file.
//!
//! A file of a few kilobytes can unpack to megabytes of white space and point at
//! it from a million places, so a limit on size alone does not limit the work.
//! A [`Reader`] therefore pays for each byte it looks at from a [`WorkMeter`], and
//! has no way to look without paying. When the meter is used up, every reader on
//! it behaves as if its data had ended, so all loops over the data end too.
//!
//! A slice that a reader hands out is paid for. Going over it again a fixed number
//! of times is fine. Keeping it and scanning it again later is not: make a new
//! reader for that.

use std::cell::Cell;
use std::ops::Range;

use super::{hex_nibble, is_pdf_delimiter, is_pdf_whitespace};

/// How often one pass over a file or a content stream may look at each byte, on
/// average. A normal pass needs at most about half of that. The limit only matters
/// for input that makes the pass go back again and again.
pub(super) const MAX_LOOKS_PER_BYTE: usize = 32;

/// Allowance of a pass over very little data.
const MIN_PASS_WORK_BYTES: usize = 4 * 1024;

/// An allowance of bytes that may be looked at.
#[derive(Debug)]
pub(super) struct WorkMeter {
    left: Cell<usize>,
    spent: Cell<usize>,
}

impl WorkMeter {
    pub(super) const fn new(allowance: usize) -> Self {
        Self {
            left: Cell::new(allowance),
            spent: Cell::new(0),
        }
    }

    /// Allowance for work that has to stay proportional to `len` bytes of input.
    pub(super) const fn for_pass_over(len: usize) -> Self {
        Self::new(
            len.saturating_mul(MAX_LOOKS_PER_BYTE)
                .saturating_add(MIN_PASS_WORK_BYTES),
        )
    }

    /// Pays for `bytes` of work, at least one. Returns `false` if nothing was left.
    pub(super) fn charge(&self, bytes: usize) -> bool {
        let left = self.left.get();
        // A refused request is a step as well, so a loop that keeps asking shows.
        let cost = if left == 0 { 1 } else { bytes.max(1) };
        self.left.set(left.saturating_sub(cost));
        self.spent.set(self.spent.get().saturating_add(cost));
        left > 0
    }

    /// Adds the steps paid by `other` to the count, without paying for them again.
    pub(super) fn count_steps_of(&self, other: &Self) {
        self.spent
            .set(self.spent.get().saturating_add(other.spent.get()));
    }

    /// The part of `bytes` that there is enough left to look at.
    pub(super) fn affordable<'b>(&self, bytes: &'b [u8]) -> &'b [u8] {
        &bytes[..bytes.len().min(self.left.get())]
    }

    pub(super) fn is_used_up(&self) -> bool {
        self.left.get() == 0
    }

    /// Number of steps so far, including refused ones.
    pub(super) fn spent(&self) -> usize {
        self.spent.get()
    }
}

/// A position in some bytes, which can only be looked at by paying for them.
#[derive(Debug, Clone)]
pub(super) struct Reader<'a, 'w> {
    bytes: &'a [u8],
    /// Never beyond the end of `bytes`.
    pos: usize,
    work: &'w WorkMeter,
}

impl<'a, 'w> Reader<'a, 'w> {
    pub(super) const fn new(bytes: &'a [u8], work: &'w WorkMeter) -> Self {
        Self {
            bytes,
            pos: 0,
            work,
        }
    }

    /// A reader for other bytes that pays from the same meter.
    pub(super) const fn over<'b>(&self, bytes: &'b [u8]) -> Reader<'b, 'w> {
        Reader::new(bytes, self.work)
    }

    /// The same position, paid for from another meter.
    pub(super) const fn paid_by<'v>(&self, work: &'v WorkMeter) -> Reader<'a, 'v> {
        Reader {
            bytes: self.bytes,
            pos: self.pos,
            work,
        }
    }

    pub(super) const fn len(&self) -> usize {
        self.bytes.len()
    }

    pub(super) const fn pos(&self) -> usize {
        self.pos
    }

    pub(super) fn set_pos(&mut self, pos: usize) {
        self.pos = pos.min(self.bytes.len());
    }

    pub(super) fn advance(&mut self, bytes: usize) {
        self.set_pos(self.pos.saturating_add(bytes));
    }

    /// The bytes between `start` and here, which have been looked at already.
    pub(super) fn since(&self, start: usize) -> &'a [u8] {
        self.bytes.get(start..self.pos).unwrap_or_default()
    }

    /// Whether data may look shorter than it is, because nothing is left to pay.
    pub(super) fn is_out_of_work(&self) -> bool {
        self.work.is_used_up()
    }

    /// The byte at an absolute position.
    pub(super) fn byte(&self, at: usize) -> Option<u8> {
        if !self.work.charge(1) {
            return None;
        }
        self.bytes.get(at).copied()
    }

    /// The bytes at an absolute range, if all of them exist.
    pub(super) fn range(&self, range: Range<usize>) -> Option<&'a [u8]> {
        let slice = self.bytes.get(range);
        let is_paid = self.work.charge(slice.map_or(1, <[u8]>::len));
        slice.filter(|_| is_paid)
    }

    /// Absolute position of the first `needle` that starts at or after `from`.
    pub(super) fn find(&self, from: usize, needle: &[u8]) -> Option<usize> {
        let rest = self.bytes.get(from..)?;
        let affordable = self.work.affordable(rest);
        let found = super::find_subslice(affordable, needle);
        self.work
            .charge(found.map_or(affordable.len(), |at| at + needle.len()));
        found.map(|at| from + at)
    }

    pub(super) fn peek(&self) -> Option<u8> {
        self.byte(self.pos)
    }

    /// Whether the next two bytes are both `b`, as in `<<`.
    pub(super) fn is_double(&self, b: u8) -> bool {
        self.peek() == Some(b) && self.byte(self.pos + 1) == Some(b)
    }

    /// Moves over the bytes that `accept` takes and returns them.
    ///
    /// Returns nothing if the allowance ends first, because half a number or name
    /// would be a wrong one.
    pub(super) fn take_while(&mut self, mut accept: impl FnMut(u8) -> bool) -> &'a [u8] {
        let rest = &self.bytes[self.pos..];
        let affordable = self.work.affordable(rest);
        // A plain loop, because unoptimised builds spend most of their time here.
        let mut len = 0usize;
        while len < affordable.len() && accept(affordable[len]) {
            len += 1;
        }
        if len < affordable.len() {
            self.work.charge(len + 1);
            self.pos += len;
            return &rest[..len];
        }
        self.work.charge(affordable.len());
        self.pos = self.bytes.len();
        if affordable.len() < rest.len() {
            return &[];
        }
        rest
    }

    /// Moves over white space and comments.
    pub(super) fn skip_blank(&mut self) {
        // Mostly there is nothing to skip.
        if self
            .peek()
            .is_some_and(|b| b != b'%' && !is_pdf_whitespace(b))
        {
            return;
        }
        let mut in_comment = false;
        self.take_while(|b| {
            if in_comment {
                in_comment = b != b'\n' && b != b'\r';
                return true;
            }
            in_comment = b == b'%';
            in_comment || is_pdf_whitespace(b)
        });
    }

    /// Reads up to the next white space or delimiter.
    pub(super) fn read_token(&mut self) -> &'a [u8] {
        self.take_while(|b| !is_pdf_whitespace(b) && !is_pdf_delimiter(b))
    }

    /// Reads a name if one starts here, and returns it without the slash.
    pub(super) fn read_name(&mut self) -> Option<&'a [u8]> {
        if self.peek() != Some(b'/') {
            return None;
        }
        self.advance(1);
        let name = self.read_token();
        (!self.is_out_of_work()).then_some(name)
    }

    /// Reads digits after optional white space.
    pub(super) fn read_unsigned(&mut self) -> Option<usize> {
        self.skip_blank();
        let digits = self.take_while(|b| b.is_ascii_digit());
        if digits.is_empty() {
            return None;
        }
        std::str::from_utf8(digits).ok()?.parse().ok()
    }

    /// Reads `N G R` and returns the object number. Does not move if there is none.
    pub(super) fn read_reference(&mut self) -> Option<u32> {
        let mut ahead = self.clone();
        let number = u32::try_from(ahead.read_unsigned()?).ok()?;
        ahead.read_unsigned()?;
        ahead.skip_blank();
        if ahead.peek() != Some(b'R') {
            return None;
        }
        ahead.advance(1);
        let ends_token = ahead
            .peek()
            .is_none_or(|b| is_pdf_whitespace(b) || is_pdf_delimiter(b));
        if !ends_token {
            return None;
        }
        self.pos = ahead.pos;
        Some(number)
    }

    /// Moves over a literal string `(...)`. Returns `false` if it does not end.
    pub(super) fn skip_literal(&mut self) -> bool {
        let mut depth = 0usize;
        let mut is_escaped = false;
        let mut is_closed = false;
        self.take_while(|b| {
            if is_closed {
                return false;
            }
            match b {
                _ if is_escaped => is_escaped = false,
                b'\\' => is_escaped = true,
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    is_closed = depth == 0;
                }
                _ => {}
            }
            true
        });
        is_closed
    }

    /// Reads a literal string `(...)`, resolving its escapes.
    pub(super) fn read_literal(&mut self) -> Vec<u8> {
        self.advance(1);
        let mut depth = 1usize;
        let mut raw = Vec::new();
        while let Some(b) = self.peek() {
            self.advance(1);
            match b {
                b'\\' => {
                    let Some(escaped) = self.peek() else { break };
                    self.advance(1);
                    match escaped {
                        b'n' => raw.push(b'\n'),
                        b'r' => raw.push(b'\r'),
                        b't' => raw.push(b'\t'),
                        b'b' => raw.push(0x08),
                        b'f' => raw.push(0x0C),
                        b'\r' => {
                            if self.peek() == Some(b'\n') {
                                self.advance(1);
                            }
                        }
                        b'\n' => {}
                        b'0'..=b'7' => {
                            let mut value = escaped - b'0';
                            for _ in 0..2 {
                                let Some(digit @ b'0'..=b'7') = self.peek() else {
                                    break;
                                };
                                value = value.wrapping_mul(8).wrapping_add(digit - b'0');
                                self.advance(1);
                            }
                            raw.push(value);
                        }
                        other => raw.push(other),
                    }
                }
                b'(' => {
                    depth += 1;
                    raw.push(b);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    raw.push(b);
                }
                b'\r' => {
                    // PDF 1.7 §7.3.4.2: an unescaped CR or CRLF inside a literal
                    // string counts as LF.
                    raw.push(b'\n');
                    if self.peek() == Some(b'\n') {
                        self.advance(1);
                    }
                }
                other => raw.push(other),
            }
        }
        raw
    }

    /// Moves over a hex string `<...>`. Returns `false` if it does not end.
    pub(super) fn skip_hex(&mut self) -> bool {
        self.take_while(|b| b != b'>');
        let is_closed = self.peek() == Some(b'>');
        self.advance(1);
        is_closed
    }

    /// Reads a hex string `<...>`, keeping at most `max_len` bytes.
    pub(super) fn read_hex(&mut self, max_len: usize) -> Vec<u8> {
        self.advance(1);
        let digits = self.take_while(|b| b != b'>');
        self.advance(1);
        let mut nibbles = digits.iter().filter_map(|&b| hex_nibble(b));
        let mut raw = Vec::new();
        while raw.len() < max_len
            && let Some(high) = nibbles.next()
        {
            // A missing last digit counts as zero.
            raw.push((high << 4) | nibbles.next().unwrap_or(0));
        }
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_look_is_paid_for_and_the_data_ends_with_the_allowance() {
        let blank = [b' '; 1000];
        let work = WorkMeter::new(2500);
        // The first byte is looked at twice.
        for expected in [1001, 2002, 2500] {
            Reader::new(&blank, &work).skip_blank();
            assert_eq!(work.spent(), expected);
        }
        assert!(work.is_used_up());

        // Nothing can be seen any more, and asking still counts as a step.
        let mut reader = Reader::new(b"/Name 1 0 R (x) <41>", &work);
        assert_eq!(reader.peek(), None);
        assert_eq!(reader.byte(3), None);
        assert_eq!(reader.range(0..2), None);
        assert_eq!(reader.find(0, b"1"), None);
        assert_eq!(reader.read_name(), None);
        assert_eq!(reader.clone().read_reference(), None);
        assert!(reader.read_token().is_empty());
        assert_eq!(reader.pos(), 20, "at the end");
        assert!(work.spent() > 2500 + 6);
    }

    #[test]
    fn a_token_cut_by_the_allowance_is_not_returned() {
        let work = WorkMeter::new(3);
        assert_eq!(Reader::new(b"12345", &work).read_unsigned(), None);
        let work = WorkMeter::new(3);
        assert_eq!(Reader::new(b"/Type1C", &work).read_name(), None);
    }

    #[test]
    fn strings_and_references_are_read_like_the_specification_says() {
        let work = WorkMeter::new(10_000);
        let read = |bytes: &[u8]| {
            let mut reader = Reader::new(bytes, &work);
            let raw = reader.read_literal();
            let mut skipped = Reader::new(bytes, &work);
            assert!(skipped.skip_literal());
            assert_eq!(skipped.pos(), reader.pos());
            raw
        };
        assert_eq!(read(b"(a(b)\\)\\101\\\r\nc\r\nd)e"), b"a(b))Ac\nd");
        assert!(!Reader::new(b"(a\\)", &work).skip_literal());
        assert_eq!(Reader::new(b"<4 1 5>", &work).read_hex(9), b"AP");
        assert_eq!(Reader::new(b"<414243>", &work).read_hex(2), b"AB");

        let mut reader = Reader::new(b" 7 %c\n 0 R/", &work);
        assert_eq!(reader.read_reference(), Some(7));
        assert_eq!(reader.pos(), 10);
        let mut number = Reader::new(b"7 0 Rx", &work);
        assert_eq!(number.read_reference(), None);
        assert_eq!(number.pos(), 0);
    }
}
