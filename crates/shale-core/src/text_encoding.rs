//! Shared decoder for local text files of unknown encoding.
//!
//! Chat attachments and Local Knowledge both read files written by arbitrary
//! tools, so UTF-8 cannot be assumed: Windows PowerShell 5.1 redirection writes
//! UTF-16, and older editors write Windows-1252, Shift_JIS, GBK and similar.
//! Keeping the decision in one place means a file that can be attached can also
//! be indexed.

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE};
use std::cmp::Ordering;
use std::fmt;
use thiserror::Error;

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
const UTF16_LE_BOM: &[u8] = &[0xFF, 0xFE];
const UTF16_BE_BOM: &[u8] = &[0xFE, 0xFF];

/// The bytes do not look like text in any supported encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("content is binary, not text")]
pub struct BinaryContentError;

/// Why decoded text may differ from what the author wrote.
///
/// Callers must pass this on to the user: a wrong guess produces readable but
/// wrong characters that nothing later in the pipeline can detect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeDoubt {
    /// Nothing in the file states its encoding, so the most likely one was used.
    GuessedEncoding(&'static str),
    /// Some bytes are invalid in the file's encoding and could not be read.
    DamagedCharacters,
}

impl fmt::Display for DecodeDoubt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GuessedEncoding(name) => write!(
                f,
                "the text encoding was guessed ({name}), so some characters may be wrong"
            ),
            Self::DamagedCharacters => {
                f.write_str("some characters are damaged and could not be read")
            }
        }
    }
}

/// Text read from a file, with a doubt when it may not be exact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedText {
    pub text: String,
    pub doubt: Option<DecodeDoubt>,
}

impl DecodedText {
    fn certain(text: String) -> Self {
        Self { text, doubt: None }
    }
}

/// Decodes the bytes of a text file to a `String` without a byte-order mark.
///
/// Encodings are tried from most to least certain: byte-order mark, UTF-16
/// without a mark, UTF-8, damaged UTF-8, then a statistically detected legacy
/// encoding. Set `truncated` when `bytes` is only the beginning of the file, so
/// that a character cut in half at the end is dropped instead of being treated
/// as invalid.
pub fn decode_text_bytes(bytes: &[u8], truncated: bool) -> Result<DecodedText, BinaryContentError> {
    if let Some(body) = bytes.strip_prefix(UTF16_LE_BOM) {
        return decode_marked_utf16(UTF_16LE, body, truncated);
    }
    if let Some(body) = bytes.strip_prefix(UTF16_BE_BOM) {
        return decode_marked_utf16(UTF_16BE, body, truncated);
    }

    let bytes = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
    if bytes.contains(&0) {
        return decode_unmarked_utf16(bytes, truncated).ok_or(BinaryContentError);
    }

    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(DecodedText::certain(text.to_owned())),
        Err(err) if truncated && err.error_len().is_none() => {
            // Everything before the cut is valid, so nothing is replaced here.
            let valid = String::from_utf8_lossy(&bytes[..err.valid_up_to()]);
            Ok(DecodedText::certain(valid.into_owned()))
        }
        Err(_) => decode_invalid_utf8(bytes, truncated),
    }
}

