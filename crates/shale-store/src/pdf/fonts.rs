//! Turns the character codes of show-text operators into Unicode, using the
//! selected font's `/ToUnicode` map or `/Encoding` (PDF 1.7 §9.10).

use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

use super::cmap::ToUnicodeMap;
use super::document::{Document, entry, read_stream_body, unescape_name};
use super::encodings::{BaseEncoding, glyph_name_text, push_font_char, usable_char};
use super::reader::{Reader, WorkMeter};
use super::type1c;
use super::{StreamFilter, decode_pdf_string_bytes, find_subslice, inflate_prefix};

/// Maximum distinct fonts decoded per document. Later ones count as undecodable.
const MAX_FONTS: usize = 2048;

/// Maximum decoded size of one `/ToUnicode` stream.
const MAX_CMAP_BYTES: usize = 2 * 1024 * 1024;

/// Maximum `/ToUnicode` mappings stored across a whole document.
const MAX_CMAP_ENTRIES: usize = 256 * 1024;

/// Maximum glyph width entries stored across a whole document.
const MAX_WIDTH_ENTRIES: usize = 256 * 1024;

/// Highest character code or CID that a font can have.
const MAX_CHAR_CODE: u32 = 0xFFFF;

/// How much of an embedded font program is searched for its encoding, which comes
/// near the start. This is outside the shared inflate budget, because documents
/// with a copy of each font per page would use it up. [`MAX_FONTS`] bounds it.
const MAX_FONT_HEADER_BYTES: usize = 8 * 1024;

/// `/Flags` bits of a font descriptor (PDF 1.7 table 123).
const FLAG_SYMBOLIC: usize = 1 << 2;
const FLAG_NONSYMBOLIC: usize = 1 << 5;

/// How much shown text could and could not be decoded, in characters.
/// Whitespace is not counted.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct DecodeStats {
    pub(super) decoded: usize,
    pub(super) undecodable: usize,
}

/// How far showing a string moves the text position, before scaling.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Advance {
    /// Sum of glyph widths in ems, or `None` if the font does not give them.
    pub(super) width: Option<f64>,
    pub(super) codes: usize,
    /// Single-byte codes 32, to which word spacing applies.
    pub(super) spaces: usize,
}

/// Glyph widths in ems. They are only needed to tell a kerning adjustment from
/// a word gap when a producer positions the pieces of a word one by one.
#[derive(Debug)]
struct Widths {
    /// `(first code, last code, width)`, sorted by first code.
    ranges: Vec<(u32, u32, f64)>,
    default: f64,
}

impl Widths {
    fn get(&self, code: u32) -> f64 {
        let after = self.ranges.partition_point(|&(first, _, _)| first <= code);
        after
            .checked_sub(1)
            .and_then(|idx| self.ranges.get(idx))
            .filter(|&&(_, last, _)| code <= last)
            .map_or(self.default, |&(_, _, width)| width)
    }
}

/// Handle to a font held by a [`FontResolver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FontId(usize);

#[derive(Debug)]
enum Font {
    /// The file defines no fonts at all, so strings are read as plain text.
    PlainText,
    /// Nothing says what the codes mean. `code_len` is their width in bytes.
    Undecodable { code_len: usize },
    /// One byte per character. Codes missing from `to_unicode` use `glyphs`.
    Simple {
        to_unicode: Option<ToUnicodeMap>,
        /// Text for each of the 256 codes. Empty means unknown.
        glyphs: Vec<Box<str>>,
        widths: Option<Widths>,
    },
    /// Multi-byte codes.
    Composite {
        to_unicode: ToUnicodeMap,
        two_byte_codes: bool,
        widths: Option<Widths>,
    },
    /// Codes that already are UTF-16BE.
    Utf16,
}

type FontMap<'a> = HashMap<Vec<u8>, &'a [u8]>;

#[derive(Debug)]
pub(super) struct FontResolver<'a> {
    doc: &'a Document<'a>,
    fonts: Vec<Font>,
    /// Both caches are keyed by the address of the parsed value, which is
    /// unique and stable because all values borrow from the same buffers.
    /// A font is listed under its dictionary and under the references to it.
    font_by_value: HashMap<usize, FontId>,
    map_by_resources: HashMap<usize, Rc<FontMap<'a>>>,
    cmap_entries_left: usize,
    width_entries_left: usize,
}

