//! Safe, bounded XML text extraction using `roxmltree` with DTDs disabled.
//!
//! Rejects all `<!DOCTYPE ...>` / XXE / entity-expansion payloads unconditionally,
//! enforces strict node-count, element-depth, and output-byte caps, and walks the
//! XML tree iteratively so deeply nested inputs can never overflow the stack.

use roxmltree::{Document, Node, NodeType, ParsingOptions};

use super::{
    ExtractError, MAX_EXTRACTED_TEXT_BYTES, MAX_TEXT_FORMAT_INPUT_BYTES, MAX_XML_DEPTH,
    MAX_XML_NODES,
};

/// Extracts readable plain text from an XML document without DTD or entity expansion.
///
/// Strips tags, XML comments, and processing instructions while preserving text nodes
/// and `<![CDATA[...]]>` content, decoding standard predefined XML entities and
/// numeric character references, and separating structural elements onto clean lines.
pub fn extract_xml_text(xml: &str) -> Result<String, ExtractError> {
    extract_xml_text_bounded(xml, MAX_EXTRACTED_TEXT_BYTES)
}

/// Like [`extract_xml_text`] with an explicit output byte cap.
pub fn extract_xml_text_bounded(xml: &str, max_text_bytes: usize) -> Result<String, ExtractError> {
    if xml.len() > MAX_TEXT_FORMAT_INPUT_BYTES {
        return Err(ExtractError::TooLarge);
    }
    let trimmed = xml.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(ExtractError::NoText);
    }

    let doc = parse_xml_strict(trimmed)?;
    let mut out = String::new();
    let mut pending_newline = false;
    let mut pending_space = false;

    enum Frame<'a, 'input> {
        Enter(Node<'a, 'input>, usize, bool),
        Leave(bool),
    }

    let mut stack = vec![Frame::Enter(doc.root(), 0, false)];
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Leave(break_after) => {
                if break_after && !out.is_empty() {
                    pending_newline = true;
                }
            }
            Frame::Enter(node, depth, parent_is_mixed) => {
                if depth > MAX_XML_DEPTH {
                    return Err(ExtractError::TooLarge);
                }
                match node.node_type() {
                    NodeType::Root => {
                        let mut child = node.last_child();
                        while let Some(c) = child {
                            stack.push(Frame::Enter(c, depth + 1, false));
                            child = c.prev_sibling();
                        }
                    }
                    NodeType::Element => {
                        let local = node.tag_name().name();
                        if local.eq_ignore_ascii_case("br") {
                            if !out.is_empty() {
                                pending_newline = true;
                            }
                            continue;
                        }
                        let is_block = !parent_is_mixed;
                        if is_block && !out.is_empty() {
                            pending_newline = true;
                        }
                        stack.push(Frame::Leave(is_block));
                        let self_is_mixed = has_direct_non_ws_text(node);
                        let mut child = node.last_child();
                        while let Some(c) = child {
                            stack.push(Frame::Enter(c, depth + 1, self_is_mixed));
                            child = c.prev_sibling();
                        }
                    }
                    NodeType::Text => {
                        if let Some(text) = node.text()
                            && append_xml_text(
                                text,
                                &mut out,
                                &mut pending_newline,
                                &mut pending_space,
                                max_text_bytes,
                            )
                        {
                            break;
                        }
                    }
                    NodeType::PI | NodeType::Comment => {}
                }
            }
        }
    }

    let final_len = out.trim_end().len();
    out.truncate(final_len);
    if out.trim().is_empty() {
        Err(ExtractError::NoText)
    } else {
        Ok(out)
    }
}

/// Parses XML strictly with DTDs disabled, entity resolver disabled, and node count bounded.
pub(super) fn parse_xml_strict(xml: &str) -> Result<Document<'_>, ExtractError> {
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_XML_NODES,
        entity_resolver: None,
    };
    Document::parse_with_options(xml, options).map_err(|err| match err {
        roxmltree::Error::DtdDetected => ExtractError::DtdDetected,
        roxmltree::Error::NodesLimitReached => ExtractError::TooLarge,
        _ => ExtractError::Malformed,
    })
}

fn has_direct_non_ws_text(node: Node<'_, '_>) -> bool {
    node.children().any(|child| {
        child.node_type() == NodeType::Text && child.text().is_some_and(|t| !t.trim().is_empty())
    })
}

