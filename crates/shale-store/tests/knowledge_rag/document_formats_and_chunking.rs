use std::io::Write;

use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use shale_store::knowledge::{
    ExtractError, MAX_ZIP_ENTRIES, chunk_document_for_path, extract_docx_text, extract_epub_text,
};

use super::*;

struct TestZipBuilder {
    entries: Vec<TestZipEntry>,
}

struct TestZipEntry {
    name: Vec<u8>,
    method: u16,
    crc32: u32,
    compressed: Vec<u8>,
    uncompressed_size: u32,
    external_attr: u32,
}

impl TestZipBuilder {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn add_stored(mut self, name: &str, data: &[u8]) -> Self {
        let mut crc = Crc::new();
        crc.update(data);
        self.entries.push(TestZipEntry {
            name: name.as_bytes().to_vec(),
            method: 0,
            crc32: crc.sum(),
            compressed: data.to_vec(),
            uncompressed_size: u32::try_from(data.len()).unwrap(),
            external_attr: 0o100_644 << 16,
        });
        self
    }

    fn add_deflated(mut self, name: &str, data: &[u8]) -> Self {
        let mut crc = Crc::new();
        crc.update(data);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
        enc.write_all(data).unwrap();
        let compressed = enc.finish().unwrap();
        self.entries.push(TestZipEntry {
            name: name.as_bytes().to_vec(),
            method: 8,
            crc32: crc.sum(),
            compressed,
            uncompressed_size: u32::try_from(data.len()).unwrap(),
            external_attr: 0o100_644 << 16,
        });
        self
    }

    fn add_symlink(mut self, name: &str, target: &[u8]) -> Self {
        let mut crc = Crc::new();
        crc.update(target);
        self.entries.push(TestZipEntry {
            name: name.as_bytes().to_vec(),
            method: 0,
            crc32: crc.sum(),
            compressed: target.to_vec(),
            uncompressed_size: u32::try_from(target.len()).unwrap(),
            external_attr: 0o120_777 << 16,
        });
        self
    }

    fn finish(self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut offsets = Vec::with_capacity(self.entries.len());

        for entry in &self.entries {
            let offset = u32::try_from(out.len()).unwrap();
            offsets.push(offset);
            out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
            out.extend_from_slice(&20_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&entry.method.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&entry.crc32.to_le_bytes());
            out.extend_from_slice(&u32::try_from(entry.compressed.len()).unwrap().to_le_bytes());
            out.extend_from_slice(&entry.uncompressed_size.to_le_bytes());
            out.extend_from_slice(&u16::try_from(entry.name.len()).unwrap().to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&entry.name);
            out.extend_from_slice(&entry.compressed);
        }

        let cd_offset = u32::try_from(out.len()).unwrap();
        for (entry, &offset) in self.entries.iter().zip(&offsets) {
            out.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
            out.extend_from_slice(&((3_u16 << 8) | 20).to_le_bytes());
            out.extend_from_slice(&20_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&entry.method.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&entry.crc32.to_le_bytes());
            out.extend_from_slice(&u32::try_from(entry.compressed.len()).unwrap().to_le_bytes());
            out.extend_from_slice(&entry.uncompressed_size.to_le_bytes());
            out.extend_from_slice(&u16::try_from(entry.name.len()).unwrap().to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&entry.external_attr.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&entry.name);
        }

        let cd_size = u32::try_from(out.len()).unwrap() - cd_offset;
        let count = u16::try_from(self.entries.len()).unwrap();
        out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out
    }
}

fn valid_docx_fixture() -> Vec<u8> {
    const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="{W_NS}">
  <w:body>
    <w:p><w:r><w:t>Quaternion</w:t></w:r><w:r><w:t> Stabilization Runbook &amp; Notes</w:t></w:r></w:p>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Thruster</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Nominal</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>GyroDelta</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>0.002 rad/s</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#
    );
    let footnote_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:footnotes xmlns:w="{W_NS}">
  <w:footnote w:id="1"><w:p><w:r><w:t>Verified in vacuum chamber 4.</w:t></w:r></w:p></w:footnote>