const PLAIN_TEXT: FontId = FontId(0);
const UNDECODABLE: FontId = FontId(1);

impl<'a> FontResolver<'a> {
    pub(super) fn new(doc: &'a Document<'a>) -> Self {
        Self {
            doc,
            fonts: Vec::from([Font::PlainText, Font::Undecodable { code_len: 1 }]),
            font_by_value: HashMap::new(),
            map_by_resources: HashMap::new(),
            cmap_entries_left: MAX_CMAP_ENTRIES,
            width_entries_left: MAX_WIDTH_ENTRIES,
        }
    }

    /// Font for text shown before any font is selected, or with an unknown name.
    pub(super) fn unknown_font(&self) -> FontId {
        if self.doc.defines_fonts() {
            UNDECODABLE
        } else {
            PLAIN_TEXT
        }
    }

    /// Looks up the font that `name` selects under `resources`.
    pub(super) fn select(
        &mut self,
        resources: Option<&'a [u8]>,
        name: &[u8],
        inflate_budget: &mut usize,
    ) -> FontId {
        let Some(listed) = resources
            .map(|resources| self.font_map(resources))
            .and_then(|map| map.get(unescape_name(name).as_ref()).copied())
        else {
            return self.unknown_font();
        };
        // Content can select the same font a million times, so nothing but this
        // lookup may happen each time.
        let listed_key = listed.as_ptr() as usize;
        if let Some(&id) = self.font_by_value.get(&listed_key) {
            return id;
        }
        let Some(value) = self.doc.resolve(listed) else {
            let id = self.unknown_font();
            self.font_by_value.insert(listed_key, id);
            return id;
        };
        let key = value.as_ptr() as usize;
        let id = match self.font_by_value.get(&key) {
            Some(&id) => id,
            None if self.fonts.len() >= MAX_FONTS => UNDECODABLE,
            None => {
                let font = self
                    .load_font(value, inflate_budget)
                    // A font that was read only in part would give wrong text.
                    .filter(|_| !self.doc.is_out_of_work())
                    .unwrap_or(Font::Undecodable { code_len: 1 });
                self.fonts.push(font);
                FontId(self.fonts.len() - 1)
            }
        };
        self.font_by_value.insert(key, id);
        self.font_by_value.insert(listed_key, id);
        id
    }

