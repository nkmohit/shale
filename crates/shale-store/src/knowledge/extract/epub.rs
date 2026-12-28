//! Bounded, safe `.epub` text extractor.
//!
//! Parses `META-INF/container.xml` -> OPF `<manifest>` + `<spine>` in reading order
//! using DTD-disabled `roxmltree`, resolves and validates every chapter path strictly
//! within the ZIP root (deduplicating repeated spine references to prevent amplification),
//! rejects inline DTD `<!ENTITY` declarations in chapters, and extracts XHTML/HTML
//! chapter text through the shared linear-time HTML stripper.

use std::collections::{HashMap, HashSet};

use roxmltree::NodeType;

use super::html::{strip_html_to_text_bounded, strip_xhtml_to_text_bounded};
use super::xml::parse_xml_strict;
use super::zip::ZipArchive;
use super::{ExtractError, MAX_EXTRACTED_TEXT_BYTES};

/// Maximum `<manifest>` items read from one OPF package document.
const MAX_EPUB_MANIFEST_ITEMS: usize = 2_048;

/// Maximum `<spine>` `<itemref>` entries traversed from one OPF package document.
const MAX_EPUB_SPINE_ITEMS: usize = 512;

/// Extracts readable plain text from an `.epub` container in spine reading order.
pub fn extract_epub_text(bytes: &[u8]) -> Result<String, ExtractError> {
    extract_epub_text_bounded(bytes, MAX_EXTRACTED_TEXT_BYTES)
}

/// Like [`extract_epub_text`] with an explicit output byte cap.
pub fn extract_epub_text_bounded(
    bytes: &[u8],
    max_text_bytes: usize,
) -> Result<String, ExtractError> {
    let mut archive = ZipArchive::open(bytes)?;

    let container_bytes = archive.read_entry("META-INF/container.xml")?;
    let container_str = decode_text_entry(&container_bytes)?;
    let opf_path = parse_container_opf_path(&container_str)?;

    let opf_bytes = archive.read_entry(&opf_path)?;
    let opf_str = decode_text_entry(&opf_bytes)?;
    let opf_dir = opf_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let chapter_paths = parse_opf_spine_chapters(&opf_str, opf_dir)?;

    let mut out = String::new();
    let mut visited: HashSet<String> = HashSet::new();

    for (chapter_path, is_xhtml) in chapter_paths {
        if out.len() >= max_text_bytes {
            break;
        }
        // Deduplicate spine references so a hostile OPF repeating one chapter
        // hundreds of times cannot amplify output.
        if !visited.insert(chapter_path.clone()) {
            continue;
        }
        if !archive.contains(&chapter_path) {
            continue;
        }
        let chapter_bytes = archive.read_entry(&chapter_path)?;
        let chapter_html = decode_text_entry(&chapter_bytes)?;
        if contains_entity_declaration(&chapter_html) {
            return Err(ExtractError::DtdDetected);
        }

        let sep_len = if out.is_empty() { 0 } else { 2 };
        let remaining = max_text_bytes.saturating_sub(out.len() + sep_len);
        if remaining == 0 {
            break;
        }
        let (stripped, _) = if is_xhtml {
            strip_xhtml_to_text_bounded(&chapter_html, remaining)
        } else {
            strip_html_to_text_bounded(&chapter_html, remaining)
        };
        if !stripped.trim().is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&stripped);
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

fn decode_text_entry(bytes: &[u8]) -> Result<String, ExtractError> {
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return Ok(utf8.strip_prefix('\u{feff}').unwrap_or(utf8).to_owned());
    }
    shale_core::decode_text_bytes(bytes, false)
        .map(|decoded| decoded.text)
        .map_err(|_| ExtractError::Malformed)
}