</w:footnotes>"#
    );
    TestZipBuilder::new()
        .add_deflated("word/document.xml", doc_xml.as_bytes())
        .add_deflated("word/footnotes.xml", footnote_xml.as_bytes())
        .finish()
}

fn valid_epub_fixture() -> Vec<u8> {
    let container = r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch1" href="chapters/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="chapters/ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;
    let ch1 = r#"<!DOCTYPE html>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><style>.secret_epub_css{}</style><script>const secret_epub_js = 1;</script></head>
<body>
  <!-- secret_epub_comment -->
  <h1>Chapter 1: Orbital Mechanics</h1>
  <p>Hohmann transfer orbits minimize delta&ndash;v expenditure.</p>
</body>
</html>"#;
    let ch2 = r#"<html xmlns="http://www.w3.org/1999/xhtml">
<body>
  <template><p>secret_epub_template</p></template>
  <h1>Chapter 2: Aerobraking</h1>
  <p>Atmospheric drag reduces apoapsis cleanly.</p>
</body>
</html>"#;

    TestZipBuilder::new()
        .add_stored("mimetype", b"application/epub+zip")
        .add_stored("META-INF/container.xml", container.as_bytes())
        .add_deflated("OEBPS/content.opf", opf.as_bytes())
        .add_deflated("OEBPS/chapters/ch1.xhtml", ch1.as_bytes())
        .add_deflated("OEBPS/chapters/ch2.xhtml", ch2.as_bytes())
        .finish()
}