/// Decodes UTF-16 announced by a byte-order mark.
fn decode_marked_utf16(
    encoding: &'static Encoding,
    body: &[u8],
    truncated: bool,
) -> Result<DecodedText, BinaryContentError> {
    // A stray odd byte cannot be a code unit; dropping it keeps the rest usable.
    let whole_units = &body[..body.len() & !1];
    let stray_byte = !truncated && whole_units.len() != body.len();
    let (text, replaced) = decode_with(encoding, whole_units, truncated);

    // The mark is only two bytes, so binary data can start with it by chance.
    // Such data decodes to NULs, or to many control characters or lone
    // surrogates. Real text can hold some control characters: a BEL on every
    // line of captured terminal output, or C1 controls left by an earlier wrong
    // conversion. Lone surrogates need a stricter limit, because they are only
    // about 3% of random data. One of either is always allowed, because it
    // exceeds the limit in any short file.
    let total = text.chars().count();
    let controls = binary_control_count(&text);
    let unreadable = text
        .chars()
        .filter(|&c| c == char::REPLACEMENT_CHARACTER)
        .count();
    let exceeds = |count: usize, percent: usize| count > 1 && count * 100 > total * percent;
    if text.contains('\0')
        || (controls + unreadable) * 2 > total
        || exceeds(controls, 25)
        || exceeds(unreadable, 1)
    {
        return Err(BinaryContentError);
    }
    Ok(DecodedText {
        text,
        doubt: (replaced || stray_byte).then_some(DecodeDoubt::DamagedCharacters),
    })
}

/// Recognizes UTF-16 without a byte-order mark by its NUL pattern.
///
/// Every ASCII character in UTF-16 contains a NUL byte. Requiring one in at
/// least half of the code units, plus a clean decode, keeps executables,
/// archives and numeric arrays classified as binary.
fn decode_unmarked_utf16(bytes: &[u8], truncated: bool) -> Option<DecodedText> {
    let units = bytes.len() / 2;
    if units < 2 || (!truncated && !bytes.len().is_multiple_of(2)) {
        return None;
    }
    let whole_units = &bytes[..units * 2];
    let units_with_nul = whole_units
        .as_chunks::<2>()
        .0
        .iter()
        .filter(|unit| unit.contains(&0))
        .count();
    if units_with_nul * 2 < units {
        return None;
    }

    // The side of the NULs alone does not give the byte order: `─` (U+2500),
    // `一` (U+4E00) and half of `😀` have theirs on the opposite side to ASCII,
    // and `─` read in the wrong order is a valid `%`. ASCII whitespace does give
    // it, because swapped it becomes a character that text almost never uses
    // (a line feed becomes the unassigned U+0A00). Letters and digits are weaker
    // evidence, because swapped `一` is an `N`.
    let little = AsciiEvidence::count(whole_units, u16::from_le_bytes);
    let big = AsciiEvidence::count(whole_units, u16::from_be_bytes);
    let (encoding, chosen, other) = match little.cmp(&big) {
        Ordering::Greater => (UTF_16LE, little, big),
        Ordering::Less => (UTF_16BE, big, little),
        Ordering::Equal => return None,
    };
    let is_certain =
        chosen.whitespace > 0 && other.whitespace == 0 && chosen.alphanumeric >= other.alphanumeric;

    let (text, replaced) = decode_with(encoding, whole_units, truncated);
    if replaced || binary_control_count(&text) > 0 {
        return None;
    }
    Some(DecodedText {
        text,
        doubt: (!is_certain).then(|| DecodeDoubt::GuessedEncoding(encoding.name())),
    })
}

/// How much a byte order makes UTF-16 look like text. The derived ordering
/// compares whitespace first, as the stronger evidence.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct AsciiEvidence {
    whitespace: usize,
    alphanumeric: usize,
}

impl AsciiEvidence {
    fn count(bytes: &[u8], to_unit: fn([u8; 2]) -> u16) -> Self {
        let mut evidence = Self {
            whitespace: 0,
            alphanumeric: 0,
        };
        for &pair in bytes.as_chunks::<2>().0 {
            if let Ok(ascii) = u8::try_from(to_unit(pair)) {
                evidence.whitespace += usize::from(matches!(ascii, b' ' | b'\t' | b'\n' | b'\r'));
                evidence.alphanumeric += usize::from(ascii.is_ascii_alphanumeric());
            }
        }
        evidence
    }
}

