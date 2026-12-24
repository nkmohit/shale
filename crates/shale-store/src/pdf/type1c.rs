//! Reads the built-in encoding of a bare CFF (`Type1C`) font program, for simple
//! fonts whose dictionary names no encoding (Adobe Technical Note 5176).

use super::encodings::{BaseEncoding, glyph_name_text};
use super::reader::Reader;

/// Strings 150 to 228 of the CFF standard strings. Strings 1 to 149 are the
/// glyphs of `StandardEncoding` in code order, and the rest are expert glyphs.
const LATIN_STRINGS: &str = "\
    \u{B9}\u{AC}\u{B5}\u{2122}\u{D0}\u{BD}\u{B1}\u{DE}\u{BC}\u{F7}\u{A6}\u{B0}\u{FE}\u{BE}\u{B2}\
    \u{AE}\u{2212}\u{F0}\u{D7}\u{B3}\u{A9}\
    \u{C1}\u{C2}\u{C4}\u{C0}\u{C5}\u{C3}\u{C7}\u{C9}\u{CA}\u{CB}\u{C8}\u{CD}\u{CE}\u{CF}\u{CC}\u{D1}\
    \u{D3}\u{D4}\u{D6}\u{D2}\u{D5}\u{160}\u{DA}\u{DB}\u{DC}\u{D9}\u{DD}\u{178}\u{17D}\
    \u{E1}\u{E2}\u{E4}\u{E0}\u{E5}\u{E3}\u{E7}\u{E9}\u{EA}\u{EB}\u{E8}\u{ED}\u{EE}\u{EF}\u{EC}\u{F1}\
    \u{F3}\u{F4}\u{F6}\u{F2}\u{F5}\u{161}\u{FA}\u{FB}\u{FC}\u{F9}\u{FD}\u{FF}\u{17E}";

/// Number of predefined strings. Larger identifiers index the font's own strings.
const STANDARD_STRING_COUNT: usize = 391;

/// Text for each of the 256 codes, or `None` if the encoding cannot be read.
/// `font` may be cut off after its header tables.
///
/// The tables can list a glyph many times and make each lookup long, so all of
/// them are read through the [`Reader`] and paid for.
pub(super) fn built_in_glyphs(font: &Reader<'_, '_>) -> Option<Vec<Box<str>>> {
    let header_len = usize::from(font.byte(2)?);
    let (_, after_names) = index_item(font, header_len, 0)?;
    let (top_dict, strings) = index_item(font, after_names, 0)?;
    let top_dict = font.over(top_dict?);
    let standard = BaseEncoding::Standard.table();

    let encoding = match top_dict_offset(&top_dict, 16) {
        None | Some(0) => {
            return Some(
                standard
                    .iter()
                    .map(|ch| ch.map(|ch| ch.to_string().into()).unwrap_or_default())
                    .collect(),
            );
        }
        // The predefined expert encoding holds small capitals and fractions.
        Some(1) => return None,
        Some(offset) => offset,
    };
    let charset = top_dict_offset(&top_dict, 15).unwrap_or(0);

    let standard_strings: Vec<char> = standard
        .iter()
        .flatten()
        .skip(CONTROL_CODES)
        .copied()
        .collect();
    let latin_strings: Vec<char> = LATIN_STRINGS.chars().collect();
    let text = |glyph: usize| -> Option<Box<str>> {
        let string = charset_string(font, charset, glyph)?;
        if string >= STANDARD_STRING_COUNT {
            let (name, _) = index_item(font, strings, string - STANDARD_STRING_COUNT)?;
            return glyph_name_text(name?).map(Into::into);
        }
        let ch = match string {
            0 => return None,
            1..=149 => standard_strings.get(string - 1)?,
            _ => latin_strings.get(string - 150)?,
        };
        Some(ch.to_string().into())
    };

    let mut glyphs = vec![Box::<str>::default(); 256];
    let format = font.byte(encoding)?;
    let count = usize::from(font.byte(encoding + 1)?);
    // Glyph 0 is `.notdef` and is not listed.
    let mut glyph = 1usize;
    match format & 0x7F {
        0 => {
            for &code in font.range(encoding + 2..encoding + 2 + count)? {
                glyphs[usize::from(code)] = text(glyph).unwrap_or_default();
                glyph += 1;
            }
        }
        1 => {
            let ranges = font.range(encoding + 2..encoding + 2 + count * 2)?;
            for &[first, more] in ranges.as_chunks::<2>().0 {
                for slot in glyphs
                    .iter_mut()
                    .skip(usize::from(first))
                    .take(usize::from(more) + 1)
                {
                    *slot = text(glyph).unwrap_or_default();
                    glyph += 1;
                }
            }
        }
        _ => return None,
    }
    glyphs.iter().any(|text| !text.is_empty()).then_some(glyphs)
}