    /// Appends the text of one string operand to `out`, up to `max_len` bytes.
    ///
    /// Undecodable codes are counted and leave a single space, so the words on
    /// either side do not run together. A short code can stand for many characters,
    /// so the output is paid for from `work`.
    pub(super) fn decode(
        &self,
        id: FontId,
        raw: &[u8],
        out: &mut String,
        max_len: usize,
        stats: &mut DecodeStats,
        work: &WorkMeter,
    ) -> Advance {
        let mut advance = Advance::default();
        let start = out.len();
        let mut missing = 0usize;
        let mut note_missing = |out: &mut String| {
            missing += 1;
            if out
                .chars()
                .next_back()
                .is_some_and(|ch| !ch.is_whitespace())
            {
                out.push(' ');
            }
        };

        match &self.fonts[id.0] {
            Font::PlainText => push_bounded(&decode_pdf_string_bytes(raw), out, max_len),
            Font::Undecodable { code_len } => {
                if !raw.is_empty() {
                    note_missing(out);
                    missing = raw.len().div_ceil(*code_len);
                }
            }
            Font::Simple {
                to_unicode: None, ..
            } if raw.starts_with(&[0xFE, 0xFF]) || raw.starts_with(&[0xEF, 0xBB, 0xBF]) => {
                // Not valid for shown text, but some generators write it anyway.
                push_bounded(&decode_pdf_string_bytes(raw), out, max_len);
            }
            Font::Simple {
                to_unicode,
                glyphs,
                widths,
            } => {
                advance.codes = raw.len();
                advance.spaces = raw.iter().filter(|&&code| code == b' ').count();
                advance.width = widths
                    .as_ref()
                    .map(|widths| raw.iter().map(|&code| widths.get(code.into())).sum());
                for &code in raw {
                    if out.len() >= max_len {
                        break;
                    }
                    let mapped = to_unicode
                        .as_ref()
                        .is_some_and(|map| map.append(u32::from(code), out));
                    if mapped {
                        continue;
                    }
                    match glyphs
                        .get(usize::from(code))
                        .filter(|text| !text.is_empty())
                    {
                        Some(text) => text.chars().for_each(|ch| push_font_char(ch, out)),
                        None if code.is_ascii_whitespace() => out.push(' '),
                        None => note_missing(out),
                    }
                }
            }
            Font::Composite {
                to_unicode,
                two_byte_codes,
                widths,
            } => {
                advance.width = widths.as_ref().map(|_| 0.0);
                let mut rest = raw;
                while !rest.is_empty() && out.len() < max_len {
                    let len = if *two_byte_codes {
                        2
                    } else {
                        to_unicode.code_len(rest)
                    };
                    let (code, after) = rest.split_at(len.clamp(1, rest.len()));
                    rest = after;
                    let value = code
                        .iter()
                        .fold(0u32, |value, &b| (value << 8) | u32::from(b));
                    advance.codes += 1;
                    if let (Some(total), Some(widths)) = (&mut advance.width, widths) {
                        *total += widths.get(value);
                    }
                    if code.len() != len || !to_unicode.append(value, out) {
                        note_missing(out);
                    }
                }
            }
            Font::Utf16 => {
                let units = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_be_bytes);
                for decoded in char::decode_utf16(units) {
                    if out.len() >= max_len {
                        break;
                    }
                    match decoded {
                        Ok(ch) if usable_char(ch) => push_font_char(ch, out),
                        _ => note_missing(out),
                    }
                }
            }
        }