/// Appends normalized XML text into `out`, returning `true` if `max_text_bytes` was reached
/// or a character could not fit so traversal stops without appending later short characters.
fn append_xml_text(
    text: &str,
    out: &mut String,
    pending_newline: &mut bool,
    pending_space: &mut bool,
    max_text_bytes: usize,
) -> bool {
    for c in text.chars() {
        if out.len() >= max_text_bytes {
            return true;
        }
        if c.is_whitespace() {
            if !out.is_empty() {
                *pending_space = true;
            }
        } else {
            let mut sep = "";
            if !out.is_empty() {
                if *pending_newline {
                    sep = "\n";
                } else if *pending_space {
                    sep = " ";
                }
            }
            let needed = sep.len() + c.len_utf8();
            if out.len() + needed > max_text_bytes {
                return true;
            }
            out.push_str(sep);
            out.push(c);
            *pending_newline = false;
            *pending_space = false;
        }
    }
    out.len() >= max_text_bytes
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn extracts_text_cdata_entities_and_strips_comments() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<catalog>
  <!-- internal comment must not appear -->
  <book id="1">
    <title>Rust &amp; Systems</title>
    <summary>Learn <b>safe</b> &lt;concurrency&gt;.</summary>
    <notes><![CDATA[raw <tag> & literal]]></notes>
  </book>
</catalog>"#;

        let text = extract_xml_text(xml).expect("valid xml");
        assert!(!text.contains("internal comment"));
        assert!(!text.contains("<book"));
        assert_eq!(
            text,
            "Rust & Systems\nLearn safe <concurrency>.\nraw <tag> & literal"
        );
    }

    #[test]
    fn rejects_dtd_xxe_and_billion_laughs_payloads() {
        let xxe = r#"<?xml version="1.0"?>
<!DOCTYPE foo [ <!ENTITY xxe SYSTEM "file:///etc/passwd"> ]>
<root>&xxe;</root>"#;
        assert_eq!(extract_xml_text(xxe), Err(ExtractError::DtdDetected));

        let billion_laughs = r#"<?xml version="1.0"?>
<!DOCTYPE lolz [
  <!ENTITY lol "lol">
  <!ENTITY lol2 "&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;">
  <!ENTITY lol3 "&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;">
]>
<lolz>&lol3;</lolz>"#;
        assert_eq!(
            extract_xml_text(billion_laughs),
            Err(ExtractError::DtdDetected)
        );
    }

    #[test]
    fn rejects_deeply_nested_and_oversized_xml() {
        let mut deep = String::new();
        for _ in 0..(MAX_XML_DEPTH + 10) {
            deep.push_str("<a>");
        }
        deep.push('x');
        for _ in 0..(MAX_XML_DEPTH + 10) {
            deep.push_str("</a>");
        }
        assert_eq!(extract_xml_text(&deep), Err(ExtractError::TooLarge));

        let huge = format!("<r>{}</r>", "a".repeat(MAX_TEXT_FORMAT_INPUT_BYTES + 64));
        assert_eq!(extract_xml_text(&huge), Err(ExtractError::TooLarge));
    }

    #[test]
    fn rejects_malformed_and_empty_xml() {
        assert_eq!(
            extract_xml_text("<unclosed>text"),
            Err(ExtractError::Malformed)
        );
        assert_eq!(
            extract_xml_text("<empty><!-- only comment --></empty>"),
            Err(ExtractError::NoText)
        );
    }

    #[test]
    fn handles_utf16_encoding_declaration_after_decode() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-16\"?><doc><item>Decoded OK</item></doc>";
        assert_eq!(extract_xml_text(xml).expect("utf16 decl"), "Decoded OK");
    }

    #[test]
    fn wide_sibling_xml_runs_in_linear_time() {
        let mut xml = String::with_capacity(50_000 * 4 + 32);
        xml.push_str("<r>");
        for _ in 0..50_000 {
            xml.push_str("<a/>");
        }
        xml.push_str("<z>ok</z></r>");

        let started = Instant::now();
        let text = extract_xml_text(&xml).expect("wide xml");
        let elapsed = started.elapsed();

        assert_eq!(text, "ok");
        assert!(
            elapsed < Duration::from_millis(250),
            "50,000-sibling XML took {elapsed:?}, expected < 250ms"
        );
    }

    #[test]
    fn stops_appending_after_multibyte_truncation_boundary() {
        // "ab" = 2 bytes; "\n" + "€" = 4 bytes (2 + 4 = 6 > 4), while "\n" + "z" = 2 bytes
        // (2 + 2 = 4 <= 4). Once "€" does not fit, "z" must not be appended out of order.
        let xml = "<r><a>ab</a><b>€</b><c>z</c></r>";
        assert_eq!(extract_xml_text_bounded(xml, 4).expect("bounded"), "ab");

        // Same invariant within a single text node.
        let single = "<r>ab€z</r>";
        assert_eq!(extract_xml_text_bounded(single, 4).expect("bounded"), "ab");
    }
}
