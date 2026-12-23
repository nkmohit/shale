//! Bounded parser for `/ToUnicode` CMaps (PDF 1.7 §9.10.3).
//!
//! Only the parts that carry mappings are read: `codespacerange`, `bfchar`, and
//! `bfrange`. Ranges are stored as ranges and never expanded, so `<0000> <FFFF>`
//! costs one entry. `usecmap` is not followed, so there is no recursion.

use std::collections::HashMap;

use super::{encodings::push_font_char, encodings::usable_char, parse_pdf_literal_raw};
use super::{hex_nibble, is_pdf_delimiter, is_pdf_whitespace, read_pdf_name};

/// Maximum codespace ranges kept from one CMap.
const MAX_CODESPACE_RANGES: usize = 16;

/// Maximum bytes in one mapping target (PDF allows 512; real ones are ligatures).
const MAX_TARGET_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CodespaceRange {
    len: usize,
    lo: [u8; 4],
    hi: [u8; 4],
}

impl CodespaceRange {
    fn contains(&self, code: &[u8]) -> bool {
        code.len() == self.len
            && code
                .iter()
                .zip(self.lo.iter().zip(&self.hi))
                .all(|(b, (lo, hi))| (lo..=hi).contains(&b))
    }
}

#[derive(Debug)]
struct MappedRange {
    lo: u32,
    hi: u32,
    /// Text for `lo`. Later codes add their offset to its last character.
    first: Box<str>,
}

/// Character code to Unicode mapping of one font.
#[derive(Debug, Default)]
pub(super) struct ToUnicodeMap {
    codespaces: Vec<CodespaceRange>,
    chars: HashMap<u32, Box<str>>,
    /// Sorted by `lo`.
    ranges: Vec<MappedRange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Codespace,
    Chars,
    Ranges,
}

enum Token<'a> {
    Hex(Vec<u8>),
    ArrayStart,
    ArrayEnd,
    Keyword(&'a [u8]),
    Other,
}

impl ToUnicodeMap {
    /// Parses a CMap, taking each stored mapping from `entries_left`.
    pub(super) fn parse(bytes: &[u8], entries_left: &mut usize) -> Self {
        let mut map = Self::default();
        let mut section = Section::None;
        let mut operands: Vec<Vec<u8>> = Vec::new();
        // Next code to map while inside the array form of a `bfrange` target.
        let mut array_codes: Option<(u32, u32)> = None;
        let mut pos = 0usize;

        while let Some(token) = next_token(bytes, &mut pos) {
            if *entries_left == 0 {
                break;
            }
            match token {
                Token::Keyword(word) => {
                    section = match word {
                        b"begincodespacerange" => Section::Codespace,
                        b"beginbfchar" => Section::Chars,
                        b"beginbfrange" => Section::Ranges,
                        _ => Section::None,
                    };
                    operands.clear();
                    array_codes = None;
                }
                Token::Hex(value) if section != Section::None => {
                    if let Some((next, last)) = array_codes {
                        if next <= last {
                            map.insert_char(next, &value, entries_left);
                            array_codes = next.checked_add(1).map(|next| (next, last));
                        }
                        continue;
                    }
                    operands.push(value);
                    match (section, operands.as_slice()) {
                        (Section::Codespace, [lo, hi]) => map.insert_codespace(lo, hi),
                        (Section::Chars, [code, target]) => {
                            if let Some(code) = code_value(code) {
                                map.insert_char(code, target, entries_left);
                            }
                        }
                        (Section::Ranges, [lo, hi, target]) => {
                            map.insert_range(lo, hi, target, entries_left);
                        }
                        _ => continue,
                    }
                    operands.clear();
                }
                Token::ArrayStart if section == Section::Ranges => {
                    if let [lo, hi] = operands.as_slice()
                        && let (Some(lo), Some(hi)) = (code_value(lo), code_value(hi))
                    {
                        array_codes = Some((lo, hi));
                    }
                    operands.clear();
                }
                Token::ArrayEnd => array_codes = None,
                Token::Hex(_) | Token::ArrayStart | Token::Other => {}
            }
        }
        map.ranges.sort_by_key(|range| range.lo);
        map
    }

    pub(super) fn is_empty(&self) -> bool {
        self.chars.is_empty() && self.ranges.is_empty()
    }

