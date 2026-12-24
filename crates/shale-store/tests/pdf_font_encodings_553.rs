//! Regression tests for issue #553: shown strings must be decoded with the font
//! that is selected, and text that cannot be decoded must be reported.
//!
//! The PDFs are synthetic, but their font dictionaries, CMaps, and operators copy
//! the structure written by Chrome (Skia), macOS Quartz, LibreOffice, Word, and TeX.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flate2::{Compression, write::ZlibEncoder};
use shale_store::{MemorySecretStore, PdfTextError, Store, extract_pdf_text, read_pdf_text};

fn zlib(input: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(input).expect("zlib write");
    encoder.finish().expect("zlib finish")
}

/// Writes numbered objects. No xref table is needed: the reader scans for `obj`.
struct Pdf(Vec<u8>);

impl Pdf {
    fn new() -> Self {
        Self(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec())
    }

    fn object(mut self, number: u32, body: &str) -> Self {
        write!(self.0, "{number} 0 obj\n{body}\nendobj\n").expect("write");
        self
    }

    fn stream(self, number: u32, extra: &str, content: impl AsRef<[u8]>) -> Self {
        self.raw_stream(
            number,
            &format!("{extra} /Filter /FlateDecode"),
            &zlib(content.as_ref()),
        )
    }

    fn raw_stream(mut self, number: u32, extra: &str, body: &[u8]) -> Self {
        write!(
            self.0,
            "{number} 0 obj\n<< {extra} /Length {} >>\nstream\n",
            body.len()
        )
        .expect("write");
        self.0.extend_from_slice(body);
        self.0.extend_from_slice(b"\nendstream\nendobj\n");
        self
    }

    /// Page 1 with content stream 2 and the given `/Font` entries.
    fn page(self, fonts: &str, content: impl AsRef<[u8]>) -> Self {
        self.object(
            1,
            &format!("<< /Type /Page /Contents 2 0 R /Resources << /Font << {fonts} >> >> >>"),
        )
        .stream(2, "", content)
    }

    fn finish(mut self) -> Vec<u8> {
        self.0
            .extend_from_slice(b"trailer\n<< /Size 99 /Root 90 0 R >>\n%%EOF\n");
        self.0
    }
}

fn cmap(body: &str) -> String {
    format!(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo\n\
         << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
         1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n{body}\n\
         endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend"
    )
}

const TYPE0_FONT: &str = "<< /Type /Font /Subtype /Type0 /BaseFont /AAAAAA+Times \
     /Encoding /Identity-H /DescendantFonts [<< /Type /Font /Subtype /CIDFontType2 >>] \
     /ToUnicode 4 0 R >>";

/// Skia numbers glyphs as in the source font, where `A` is glyph `0x24`.
fn glyph_ids(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\u{e9}' => "0070".to_owned(),
            _ => format!("{:04X}", u32::from(ch) - 29),
        })
        .collect()
}

/// The structure of Chrome's "Save as PDF" for the page in the issue.
fn chrome_pdf() -> Vec<u8> {
    let content = format!(
        ".24 0 0 -.24 0 792 cm\nq\n3.125 0 0 3.125 115.625 115.625 cm\n/G3 gs\n\
         /NonStruct <</MCID 0 /Lang (en-US)>>BDC\nBT\n/F4 16 Tf\n1 0 0 -1 8 22 Tm\n<{}> Tj\nET\nEMC\n\
         BT\n/F4 16 Tf\n1 0 0 -1 8 56 Tm\n<{}> Tj\n/Span<</ActualText (fi) >> BDC\n<00C0> Tj\nEMC\n<{}> Tj\nET\n\
         BT\n/Span<</ActualText <FEFF65E5> >> BDC\n/F5 16 Tf\n1 0 0 -1 8 93 Tm\n<044F> Tj\nEMC\n\
         <04C6072D4ADF4B35> Tj\nET\nQ\n",
        glyph_ids("Quarterly revenue grew because of the pelican migration project."),
        glyph_ids("Caf\u{e9} r\u{e9}sum\u{e9} of"),
        glyph_ids("ce"),
    );
    Pdf::new()
        .page("/F4 3 0 R /F5 5 0 R", content)
        .object(3, TYPE0_FONT)
        .stream(
            4,
            "",
            cmap(
                "3 beginbfchar\n<0003> <0020>\n<0070> <00E9>\n<00C0> <FB01>\nendbfchar\n\
                 2 beginbfrange\n<0011> <003D> <002E>\n<0044> <005D> <0061>\nendbfrange",
            ),
        )
        .object(5, &TYPE0_FONT.replace("4 0 R", "6 0 R"))
        .stream(
            6,
            "",
            cmap(
                "5 beginbfchar\n<044F> <2F47>\n<04C6> <672C>\n<072D> <8A9E>\n\
                 <4ADF> <306E>\n<4B35> <30C6>\nendbfchar",
            ),
        )
        .finish()
}