#[test]
fn html_htm_csv_tsv_xml_docx_and_epub_index_cleanly_and_strip_active_markup() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("formats.db");
    let root = dir.path().join("kb");
    fs::create_dir_all(&root).unwrap();

    fs::write(
        root.join("guide.html"),
        r#"<!DOCTYPE html>
<html>
<head>
  <title>Telemetry Portal</title>
  <style>.hidden { content: "leaked_html_style_99"; }</style>
  <script>var leaked_html_script_99 = "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789";</script>
</head>
<body>
  <!-- leaked_html_comment_99 -->
  <noscript>leaked_html_noscript_99</noscript>
  <template><div>leaked_html_template_99</div></template>
  <h1>Telemetry &amp; Diagnostics</h1>
  <p>Latency stays below 8ms &mdash; verified for &copy; 2026.</p>
  <p>Token sample: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.secretSignatureToken12345</p>
</body>
</html>"#,
    )
    .unwrap();

    fs::write(
        root.join("legacy.htm"),
        "<html><body><h2>Legacy HTM Page</h2><p>Helium cryostat calibration &ldquo;ok&rdquo;.</p></body></html>",
    )
    .unwrap();

    fs::write(
        root.join("inventory.csv"),
        "Component,Zone,Lead,Description\n\
         CryoValve,North,\"Dana \"\"Chief\"\" Park\",\"Liquid nitrogen, 77K\"\n\
         FluxGate,South,Eli Vance,\"Tri-axis\nmagnetometer\"\n",
    )
    .unwrap();

    fs::write(
        root.join("thresholds.tsv"),
        "Metric\tCeiling\tAction\nthermal_drift_mk\t45\tthrottle_heaters\n",
    )
    .unwrap();

    fs::write(
        root.join("manifest.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest>
  <!-- leaked_xml_comment_99 -->
  <module>
    <name>SpectrometerDriver</name>
    <notes><![CDATA[Handles <raw> & calibrated frames.]]></notes>
  </module>
</manifest>"#,
    )
    .unwrap();

    fs::write(root.join("runbook.docx"), valid_docx_fixture()).unwrap();
    fs::write(root.join("handbook.epub"), valid_epub_fixture()).unwrap();

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let folder = store.add_knowledge_folder("Formats", &root).unwrap();
    let stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats.files_indexed, 7);
    assert!(stats.skipped_files.is_empty(), "{:?}", stats.skipped_files);

    // HTML / HTM search works and stripped markup never enters the index.
    let html_hits = store
        .query_knowledge(None, "Telemetry Diagnostics Latency", 5)
        .unwrap();
    assert_eq!(html_hits.passages[0].relative_path, "guide.html");
    assert!(
        html_hits.passages[0]
            .excerpt
            .contains("Telemetry & Diagnostics")
    );
    assert!(html_hits.passages[0].excerpt.contains("© 2026"));
    assert!(
        html_hits.passages[0].excerpt.contains("[REDACTED_TOKEN]"),
        "secrets in stripped HTML must still be redacted: {}",
        html_hits.passages[0].excerpt
    );

    for leaked in [
        "leaked_html_style_99",
        "leaked_html_script_99",
        "leaked_html_comment_99",
        "leaked_html_noscript_99",
        "leaked_html_template_99",
        "leaked_xml_comment_99",
        "secret_epub_css",
        "secret_epub_js",
        "secret_epub_comment",
        "secret_epub_template",
        "secretSignatureToken12345",
    ] {
        let res = store.query_knowledge(None, leaked, 5).unwrap();
        assert!(
            res.passages.is_empty(),
            "stripped/redacted marker {leaked:?} leaked into index: {:?}",
            res.passages
        );
    }

    assert_eq!(
        store
            .query_knowledge(None, "Helium cryostat calibration", 5)
            .unwrap()
            .passages[0]
            .relative_path,
        "legacy.htm"
    );

    // CSV & TSV search works with header labels preserved.
    let csv_hits = store
        .query_knowledge(None, "CryoValve Dana Chief Park", 5)
        .unwrap();
    assert_eq!(csv_hits.passages[0].relative_path, "inventory.csv");
    assert!(
        csv_hits.passages[0]
            .excerpt
            .contains("Component: CryoValve | Zone: North")
    );

    let tsv_hits = store
        .query_knowledge(None, "thermal_drift_mk throttle_heaters", 5)
        .unwrap();
    assert_eq!(tsv_hits.passages[0].relative_path, "thresholds.tsv");

    // XML, DOCX, EPUB search works cleanly.
    let xml_hits = store
        .query_knowledge(None, "SpectrometerDriver calibrated frames", 5)
        .unwrap();
    assert_eq!(xml_hits.passages[0].relative_path, "manifest.xml");
    assert!(xml_hits.passages[0].excerpt.contains("<raw> & calibrated"));

    let docx_hits = store
        .query_knowledge(None, "Quaternion Stabilization GyroDelta", 5)
        .unwrap();
    assert_eq!(docx_hits.passages[0].relative_path, "runbook.docx");
    assert!(
        docx_hits.passages[0]
            .excerpt
            .contains("GyroDelta | 0.002 rad/s")
    );

    let epub_hits = store
        .query_knowledge(None, "Hohmann transfer orbits Aerobraking", 5)
        .unwrap();
    assert_eq!(epub_hits.passages[0].relative_path, "handbook.epub");
    assert!(epub_hits.passages[0].excerpt.contains("delta–v"));

    // Verify pre-upgrade `.html` row (lacking `html1-` hash prefix) automatically re-indexes.
    let conn = Connection::open(&db_path).unwrap();
    let changed = conn
        .execute(
            "UPDATE knowledge_documents SET content_hash = replace(content_hash, 'html1-', '')
             WHERE relative_path = 'guide.html'",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let reindex = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(reindex.files_indexed, 1);
    let noop = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(noop.files_indexed, 0);

    verify_fts_integrity(&db_path);
}