        work.charge(raw.len() + (out.len() - start));
        let shown = out[start..]
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .count();
        stats.decoded = stats.decoded.saturating_add(shown);
        stats.undecodable = stats.undecodable.saturating_add(missing);
        advance
    }

    fn font_map(&mut self, resources: &'a [u8]) -> Rc<FontMap<'a>> {
        let key = resources.as_ptr() as usize;
        if let Some(map) = self.map_by_resources.get(&key) {
            return Rc::clone(map);
        }
        let fonts = entry(&self.doc.dict(resources), b"Font")
            .map(|value| self.doc.dict(value))
            .unwrap_or_default();
        let map: Rc<FontMap<'a>> = Rc::new(
            fonts
                .into_iter()
                .map(|(name, value)| (unescape_name(name).into_owned(), value))
                .collect(),
        );
        self.map_by_resources.insert(key, Rc::clone(&map));
        map
    }

    fn load_font(&mut self, value: &'a [u8], inflate_budget: &mut usize) -> Option<Font> {
        let dict = self.doc.dict(value);
        let subtype = self.doc.name_entry(&dict, b"Subtype")?;
        let encoding = entry(&dict, b"Encoding");
        let encoding_name = encoding.and_then(|value| self.doc.name(value));
        let to_unicode = entry(&dict, b"ToUnicode");

        if subtype == b"Type0" {
            // Some producers write the name of an identity CMap here instead of a
            // stream, meaning that the codes are already Unicode.
            let codes_are_unicode = to_unicode
                .and_then(|value| self.doc.name(value))
                .is_some_and(|name| name.starts_with(b"Identity"));
            if codes_are_unicode {
                return Some(Font::Utf16);
            }
            if let Some(map) = to_unicode.and_then(|v| self.load_cmap(v, inflate_budget)) {
                // Widths are listed by CID, which equals the code only here.
                let widths = (encoding_name == Some(b"Identity-H"))
                    .then(|| self.composite_widths(&dict))
                    .flatten();
                return Some(Font::Composite {
                    widths,
                    to_unicode: map,
                    two_byte_codes: encoding_name
                        .is_some_and(|name| name.starts_with(b"Identity") || is_utf16_cmap(name)),
                });
            }
            return Some(if encoding_name.is_some_and(is_utf16_cmap) {
                Font::Utf16
            } else {
                Font::Undecodable { code_len: 2 }
            });
        }

        let to_unicode = to_unicode.and_then(|v| self.load_cmap(v, inflate_budget));
        let glyphs = self.simple_glyphs(&dict, subtype, encoding);
        if to_unicode.is_none() && glyphs.iter().all(|text| text.is_empty()) {
            return None;
        }
        let widths = self.simple_widths(&dict, subtype);
        Some(Font::Simple {
            to_unicode,
            glyphs,
            widths,
        })
    }

    /// Reads a character code. Larger numbers are refused, because counting up
    /// from them could overflow.
    fn char_code(&self, value: &'a [u8]) -> Option<u32> {
        u32::try_from(self.doc.unsigned(value)?)
            .ok()
            .filter(|&code| code <= MAX_CHAR_CODE)
    }

    fn take_width_entries(&mut self, wanted: usize) -> usize {
        let taken = wanted.min(self.width_entries_left);
        self.width_entries_left -= taken;
        taken
    }

    fn simple_widths(&mut self, dict: &[(&'a [u8], &'a [u8])], subtype: &[u8]) -> Option<Widths> {
        let items = self.doc.array(entry(dict, b"Widths")?)?;
        let first = self.char_code(entry(dict, b"FirstChar")?)?;
        // Type 3 glyphs have their own coordinate system; others use 1/1000 em.
        let scale = if subtype == b"Type3" {
            let matrix = self.doc.array(entry(dict, b"FontMatrix")?)?;
            self.doc.number(matrix.first()?)?
        } else {
            0.001
        };
        let count = self.take_width_entries(items.len().min(256));
        let ranges = (first..)
            .zip(&items[..count])
            .map(|(code, item)| (code, code, self.doc.number(item).unwrap_or(0.0) * scale))
            .collect();
        Some(Widths {
            ranges,
            default: 0.0,
        })
    }

    /// Reads `/W` and `/DW` of the descendant font (PDF 1.7 §9.7.4.3).
    fn composite_widths(&mut self, dict: &[(&'a [u8], &'a [u8])]) -> Option<Widths> {
        let descendants = self.doc.array(entry(dict, b"DescendantFonts")?)?;
        let descendant = self.doc.dict(descendants.first()?);
        let default = entry(&descendant, b"DW")
            .and_then(|value| self.doc.number(value))
            .unwrap_or(1000.0)
            * 0.001;
        let items = entry(&descendant, b"W")
            .and_then(|value| self.doc.array(value))
            .unwrap_or_default();

        // Either `first [w1 w2 ...]` or `first last w`.
        let mut ranges = Vec::new();
        let mut rest = items.as_slice();
        while let [first, second, tail @ ..] = rest {
            let Some(first) = self.char_code(first) else {
                break;
            };
            if let Some(list) = self.doc.array(second) {
                let count = self.take_width_entries(list.len());
                ranges.extend((first..).zip(&list[..count]).map(|(code, item)| {
                    (code, code, self.doc.number(item).unwrap_or(0.0) * 0.001)
                }));
                rest = tail;
            } else if let ([width, tail @ ..], Some(last)) = (
                tail,
                self.doc
                    .unsigned(second)
                    .and_then(|n| u32::try_from(n).ok()),
            ) {
                if self.take_width_entries(1) == 1 {
                    ranges.push((first, last, self.doc.number(width).unwrap_or(0.0) * 0.001));
                }
                rest = tail;
            } else {
                break;
            }
        }
        ranges.sort_by_key(|&(first, _, _)| first);
        Some(Widths { ranges, default })
    }

    fn load_cmap(&mut self, value: &'a [u8], inflate_budget: &mut usize) -> Option<ToUnicodeMap> {
        let record = self.doc.stream(self.doc.stream_index(value)?)?;
        // Many fonts can name the same stream, and a long one can unpack to little,
        // so the packed size is paid for as well.
        let work = self.doc.work();
        if !work.charge(record.body.len()) {
            return None;
        }
        let body = read_stream_body(record, MAX_CMAP_BYTES, inflate_budget).ok()?;
        let map = ToUnicodeMap::parse(Reader::new(&body, work), &mut self.cmap_entries_left);
        (!map.is_empty()).then_some(map)
    }

    /// Builds the code table of a simple font from `/Encoding`, `/Differences`,
    /// and, where those are silent, the font's built-in encoding.
    fn simple_glyphs(
        &self,
        dict: &[(&'a [u8], &'a [u8])],
        subtype: &[u8],
        encoding: Option<&'a [u8]>,
    ) -> Vec<Box<str>> {
        let encoding_dict = encoding
            .map(|value| self.doc.dict(value))
            .unwrap_or_default();
        let named = encoding
            .and_then(|value| self.doc.name(value))
            .or_else(|| self.doc.name_entry(&encoding_dict, b"BaseEncoding"))
            .and_then(BaseEncoding::from_name);
        let mut glyphs = match named {
            Some(base) => encoding_glyphs(base),
            None => self.built_in_glyphs(dict, subtype),
        };

        let differences = entry(&encoding_dict, b"Differences")
            .and_then(|value| self.doc.array(value))
            .unwrap_or_default();
        let mut code = 0usize;
        for item in differences {
            if let Some(name) = self.doc.name(item) {
                if let Some(slot) = glyphs.get_mut(code) {
                    // An unknown name still replaces the base glyph: what is
                    // drawn is no longer the base character.
                    let name = unescape_name(name);
                    *slot = glyph_name_text(&name)
                        .or_else(|| {
                            (subtype == b"Type3")
                                .then(|| bitmap_glyph_text(&name, code))
                                .flatten()
                        })
                        .unwrap_or_default()
                        .into();
                }
                code = code.saturating_add(1);
            } else if let Some(next) = self.doc.unsigned(item) {
                code = next;
            }
        }
        glyphs
    }

    /// Decoded start of the font program under `key` of a font descriptor.
    fn font_program_header(
        &self,
        descriptor: &[(&'a [u8], &'a [u8])],
        key: &[u8],
    ) -> Option<Cow<'a, [u8]>> {
        let idx = self.doc.stream_index(entry(descriptor, key)?)?;
        let record = self.doc.stream(idx)?;
        match record.info.filter {
            StreamFilter::None => {
                let len = record.body.len().min(MAX_FONT_HEADER_BYTES);
                Some(Cow::Borrowed(&record.body[..len]))
            }
            StreamFilter::FlateDecode => Some(Cow::Owned(inflate_prefix(
                record.body,
                MAX_FONT_HEADER_BYTES,
                self.doc.work(),
            ))),
            StreamFilter::Unsupported => None,
        }
    }

    fn built_in_glyphs(&self, dict: &[(&'a [u8], &'a [u8])], subtype: &[u8]) -> Vec<Box<str>> {
        let unknown = || vec![Box::<str>::default(); 256];
        if subtype == b"Type3" {
            return unknown();
        }
        let Some(descriptor) = entry(dict, b"FontDescriptor").map(|value| self.doc.dict(value))
        else {
            // One of the standard 14 fonts. All but these two use StandardEncoding.
            let name = self.doc.name_entry(dict, b"BaseFont").unwrap_or_default();
            let is_pictorial = [&b"Symbol"[..], b"ZapfDingbats"]
                .iter()
                .any(|pictorial| find_subslice(name, pictorial).is_some());
            return if is_pictorial {
                unknown()
            } else {
                encoding_glyphs(BaseEncoding::Standard)
            };
        };

        // TeX and Ghostscript output names no encoding and relies on the embedded
        // font program.
        let work = self.doc.work();
        if let Some(glyphs) = self
            .font_program_header(&descriptor, b"FontFile")
            .and_then(|header| type1_glyphs(Reader::new(&header, work)))
            .or_else(|| {
                let header = self.font_program_header(&descriptor, b"FontFile3")?;
                type1c::built_in_glyphs(&Reader::new(&header, work))
            })
        {
            return glyphs;
        }

        let flags = entry(&descriptor, b"Flags")
            .and_then(|value| self.doc.unsigned(value))
            .unwrap_or(FLAG_SYMBOLIC);
        if flags & FLAG_NONSYMBOLIC != 0 && flags & FLAG_SYMBOLIC == 0 {
            encoding_glyphs(BaseEncoding::Standard)
        } else {
            unknown()
        }
    }
}

