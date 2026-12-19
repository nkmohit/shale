use super::*;

#[test]
fn pdf_extractor_handles_escapes_arrays_hex_and_corrupt_bytes() {
    let pdf =
        b"%PDF-1.4\nstream\nBT\n[(Hello ) -20 (World\\(1\\))] TJ\n<5368616c65> Tj\nET\nendstream\n";
    let text = extract_pdf_text(pdf).expect("valid uncompressed pdf text");
    assert!(text.contains("Hello World(1)"), "got: {text}");
    assert!(text.contains("Shale"), "got: {text}");

    // Standard PDF 1.7 §7.5.2 binary header comment (% followed by 4 bytes >= 0x80).
    let pdf_binary_header =
        b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n1 0 obj\nstream\nBT\n(Binary header comment PDF) Tj\nET\nendstream\nendobj\n%%EOF\n";
    let header_text =
        extract_pdf_text(pdf_binary_header).expect("PDF 1.7 binary header comment should parse");
    assert!(
        header_text.contains("Binary header comment PDF"),
        "got: {header_text}"
    );

    assert!(extract_pdf_text(b"not a pdf at all").is_none());
    assert!(extract_pdf_text(b"%PDF-1.4\nstream\n\x00\x01\xff\xfe\nendstream").is_none());
}

fn zlib_compress(input: &[u8]) -> Vec<u8> {
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(input).expect("zlib write");
    encoder.finish().expect("zlib finish")
}

fn build_flate_pdf(content_stream: &[u8], filter_decl: &str, crlf_stream: bool) -> Vec<u8> {
    let compressed = zlib_compress(content_stream);
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n1 0 obj\n<< ");
    pdf.extend_from_slice(filter_decl.as_bytes());
    pdf.extend_from_slice(format!(" /Length {} >>", compressed.len()).as_bytes());
    if crlf_stream {
        pdf.extend_from_slice(b"stream\r\n");
    } else {
        pdf.extend_from_slice(b"\nstream\n");
    }
    pdf.extend_from_slice(&compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
    pdf
}

#[test]
fn pdf_flatedecode_compressed_indexing_and_cited_retrieval() {
    let content = b"BT\n/F1 12 Tf\n(Hello Knowledge Base) Tj\nT*\n(FlateDecode compressed retrieval works) Tj\nET\n";
    let pdf_single = build_flate_pdf(content, "/Filter /FlateDecode", false);
    let text_single =
        extract_pdf_text(&pdf_single).expect("FlateDecode single-filter PDF should extract");
    assert!(
        text_single.contains("Hello Knowledge Base"),
        "got: {text_single}"
    );
    assert!(
        text_single.contains("FlateDecode compressed retrieval works"),
        "got: {text_single}"
    );

    // Array filter syntax `/Filter [ /FlateDecode ]` + `>>stream\r\n` boundary.
    let pdf_array = build_flate_pdf(content, "/Filter [ /FlateDecode ]", true);
    let text_array =
        extract_pdf_text(&pdf_array).expect("FlateDecode array-filter PDF should extract");
    assert!(
        text_array.contains("Hello Knowledge Base"),
        "got: {text_array}"
    );

    // End-to-end indexing and cited retrieval through Store.
    let dir = tempdir().unwrap();
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).unwrap();
    fs::write(docs_dir.join("compressed_spec.pdf"), &pdf_single).unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("PDFs", &docs_dir).unwrap();
    let stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats.files_indexed, 1);

    let hits = store
        .query_knowledge(None, "FlateDecode compressed retrieval", 5)
        .unwrap();
    assert_eq!(hits.passages.len(), 1);
    assert_eq!(hits.passages[0].relative_path, "compressed_spec.pdf");
    assert!(
        hits.passages[0]
            .excerpt
            .contains("FlateDecode compressed retrieval works")
    );
}