/// Backspace, tab, line feed, form feed, and carriage return, which the encoding
/// tables map to white space but which are not glyphs.
const CONTROL_CODES: usize = 5;

/// Finds item `wanted` of the INDEX at `start`. Returns it, if there is one, and
/// the position after the INDEX.
fn index_item<'a>(
    font: &Reader<'a, '_>,
    start: usize,
    wanted: usize,
) -> Option<(Option<&'a [u8]>, usize)> {
    let count = usize::from(u16::from_be_bytes([
        font.byte(start)?,
        font.byte(start + 1)?,
    ]));
    if count == 0 {
        return Some((None, start + 2));
    }
    let offset_size = usize::from(font.byte(start + 2)?);
    if !(1..=4).contains(&offset_size) {
        return None;
    }
    let offsets = start + 3;
    // Offsets count from the byte before the data.
    let base = offsets + (count + 1) * offset_size - 1;
    let offset = |item: usize| -> Option<usize> {
        let at = offsets + item * offset_size;
        let bytes = font.range(at..at + offset_size)?;
        let value = bytes
            .iter()
            .fold(0usize, |value, &b| (value << 8) | usize::from(b));
        base.checked_add(value)
    };
    let item = if wanted < count {
        font.range(offset(wanted)?..offset(wanted + 1)?)
    } else {
        None
    };
    Some((item, offset(count)?))
}

/// Reads the integer operand of a one-byte Top DICT operator.
fn top_dict_offset(dict: &Reader<'_, '_>, operator: u8) -> Option<usize> {
    let mut operand: Option<i32> = None;
    let mut i = 0usize;
    while let Some(b) = dict.byte(i) {
        i += 1;
        let byte = |at: usize| dict.byte(at).map(i32::from);
        match b {
            0..=21 => {
                if b == 12 {
                    i += 1;
                } else if b == operator {
                    return usize::try_from(operand?).ok();
                }
                operand = None;
            }
            28 => {
                operand = Some((byte(i)? << 8) | byte(i + 1)?);
                i += 2;
            }
            29 => {
                let bytes = dict.range(i..i + 4)?;
                operand = Some(i32::from_be_bytes(bytes.try_into().ok()?));
                i += 4;
            }
            // A real number ends at the first `f` nibble.
            30 => {
                while byte(i)? & 0x0F != 0x0F && byte(i)? >> 4 != 0x0F {
                    i += 1;
                }
                i += 1;
                operand = None;
            }
            32..=246 => operand = Some(i32::from(b) - 139),
            247..=250 => {
                operand = Some((i32::from(b) - 247) * 256 + byte(i)? + 108);
                i += 1;
            }
            251..=254 => {
                operand = Some(-(i32::from(b) - 251) * 256 - byte(i)? - 108);
                i += 1;
            }
            _ => {}
        }
    }
    None
}