/// Text of a glyph that pdfTeX named after its own code, such as `/a84` for `T`.
///
/// Bitmap TeX fonts have no other names. Their codes match ASCII in this range.
fn bitmap_glyph_text(name: &[u8], code: usize) -> Option<String> {
    let ascii = u8::try_from(code)
        .ok()
        .filter(|code| (32..=126).contains(code))?;
    (name == format!("a{code}").as_bytes()).then(|| char::from(ascii).to_string())
}

fn push_bounded(text: &str, out: &mut String, max_len: usize) {
    for ch in text.chars() {
        if out.len() >= max_len {
            break;
        }
        out.push(ch);
    }
}

/// Predefined CMaps whose codes are UTF-16BE, such as `UniJIS-UTF16-H`.
fn is_utf16_cmap(name: &[u8]) -> bool {
    name.starts_with(b"Uni")
        && (find_subslice(name, b"-UTF16-").is_some() || find_subslice(name, b"-UCS2-").is_some())
}

fn encoding_glyphs(base: BaseEncoding) -> Vec<Box<str>> {
    base.table()
        .iter()
        .map(|ch| ch.map(|ch| ch.to_string().into()).unwrap_or_default())
        .collect()
}

/// Reads the `/Encoding` of a Type 1 font program header, which is either
/// `StandardEncoding def` or a series of `dup <code> /<name> put`.
fn type1_glyphs(mut program: Reader<'_, '_>) -> Option<Vec<Box<str>>> {
    let start = program.find(0, b"/Encoding")? + b"/Encoding".len();
    program.set_pos(start);
    if next_word(&mut program)? == b"StandardEncoding" {
        return Some(encoding_glyphs(BaseEncoding::Standard));
    }

    let mut glyphs = vec![Box::<str>::default(); 256];
    let mut found = false;
    while let Some(word) = next_word(&mut program) {
        match word {
            b"dup" => {
                // The space before the name is optional: `dup 65/A put`.
                let code_word = next_word(&mut program)?;
                let mut code_word = program.over(code_word);
                let code = code_word.read_unsigned()?;
                code_word.take_while(|b| b != b'/');
                let name = match code_word.read_name() {
                    Some(name) => name,
                    None => {
                        let word = next_word(&mut program)?;
                        program.over(word).read_name()?
                    }
                };
                if let Some(text) = glyph_name_text(name)
                    && let Some(slot) = glyphs.get_mut(code)
                {
                    *slot = text.into();
                    found = true;
                }
            }
            b"def" | b"readonly" | b"eexec" => break,
            _ => {}
        }
    }
    found.then_some(glyphs)
}