    /// Appends the text for `code`. Returns `false` if it has no usable mapping.
    pub(super) fn append(&self, code: u32, out: &mut String) -> bool {
        if let Some(text) = self.chars.get(&code) {
            text.chars().for_each(|ch| push_font_char(ch, out));
            return true;
        }
        let after = self.ranges.partition_point(|range| range.lo <= code);
        let Some(range) = after.checked_sub(1).and_then(|idx| self.ranges.get(idx)) else {
            return false;
        };
        let mut prefix = range.first.chars();
        let last = prefix
            .next_back()
            .and_then(|last| u32::from(last).checked_add(code - range.lo))
            .and_then(char::from_u32)
            .filter(|&ch| usable_char(ch));
        match last {
            Some(last) if code <= range.hi => {
                prefix.for_each(|ch| push_font_char(ch, out));
                push_font_char(last, out);
                true
            }
            _ => false,
        }
    }

    /// Length in bytes of the code at the start of `bytes`.
    pub(super) fn code_len(&self, bytes: &[u8]) -> usize {
        if self.codespaces.is_empty() {
            return 2;
        }
        (1..=4usize)
            .find(|&len| {
                bytes
                    .get(..len)
                    .is_some_and(|code| self.codespaces.iter().any(|range| range.contains(code)))
            })
            // Not a valid code: skip as many bytes as the shortest one has.
            .or_else(|| self.codespaces.iter().map(|range| range.len).min())
            .unwrap_or(2)
    }

    fn insert_codespace(&mut self, lo: &[u8], hi: &[u8]) {
        if lo.len() != hi.len()
            || !(1..=4).contains(&lo.len())
            || self.codespaces.len() >= MAX_CODESPACE_RANGES
        {
            return;
        }
        let mut range = CodespaceRange {
            len: lo.len(),
            lo: [0; 4],
            hi: [0; 4],
        };
        range.lo[..lo.len()].copy_from_slice(lo);
        range.hi[..hi.len()].copy_from_slice(hi);
        self.codespaces.push(range);
    }

    fn insert_char(&mut self, code: u32, target: &[u8], entries_left: &mut usize) {
        if let Some(text) = target_text(target)
            && text.chars().all(usable_char)
            && *entries_left > 0
        {
            *entries_left -= 1;
            self.chars.insert(code, text);
        }
    }

    fn insert_range(&mut self, lo: &[u8], hi: &[u8], target: &[u8], entries_left: &mut usize) {
        // The last character may only become usable after its offset is added
        // (`<00> <FF> <0000>` is common), so it is checked on lookup.
        if let (Some(lo), Some(hi), Some(first)) =
            (code_value(lo), code_value(hi), target_text(target))
            && lo <= hi
            && first.chars().rev().skip(1).all(usable_char)
            && *entries_left > 0
        {
            *entries_left -= 1;
            self.ranges.push(MappedRange { lo, hi, first });
        }
    }
}

fn code_value(bytes: &[u8]) -> Option<u32> {
    (1..=4).contains(&bytes.len()).then(|| {
        bytes
            .iter()
            .fold(0u32, |value, &b| (value << 8) | u32::from(b))
    })
}

/// Decodes a UTF-16BE mapping target. A single byte is accepted as U+00XX.
fn target_text(bytes: &[u8]) -> Option<Box<str>> {
    if let [byte] = bytes {
        return Some(char::from(*byte).to_string().into());
    }
    if bytes.is_empty() || bytes.len() > MAX_TARGET_BYTES || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_be_bytes);
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()
        .map(Into::into)
}

fn next_token<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<Token<'a>> {
    super::skip_pdf_ws_and_comments(bytes, pos);
    let start = *pos;
    let &b = bytes.get(start)?;
    Some(match b {
        b'<' if bytes.get(start + 1) == Some(&b'<') => {
            *pos += 2;
            Token::Other
        }
        b'<' => {
            let (raw, next) = read_code_string(bytes, start);
            *pos = next;
            Token::Hex(raw)
        }
        b'[' => {
            *pos += 1;
            Token::ArrayStart
        }
        b']' => {
            *pos += 1;
            Token::ArrayEnd
        }
        b'(' => {
            *pos = parse_pdf_literal_raw(bytes, start).1;
            Token::Other
        }
        b'/' => {
            *pos = read_pdf_name(bytes, start).1;
            Token::Other
        }
        _ if is_pdf_delimiter(b) => {
            *pos += 1;
            Token::Other
        }
        _ => {
            while bytes
                .get(*pos)
                .is_some_and(|&b| !is_pdf_whitespace(b) && !is_pdf_delimiter(b))
            {
                *pos += 1;
            }
            let word = &bytes[start..*pos];
            if b.is_ascii_digit() {
                Token::Other
            } else {
                Token::Keyword(word)
            }
        }
    })
}