#[test]
fn hostile_archives_zip_bombs_xxe_and_oversized_files_are_safely_rejected() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("hostile");
    fs::create_dir_all(&root).unwrap();

    // Valid control document so we verify hostile siblings never abort the folder run.
    fs::write(
        root.join("ok.md"),
        "# Safe Control\nValid document survives.\n",
    )
    .unwrap();

    // 1. Truncated/corrupt DOCX and EPUB.
    fs::write(root.join("broken.docx"), b"PK\x03\x04not a real zip").unwrap();
    fs::write(root.join("broken.epub"), b"garbage bytes").unwrap();

    // 2. High compression-ratio ZIP bomb inside a DOCX (> 100:1 above 64 KiB).
    let bomb_body = vec![b'A'; 512 * 1024];
    let ratio_bomb_docx = TestZipBuilder::new()
        .add_deflated("word/document.xml", &bomb_body)
        .finish();
    assert_eq!(
        extract_docx_text(&ratio_bomb_docx),
        Err(ExtractError::BombDetected)
    );
    fs::write(root.join("ratio_bomb.docx"), &ratio_bomb_docx).unwrap();

    // 3. Entry-count bomb inside an EPUB (> MAX_ZIP_ENTRIES).
    let mut many = TestZipBuilder::new();
    for i in 0..=(MAX_ZIP_ENTRIES) {
        many = many.add_stored(&format!("c{i}.xhtml"), b"x");
    }
    let entry_bomb_epub = many.finish();
    assert_eq!(
        extract_epub_text(&entry_bomb_epub),
        Err(ExtractError::BombDetected)
    );
    fs::write(root.join("entry_bomb.epub"), &entry_bomb_epub).unwrap();

    // 4. Symlink and path traversal entries inside DOCX/EPUB.
    let symlink_docx = TestZipBuilder::new()
        .add_symlink("word/document.xml", b"/etc/passwd")
        .finish();
    assert_eq!(
        extract_docx_text(&symlink_docx),
        Err(ExtractError::UnsafeArchive)
    );
    fs::write(root.join("symlink.docx"), &symlink_docx).unwrap();

    let traversal_epub = TestZipBuilder::new()
        .add_stored("../outside.xml", b"<x/>")
        .finish();
    assert_eq!(
        extract_epub_text(&traversal_epub),
        Err(ExtractError::UnsafeArchive)
    );
    fs::write(root.join("traversal.epub"), &traversal_epub).unwrap();

    // 5. XXE / billion-laughs DOCTYPE XML payloads (standalone XML, DOCX, EPUB).
    fs::write(
        root.join("xxe.xml"),
        r#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><r>&xxe;</r>"#,
    )
    .unwrap();

    let xxe_docx = TestZipBuilder::new()
        .add_stored(
            "word/document.xml",
            br#"<!DOCTYPE d [<!ENTITY lol "lol">]><w:document/>"#,
        )
        .finish();
    fs::write(root.join("xxe.docx"), &xxe_docx).unwrap();

    // 6. Oversized DOCX (> MAX_INDEXABLE_FILE_BYTES).
    fs::write(
        root.join("huge.docx"),
        vec![0u8; MAX_INDEXABLE_FILE_BYTES as usize + 128],
    )
    .unwrap();

    let store = mem_store();
    let folder = store.add_knowledge_folder("Hostile", &root).unwrap();
    let stats = store.index_knowledge_folder(&folder.id).unwrap();

    assert_eq!(stats.files_indexed, 1, "only ok.md should be indexed");
    assert_eq!(stats.skipped_files.len(), 9);
    for skipped in &stats.skipped_files {
        let expected = if skipped.relative_path == "huge.docx" {
            KnowledgeSkipReason::TooLarge
        } else {
            KnowledgeSkipReason::ExtractFailed
        };
        assert_eq!(
            skipped.reason, expected,
            "unexpected skip reason for {}",
            skipped.relative_path
        );
    }

    let hits = store
        .query_knowledge(None, "Valid document survives", 5)
        .unwrap();
    assert_eq!(hits.passages.len(), 1);
    assert_eq!(hits.passages[0].relative_path, "ok.md");
}