fn parse_container_opf_path(container_xml: &str) -> Result<String, ExtractError> {
    let doc = parse_xml_strict(container_xml.trim())?;
    let mut fallback: Option<String> = None;
    for node in doc.descendants() {
        if node.node_type() == NodeType::Element && node.tag_name().name() == "rootfile" {
            let Some(full_path) = node.attribute("full-path") else {
                continue;
            };
            let resolved = resolve_archive_relative_path("", full_path)?;
            if node.attribute("media-type") == Some("application/oebps-package+xml") {
                return Ok(resolved);
            }
            if fallback.is_none() {
                fallback = Some(resolved);
            }
        }
    }
    fallback.ok_or(ExtractError::Malformed)
}

fn parse_opf_spine_chapters(
    opf_xml: &str,
    opf_dir: &str,
) -> Result<Vec<(String, bool)>, ExtractError> {
    let doc = parse_xml_strict(opf_xml.trim())?;
    let mut manifest: HashMap<&str, (&str, Option<&str>)> = HashMap::new();
    let mut spine_ids: Vec<&str> = Vec::new();

    for node in doc.descendants() {
        if node.node_type() != NodeType::Element {
            continue;
        }
        match node.tag_name().name() {
            "item"
                if node
                    .parent()
                    .is_some_and(|p| p.tag_name().name() == "manifest") =>
            {
                if manifest.len() >= MAX_EPUB_MANIFEST_ITEMS {
                    return Err(ExtractError::BombDetected);
                }
                if let (Some(id), Some(href)) = (node.attribute("id"), node.attribute("href")) {
                    manifest.insert(id, (href, node.attribute("media-type")));
                }
            }
            "itemref"
                if node
                    .parent()
                    .is_some_and(|p| p.tag_name().name() == "spine") =>
            {
                if spine_ids.len() >= MAX_EPUB_SPINE_ITEMS {
                    return Err(ExtractError::BombDetected);
                }
                if let Some(idref) = node.attribute("idref") {
                    spine_ids.push(idref);
                }
            }
            _ => {}
        }
    }

    let mut chapters = Vec::with_capacity(spine_ids.len());
    for idref in spine_ids {
        let Some(&(href, media_type)) = manifest.get(idref) else {
            continue;
        };
        let Some(is_xhtml) = classify_chapter_item(href, media_type) else {
            continue;
        };
        let resolved = resolve_archive_relative_path(opf_dir, href)?;
        chapters.push((resolved, is_xhtml));
    }

    Ok(chapters)
}

/// Classifies an OPF manifest item as `Some(true)` for XHTML/XML chapters,
/// `Some(false)` for `text/html` chapters, or `None` for non-document assets.
fn classify_chapter_item(href: &str, media_type: Option<&str>) -> Option<bool> {
    if let Some(mt) = media_type {
        let base = mt.split(';').next().unwrap_or("").trim();
        if base.eq_ignore_ascii_case("application/xhtml+xml")
            || base.eq_ignore_ascii_case("application/xml")
            || base.eq_ignore_ascii_case("text/xml")
        {
            return Some(true);
        }
        if base.eq_ignore_ascii_case("text/html") {
            return Some(false);
        }
        return None;
    }
    let clean = href.split(['#', '?']).next().unwrap_or("");
    let ext = clean.rsplit_once('.').map_or("", |(_, e)| e);
    if ext.eq_ignore_ascii_case("xhtml") || ext.eq_ignore_ascii_case("xml") {
        Some(true)
    } else if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
        Some(false)
    } else {
        None
    }
}

/// Resolves an OPF `href` (which may be percent-encoded and relative to `base_dir`)
/// strictly within the archive root. Rejects absolute paths, backslashes, control
/// characters, drive prefixes, and `..` segments that escape above the archive root.
fn resolve_archive_relative_path(base_dir: &str, raw_href: &str) -> Result<String, ExtractError> {
    let without_fragment = raw_href.split(['#', '?']).next().unwrap_or("");
    let decoded = percent_decode_utf8(without_fragment)?;
    if decoded.is_empty()
        || decoded.starts_with('/')
        || decoded.contains('\\')
        || decoded.chars().any(char::is_control)
    {
        return Err(ExtractError::UnsafeArchive);
    }

    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };

    for seg in decoded.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                if parts.pop().is_none() {
                    return Err(ExtractError::UnsafeArchive);
                }
            }
            normal => {
                if parts.is_empty() && normal.contains(':') {
                    return Err(ExtractError::UnsafeArchive);
                }
                parts.push(normal);
            }
        }
    }

    if parts.is_empty() {
        return Err(ExtractError::UnsafeArchive);
    }
    Ok(parts.join("/"))
}

