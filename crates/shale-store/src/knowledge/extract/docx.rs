//! Bounded, safe `.docx` (OOXML WordprocessingML) text extractor.
//!
//! Reads `word/document.xml` plus bounded headers, footnotes, endnotes, and footers
//! from a validated ZIP archive, strips XML markup via DTD-disabled `roxmltree`,
//! preserves paragraph and table cell/row boundaries, skips tracked deletions and
//! Word field instruction codes, and enforces strict archive and output size caps.

use roxmltree::{Node, NodeType};

use super::xml::parse_xml_strict;
use super::zip::ZipArchive;
use super::{ExtractError, MAX_EXTRACTED_TEXT_BYTES, MAX_XML_DEPTH};

/// Maximum number of header or footer XML parts read from one `.docx`.
const MAX_DOCX_AUX_PARTS: usize = 16;

/// Extracts readable plain text from a `.docx` container.
pub fn extract_docx_text(bytes: &[u8]) -> Result<String, ExtractError> {
    extract_docx_text_bounded(bytes, MAX_EXTRACTED_TEXT_BYTES)
}

/// Like [`extract_docx_text`] with an explicit output byte cap.
pub fn extract_docx_text_bounded(
    bytes: &[u8],
    max_text_bytes: usize,
) -> Result<String, ExtractError> {
    let mut archive = ZipArchive::open(bytes)?;

    let main_path = resolve_main_document_path(&mut archive)?;
    let mut parts: Vec<String> = vec![main_path.clone()];

    // Collect bounded auxiliary parts (footnotes, endnotes, headers, footers) in deterministic order.
    let mut headers: Vec<(u64, String)> = Vec::new();
    let mut footers: Vec<(u64, String)> = Vec::new();
    let mut has_footnotes = false;
    let mut has_endnotes = false;

    for name in archive.file_names() {
        if name == main_path {
            continue;
        }
        if name == "word/footnotes.xml" {
            has_footnotes = true;
        } else if name == "word/endnotes.xml" {
            has_endnotes = true;
        } else if let Some(num) = numbered_word_part_index(name, "word/header") {
            headers.push((num, name.to_owned()));
        } else if let Some(num) = numbered_word_part_index(name, "word/footer") {
            footers.push((num, name.to_owned()));
        }
    }
    headers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    headers.truncate(MAX_DOCX_AUX_PARTS);
    footers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    footers.truncate(MAX_DOCX_AUX_PARTS);

    if has_footnotes {
        parts.push("word/footnotes.xml".to_owned());
    }
    if has_endnotes {
        parts.push("word/endnotes.xml".to_owned());
    }
    parts.extend(headers.into_iter().map(|(_, name)| name));
    parts.extend(footers.into_iter().map(|(_, name)| name));

    let mut out = String::new();
    for (idx, part_path) in parts.iter().enumerate() {
        if out.len() >= max_text_bytes {
            break;
        }
        let xml_bytes = archive.read_entry(part_path)?;
        let xml_str = decode_xml_part(&xml_bytes)?;
        let remaining = max_text_bytes.saturating_sub(out.len() + usize::from(!out.is_empty()) * 2);
        if remaining == 0 {
            break;
        }
        match extract_wordprocessing_xml(&xml_str, remaining) {
            Ok(part_text) => {
                if !part_text.trim().is_empty() {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str(&part_text);
                }
            }
            Err(ExtractError::NoText) => {
                // Empty header/footer/footnote part is normal; primary document checked at end.
                let _ = idx;
            }
            Err(err) => return Err(err),
        }
    }

    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    if out.trim().is_empty() {
        Err(ExtractError::NoText)
    } else {
        Ok(out)
    }
}

fn numbered_word_part_index(name: &str, prefix: &str) -> Option<u64> {
    let mid = name.strip_prefix(prefix)?.strip_suffix(".xml")?;
    if mid.is_empty() || !mid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(mid.parse::<u64>().unwrap_or(u64::MAX))
}

fn resolve_main_document_path(archive: &mut ZipArchive<'_>) -> Result<String, ExtractError> {
    if archive.contains("word/document.xml") {
        return Ok("word/document.xml".to_owned());
    }
    if archive.contains("_rels/.rels") {
        let rels_bytes = archive.read_entry("_rels/.rels")?;
        let rels_str = decode_xml_part(&rels_bytes)?;
        let doc = parse_xml_strict(&rels_str)?;
        for node in doc.descendants() {
            if node.node_type() == NodeType::Element && node.tag_name().name() == "Relationship" {
                let is_office_doc = node
                    .attribute("Type")
                    .is_some_and(|t| t.ends_with("/officeDocument"));
                if is_office_doc && let Some(target) = node.attribute("Target") {
                    let normalized = target.trim_start_matches('/');
                    if archive.contains(normalized) {
                        return Ok(normalized.to_owned());
                    }
                }
            }
        }
    }
    Err(ExtractError::Malformed)
}