/// Reads up to the next white space in a font program.
fn next_word<'a>(program: &mut Reader<'a, '_>) -> Option<&'a [u8]> {
    program.take_while(|b| b.is_ascii_whitespace());
    let word = program.take_while(|b| !b.is_ascii_whitespace());
    (!word.is_empty()).then_some(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_type1(program: &[u8]) -> Option<Vec<Box<str>>> {
        type1_glyphs(Reader::new(program, &WorkMeter::new(1 << 20)))
    }

    #[test]
    fn type1_header_encoding_is_read() {
        let header = b"%!PS-AdobeFont-1.0: CMR10\n/Encoding 256 array\n\
            0 1 255 {1 index exch /.notdef put} for\n\
            dup 11 /ff put\ndup 65/A put\nreadonly def\n\
            dup 66 /B put currentfile eexec";
        let glyphs = read_type1(header).expect("encoding");
        assert_eq!(&*glyphs[11], "\u{FB00}");
        assert_eq!(&*glyphs[65], "A");
        assert_eq!(&*glyphs[66], "", "entries after the array are not encoding");

        let standard = read_type1(b"/Encoding StandardEncoding def").expect("standard");
        assert_eq!(&*standard[0x27], "\u{2019}");
        assert!(read_type1(b"/Encoding 256 array dup").is_none());
        assert!(read_type1(b"no encoding here").is_none());
    }
}