/// String identifier naming `glyph` (at least 1) in the charset at `offset`.
fn charset_string(font: &Reader<'_, '_>, offset: usize, glyph: usize) -> Option<usize> {
    let read_u16 = |at: usize| -> Option<usize> {
        Some(usize::from(u16::from_be_bytes([
            font.byte(at)?,
            font.byte(at + 1)?,
        ])))
    };
    match offset {
        // The predefined ISOAdobe charset numbers glyphs like the strings.
        0 => return (glyph <= 228).then_some(glyph),
        1 | 2 => return None,
        _ => {}
    }
    let format = font.byte(offset)?;
    if format == 0 {
        return read_u16(offset + 1 + (glyph - 1) * 2);
    }
    let count_size = match format {
        1 => 1,
        2 => 2,
        _ => return None,
    };
    // Every range covers at least one glyph, so this ends within `glyph` steps.
    let mut remaining = glyph - 1;
    let mut at = offset + 1;
    loop {
        let first = read_u16(at)?;
        let more = if count_size == 1 {
            usize::from(font.byte(at + 2)?)
        } else {
            read_u16(at + 2)?
        };
        if remaining <= more {
            return Some(first + remaining);
        }
        remaining -= more + 1;
        at += 2 + count_size;
    }
}

#[cfg(test)]
mod tests {
    use super::super::reader::WorkMeter;
    use super::*;

    fn read(font: &[u8]) -> Option<Vec<Box<str>>> {
        built_in_glyphs(&Reader::new(font, &WorkMeter::new(1 << 20)))
    }

    fn index(items: &[&[u8]]) -> Vec<u8> {
        let mut out = (items.len() as u16).to_be_bytes().to_vec();
        out.push(1);
        let mut offset = 1u8;
        out.push(offset);
        for item in items {
            offset += item.len() as u8;
            out.push(offset);
        }
        items.iter().for_each(|item| out.extend_from_slice(item));
        out
    }

    /// A font with the glyphs `A`, `aacute`, and `uni0416` at codes 1, 2, and 9.
    fn font() -> Vec<u8> {
        let build = |charset: u8, encoding: u8| {
            let mut out = vec![1, 0, 4, 1];
            out.extend(index(&[b"F"]));
            // A real number operand, then the charset and encoding offsets.
            let dict = [30, 0x1A, 0x5F, 5, 139 + charset, 15, 139 + encoding, 16];
            out.extend(index(&[&dict]));
            out.extend(index(&[b"uni0416"]));
            out
        };
        let len = build(0, 0).len() as u8;
        let mut out = build(len, len + 7);
        out.extend([0, 0, 34, 0, 200, 1, 135]);
        out.extend([1, 2, 1, 1, 9, 0]);
        out
    }

    #[test]
    fn string_table_matches_the_specification() {
        assert_eq!(LATIN_STRINGS.chars().count(), 79);
        let standard = BaseEncoding::Standard.table();
        let assigned: Vec<char> = standard
            .iter()
            .flatten()
            .skip(CONTROL_CODES)
            .copied()
            .collect();
        assert_eq!(assigned.len(), 149);
        assert_eq!(assigned[0], ' ');
        assert_eq!(assigned[33], 'A');
        assert_eq!(assigned[148], '\u{DF}');
    }

    #[test]
    fn custom_encoding_is_read_through_the_charset() {
        let glyphs = read(&font()).expect("encoding");
        assert_eq!(&*glyphs[1], "A");
        assert_eq!(&*glyphs[2], "\u{E1}");
        assert_eq!(&*glyphs[9], "\u{416}");
        assert_eq!(&*glyphs[65], "");
    }

    #[test]
    fn truncated_and_corrupted_fonts_do_not_panic() {
        let font = font();
        for len in 0..font.len() {
            let _ = read(&font[..len]);
        }
        for at in 0..font.len() {
            for value in [0, 1, 0x7F, 0xFF] {
                let mut bad = font.clone();
                bad[at] = value;
                let _ = read(&bad);
            }
        }
    }
}