#[test]
fn pdf_flatedecode_zip_bomb_is_safely_capped_without_oom() {
    // Construct a >10 MiB payload of repetitive valid PDF text that compresses
    // to only a few KiB, exceeding the 8 MiB per-stream decompression cap.
    let line = b"BT (zipbomb_payload_line_0123456789) Tj ET\n";
    let target_bytes = shale_store::pdf::MAX_PDF_DECOMPRESSED_STREAM_BYTES + 2 * 1024 * 1024;
    let mut bomb_plain = Vec::with_capacity(target_bytes + line.len());
    while bomb_plain.len() < target_bytes {
        bomb_plain.extend_from_slice(line);
    }

    let bomb_pdf = build_flate_pdf(&bomb_plain, "/Filter /FlateDecode", false);
    assert!(
        bomb_pdf.len() < 128 * 1024,
        "fixture should be a genuine high-ratio compression bomb (got {} bytes)",
        bomb_pdf.len()
    );

    // Must return None cleanly without OOM or panic.
    assert!(extract_pdf_text(&bomb_pdf).is_none());

    // A PDF with a valid small stream followed by a bomb stream still preserves
    // the valid stream's text and safely rejects the bomb stream.
    let good_compressed = zlib_compress(b"BT (Safe preamble content) Tj ET\n");
    let bomb_compressed = zlib_compress(&bomb_plain);
    let mut mixed_pdf = Vec::new();
    mixed_pdf.extend_from_slice(b"%PDF-1.7\n1 0 obj\n<< /Filter /FlateDecode /Length ");
    mixed_pdf.extend_from_slice(good_compressed.len().to_string().as_bytes());
    mixed_pdf.extend_from_slice(b" >>\nstream\n");
    mixed_pdf.extend_from_slice(&good_compressed);
    mixed_pdf.extend_from_slice(b"\nendstream\nendobj\n2 0 obj\n<< /Filter /FlateDecode /Length ");
    mixed_pdf.extend_from_slice(bomb_compressed.len().to_string().as_bytes());
    mixed_pdf.extend_from_slice(b" >>\nstream\n");
    mixed_pdf.extend_from_slice(&bomb_compressed);
    mixed_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let mixed_text =
        extract_pdf_text(&mixed_pdf).expect("valid stream before bomb should still extract");
    assert!(
        mixed_text.contains("Safe preamble content"),
        "got: {mixed_text}"
    );
    assert!(
        !mixed_text.contains("zipbomb_payload_line"),
        "bomb stream must not be extracted"
    );
}

#[test]
fn pdf_stream_keyword_boundary_ignores_literal_stream_substrings() {
    let pdf = concat!(
        "%PDF-1.7\n",
        "% comment mentioning stream\n",
        "1 0 obj\n",
        "<< /Title (Upstream Architecture) /Subject (Downstream Bitstream Pipeline) >>\n",
        "endobj\n",
        "2 0 obj\n",
        "<< /Length 36 >>\n",
        "stream\n",
        "BT (Target Content Alpha) Tj ET\n",
        "endstream\n",
        "endobj\n",
        "%%EOF\n",
    );

    let text = extract_pdf_text(pdf.as_bytes())
        .expect("PDF with 'Upstream' metadata before stream must extract cleanly");
    assert_eq!(text, "Target Content Alpha");
}