/// Reads a hex string, keeping at most one byte more than any valid operand.
fn read_code_string(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut high: Option<u8> = None;
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        i += 1;
        if b == b'>' {
            break;
        }
        let Some(nibble) = hex_nibble(b) else {
            continue;
        };
        match high.take() {
            Some(hi) if out.len() <= MAX_TARGET_BYTES => out.push((hi << 4) | nibble),
            Some(_) => {}
            None => high = Some(nibble),
        }
    }
    if let Some(hi) = high {
        out.push(hi << 4);
    }
    (out, i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(map: &ToUnicodeMap, code: u32) -> Option<String> {
        let mut out = String::new();
        map.append(code, &mut out).then_some(out)
    }

    #[test]
    fn parses_chars_ranges_and_target_arrays() {
        let mut left = 100;
        let map = ToUnicodeMap::parse(
            b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
              /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
              1 begincodespacerange <0000> <FFFF> endcodespacerange\n\
              2 beginbfchar <0003> <0020> <0004> <D83DDE80> endbfchar\n\
              2 beginbfrange <0010><0012><0061>\n\
              <0020> <0021> [<00660069> <00E9>] endbfrange endcmap",
            &mut left,
        );
        assert_eq!(lookup(&map, 3).as_deref(), Some(" "));
        assert_eq!(lookup(&map, 4).as_deref(), Some("\u{1F680}"));
        assert_eq!(lookup(&map, 0x12).as_deref(), Some("c"));
        assert_eq!(lookup(&map, 0x13), None);
        assert_eq!(lookup(&map, 0x20).as_deref(), Some("fi"));
        assert_eq!(lookup(&map, 0x21).as_deref(), Some("\u{e9}"));
        assert_eq!(lookup(&map, 0x22), None);
        assert_eq!(map.code_len(&[0, 3]), 2);
        assert_eq!(left, 95);
    }

    #[test]
    fn mixed_width_codespaces_split_codes_per_byte() {
        let map = ToUnicodeMap::parse(
            b"begincodespacerange <00> <80> <8140> <9FFC> endcodespacerange",
            &mut 10,
        );
        assert_eq!(map.code_len(&[0x41, 0x42]), 1);
        assert_eq!(map.code_len(&[0x81, 0x40]), 2);
        assert_eq!(map.code_len(&[0xFF, 0x00]), 1);
    }

    #[test]
    fn hostile_input_is_bounded_and_unusable_targets_are_rejected() {
        // A range over every code costs one entry and cannot overflow.
        let mut left = 10;
        let map = ToUnicodeMap::parse(
            b"beginbfrange <00000000> <FFFFFFFF> <0041> endbfrange",
            &mut left,
        );
        assert_eq!(left, 9);
        assert_eq!(lookup(&map, 0).as_deref(), Some("A"));
        assert_eq!(lookup(&map, u32::MAX), None);

        // Entry allowance, oversized targets, reversed ranges, and nested arrays.
        let mut left = 3;
        let many = "beginbfchar ".to_owned() + &"<01> <0041> ".repeat(1000);
        ToUnicodeMap::parse(many.as_bytes(), &mut left);
        assert_eq!(left, 0);
        let long = format!("beginbfchar <01> <{}> endbfchar", "0041".repeat(500));
        assert!(ToUnicodeMap::parse(long.as_bytes(), &mut 10).is_empty());
        let odd = b"beginbfrange <09> <01> <0041> <01> <02> [[[[<0041>]]]] endbfrange";
        ToUnicodeMap::parse(odd, &mut 10);

        // NUL, U+FFFD, private use, and lone surrogates are not text.
        for target in ["0000", "FFFD", "E001", "D800"] {
            let cmap = format!("beginbfchar <01> <{target}> endbfchar");
            let map = ToUnicodeMap::parse(cmap.as_bytes(), &mut 10);
            assert_eq!(lookup(&map, 1), None, "{target}");
        }
    }
}