/// Decodes NUL-free bytes that are not valid UTF-8.
fn decode_invalid_utf8(bytes: &[u8], truncated: bool) -> Result<DecodedText, BinaryContentError> {
    // Short binary payloads may lack a NUL, but text never needs these controls
    // and every supported legacy encoding keeps them at their ASCII positions.
    let lossy = String::from_utf8_lossy(bytes);
    if binary_control_count(&lossy) > 0 {
        return Err(BinaryContentError);
    }

    // Legacy text rarely forms valid multi-byte UTF-8 sequences. If those
    // outnumber the errors, this is UTF-8 with some damage, and reinterpreting
    // it as a legacy encoding would garble every intact non-ASCII character.
    let (mut multibyte_chars, mut invalid_sequences) = (0_usize, 0_usize);
    for chunk in bytes.utf8_chunks() {
        multibyte_chars += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        invalid_sequences += usize::from(!chunk.invalid().is_empty());
    }
    if multibyte_chars > invalid_sequences {
        return Ok(DecodedText {
            text: lossy.into_owned(),
            doubt: Some(DecodeDoubt::DamagedCharacters),
        });
    }

    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(bytes, !truncated);
    let encoding = detector.guess(None, Utf8Detection::Deny);
    let (text, _) = decode_with(encoding, bytes, truncated);
    // Bytes that the detected encoding leaves unassigned decode to C1 controls,
    // which do not occur in text.
    if binary_control_count(&text) > 0 {
        return Err(BinaryContentError);
    }
    Ok(DecodedText {
        text,
        doubt: Some(DecodeDoubt::GuessedEncoding(encoding.name())),
    })
}

/// Decodes `bytes` and reports whether malformed sequences were replaced. A
/// sequence cut off by truncation is dropped.
fn decode_with(encoding: &'static Encoding, bytes: &[u8], truncated: bool) -> (String, bool) {
    let mut decoder = encoding.new_decoder_without_bom_handling();
    // `decode_to_string` never grows its output, so reserve the worst case. The
    // length can only overflow for inputs far larger than addressable memory.
    let capacity = decoder
        .max_utf8_buffer_length(bytes.len())
        .unwrap_or_default();
    let mut text = String::with_capacity(capacity);
    let (_, _, replaced) = decoder.decode_to_string(bytes, &mut text, !truncated);
    text.shrink_to_fit();
    (text, replaced)
}