fn percent_decode_utf8(input: &str) -> Result<String, ExtractError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let Some(&hi) = bytes.get(i + 1) else {
                return Err(ExtractError::Malformed);
            };
            let Some(&lo) = bytes.get(i + 2) else {
                return Err(ExtractError::Malformed);
            };
            let (Some(h), Some(l)) = (hex_val(hi), hex_val(lo)) else {
                return Err(ExtractError::Malformed);
            };
            out.push((h << 4) | l);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ExtractError::Malformed)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Detects inline DTD `<!ENTITY` declarations in EPUB XHTML chapters while permitting
/// benign `<!DOCTYPE html ...>` declarations without entity definitions.
fn contains_entity_declaration(html: &str) -> bool {
    const NEEDLE: &[u8] = b"<!ENTITY";
    let bytes = html.as_bytes();
    if bytes.len() < NEEDLE.len() {
        return false;
    }
    bytes
        .windows(NEEDLE.len())
        .any(|w| w.eq_ignore_ascii_case(NEEDLE))
}

#[cfg(test)]
mod tests {
    use super::super::zip::test_helpers::ZipBuilder;
    use super::*;

    fn minimal_container(opf_path: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="{opf_path}" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#
        )
    }

    #[test]
    fn extracts_epub_chapters_in_spine_order_and_strips_html_markup() {
        let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="css" href="styles/main.css" media-type="text/css"/>
    <item id="ch2" href="Text/Chapter%202.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1" href="Text/ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
    <itemref idref="ch1"/>
  </spine>
</package>"#;

        let ch1 = r#"<!DOCTYPE html>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>Ch 1</title><style>.x{}</style><script>var leaked_js = 1;</script></head>
<body>
  <!-- hidden comment -->
  <h1>Chapter One</h1>
  <p>First chapter &amp; prologue.</p>
</body>
</html>"#;
        let ch2 = r#"<html xmlns="http://www.w3.org/1999/xhtml">
<body>
  <template><p>hidden_template</p></template>
  <h1>Chapter Two</h1>
  <p>Second chapter concludes &mdash; finely.</p>
</body>
</html>"#;

        let epub = ZipBuilder::new()
            .add_stored("mimetype", b"application/epub+zip")
            .add_stored(
                "META-INF/container.xml",
                minimal_container("OEBPS/content.opf").as_bytes(),
            )
            .add_deflated("OEBPS/content.opf", opf.as_bytes())
            .add_deflated("OEBPS/styles/main.css", b"body { color: black; }")
            .add_deflated("OEBPS/Text/ch1.xhtml", ch1.as_bytes())
            .add_deflated("OEBPS/Text/Chapter 2.xhtml", ch2.as_bytes())
            .finish();

        let text = extract_epub_text(&epub).expect("valid epub");
        assert!(!text.contains("leaked_js"));
        assert!(!text.contains("hidden comment"));
        assert!(!text.contains("hidden_template"));
        assert!(!text.contains("color: black"));

        let idx_one = text.find("Chapter One").expect("chapter one");
        let idx_two = text.find("Chapter Two").expect("chapter two");
        assert!(idx_one < idx_two, "spine order must be preserved:\n{text}");
        // Duplicate spine idref="ch1" must not duplicate Chapter One.
        assert_eq!(text.matches("First chapter & prologue.").count(), 1);
        assert!(text.contains("Second chapter concludes — finely."));
    }

    #[test]
    fn rejects_epub_with_xxe_dtd_or_spine_path_traversal() {
        // XXE in container.xml
        let xxe_container = r#"<?xml version="1.0"?>
<!DOCTYPE container [ <!ENTITY xxe SYSTEM "file:///etc/passwd"> ]>
<container><rootfiles><rootfile full-path="&xxe;"/></rootfiles></container>"#;
        let epub_xxe = ZipBuilder::new()
            .add_stored("META-INF/container.xml", xxe_container.as_bytes())
            .finish();
        assert_eq!(extract_epub_text(&epub_xxe), Err(ExtractError::DtdDetected));

        // Entity bomb in chapter XHTML
        let opf = r#"<package xmlns="http://www.idpf.org/2007/opf">
          <manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
          <spine><itemref idref="c1"/></spine>
        </package>"#;
        let entity_chapter =
            r#"<!DOCTYPE html [ <!ENTITY lol "lol"> ]><html><body>&lol;</body></html>"#;
        let epub_entity = ZipBuilder::new()
            .add_stored(
                "META-INF/container.xml",
                minimal_container("content.opf").as_bytes(),
            )
            .add_stored("content.opf", opf.as_bytes())
            .add_stored("ch1.xhtml", entity_chapter.as_bytes())
            .finish();
        assert_eq!(
            extract_epub_text(&epub_entity),
            Err(ExtractError::DtdDetected)
        );

        // Spine href escaping archive root
        let traversal_opf = r#"<package xmlns="http://www.idpf.org/2007/opf">
          <manifest><item id="c1" href="../../etc/passwd.xhtml" media-type="application/xhtml+xml"/></manifest>
          <spine><itemref idref="c1"/></spine>
        </package>"#;
        let epub_traversal = ZipBuilder::new()
            .add_stored(
                "META-INF/container.xml",
                minimal_container("OEBPS/content.opf").as_bytes(),
            )
            .add_stored("OEBPS/content.opf", traversal_opf.as_bytes())
            .finish();
        assert_eq!(
            extract_epub_text(&epub_traversal),
            Err(ExtractError::UnsafeArchive)
        );

        // Drive-prefix segment emerging after `..` or `.` is rejected directly in path resolution.
        assert_eq!(
            resolve_archive_relative_path("OEBPS", "../C:/foo.xhtml"),
            Err(ExtractError::UnsafeArchive)
        );
        assert_eq!(
            resolve_archive_relative_path("", "./C:/foo.xhtml"),
            Err(ExtractError::UnsafeArchive)
        );
    }

    #[test]
    fn distinguishes_xhtml_and_html_chapters_for_self_closing_scripts() {
        let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="x1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="h2" href="ch2.html" media-type="text/html"/>
  </manifest>
  <spine>
    <itemref idref="x1"/>
    <itemref idref="h2"/>
  </spine>
</package>"#;
        let ch1_xhtml = r#"<html xmlns="http://www.w3.org/1999/xhtml">
<head><script src="reader.js"/></head>
<body><p>XHTML body preserved</p></body>
</html>"#;
        let ch2_html = r#"<!DOCTYPE html>
<html><body><script/>alert_leaked()</script><p>HTML5 body preserved</p></body></html>"#;

        let epub = ZipBuilder::new()
            .add_stored(
                "META-INF/container.xml",
                minimal_container("OEBPS/content.opf").as_bytes(),
            )
            .add_stored("OEBPS/content.opf", opf.as_bytes())
            .add_stored("OEBPS/ch1.xhtml", ch1_xhtml.as_bytes())
            .add_stored("OEBPS/ch2.html", ch2_html.as_bytes())
            .finish();

        let text = extract_epub_text(&epub).expect("valid mixed epub");
        assert!(text.contains("XHTML body preserved"), "got:\n{text}");
        assert!(text.contains("HTML5 body preserved"), "got:\n{text}");
        assert!(!text.contains("alert_leaked"), "got:\n{text}");
    }
}