fn decode_xml_part(bytes: &[u8]) -> Result<String, ExtractError> {
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return Ok(utf8.strip_prefix('\u{feff}').unwrap_or(utf8).to_owned());
    }
    shale_core::decode_text_bytes(bytes, false)
        .map(|decoded| decoded.text)
        .map_err(|_| ExtractError::Malformed)
}

/// Extracts paragraphs and tables from WordprocessingML XML iteratively with DTDs disabled.
fn extract_wordprocessing_xml(xml: &str, max_text_bytes: usize) -> Result<String, ExtractError> {
    let trimmed = xml.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(ExtractError::NoText);
    }
    let doc = parse_xml_strict(trimmed)?;

    let mut out = String::new();
    let mut cell_depth = 0usize;
    let mut cell_has_text = false;
    let mut row_has_text = false;
    let mut para_has_text = false;
    let mut pending_newline = false;
    let mut pending_cell_sep = false;

    enum Frame<'a, 'input> {
        Enter(Node<'a, 'input>, usize),
        LeaveParagraph,
        LeaveCell,
        LeaveRow,
    }

    let mut stack = vec![Frame::Enter(doc.root(), 0)];
    while let Some(frame) = stack.pop() {
        if out.len() >= max_text_bytes {
            break;
        }
        match frame {
            Frame::LeaveParagraph => {
                if para_has_text {
                    if cell_depth > 0 {
                        // Multiple paragraphs inside a single table cell stay on the row.
                        cell_has_text = true;
                    } else {
                        pending_newline = true;
                    }
                }
                para_has_text = false;
            }
            Frame::LeaveCell => {
                cell_depth = cell_depth.saturating_sub(1);
                if cell_has_text {
                    row_has_text = true;
                    pending_cell_sep = true;
                }
                cell_has_text = false;
            }
            Frame::LeaveRow => {
                pending_cell_sep = false;
                if row_has_text {
                    pending_newline = true;
                }
                row_has_text = false;
            }
            Frame::Enter(node, depth) => {
                if depth > MAX_XML_DEPTH {
                    return Err(ExtractError::TooLarge);
                }
                match node.node_type() {
                    NodeType::Root => {
                        let children: Vec<_> = node.children().collect();
                        for child in children.into_iter().rev() {
                            stack.push(Frame::Enter(child, depth + 1));
                        }
                    }
                    NodeType::Element => {
                        let name = node.tag_name().name();
                        // Skip tracked deletions, field codes, AlternateContent fallbacks,
                        // and footnote/endnote separator boilerplate.
                        if matches!(
                            name,
                            "del" | "delText" | "moveFrom" | "instrText" | "Fallback"
                        ) {
                            continue;
                        }
                        if matches!(name, "footnote" | "endnote")
                            && node.attributes().any(|a| {
                                a.name() == "type"
                                    && matches!(a.value(), "separator" | "continuationSeparator")
                            })
                        {
                            continue;
                        }

                        match name {
                            "t" => {
                                for child in node.children().filter(Node::is_text) {
                                    if out.len() >= max_text_bytes {
                                        break;
                                    }
                                    if let Some(text) = child.text() {
                                        emit_docx_run(
                                            text,
                                            &mut out,
                                            &mut pending_newline,
                                            &mut pending_cell_sep,
                                            &mut para_has_text,
                                            &mut cell_has_text,
                                            cell_depth > 0,
                                            max_text_bytes,
                                        );
                                    }
                                }
                            }
                            "tab" => {
                                emit_docx_run(
                                    " ",
                                    &mut out,
                                    &mut pending_newline,
                                    &mut pending_cell_sep,
                                    &mut para_has_text,
                                    &mut cell_has_text,
                                    cell_depth > 0,
                                    max_text_bytes,
                                );
                            }
                            "noBreakHyphen" => {
                                emit_docx_run(
                                    "-",
                                    &mut out,
                                    &mut pending_newline,
                                    &mut pending_cell_sep,
                                    &mut para_has_text,
                                    &mut cell_has_text,
                                    cell_depth > 0,
                                    max_text_bytes,
                                );
                            }
                            "br" | "cr" => {
                                if cell_depth > 0 {
                                    emit_docx_run(
                                        " ",
                                        &mut out,
                                        &mut pending_newline,
                                        &mut pending_cell_sep,
                                        &mut para_has_text,
                                        &mut cell_has_text,
                                        true,
                                        max_text_bytes,
                                    );
                                } else if !out.is_empty() {
                                    pending_newline = true;
                                }
                            }
                            "p" => {
                                if cell_depth > 0 && cell_has_text {
                                    // Separate multiple paragraphs inside one table cell with space.
                                    if !out.ends_with([' ', '\n']) && out.len() < max_text_bytes {
                                        out.push(' ');
                                    }
                                }
                                para_has_text = false;
                                stack.push(Frame::LeaveParagraph);
                                let children: Vec<_> = node.children().collect();
                                for child in children.into_iter().rev() {
                                    stack.push(Frame::Enter(child, depth + 1));
                                }
                            }
                            "tc" => {
                                cell_depth += 1;
                                cell_has_text = false;
                                stack.push(Frame::LeaveCell);
                                let children: Vec<_> = node.children().collect();
                                for child in children.into_iter().rev() {
                                    stack.push(Frame::Enter(child, depth + 1));
                                }
                            }
                            "tr" => {
                                row_has_text = false;
                                pending_cell_sep = false;
                                stack.push(Frame::LeaveRow);
                                let children: Vec<_> = node.children().collect();
                                for child in children.into_iter().rev() {
                                    stack.push(Frame::Enter(child, depth + 1));
                                }
                            }
                            _ => {
                                let children: Vec<_> = node.children().collect();
                                for child in children.into_iter().rev() {
                                    stack.push(Frame::Enter(child, depth + 1));
                                }
                            }
                        }
                    }
                    NodeType::Text | NodeType::PI | NodeType::Comment => {}
                }
            }
        }
    }

    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    if out.trim().is_empty() {
        Err(ExtractError::NoText)
    } else {
        Ok(out)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_docx_run(
    text: &str,
    out: &mut String,
    pending_newline: &mut bool,
    pending_cell_sep: &mut bool,
    para_has_text: &mut bool,
    cell_has_text: &mut bool,
    in_cell: bool,
    max_text_bytes: usize,
) {
    if text.is_empty() || out.len() >= max_text_bytes {
        return;
    }
    // Avoid emitting leading separators for pure-whitespace runs before any paragraph text.
    if !*para_has_text && text.trim().is_empty() {
        return;
    }

    if !out.is_empty() {
        if *pending_newline {
            if out.len() + 1 > max_text_bytes {
                return;
            }
            out.push('\n');
            *pending_newline = false;
            *pending_cell_sep = false;
        } else if *pending_cell_sep {
            if out.len() + 3 > max_text_bytes {
                return;
            }
            out.push_str(" | ");
            *pending_cell_sep = false;
        }
    }

    let remaining = max_text_bytes.saturating_sub(out.len());
    let kept = &text[..text.floor_char_boundary(remaining)];
    out.push_str(kept);
    if !kept.is_empty() {
        *para_has_text = true;
        if in_cell {
            *cell_has_text = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::zip::test_helpers::ZipBuilder;
    use super::*;

    const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

    #[test]
    fn extracts_docx_paragraphs_split_runs_tables_headers_footers_and_footnotes() {
        let document_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="{W_NS}">
  <w:body>
    <w:p>
      <w:r><w:t>Arch</w:t></w:r>
      <w:r><w:t>itecture &amp; Design</w:t></w:r>
      <w:del><w:r><w:delText>DELETED_SECRET</w:delText></w:r></w:del>
      <w:r><w:instrText>HYPERLINK "http://internal"</w:instrText></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Line A</w:t><w:br/><w:t>Line B</w:t></w:r>
    </w:p>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Subsystem</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Owner</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Storage</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Core Team</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#
        );
        let footnotes_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:footnotes xmlns:w="{W_NS}">
  <w:footnote w:type="separator"><w:p><w:r><w:t>---</w:t></w:r></w:p></w:footnote>
  <w:footnote w:id="1"><w:p><w:r><w:t>Footnote: WAL mode enabled.</w:t></w:r></w:p></w:footnote>
</w:footnotes>"#
        );
        let header_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:hdr xmlns:w="{W_NS}"><w:p><w:r><w:t>Engineering Spec v2</w:t></w:r></w:p></w:hdr>"#
        );
        let footer_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:ftr xmlns:w="{W_NS}"><w:p><w:r><w:t>Internal Review Copy</w:t></w:r></w:p></w:ftr>"#
        );

        let docx = ZipBuilder::new()
            .add_deflated("word/document.xml", document_xml.as_bytes())
            .add_deflated("word/footnotes.xml", footnotes_xml.as_bytes())
            .add_stored("word/header1.xml", header_xml.as_bytes())
            .add_stored("word/footer1.xml", footer_xml.as_bytes())
            .finish();

        let text = extract_docx_text(&docx).expect("valid docx");
        assert!(!text.contains("DELETED_SECRET"), "got:\n{text}");
        assert!(!text.contains("HYPERLINK"), "got:\n{text}");
        assert!(text.contains("Architecture & Design"), "got:\n{text}");
        assert!(text.contains("Line A\nLine B"), "got:\n{text}");
        assert!(
            text.contains("Subsystem | Owner\nStorage | Core Team"),
            "got:\n{text}"
        );
        assert!(text.contains("Footnote: WAL mode enabled."), "got:\n{text}");
        assert!(text.contains("Engineering Spec v2"), "got:\n{text}");
        assert!(text.contains("Internal Review Copy"), "got:\n{text}");
    }

    #[test]
    fn rejects_docx_with_xxe_doctype_bomb_or_missing_document() {
        let xxe_xml = r#"<?xml version="1.0"?>
<!DOCTYPE w:document [ <!ENTITY xxe SYSTEM "file:///etc/passwd"> ]>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body><w:p><w:r><w:t>&xxe;</w:t></w:r></w:p></w:body>
</w:document>"#;
        let xxe_docx = ZipBuilder::new()
            .add_stored("word/document.xml", xxe_xml.as_bytes())
            .finish();
        assert_eq!(extract_docx_text(&xxe_docx), Err(ExtractError::DtdDetected));

        let empty_docx = ZipBuilder::new()
            .add_stored("[Content_Types].xml", b"<Types/>")
            .finish();
        assert_eq!(extract_docx_text(&empty_docx), Err(ExtractError::Malformed));
    }

    #[test]
    fn deduplicates_main_path_sorts_headers_numerically_and_preserves_text_around_comments() {
        // 1. Main path deduplication when word/document.xml is absent and _rels/.rels points to
        //    word/footnotes.xml (an auxiliary part name).
        let rels_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/footnotes.xml"/>
</Relationships>"#;
        let single_part_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="{W_NS}">
  <w:body>
    <w:p><w:r><w:t><!-- leading comment -->Hello<!-- middle --> World</w:t></w:r></w:p>
  </w:body>
</w:document>"#
        );
        let dedup_docx = ZipBuilder::new()
            .add_stored("_rels/.rels", rels_xml.as_bytes())
            .add_stored("word/footnotes.xml", single_part_xml.as_bytes())
            .finish();
        let dedup_text = extract_docx_text(&dedup_docx).expect("dedup docx");
        assert_eq!(dedup_text, "Hello World");

        // 2. Numeric sorting of headerN.xml across 1..=18 so header2..header9 are kept before
        //    header10..header16 and header17/header18 are truncated at MAX_DOCX_AUX_PARTS (16).
        let main_doc = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>Main Body</w:t></w:r></w:p></w:body></w:document>"#
        );
        let mut builder = ZipBuilder::new().add_stored("word/document.xml", main_doc.as_bytes());
        // Insert in reverse/scrambled order to ensure numeric sorting drives order and truncation.
        for n in (1..=18).rev() {
            let hdr = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<w:hdr xmlns:w="{W_NS}"><w:p><w:r><w:t>HDR_{n:02}_TOKEN</w:t></w:r></w:p></w:hdr>"#
            );
            builder = builder.add_stored(&format!("word/header{n}.xml"), hdr.as_bytes());
        }
        let sorted_docx = builder.finish();
        let sorted_text = extract_docx_text(&sorted_docx).expect("sorted headers docx");
        let idx_2 = sorted_text.find("HDR_02_TOKEN").expect("header2 kept");
        let idx_10 = sorted_text.find("HDR_10_TOKEN").expect("header10 kept");
        let idx_16 = sorted_text.find("HDR_16_TOKEN").expect("header16 kept");
        assert!(idx_2 < idx_10 && idx_10 < idx_16, "got:\n{sorted_text}");
        assert!(!sorted_text.contains("HDR_17_TOKEN"), "got:\n{sorted_text}");
        assert!(!sorted_text.contains("HDR_18_TOKEN"), "got:\n{sorted_text}");
    }
}