/// The structure of macOS "Save as PDF": MacRoman Latin text, and a CJK word split
/// over several text objects, with names like `/gid208` that mean nothing.
fn quartz_pdf() -> Vec<u8> {
    let mut content =
        b"q Q q /Cs1 cs 0 sc q 1 0 0 1 16.6 0 cm BT 0.0001 Tc 12 0 0 12 0 763.284 Tm\n\
          /TT1 1 Tf (Quarterly revenue grew because of the pelican migration project.)\nTj ET Q \
          q 1 0 0 1 16.6 0 cm BT 12 0 0 12 0 751.284 Tm /TT1 1 Tf\n("
            .to_vec();
    content.extend_from_slice(b"Caf\x8E na\x95ve r\x8Esum\x8E \xD0 \xD2quoted\xD3 words");
    content.extend_from_slice(
        b") Tj ET Q /Span << /ActualText (\xFE\xFFe\xE5) >> BDC q 1 0 0 1 16.6 0 cm BT \
          12 0 0 12 0 739.284\nTm /Ty2 1 Tf (!) Tj ET Q EMC q 1 0 0 1 16.6 0 cm BT \
          12 0 0 12 12 739.284 Tm\n/Ty2 1 Tf (\"#) Tj ET Q",
    );
    Pdf::new()
        .page("/TT1 3 0 R /Ty2 5 0 R", content)
        .object(
            3,
            "<< /Type /Font /Subtype /TrueType /BaseFont /AAAAAB+Monaco \
             /Encoding /MacRomanEncoding /FontDescriptor << /Flags 32 >> >>",
        )
        .object(
            5,
            "<< /Type /Font /Subtype /Type1 /BaseFont /AAAAAE+PingFang /ToUnicode 6 0 R \
             /FontDescriptor << /Flags 4 >> /Encoding << /Type /Encoding \
             /Differences [ 33 /gid208 /gid411 /gid294 ] >> >>",
        )
        .stream(
            6,
            "",
            "1 begincodespacerange\n<00><FF>\nendcodespacerange\n3 beginbfrange\n\
             <21><21><2f47>\n<22><22><672c>\n<23><23><8a9e>\nendbfrange",
        )
        .finish()
}