#[test]
fn pdf_utf16be_and_latin1_non_ascii_string_decoding() {
    // 1. UTF-16BE BOM hex strings: accented Latin ("Café"), CJK ("日本語"), surrogate pair ("🚀").
    let utf16_pdf = concat!(
        "%PDF-1.7\n",
        "1 0 obj\n",
        "stream\n",
        "BT\n",
        "<FEFF00430061006600E9> Tj\n",
        "T*\n",
        "<FEFF65E5672C8A9E> Tj\n",
        "T*\n",
        "<FEFFD83DDE80> Tj\n",
        "T*\n",
        "<EFBBBF555446382D436166C3A9> Tj\n",
        "ET\n",
        "endstream\n",
        "endobj\n",
        "%%EOF\n",
    );
    let utf16_text =
        extract_pdf_text(utf16_pdf.as_bytes()).expect("UTF-16BE BOM hex strings should decode");
    assert!(utf16_text.contains("Café"), "got: {utf16_text}");
    assert!(utf16_text.contains("日本語"), "got: {utf16_text}");
    assert!(utf16_text.contains("🚀"), "got: {utf16_text}");
    assert!(utf16_text.contains("UTF8-Café"), "got: {utf16_text}");

    // 2. Non-ASCII Latin-1 / WinAnsi literal & hex strings (raw high bytes, octal escapes, hex).
    let mut latin1_pdf = Vec::new();
    latin1_pdf.extend_from_slice(b"%PDF-1.7\n1 0 obj\nstream\nBT\n");
    latin1_pdf.extend_from_slice(b"(Caf\xE9 r\\351sum\\351 na\xEFve Se\xF1or fa\xE7ade) Tj\nT*\n");
    latin1_pdf.extend_from_slice(b"(Price 100\x80 \x97 \xFCber) Tj\nT*\n");
    latin1_pdf.extend_from_slice(b"<436166E9> Tj\n");
    latin1_pdf.extend_from_slice(b"ET\nendstream\nendobj\n%%EOF\n");

    let latin1_text =
        extract_pdf_text(&latin1_pdf).expect("Latin-1 / WinAnsi PDF strings should decode");
    assert!(
        latin1_text.contains("Café résumé naïve Señor façade"),
        "got: {latin1_text}"
    );
    assert!(
        latin1_text.contains("Price 100€ — über"),
        "got: {latin1_text}"
    );

    // 3. UTF-16BE BOM literal string inside a FlateDecode stream.
    let utf16_literal_stream = b"BT (\xFE\xFF\x00C\x00a\x00f\x00\xE9) Tj ET\n";
    let utf16_literal_pdf = build_flate_pdf(utf16_literal_stream, "/Filter /FlateDecode", false);
    let utf16_literal_text = extract_pdf_text(&utf16_literal_pdf)
        .expect("UTF-16BE literal string in FlateDecode stream should decode");
    assert_eq!(utf16_literal_text, "Café");
}

#[test]
fn pdf_tj_kerning_array_inserts_word_spaces() {
    let pdf = concat!(
        "%PDF-1.7\n",
        "1 0 obj\n",
        "stream\n",
        "BT\n",
        "[(Rust) -240 (Memory) -240 (Safety)] TJ\n",
        "T*\n",
        "[(Ke) -20 (rning)] TJ\n",
        "T*\n",
        "[(Word) -120 (Boundary)] TJ\n",
        "T*\n",
        "[(Already ) -250 (Spaced)] TJ\n",
        "T*\n",
        "[-300 (Indented) -200 (Text)] TJ\n",
        "ET\n",
        "endstream\n",
        "endobj\n",
        "%%EOF\n",
    );

    let text = extract_pdf_text(pdf.as_bytes()).expect("TJ kerning PDF should extract");
    assert!(text.contains("Rust Memory Safety"), "got: {text}");
    assert!(text.contains("Kerning"), "got: {text}");
    assert!(text.contains("Word Boundary"), "got: {text}");
    assert!(text.contains("Already Spaced"), "got: {text}");
    assert!(
        !text.contains("Already  Spaced"),
        "should not insert duplicate spaces: {text}"
    );
    assert!(text.contains("Indented Text"), "got: {text}");

    // Verify FTS5 word matching works on TJ-spaced PDF text.
    let dir = tempdir().unwrap();
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).unwrap();
    fs::write(docs_dir.join("kerning.pdf"), pdf.as_bytes()).unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("Kerning", &docs_dir).unwrap();
    store.index_knowledge_folder(&folder.id).unwrap();

    let hits = store
        .query_knowledge(None, "Rust Memory Safety", 5)
        .unwrap();
    assert_eq!(hits.passages.len(), 1);
    assert_eq!(hits.passages[0].relative_path, "kerning.pdf");
}
