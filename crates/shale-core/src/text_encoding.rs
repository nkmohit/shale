//! Shared decoder for local text files of unknown encoding.
//!
//! Chat attachments and Local Knowledge both read files written by arbitrary
//! tools, so UTF-8 cannot be assumed: Windows PowerShell 5.1 redirection writes
//! UTF-16, and older editors write Windows-1252, Shift_JIS, GBK and similar.
//! Keeping the decision in one place means a file that can be attached can also
//! be indexed.

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE};
use thiserror::Error;

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
const UTF16_LE_BOM: &[u8] = &[0xFF, 0xFE];
const UTF16_BE_BOM: &[u8] = &[0xFE, 0xFF];

/// The bytes do not look like text in any supported encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("content is binary, not text")]
pub struct BinaryContentError;

/// Decodes the bytes of a text file to a `String` without a byte-order mark.
///
/// Encodings are tried from most to least certain: byte-order mark, UTF-16
/// without a mark, UTF-8, damaged UTF-8, then a statistically detected legacy
/// encoding. Set `truncated` when `bytes` is only the beginning of the file, so
/// that a character cut in half at the end is dropped instead of being treated
/// as invalid.
pub fn decode_text_bytes(bytes: &[u8], truncated: bool) -> Result<String, BinaryContentError> {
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
        Ok(text) => Ok(text.to_owned()),
        Err(err) if truncated && err.error_len().is_none() => {
            // Everything before the cut is valid, so nothing is replaced here.
            Ok(String::from_utf8_lossy(&bytes[..err.valid_up_to()]).into_owned())
        }
        Err(_) => decode_invalid_utf8(bytes, truncated),
    }
}

/// Decodes UTF-16 announced by a byte-order mark.
fn decode_marked_utf16(
    encoding: &'static Encoding,
    body: &[u8],
    truncated: bool,
) -> Result<String, BinaryContentError> {
    // A stray odd byte cannot be a code unit; dropping it keeps the rest usable.
    let whole_units = &body[..body.len() & !1];
    let text = decode_with(encoding, whole_units, truncated);

    // The mark is only two bytes, so binary data can start with it by chance.
    // Such data decodes to NULs, control characters or many lone surrogates,
    // while real text has at most an isolated damaged character.
    let replaced = text
        .chars()
        .filter(|&c| c == char::REPLACEMENT_CHARACTER)
        .count();
    if has_binary_controls(&text) || replaced * 100 > text.chars().count() {
        return Err(BinaryContentError);
    }
    Ok(text)
}

/// Recognizes UTF-16 without a byte-order mark by its NUL pattern.
///
/// ASCII characters in UTF-16 have a NUL in the high byte and never in the low
/// byte. Requiring that for at least half of the code units, plus a clean
/// decode, keeps executables, archives and numeric arrays classified as binary.
fn decode_unmarked_utf16(bytes: &[u8], truncated: bool) -> Option<String> {
    let units = bytes.len() / 2;
    if units < 2 || (!truncated && !bytes.len().is_multiple_of(2)) {
        return None;
    }
    let whole_units = &bytes[..units * 2];
    let nuls_at = |offset: usize| {
        whole_units
            .iter()
            .skip(offset)
            .step_by(2)
            .filter(|&&byte| byte == 0)
            .count()
    };
    let encoding = match (nuls_at(0), nuls_at(1)) {
        (0, high) if high * 2 >= units => UTF_16LE,
        (high, 0) if high * 2 >= units => UTF_16BE,
        _ => return None,
    };
    let text = decode_with(encoding, whole_units, truncated);
    (!has_binary_controls(&text) && !text.contains(char::REPLACEMENT_CHARACTER)).then_some(text)
}

/// Decodes NUL-free bytes that are not valid UTF-8.
fn decode_invalid_utf8(bytes: &[u8], truncated: bool) -> Result<String, BinaryContentError> {
    // Short binary payloads may lack a NUL, but text never needs these controls
    // and every supported legacy encoding keeps them at their ASCII positions.
    let lossy = String::from_utf8_lossy(bytes);
    if has_binary_controls(&lossy) {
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
        return Ok(lossy.into_owned());
    }

    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(bytes, !truncated);
    let encoding = detector.guess(None, Utf8Detection::Deny);
    let text = decode_with(encoding, bytes, truncated);
    // Bytes that the detected encoding leaves unassigned decode to C1 controls,
    // which do not occur in text.
    if has_binary_controls(&text) {
        return Err(BinaryContentError);
    }
    Ok(text)
}

/// Decodes `bytes`, replacing malformed sequences. A sequence cut off by
/// truncation is dropped.
fn decode_with(encoding: &'static Encoding, bytes: &[u8], truncated: bool) -> String {
    let mut decoder = encoding.new_decoder_without_bom_handling();
    // `decode_to_string` never grows its output, so reserve the worst case. The
    // length can only overflow for inputs far larger than addressable memory.
    let capacity = decoder
        .max_utf8_buffer_length(bytes.len())
        .unwrap_or_default();
    let mut text = String::with_capacity(capacity);
    let _ = decoder.decode_to_string(bytes, &mut text, !truncated);
    text.shrink_to_fit();
    text
}

/// Whether `text` contains control characters that text files do not use.
fn has_binary_controls(text: &str) -> bool {
    // DOS tools terminate text files with Ctrl-Z.
    let text = text.strip_suffix('\u{1A}').unwrap_or(text);
    text.chars().any(|c| {
        c.is_control()
            && !matches!(
                c,
                '\t' | '\n' | '\r' | '\u{08}' | '\u{0B}' | '\u{0C}' | '\u{1B}'
            )
    })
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
        decode_text_bytes(bytes, false)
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
            assert_eq!(decode_text_bytes(cut, true).as_deref(), Ok(expected));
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
        ] {
            assert_eq!(decode(bytes), Err(BinaryContentError), "{bytes:02X?}");
        }
    }
}
