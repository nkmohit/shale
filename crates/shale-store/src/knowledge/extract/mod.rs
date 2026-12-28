//! Bounded, safe text extractors for HTML, XML, CSV/TSV, DOCX, and EPUB knowledge documents.
//!
//! All extractors operate strictly in-memory over bytes already read within the
//! knowledge folder root, enforce explicit size/count/ratio/depth budgets, reject
//! DTDs/XXE/entity expansion and ZIP bombs, and run in linear time without `unsafe`
//! or panics on untrusted input.

pub mod csv;
pub mod docx;
pub mod epub;
pub mod html;
pub mod xml;
pub(crate) mod zip;

use shale_core::KnowledgeSkipReason;

use super::ingestion::FileFormat;

pub use csv::{extract_csv_text, extract_tsv_text};
pub use docx::extract_docx_text;
pub use epub::extract_epub_text;
pub use html::{strip_html_to_text, strip_html_to_text_bounded};
pub use xml::extract_xml_text;

/// Maximum extracted plain-text bytes accumulated from a single document (8 MiB),
/// matching [`crate::pdf::MAX_PDF_DECOMPRESSED_DOC_BYTES`].
pub const MAX_EXTRACTED_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum compressed archive input size accepted by container extractors (8 MiB).
pub const MAX_ARCHIVE_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of entries permitted inside a ZIP-based container (`.docx`, `.epub`).
pub const MAX_ZIP_ENTRIES: usize = 1_024;

/// Maximum uncompressed bytes permitted for a single ZIP entry (4 MiB).
pub const MAX_ZIP_ENTRY_UNCOMPRESSED_BYTES: usize = 4 * 1024 * 1024;

/// Maximum cumulative uncompressed bytes permitted across all extracted entries
/// in a single ZIP container (8 MiB), matching PDF decompression caps.
pub const MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES: usize = 8 * 1024 * 1024;

/// Maximum expansion ratio (`uncompressed / compressed`) permitted once an entry
/// decompresses beyond [`ZIP_RATIO_FLOOR_BYTES`].
pub const MAX_ZIP_COMPRESSION_RATIO: usize = 100;

/// Minimum decompressed bytes before [`MAX_ZIP_COMPRESSION_RATIO`] is enforced, so
/// tiny legitimate XML entries with repetitive namespace boilerplate are never rejected.
pub const ZIP_RATIO_FLOOR_BYTES: usize = 64 * 1024;

/// Maximum XML nodes permitted by `roxmltree` per XML document.
pub const MAX_XML_NODES: u32 = 100_000;

/// Maximum XML element nesting depth traversed iteratively.
pub const MAX_XML_DEPTH: usize = 256;

/// Maximum input bytes accepted by standalone XML/CSV extractors (8 MiB).
pub const MAX_TEXT_FORMAT_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// Why text could not be safely extracted from a structured or container document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ExtractError {
    #[error("document exceeds safe size limits")]
    TooLarge,
    #[error("document is malformed or unsupported")]
    Malformed,
    #[error("archive contains unsafe paths, symlinks, or duplicate/overlapping entries")]
    UnsafeArchive,
    #[error("archive exceeds decompression or amplification safety limits")]
    BombDetected,
    #[error("XML DTD or entity declaration is not permitted")]
    DtdDetected,
    #[error("document contains no extractable text")]
    NoText,
}

impl ExtractError {
    /// Maps an extraction failure to the corresponding [`KnowledgeSkipReason`].
    #[must_use]
    pub const fn to_skip_reason(self) -> KnowledgeSkipReason {
        match self {
            Self::NoText => KnowledgeSkipReason::Empty,
            Self::TooLarge
            | Self::Malformed
            | Self::UnsafeArchive
            | Self::BombDetected
            | Self::DtdDetected => KnowledgeSkipReason::ExtractFailed,
        }
    }
}

/// Extracts searchable plain text from `bytes` according to `format`.
///
/// Returns `(extracted_text, encoding_doubt)` where `encoding_doubt` indicates
/// that character encoding for a text-based file had to be guessed or repaired.
pub(super) fn extract_by_format(
    format: FileFormat,
    bytes: &[u8],
) -> Result<(String, Option<shale_core::DecodeDoubt>), KnowledgeSkipReason> {
    match format {
        FileFormat::PlainText => {
            let decoded = super::ingestion::extract_plain_text(bytes)?;
            Ok((decoded.text, decoded.doubt))
        }
        FileFormat::Html => {
            let decoded = super::ingestion::extract_plain_text(bytes)?;
            let (stripped, _) = strip_html_to_text_bounded(&decoded.text, MAX_EXTRACTED_TEXT_BYTES);
            if stripped.trim().is_empty() {
                Err(KnowledgeSkipReason::Empty)
            } else {
                Ok((stripped, decoded.doubt))
            }
        }
        FileFormat::Xml => {
            let decoded = super::ingestion::extract_plain_text(bytes)?;
            let text = extract_xml_text(&decoded.text).map_err(ExtractError::to_skip_reason)?;
            Ok((text, decoded.doubt))
        }
        FileFormat::Csv => {
            let decoded = super::ingestion::extract_plain_text(bytes)?;
            let text = extract_csv_text(&decoded.text).map_err(ExtractError::to_skip_reason)?;
            Ok((text, decoded.doubt))
        }
        FileFormat::Tsv => {
            let decoded = super::ingestion::extract_plain_text(bytes)?;
            let text = extract_tsv_text(&decoded.text).map_err(ExtractError::to_skip_reason)?;
            Ok((text, decoded.doubt))
        }
        FileFormat::Docx => {
            let text = extract_docx_text(bytes).map_err(ExtractError::to_skip_reason)?;
            Ok((text, None))
        }
        FileFormat::Epub => {
            let text = extract_epub_text(bytes).map_err(ExtractError::to_skip_reason)?;
            Ok((text, None))
        }
        FileFormat::Pdf => {
            // Handled explicitly in indexing.rs to track `pdfs_unreadable`.
            Err(KnowledgeSkipReason::ExtractFailed)
        }
    }
}