/// Counts the control characters in `text` that text files do not use.
fn binary_control_count(text: &str) -> usize {
    // DOS tools terminate text files with Ctrl-Z.
    let text = text.strip_suffix('\u{1A}').unwrap_or(text);
    text.chars()
        .filter(|c| {
            c.is_control()
                && !matches!(
                    c,
                    '\t' | '\n' | '\r' | '\u{08}' | '\u{0B}' | '\u{0C}' | '\u{1B}'
                )
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# Résumé\r\nName\tValue “quoted” 日本語 🦀\r\n";

    fn utf16(text: &str, to_bytes: fn(u16) -> [u8; 2]) -> Vec<u8> {
        text.encode_utf16().flat_map(to_bytes).collect()
    }

    fn with_bom(bom: &[u8], body: &[u8]) -> Vec<u8> {
        [bom, body].concat()
    }

    fn decode(bytes: &[u8]) -> Result<String, BinaryContentError> {
        decode_text_bytes(bytes, false).map(|decoded| decoded.text)
    }

    fn doubt(bytes: &[u8]) -> Option<DecodeDoubt> {
        decode_text_bytes(bytes, false).unwrap().doubt
    }

    #[test]
    fn unicode_encodings_decode_to_the_same_string() {
        for bytes in [
            SAMPLE.as_bytes().to_vec(),
            with_bom(UTF8_BOM, SAMPLE.as_bytes()),
            with_bom(UTF16_LE_BOM, &utf16(SAMPLE, u16::to_le_bytes)),
            with_bom(UTF16_BE_BOM, &utf16(SAMPLE, u16::to_be_bytes)),
            utf16(SAMPLE, u16::to_le_bytes),
            utf16(SAMPLE, u16::to_be_bytes),
        ] {
            assert_eq!(decode(&bytes).as_deref(), Ok(SAMPLE));
            assert_eq!(doubt(&bytes), None);
        }
    }

    #[test]
    fn unmarked_utf16_may_hold_characters_with_a_zero_low_byte() {
        for text in [
            "release notes: done 😀",
            "item 一\n",
            "wide\u{3000}space here\n",
            // Mostly `─`, which the opposite byte order reads as a clean `%`.
            "a ─────────\n",
            "──────────\n──────────\n",
        ] {
            for bytes in [utf16(text, u16::to_le_bytes), utf16(text, u16::to_be_bytes)] {
                let expected = DecodedText::certain(text.to_owned());
                assert_eq!(decode_text_bytes(&bytes, false), Ok(expected));
            }
        }
    }

    #[test]
    fn unmarked_utf16_with_an_unclear_byte_order_is_guessed_openly_or_rejected() {
        // Without whitespace the letters decide, and the caller hears about it.
        let guessed = utf16("done😀", u16::to_le_bytes);
        assert_eq!(decode(&guessed).as_deref(), Ok("done😀"));
        assert_eq!(
            doubt(&guessed),
            Some(DecodeDoubt::GuessedEncoding("UTF-16LE"))
        );
        // `─%` in one byte order is `%─` in the other.
        assert_eq!(
            decode(&utf16("─%", u16::to_le_bytes)),
            Err(BinaryContentError)
        );
    }

    #[test]
    fn marked_utf16_tolerates_some_control_characters() {
        for text in [
            "Build done\u{07}\r\n",
            "Build done\u{07}\r\nTests done\u{07}\r\n",
            "ok\u{07}\r\nok\u{07}\r\n",
            "Name\tâ€\u{9D}\r\n",
            "a\u{07}",
        ] {
            for bytes in [
                with_bom(UTF16_LE_BOM, &utf16(text, u16::to_le_bytes)),
                with_bom(UTF16_BE_BOM, &utf16(text, u16::to_be_bytes)),
            ] {
                assert_eq!(decode(&bytes).as_deref(), Ok(text));
                assert_eq!(doubt(&bytes), None);
            }
        }
        // A NUL is never text, however long the file is.
        let with_nul = utf16(&format!("{}\0", "long text ".repeat(50)), u16::to_le_bytes);
        assert_eq!(
            decode(&with_bom(UTF16_LE_BOM, &with_nul)),
            Err(BinaryContentError)
        );
    }

    #[test]
    fn damaged_marked_utf16_is_reported() {
        let intact = with_bom(UTF16_LE_BOM, &utf16("some text", u16::to_le_bytes));
        let lone_surrogate = [&intact[..], &[0x00, 0xDC]].concat();
        let stray_byte = [&intact[..], b"x"].concat();
        for bytes in [lone_surrogate, stray_byte] {
            assert_eq!(doubt(&bytes), Some(DecodeDoubt::DamagedCharacters));
        }
    }

    #[test]
    fn empty_and_mark_only_files_are_empty_text() {
        for bytes in [&[][..], UTF8_BOM, UTF16_LE_BOM, UTF16_BE_BOM] {
            assert_eq!(decode(bytes).as_deref(), Ok(""));
        }
    }

    #[test]
    fn windows_1252_punctuation_and_accents_are_decoded() {
        for (bytes, expected) in [
            (&b"# Notes\n\x93quoted\x94\n"[..], "# Notes\n“quoted”\n"),
            (b"It\x92s done\x85\n", "It’s done…\n"),
            // Two adjacent high bytes must not be mistaken for a CJK character.
            (
                b"Viele Gr\xFC\xDFe aus M\xFCnchen\n",
                "Viele Grüße aus München\n",
            ),
        ] {
            assert_eq!(decode(bytes).as_deref(), Ok(expected));
        }
    }

    #[test]
    fn legacy_multibyte_and_cyrillic_text_is_decoded() {
        for (encoding, text) in [
            (
                encoding_rs::SHIFT_JIS,
                "これは古い日本語のテキストファイルです。\n",
            ),
            (encoding_rs::GBK, "这是一个旧的简体中文文本文件。\n"),
            (
                encoding_rs::WINDOWS_1251,
                "Это старый текстовый файл на русском языке.\n",
            ),
        ] {
            let (bytes, _, _) = encoding.encode(text);
            assert_eq!(decode(&bytes).as_deref(), Ok(text), "{}", encoding.name());
            assert_eq!(
                doubt(&bytes),
                Some(DecodeDoubt::GuessedEncoding(encoding.name()))
            );
        }
    }

    #[test]
    fn damaged_utf8_keeps_its_intact_characters() {
        let mut bytes = "naïve café – déjà vu ".as_bytes().to_vec();
        bytes.push(0xFF);
        assert_eq!(
            decode(&bytes).as_deref(),
            Ok("naïve café – déjà vu \u{FFFD}")
        );
        assert_eq!(doubt(&bytes), Some(DecodeDoubt::DamagedCharacters));
    }

    #[test]
    fn dos_end_of_file_marker_is_accepted() {
        assert!(decode(b"caf\xE9 menu\r\n\x1A").is_ok());
    }

    #[test]
    fn character_cut_by_truncation_is_dropped() {
        let marked_utf16 = with_bom(UTF16_LE_BOM, &utf16("abc🦀", u16::to_le_bytes));
        let unmarked_utf16 = utf16("abc🦀", u16::to_le_bytes);
        let (shift_jis, _, _) = encoding_rs::SHIFT_JIS.encode("古い日本語のテキスト");
        for (bytes, expected) in [
            ("abc🦀".as_bytes(), "abc"),
            (&marked_utf16, "abc"),
            (&unmarked_utf16, "abc"),
            (&shift_jis, "古い日本語のテキス"),
        ] {
            let cut = &bytes[..bytes.len() - 1];
            let decoded = decode_text_bytes(cut, true).unwrap();
            assert_eq!(decoded.text, expected);
        }
    }

    #[test]
    fn binary_content_is_rejected() {
        let mut utf32 = vec![0xFF, 0xFE, 0, 0];
        utf32.extend("text".chars().flat_map(|c| u32::from(c).to_le_bytes()));
        let counters: Vec<u8> = (0_u16..200).flat_map(u16::to_le_bytes).collect();
        // Every byte value except NUL, so only the other checks can reject it.
        let without_nul: Vec<u8> = (1..=u8::MAX).collect();
        let surrogates = with_bom(UTF16_LE_BOM, &[0x00, 0xDC, 0x41, 0x00].repeat(20));
        // Two lone surrogates in 40 characters, as in random data.
        let few_surrogates = with_bom(
            UTF16_LE_BOM,
            &[&[0x00, 0xDC][..], &[0x41, 0x4E].repeat(19)]
                .concat()
                .repeat(2),
        );
        // Small numbers without a zero, so only the control characters show it.
        let marked_numbers: Vec<u8> = (1_u16..200).flat_map(u16::to_le_bytes).collect();
        let marked_numbers = with_bom(UTF16_LE_BOM, &marked_numbers);
        for bytes in [
            &b"\x7FELF\x02\x01\x01\0\0\0\0\0\0\0\0\0"[..],
            b"PK\x03\x04\x14\0\0\0\x08\0",
            b"text with a \0 byte",
            b"\0\xFF\xFE\x01\0",
            b"\xFF\xFE\x01\0\x02\0",
            &utf32,
            &counters,
            &without_nul,
            &surrogates,
            &few_surrogates,
            &marked_numbers,
        ] {
            assert_eq!(decode(bytes), Err(BinaryContentError), "{bytes:02X?}");
        }
    }
}