#[test]
fn scope_aware_code_chunking_preserves_doc_comments_decorators_and_exact_citations_end_to_end() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("codebase");
    fs::create_dir_all(&root).unwrap();

    let mut rust_src = String::from("//! Telemetry engine\n\n");
    for i in 0..3 {
        rust_src.push_str(&format!(
            "/// Validates quantum_checksum_rust_{i} invariants.\n"
        ));
        rust_src.push_str("#[inline]\n");
        rust_src.push_str(&format!(
            "pub const fn validate_rust_block_{i}(x: u64) -> u64 {{\n"
        ));
        for k in 0..32 {
            rust_src.push_str(&format!("    let acc_{k} = x.wrapping_add({k});\n"));
        }
        rust_src.push_str("    x\n}\n\n");
    }

    let mut ts_src = String::new();
    for i in 0..3 {
        ts_src.push_str(&format!(
            "/**\n * Orchestrates zephyr_pipeline_ts_{i} frames.\n */\n"
        ));
        ts_src.push_str("@Traceable({ enabled: true })\n");
        ts_src.push_str(&format!(
            "export async function runTsStage{i}(seed: number): Promise<number> {{\n"
        ));
        for k in 0..32 {
            ts_src.push_str(&format!("  const n{k} = seed + {k};\n"));
        }
        ts_src.push_str("  return seed;\n}\n\n");
    }

    let mut py_src = String::new();
    for i in 0..3 {
        py_src.push_str(&format!("# Calibrates aurora_sensor_py_{i} gain.\n"));
        py_src.push_str(&format!("@telemetry_hook(\"/sensor/{i}\")\n"));
        py_src.push_str(&format!(
            "def calibrate_py_stage_{i}(gain: float) -> float:\n"
        ));
        for k in 0..32 {
            py_src.push_str(&format!("    step_{k} = gain + {k}\n"));
        }
        py_src.push_str("    return gain\n\n");
    }

    let mut go_src = String::from("package metrics\n\n");
    for i in 0..3 {
        go_src.push_str(&format!(
            "// CollectBeacon{i} aggregates pulsar_metric_go_{i} counters.\n"
        ));
        go_src.push_str(&format!(
            "func (c *Collector) CollectBeacon{i}(n int) int {{\n"
        ));
        for k in 0..32 {
            go_src.push_str(&format!("\tv{k} := n + {k}\n"));
        }
        go_src.push_str("\treturn n\n}\n\n");
    }

    let files = [
        ("engine.rs", rust_src),
        ("stage.mjs", ts_src),
        ("sensor.py", py_src),
        ("beacon.go", go_src),
    ];
    for (name, body) in &files {
        fs::write(root.join(name), body).unwrap();
        let chunks = chunk_document_for_path(name, body);
        let lines: Vec<&str> = body.lines().collect();
        for c in &chunks {
            assert_eq!(c.content, lines[(c.start_line - 1)..c.end_line].join("\n"));
        }
    }

    let store = mem_store();
    let folder = store.add_knowledge_folder("Codebase", &root).unwrap();
    let stats = store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(stats.files_indexed, 4);

    // Querying by doc-comment phrase must retrieve the chunk containing BOTH the
    // doc-comment/decorator and its attached declaration, with exact 1-based line numbers.
    let checks = [
        (
            "quantum_checksum_rust_2",
            "engine.rs",
            "pub const fn validate_rust_block_2",
            "#[inline]",
        ),
        (
            "zephyr_pipeline_ts_2",
            "stage.mjs",
            "export async function runTsStage2",
            "@Traceable",
        ),
        (
            "aurora_sensor_py_2",
            "sensor.py",
            "def calibrate_py_stage_2",
            "@telemetry_hook",
        ),
        (
            "pulsar_metric_go_2",
            "beacon.go",
            "func (c *Collector) CollectBeacon2",
            "// CollectBeacon2",
        ),
    ];

    for (query, expected_path, expected_sig, expected_trivia) in checks {
        let res = store.query_knowledge(None, query, 5).unwrap();
        assert!(!res.passages.is_empty(), "no hit for {query}");
        let top = &res.passages[0];
        assert_eq!(top.relative_path, expected_path);
        assert!(
            top.excerpt.contains(expected_sig),
            "declaration {expected_sig:?} missing from chunk for {query}:\n{}",
            top.excerpt
        );
        assert!(
            top.excerpt.contains(expected_trivia),
            "trivia {expected_trivia:?} missing from chunk for {query}:\n{}",
            top.excerpt
        );

        let disk_body = fs::read_to_string(root.join(expected_path)).unwrap();
        let disk_lines: Vec<&str> = disk_body.lines().collect();
        let cited_slice = disk_lines[(top.start_line - 1)..top.end_line].join("\n");
        assert_eq!(
            top.excerpt, cited_slice,
            "cited lines {}..={} for {expected_path} must match disk verbatim",
            top.start_line, top.end_line
        );
    }
}