/// A font whose codes mean nothing outside the PDF, showing `count` glyphs.
fn undecodable_pdf(count: usize) -> Vec<u8> {
    Pdf::new()
        .page(
            "/F1 3 0 R /F2 4 0 R",
            format!(
                "BT /F1 12 Tf 72 700 Td <{}> Tj /F2 12 Tf 0 -14 Td (Readable caption text) Tj ET",
                glyph_ids("Quarterly").repeat(count.div_ceil(9))
            ),
        )
        .object(3, &TYPE0_FONT.replace("/ToUnicode 4 0 R", ""))
        .object(4, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
        .finish()
}

#[test]
fn chrome_identity_h_text_is_decoded_through_to_unicode() {
    let pdf = read_pdf_text(&chrome_pdf()).expect("Chrome PDF text");
    assert_eq!(
        pdf.text,
        "Quarterly revenue grew because of the pelican migration project.\n\
         Caf\u{e9} r\u{e9}sum\u{e9} office\n\u{65E5}\u{672C}\u{8A9E}\u{306E}\u{30C6}"
    );
    assert_eq!(pdf.undecodable_chars, 0);
    assert!(!pdf.is_incomplete);
}

#[test]
fn letters_positioned_one_by_one_stay_in_their_words() {
    // Chrome moves with `Td` after each kerned pair, and in letter-spaced text
    // after each letter. Widths tell those moves from gaps between table cells.
    let id = glyph_ids;
    let content = format!(
        "BT /F1 10 Tf 1 0 0 -1 8 40 Tm <{}> Tj 5.9 0 Td <{}> Tj 24 0 Td <{}> Tj ET\n\
         BT /F1 10 Tf 1 0 0 -1 8 60 Tm <{}> Tj 60 0 Td <{}> Tj 23 0 Td <{}> Tj ET",
        id("T"),
        id("oday"),
        id("We"),
        id("Name"),
        id("Rate"),
        id("next"),
    );
    let font = TYPE0_FONT.replace(
        "/CIDFontType2",
        "/CIDFontType2 /DW 500 /W [55 [600] 68 70 500]",
    );
    let pdf = Pdf::new()
        .page("/F1 3 0 R", content)
        .object(3, &font)
        .stream(
            4,
            "",
            cmap("1 beginbfrange <0024> <005D> <0041> endbfrange"),
        )
        .finish();
    assert_eq!(
        extract_pdf_text(&pdf).as_deref(),
        Some("Today We\nName\nRate next")
    );

    // The same with a one-byte font and `TJ` adjustments.
    let pdf = Pdf::new()
        .page(
            "/F1 3 0 R",
            "BT /F1 10 Tf 8 40 Td [(T) 80 (od)] TJ 15.2 0 Td (ay) Tj ET",
        )
        .object(
            3,
            "<< /Type /Font /Subtype /TrueType /Encoding /WinAnsiEncoding /FirstChar 84 \
             /Widths [600 500 500 500 500 500 500 500 500 500 500 500 500 500 500 500 500 \
             500 500 500 500 500 500 500 500 500 500 500 500 500 500 500 500 500 500 500 500 500] >>",
        )
        .finish();
    assert_eq!(extract_pdf_text(&pdf).as_deref(), Some("Today"));
}

#[test]
fn quartz_mac_roman_and_subset_fonts_are_decoded() {
    let pdf = read_pdf_text(&quartz_pdf()).expect("Quartz PDF text");
    assert_eq!(
        pdf.text,
        "Quarterly revenue grew because of the pelican migration project.\n\
         Caf\u{e9} na\u{ef}ve r\u{e9}sum\u{e9} \u{2013} \u{201C}quoted\u{201D} words\n\
         \u{65E5}\u{672C}\u{8A9E}"
    );
    assert_eq!(pdf.undecodable_chars, 0);
}

#[test]
fn libreoffice_one_byte_subset_codes_are_decoded() {
    // LibreOffice numbers glyphs 1, 2, 3... in order of first use.
    let text = "Quarterly revenue grew Caf\u{e9} r\u{e9}sum\u{e9}";
    let mut alphabet: Vec<char> = Vec::new();
    let mut codes = String::new();
    for ch in text.chars() {
        let idx = alphabet.iter().position(|&c| c == ch).unwrap_or_else(|| {
            alphabet.push(ch);
            alphabet.len() - 1
        });
        codes.push_str(&format!("{:02X}", idx + 1));
    }
    let targets: String = alphabet
        .iter()
        .map(|&ch| format!("<{:04X}>\n", u32::from(ch)))
        .collect();
    let map = format!(
        "1 begincodespacerange\n<00> <FF>\nendcodespacerange\n1 beginbfrange\n<01> <{:02X}> [{targets}]\nendbfrange",
        alphabet.len()
    );
    let (head, tail) = codes.split_at(20);
    let pdf = Pdf::new()
        .page(
            "/F1 3 0 R",
            format!("0.1 w\nq BT\n56.8 773.9 Td /F1 12 Tf[<{head}>-1<{tail}>]TJ\nET\nQ"),
        )
        .object(
            3,
            "<< /Type /Font /Subtype /TrueType /BaseFont /BAAAAA+LiberationSerif \
             /FontDescriptor << /Flags 4 >> /ToUnicode 4 0 R >>",
        )
        .stream(4, "", map)
        .finish();
    assert_eq!(extract_pdf_text(&pdf).as_deref(), Some(text));
}

#[test]
fn differences_and_built_in_type1_encodings_are_decoded() {
    let program = b"%!PS-AdobeFont-1.0: CMR10\n/Encoding 256 array\n0 1 255 {1 index exch /.notdef put} for\n\
        dup 14 /ffi put\ndup 65 /o put\ndup 66 /c put\ndup 67 /e put\nreadonly def\ncurrentfile eexec \x80\x81";
    let pdf = Pdf::new()
        .page(
            "/F1 3 0 R /F#32 4 0 R",
            b"BT /F1 10 Tf (\x01\x02 X) Tj T* /F2 10 Tf (A\x0EBC) Tj ET",
        )
        .object(
            3,
            "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Custom /Encoding \
             << /BaseEncoding /WinAnsiEncoding /Differences [1 /Eacute /uni00E9 88 /germandbls] >> >>",
        )
        .object(
            4,
            "<< /Type /Font /Subtype /Type1 /BaseFont /GHIJKL+CMR10 /FontDescriptor 5 0 R >>",
        )
        .object(5, "<< /Type /FontDescriptor /Flags 4 /FontFile 6 0 R >>")
        .stream(6, "/Length1 200", program)
        .finish();
    assert_eq!(
        extract_pdf_text(&pdf).as_deref(),
        Some("\u{c9}\u{e9} \u{df}\noffice")
    );
}

#[test]
fn fonts_in_object_streams_and_inherited_resources_are_found() {
    // Word keeps everything but streams in object streams. Resources come from the
    // page tree, the font is set outside BT, and Q restores the first font.
    let parts = [
        (
            10,
            "<< /Type /Page /Parent 11 0 R /Contents [2 0 R 7 0 R] >>".to_owned(),
        ),
        (
            11,
            "<< /Type /Pages /Kids [10 0 R] /Resources 12 0 R >>".to_owned(),
        ),
        (
            12,
            "<< /Font 13 0 R /XObject << /Fm1 8 0 R >> >>".to_owned(),
        ),
        (13, "<< /F1 3 0 R /F2 14 0 R >>".to_owned()),
        (3, TYPE0_FONT.to_owned()),
        (
            14,
            "<< /Type /Font /Subtype /TrueType /Encoding /WinAnsiEncoding >>".to_owned(),
        ),
    ];
    let mut header = String::new();
    let mut body = String::new();
    for (number, object) in &parts {
        header.push_str(&format!("{number} {} ", body.len()));
        body.push_str(object);
        body.push(' ');
    }
    let pdf = Pdf::new()
        .stream(
            2,
            "",
            "/F2 9 Tf q /F1 9 Tf BT 1 0 0 1 72 700 Tm <00340058> Tj ET Q BT 1 0 0 1 72 680 Tm (second) Tj ET q",
        )
        .stream(7, "", "BT 1 0 0 1 72 660 Tm (third) Tj ET Q")
        .stream(8, "/Type /XObject /Subtype /Form", "BT /F1 9 Tf <00340058> Tj ET")
        .stream(4, "", cmap("1 beginbfrange <0024> <005D> <0041> endbfrange"))
        .stream(
            9,
            &format!("/Type /ObjStm /N {} /First {}", parts.len(), header.len()),
            header + &body,
        )
        .finish();
    assert_eq!(
        extract_pdf_text(&pdf).as_deref(),
        Some("Qu\nsecond\nthird\nQu")
    );
}

#[test]
fn uncompressed_two_byte_literal_strings_and_utf16_cmaps_are_decoded() {
    let mut content = b"BT /F1 12 Tf (".to_vec();
    content.extend_from_slice(&[0x65, 0xE5, 0x67, 0x2C, 0x00, b'A']);
    content.extend_from_slice(b") Tj ET");
    let pdf = Pdf::new()
        .object(
            1,
            "<< /Type /Page /Contents 2 0 R /Resources << /Font << /F1 << /Type /Font \
             /Subtype /Type0 /Encoding /UniJIS-UTF16-H >> >> >> >>",
        )
        .raw_stream(2, "", &content)
        .finish();
    assert_eq!(extract_pdf_text(&pdf).as_deref(), Some("\u{65E5}\u{672C}A"));
}

#[test]
fn undecodable_text_is_reported_and_never_returned() {
    // Mostly undecodable: no text at all.
    let mostly = undecodable_pdf(90);
    assert_eq!(read_pdf_text(&mostly), Err(PdfTextError::UndecodableFonts));
    assert_eq!(extract_pdf_text(&mostly), None);
    assert_eq!(
        PdfTextError::UndecodableFonts.to_string(),
        "PDF uses embedded font encodings Shale can't decode"
    );

    // Partly undecodable: the readable part, with the gap reported.
    let partly = read_pdf_text(&undecodable_pdf(9)).expect("readable part");
    assert_eq!(partly.text, "Readable caption text");
    assert_eq!(partly.undecodable_chars, 9);
    assert!(partly.is_incomplete);

    // A font name that the page does not define is not assumed to be plain text.
    let missing = Pdf::new()
        .page("/F1 3 0 R", "BT /Nope 12 Tf (4XDUWHUO UHYHQXH) Tj ET")
        .object(3, TYPE0_FONT)
        .finish();
    assert_eq!(read_pdf_text(&missing), Err(PdfTextError::UndecodableFonts));
}

#[test]
fn encrypted_pdfs_are_rejected() {
    let content = b"BT (\x91kq noise that looks like text) Tj ET";
    let mut in_trailer = Pdf::new().raw_stream(2, "", content).0;
    in_trailer.extend_from_slice(b"trailer\n<< /Size 9 /Encrypt 8 0 R /Root 1 0 R >>\n%%EOF\n");
    assert_eq!(read_pdf_text(&in_trailer), Err(PdfTextError::Encrypted));

    let in_xref_stream = Pdf::new()
        .raw_stream(2, "", content)
        .stream(3, "/Type /XRef /Encrypt 8 0 R", [0u8; 8])
        .finish();
    assert_eq!(read_pdf_text(&in_xref_stream), Err(PdfTextError::Encrypted));
}

#[test]
fn newer_revision_of_a_page_replaces_the_old_one() {
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";
    let pdf = Pdf::new()
        .page("/F1 3 0 R", "BT /F1 9 Tf (old wording) Tj ET")
        .object(3, font)
        .stream(2, "", "BT /F1 9 Tf (new wording) Tj ET")
        .finish();
    assert_eq!(extract_pdf_text(&pdf).as_deref(), Some("new wording"));
}

#[test]
fn page_content_left_behind_by_an_edit_is_neither_read_nor_counted() {
    const FONT: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";
    let expect_only = |pdf: Vec<u8>, text: &str| {
        let pdf = read_pdf_text(&pdf).expect("readable PDF");
        assert_eq!(pdf.text, text);
        assert_eq!(pdf.undecodable_chars, 0);
        assert!(!pdf.is_incomplete);
    };

    // The new content has a new object number, and nothing refers to stream 2.
    let edited = || {
        Pdf::new()
            .page("/F1 3 0 R", "BT /F1 9 Tf (old wording) Tj ET")
            .object(3, FONT)
            .object(
                1,
                "<< /Type /Page /Contents 9 0 R /Resources << /Font << /F1 3 0 R >> >> >>",
            )
            .stream(9, "", "BT /F1 9 Tf (new wording) Tj ET")
    };
    expect_only(edited().finish(), "new wording");

    // The same with a page tree. The newest trailer and `/Pages` decide which pages
    // exist: page 5 was deleted, but its objects are still there.
    let with_tree = edited()
        .object(
            5,
            "<< /Type /Page /Contents 6 0 R /Resources << /Font << /F9 99 0 R >> >> >>",
        )
        .stream(6, "", "BT /F9 9 Tf (text of a deleted page) Tj ET")
        .object(90, "<< /Type /Catalog /Pages 91 0 R >>")
        .object(91, "<< /Type /Pages /Kids [5 0 R 1 0 R] /Count 2 >>")
        .object(91, "<< /Type /Pages /Kids [92 0 R] /Count 1 >>")
        .object(
            92,
            "<< /Type /Pages /Kids [1 0 R 91 0 R 92 0 R] /Count 1 >>",
        );
    expect_only(with_tree.finish(), "new wording");
}

#[test]
fn content_the_page_tree_cannot_account_for_is_still_counted() {
    let opaque = || {
        Pdf::new()
            .page("/F1 3 0 R", "BT /F1 9 Tf (short) Tj ET")
            .object(3, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
            .stream(7, "", "BT /F2 9 Tf (from a page that is hidden) Tj ET")
            .object(90, "<< /Type /Catalog /Pages 91 0 R >>")
    };
    // Page 8 is listed but not in the file.
    let missing_page = opaque()
        .object(91, "<< /Type /Pages /Kids [1 0 R 8 0 R] >>")
        .finish();
    // An object stream that cannot be unpacked may hold a page.
    let unread_objects = opaque()
        .object(91, "<< /Type /Pages /Kids [1 0 R] >>")
        .raw_stream(8, "/Type /ObjStm /N 1 /First 4 /Filter /LZWDecode", b"x")
        .finish();
    for pdf in [missing_page, unread_objects] {
        assert_eq!(read_pdf_text(&pdf), Err(PdfTextError::UndecodableFonts));
    }
}

#[test]
fn text_in_nested_forms_and_annotations_belongs_to_the_page() {
    let pdf = Pdf::new()
        .object(
            1,
            "<< /Type /Page /Contents 2 0 R /Annots [10 0 R 11 0 R] /Resources << \
             /Font << /F1 3 0 R >> /XObject << /Outer 4 0 R >> >> >>",
        )
        .object(3, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
        .stream(2, "", "BT /F1 9 Tf (page) Tj ET /Outer Do")
        .stream(
            4,
            "/Subtype /Form /Resources << /XObject << /Inner 5 0 R /Loop 4 0 R >> /Font << /F1 3 0 R >> >>",
            "/Inner Do",
        )
        .stream(5, "/Subtype /Form", "BT /F1 9 Tf (nested) Tj ET")
        .object(10, "<< /Subtype /Widget /AP << /N 12 0 R >> >>")
        .object(
            11,
            "<< /Subtype /Widget /AS /On /AP << /N << /On 13 0 R /Off 14 0 R >> >> >>",
        )
        .stream(12, "/Subtype /Form", "BT /F1 9 Tf (field) Tj ET")
        .stream(13, "/Subtype /Form", "BT /Nope 9 Tf (on) Tj ET")
        // Not shown, so what is missing here does not matter.
        .stream(14, "/Subtype /Form", "BT /Nope 9 Tf (off, and much longer) Tj ET")
        .finish();
    let pdf = read_pdf_text(&pdf).expect("readable PDF");
    assert_eq!(pdf.text, "page\nnested\nfield");
    assert_eq!(pdf.undecodable_chars, 2);
}

#[test]
fn forms_left_behind_by_an_edit_are_not_read() {
    let with_own_font = "/Subtype /Form /Resources << /Font << /F1 3 0 R >> >>";
    let form = |text: &str| format!("BT /F1 9 Tf ({text}) Tj ET");
    let edited = |kids: &str| {
        Pdf::new()
            .object(
                1,
                "<< /Type /Page /Contents 2 0 R /Annots [10 0 R 11 0 R] /Resources << \
                 /Font << /F1 3 0 R >> /XObject << /Body 15 0 R >> >> >>",
            )
            .object(3, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
            .stream(2, "", "/Body Do BT /F1 9 Tf (Form) Tj ET")
            .object(10, "<< /Subtype /Widget /AP << /N 12 0 R >> >>")
            .object(
                11,
                "<< /Subtype /Widget /AS 16 0 R /AP << /N << /On 13 0 R /Off 14 0 R >> >> >>",
            )
            .object(16, "/On")
            .stream(12, with_own_font, form("Salary 50000"))
            .stream(13, with_own_font, form("ticked"))
            .stream(14, with_own_font, form("empty box"))
            .stream(15, with_own_font, form("old page body"))
            // The edit adds new forms and names them in new versions of the objects.
            .object(10, "<< /Subtype /Widget /AP << /N 22 0 R >> >>")
            .stream(22, with_own_font, form("Salary 65000"))
            .object(
                1,
                "<< /Type /Page /Contents 2 0 R /Annots [10 0 R 11 0 R] /Resources << \
                 /Font << /F1 3 0 R >> /XObject << /Body 25 0 R >> >> >>",
            )
            .stream(25, with_own_font, form("new page body"))
            .object(90, "<< /Type /Catalog /Pages 91 0 R >>")
            .object(91, &format!("<< /Type /Pages /Kids [{kids}] >>"))
            .finish()
    };
    let pdf = read_pdf_text(&edited("1 0 R")).expect("readable PDF");
    assert_eq!(pdf.text, "Form\nticked\nSalary 65000\nnew page body");
    assert!(!pdf.is_incomplete);

    // With a page missing from the file, any form may be part of that page.
    let pdf = read_pdf_text(&edited("1 0 R 8 0 R")).expect("readable PDF");
    assert!(pdf.text.contains("Salary 50000"));
}

#[test]
fn names_and_numbers_in_their_own_objects_are_read() {
    // Values of objects start with the line break after `obj`.
    let build = |flags: u32| {
        Pdf::new()
            .page("/F1 3 0 R", b"BT /F1 9 Tf (Caf\xE9) Tj 20 0 Td (s) Tj ET")
            .object(
                3,
                &format!(
                    "<< /Type /Font /Subtype 6 0 R /Encoding 7 0 R /FirstChar 8 0 R \
                     /Widths [9 0 R] /FontDescriptor << /Flags {flags} >> >>"
                ),
            )
            .object(6, "/TrueType")
            .object(7, "% a comment\n/WinAnsiEncoding")
            .object(8, "233")
            .object(9, "500")
            .finish()
    };
    for flags in [4, 32] {
        let pdf = read_pdf_text(&build(flags)).expect("named encoding");
        assert!(pdf.text.starts_with("Caf\u{e9}"), "{}", pdf.text);
        assert_eq!(pdf.undecodable_chars, 0);
    }

    // The base of an encoding dictionary can be indirect as well.
    let base = Pdf::new()
        .page("/F1 3 0 R", b"BT /F1 9 Tf (\x01\x8E) Tj ET")
        .object(
            3,
            "<< /Type /Font /Subtype /TrueType /Encoding 7 0 R \
             /FontDescriptor << /Flags 4 >> >>",
        )
        .object(7, "<< /BaseEncoding 8 0 R /Differences [9 0 R /Eacute] >>")
        .object(8, "/MacRomanEncoding")
        .object(9, "1")
        .finish();
    assert_eq!(extract_pdf_text(&base).as_deref(), Some("\u{c9}\u{e9}"));
}

#[test]
fn object_streams_do_not_use_up_the_allowance_for_page_content() {
    const MIB: usize = 1024 * 1024;
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";
    let packed = |padding: usize| format!("20 0 (structure tree){}", " ".repeat(padding));
    let page_part = |text: &str, padding: usize| {
        format!("{}BT /F1 9 Tf ({text}) Tj T* ET", " ".repeat(padding))
    };
    let build = |object_bytes: usize, page_bytes: usize| {
        Pdf::new()
            .object(
                1,
                "<< /Type /Page /Contents [2 0 R 4 0 R] /Resources << /Font << /F1 3 0 R >> >> >>",
            )
            .object(3, font)
            .stream(2, "", page_part("start", 0))
            .stream(8, "/Type /ObjStm /N 1 /First 5", packed(object_bytes))
            .stream(4, "", page_part("end", page_bytes))
            .finish()
    };

    let tagged = read_pdf_text(&build(6 * MIB, 3 * MIB)).expect("tagged PDF");
    assert_eq!(tagged.text, "start\nend");
    assert!(!tagged.exceeds_limits && !tagged.is_incomplete);

    // Whatever is over either limit is reported.
    for pdf in [build(0, 9 * MIB), build(9 * MIB, 0)] {
        let cut = read_pdf_text(&pdf).expect("part of the text");
        assert!(cut.text.starts_with("start"));
        assert!(cut.exceeds_limits && cut.is_incomplete);
        assert_eq!(cut.undecodable_chars, 0);
    }
    let nothing_left = Pdf::new()
        .page("/F1 3 0 R", page_part("all of it", 9 * MIB))
        .object(3, font)
        .finish();
    assert_eq!(read_pdf_text(&nothing_left), Err(PdfTextError::TooLarge));
}

#[test]
fn bitmap_tex_fonts_named_by_code_are_decoded() {
    let with_subtype = |subtype: &str| {
        Pdf::new()
            .page("/F1 3 0 R", "BT /F1 9 Tf (TeX\x01) Tj ET")
            .object(
                3,
                &format!(
                    "<< /Type /Font /Subtype /{subtype} /FontMatrix [0.01 0 0 0.01 0 0] \
                     /FirstChar 1 /Widths [50] /FontDescriptor << /Flags 4 >> /Encoding \
                     << /Differences [1 /a1 84 /a84 88 /a88 101 /a101 /a7] >> >>"
                ),
            )
            .finish()
    };
    let pdf = read_pdf_text(&with_subtype("Type3")).expect("bitmap font");
    assert_eq!(pdf.text, "TeX");
    assert_eq!(pdf.undecodable_chars, 1, "code 1 is not ASCII");
    // Elsewhere such a name says nothing about the character.
    assert_eq!(
        read_pdf_text(&with_subtype("Type1")),
        Err(PdfTextError::UndecodableFonts)
    );
}

#[test]
fn character_codes_near_the_integer_limit_do_not_overflow() {
    let simple = Pdf::new()
        .page("/F1 3 0 R", "BT /F1 9 Tf (simple) Tj ET")
        .object(
            3,
            "<< /Type /Font /Subtype /TrueType /Encoding /WinAnsiEncoding \
             /FirstChar 4294967295 /Widths [500 500 500] >>",
        )
        .finish();
    assert_eq!(extract_pdf_text(&simple).as_deref(), Some("simple"));

    let composite = Pdf::new()
        .page("/F1 3 0 R", "BT /F1 9 Tf <0001> Tj ET")
        .object(
            3,
            &TYPE0_FONT.replace(
                "/CIDFontType2",
                "/CIDFontType2 /W [4294967295 [500 500 500]]",
            ),
        )
        .stream(4, "", cmap("1 beginbfchar\n<0001> <0041>\nendbfchar"))
        .finish();
    assert_eq!(extract_pdf_text(&composite).as_deref(), Some("A"));
}

#[test]
fn stream_data_that_ends_in_a_letter_does_not_hide_later_objects() {
    // Ghostscript writes `endstream` straight after the data and an indirect
    // `/Length`, so the end has to be found by looking for the keyword.
    let mut pdf = Pdf::new().0;
    pdf.extend_from_slice(
        b"2 0 obj\n<</Length 7 0 R>>\nstream\nBT /F1 9 Tf (found) Tj ET\nWendstream\nendobj\n",
    );
    let pdf = Pdf(pdf)
        .object(
            1,
            "<< /Type /Page /Contents 2 0 R /Resources << /Font << /F1 3 0 R >> >> >>",
        )
        .object(3, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
        .stream(8, "", "BT ET")
        .finish();
    assert_eq!(extract_pdf_text(&pdf).as_deref(), Some("found"));
}

#[test]
fn hostile_structures_finish_quickly() {
    let started = Instant::now();

    // Reference and page-tree cycles, and nesting beyond any real file.
    let cycles = Pdf::new()
        .object(1, "<< /Type /Page /Parent 5 0 R /Contents 2 0 R >>")
        .object(5, "<< /Type /Pages /Parent 5 0 R /Resources 6 0 R >>")
        .object(6, "7 0 R")
        .object(7, "6 0 R")
        .object(8, &"[<<".repeat(50_000))
        .stream(2, "", "BT /F1 12 Tf (cycle) Tj ET")
        .finish();
    let _ = read_pdf_text(&cycles);

    // Many pages that each point at one very large dictionary.
    let mut shared = Pdf::new().object(
        5,
        &format!("<< /Type /Pages {} >>", "/K [1 2 3] ".repeat(50_000)),
    );
    for number in 10..5_000 {
        shared = shared.object(number, "<< /Type /Page /Parent 5 0 R >>");
    }
    let _ = read_pdf_text(&shared.finish());

    // Objects nested textually, so that each one contains all that follow.
    let mut overlapping = b"%PDF-1.7\n".to_vec();
    for number in 0..40_000 {
        overlapping.extend_from_slice(format!("{number} 0 obj <</A [").as_bytes());
    }
    let _ = read_pdf_text(&overlapping);

    // Unterminated inline dictionaries in a content stream.
    let unterminated = Pdf::new().stream(2, "", "BT <<(".repeat(100_000)).finish();
    let _ = read_pdf_text(&unterminated);

    // Text amplification: two-byte codes that each expand to 32 characters.
    let amplified = Pdf::new()
        .page(
            "/F1 3 0 R",
            format!("BT /F1 1 Tf <{}> Tj ET", "0001".repeat(1_000_000)),
        )
        .object(3, TYPE0_FONT)
        .stream(
            4,
            "",
            cmap(&format!(
                "1 beginbfchar <0001> <{}> endbfchar",
                "0041".repeat(32)
            )),
        )
        .finish();
    if let Ok(pdf) = read_pdf_text(&amplified) {
        assert!(pdf.text.len() <= 8 * 1024 * 1024 + 64);
    }

    // One CMap over the size limit costs that font, not a crash.
    let huge_cmap = Pdf::new()
        .page("/F1 3 0 R", "BT /F1 1 Tf <0001> Tj ET")
        .object(3, TYPE0_FONT)
        .stream(4, "", "beginbfchar <0001> <0041> ".repeat(100_000))
        .finish();
    assert_eq!(
        read_pdf_text(&huge_cmap),
        Err(PdfTextError::UndecodableFonts)
    );

    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(30),
        "hostile PDFs took {elapsed:?}"
    );
}

#[test]
fn knowledge_index_finds_real_words_and_reports_unreadable_pdfs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("docs");
    std::fs::create_dir_all(&root).expect("mkdir");
    std::fs::write(root.join("chrome.pdf"), chrome_pdf()).expect("write");
    std::fs::write(root.join("opaque.pdf"), undecodable_pdf(90)).expect("write");
    std::fs::write(root.join("partial.pdf"), undecodable_pdf(9)).expect("write");

    let db_path = dir.path().join("shale.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).expect("open store");
    let folder = store.add_knowledge_folder("PDFs", &root).expect("folder");
    let stats = store.index_knowledge_folder(&folder.id).expect("index");
    assert_eq!(stats.files_indexed, 2);
    assert_eq!(stats.files_skipped, 1);
    assert_eq!(stats.pdfs_unreadable, 2);

    let find = |query: &str| {
        store
            .query_knowledge(None, query, 5)
            .expect("query")
            .passages
    };
    assert_eq!(find("pelican migration")[0].relative_path, "chrome.pdf");

    // A document indexed before fonts were decoded has a hash without the
    // extractor prefix. It must be read again although the file is unchanged.
    let conn = rusqlite::Connection::open(&db_path).expect("open sqlite");
    let changed = conn
        .execute(
            "UPDATE knowledge_documents SET content_hash = replace(content_hash, 'pdf2-', '') \
             WHERE relative_path = 'chrome.pdf'",
            [],
        )
        .expect("age the row");
    assert_eq!(changed, 1);
    let stats = store.index_knowledge_folder(&folder.id).expect("reindex");
    assert_eq!(stats.files_indexed, 1);
    let stats = store.index_knowledge_folder(&folder.id).expect("reindex");
    assert_eq!(stats.files_indexed, 0);
}
