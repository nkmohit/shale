use std::sync::Arc;

use shale_core::{
    Attachment, ComposerTarget, CoreEvent, DecodeDoubt, DecodedText, NotificationLevel, WindowId,
};
use tokio_util::sync::CancellationToken;

use super::foreign_image::{ForeignFormat, max_image_file_bytes};
use super::image_metadata::strip_image_metadata;
use super::images::{SizeChange, SmallerImage, convert_foreign_image, fit_image_attachment};
use super::knowledge::{propose_knowledge_folder, summarize_file_names};
use super::*;

pub(super) async fn handle_attach_files(
    state: &Arc<EngineState>,
    target: ComposerTarget,
    paths: Vec<String>,
) {
    let window_id = target.window_id;
    // Counting a large folder can take a while, so files dropped with it go first.
    let mut folders = Vec::new();
    let mut doubtful_files = Vec::new();
    // One notification for all of them, because a drop can hold many files.
    let mut smaller_images = Vec::new();
    for raw_path in paths {
        let trimmed = raw_path.trim().to_owned();
        if trimmed.is_empty() {
            continue;
        }
        let check_path = trimmed.clone();
        let is_dir =
            tokio::task::spawn_blocking(move || std::fs::metadata(&check_path).map(|m| m.is_dir()))
                .await;

        match is_dir {
            Ok(Ok(true)) => {
                folders.push(trimmed);
                continue;
            }
            Ok(Err(err)) => {
                let label = std::path::Path::new(&trimmed)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| trimmed.clone());
                state.emit(CoreEvent::ContextAttachmentFailed {
                    window_id,
                    label,
                    error: format!("unable to read file: {err}"),
                    source_url: None,
                });
                continue;
            }
            Err(err) => {
                tracing::error!(error = %err, "attach_files metadata task panicked");
                continue;
            }
            Ok(Ok(false)) => {}
        }

        let ingest_path = trimmed.clone();
        match tokio::task::spawn_blocking(move || ingest_local_file(&ingest_path)).await {
            Ok(Ok(IngestedFile {
                attachment,
                doubt,
                smaller_image,
            })) => {
                smaller_images.extend(smaller_image);
                let name = attachment.name.clone();
                state.emit(CoreEvent::ContextAttachmentReady {
                    window_id,
                    target: Some(target),
                    attachment,
                    source_url: None,
                });
                if let Some(doubt) = doubt {
                    doubtful_files.push((name, doubt));
                }
            }
            Ok(Err(err)) => {
                let label = std::path::Path::new(&trimmed)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| trimmed.clone());
                state.emit(CoreEvent::ContextAttachmentFailed {
                    window_id,
                    label,
                    error: err,
                    source_url: None,
                });
            }
            Err(err) => tracing::error!(error = %err, "attach_files ingestion task panicked"),
        }
    }

    notify_doubtful_attachments(state, window_id, doubtful_files);
    if !smaller_images.is_empty() {
        state.notify_window(
            window_id,
            NotificationLevel::Info,
            "Image Made Smaller",
            super::images::smaller_images_notice(&smaller_images),
        );
    }
    for folder in folders {
        propose_knowledge_folder(state, window_id, folder).await;
    }
}

/// Tells the user which attached files may contain wrong characters.
///
/// The window shows only a few notifications at a time, so all files attached
/// together share one.
fn notify_doubtful_attachments(
    state: &Arc<EngineState>,
    window_id: WindowId,
    files: Vec<(String, DecodeDoubt)>,
) {
    let message = match files.as_slice() {
        [] => return,
        [(name, doubt)] => format!("{name}: {doubt}."),
        _ => {
            let count = files.len();
            let names: Vec<String> = files.into_iter().map(|(name, _)| name).collect();
            format!(
                "Some characters may be wrong in {}, because the text encoding was guessed or the text is damaged: {}.",
                shale_ui::theme::count_label(count as u64, "file", "files"),
                summarize_file_names(&names)
            )
        }
    };
    state.notify_window(
        window_id,
        NotificationLevel::Warning,
        "Check Attached Text",
        message,
    );
}

/// A local file read into an attachment.
#[derive(Debug)]
pub(super) struct IngestedFile {
    pub(super) attachment: Attachment,
    /// Set when the text may not match the file, which the user has to be told.
    pub(super) doubt: Option<DecodeDoubt>,
    /// Set for an image that was made smaller.
    pub(super) smaller_image: Option<SmallerImage>,
}

impl From<Attachment> for IngestedFile {
    fn from(attachment: Attachment) -> Self {
        Self {
            attachment,
            doubt: None,
            smaller_image: None,
        }
    }
}

/// Reads a local file into an attachment.
///
/// The attachment keeps only the file's name. Its `path` stays empty because
/// attachments are saved to SQLite, and the full path would record the OS
/// username and folder layout there.
pub(super) fn ingest_local_file(raw_path: &str) -> Result<IngestedFile, String> {
    use std::io::Read as _;

    let path = std::path::Path::new(raw_path);
    let meta = std::fs::metadata(path).map_err(|err| format!("unable to read file: {err}"))?;
    if !meta.is_file() {
        return Err("path is not a regular file".into());
    }

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "attachment".into());
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    // 1. Supported raster images. The extension only selects this branch; the MIME type
    //    comes from the bytes because providers reject a type that does not match them.
    if is_image_extension(&ext) {
        let max_bytes = max_image_file_bytes(&ext) as u64;
        if meta.len() > max_bytes {
            return Err(format!(
                "image exceeds the {} MiB limit",
                max_bytes / (1024 * 1024)
            ));
        }
        let file =
            std::fs::File::open(path).map_err(|err| format!("unable to open image: {err}"))?;
        let mut bytes =
            Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024));
        file.take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("unable to read image: {err}"))?;
        if bytes.len() as u64 > max_bytes {
            return Err(format!(
                "image exceeds the {} MiB limit",
                max_bytes / (1024 * 1024)
            ));
        }
        if bytes.is_empty() {
            return Err("image file is empty".into());
        }
        let mut converted_size = None;
        // Formats that no provider reads become PNG or JPEG first, so that everything below
        // sees only images that can be sent.
        if let Some(format) = ForeignFormat::from_content(&bytes) {
            let converted = convert_foreign_image(bytes, format)?;
            converted_size = converted.size_change;
            bytes = converted.bytes;
        } else if bytes.len() > shale_core::MAX_IMAGE_BYTES {
            // Something else with the extension of a format that may be larger.
            return Err(format!(
                "image exceeds the {} MiB limit",
                shale_core::MAX_IMAGE_BYTES / (1024 * 1024)
            ));
        } else if shale_core::sniff_image_mime(&bytes).is_none() {
            return Err(
                "file content is not a PNG, JPEG, WebP, GIF, BMP, TIFF, HEIC, or AVIF image".into(),
            );
        }
        // Phone photos carry GPS position, camera serial and capture time.
        let bytes = strip_image_metadata(&bytes)?.bytes;
        let image_mime =
            shale_core::sniff_image_mime(&bytes).ok_or("file content is not a supported image")?;
        let size_bytes = bytes.len() as u64;
        let data_base64 = shale_core::encode_base64(&bytes);
        let mut attachment = Attachment {
            id: shale_core::AttachmentId::new(),
            name,
            mime_type: image_mime.to_owned(),
            kind: shale_core::AttachmentKind::Image,
            size_bytes,
            path: None,
            data_base64: Some(data_base64),
            blob_sha256: None,
        };
        let fitted_size = fit_image_attachment(
            &mut attachment,
            shale_providers::PORTABLE_IMAGE_LIMITS,
            &CancellationToken::new(),
        )
        .map_err(|reason| format!("image cannot be sent: {reason}"))?;
        let size_change = match (converted_size, fitted_size) {
            (Some(first), Some(second)) => Some(SizeChange {
                from: first.from,
                to: second.to,
            }),
            (first, second) => first.or(second),
        };
        let smaller_image = size_change.map(|change| SmallerImage {
            id: attachment.id,
            name: attachment.name.clone(),
            change,
        });
        return Ok(IngestedFile {
            attachment,
            doubt: None,
            smaller_image,
        });
    }

    // 2. PDF documents kept as raw bytes (`application/pdf`) so capable providers receive
    //    native document parts and fallback providers extract text on send.
    if ext == "pdf" {
        let max_pdf = shale_core::MAX_PDF_BYTES as u64;
        if meta.len() > max_pdf {
            return Err(format!("PDF exceeds the {} MB limit", max_pdf / 1_000_000));
        }
        let file = std::fs::File::open(path).map_err(|err| format!("unable to open PDF: {err}"))?;
        let mut bytes =
            Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024));
        file.take(max_pdf + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("unable to read PDF: {err}"))?;
        if bytes.len() as u64 > max_pdf {
            return Err(format!("PDF exceeds the {} MB limit", max_pdf / 1_000_000));
        }
        if bytes.is_empty() {
            return Err("PDF file is empty".into());
        }
        let info = shale_store::inspect_pdf(&bytes).map_err(|err| err.to_string())?;
        if info.is_encrypted {
            return Err("PDF is encrypted (password-protected PDFs are not supported)".into());
        }
        let size_bytes = bytes.len() as u64;
        let data_base64 = shale_core::encode_base64(&bytes);
        return Ok(Attachment {
            id: shale_core::AttachmentId::new(),
            name,
            mime_type: shale_core::PDF_MIME_TYPE.into(),
            kind: shale_core::AttachmentKind::File,
            size_bytes,
            path: None,
            data_base64: Some(data_base64),
            blob_sha256: None,
        }
        .into());
    }

    // 3. Text, code, Markdown, JSON, YAML, TOML, SQL, etc. (bounded at 512 KiB)
    let max_text = shale_providers::MAX_INLINE_TEXT_BYTES;
    if meta.len() > (max_text as u64) * 4 {
        return Err(format!(
            "file exceeds the {} KiB inline context limit",
            max_text / 1024
        ));
    }

    let file = std::fs::File::open(path).map_err(|err| format!("unable to open file: {err}"))?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_text));
    file.take((max_text as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("unable to read file: {err}"))?;

    let mut truncated = bytes.len() > max_text;
    if truncated {
        bytes.truncate(max_text);
    }

    let DecodedText { mut text, doubt } = shale_core::decode_text_bytes(&bytes, truncated).map_err(|_| {
        "unsupported binary file (only text, code, Markdown, PDF, and PNG/JPEG/WebP/GIF/BMP/TIFF/HEIC/AVIF images are supported)".to_owned()
    })?;

    // UTF-16 and legacy encodings can grow when converted to UTF-8, so the
    // provider-facing limit has to be applied to the decoded text as well.
    if text.len() > max_text {
        text.truncate(text.floor_char_boundary(max_text));
        truncated = true;
    }
    if truncated {
        text.push_str("\n\n[Truncated at 512 KiB limit]");
    }

    let size_bytes = text.len() as u64;
    let data_base64 = shale_core::encode_base64(text.as_bytes());
    let attachment = Attachment {
        id: shale_core::AttachmentId::new(),
        name,
        mime_type: infer_text_mime_for_extension(&ext).to_owned(),
        kind: shale_core::AttachmentKind::File,
        size_bytes,
        path: None,
        data_base64: Some(data_base64),
        blob_sha256: None,
    };
    Ok(IngestedFile {
        attachment,
        doubt,
        smaller_image: None,
    })
}

fn is_image_extension(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "gif")
        || ForeignFormat::from_extension(ext).is_some()
}

/// Warning surfaced when a PDF attachment falls back to text extraction or cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PdfNotice {
    pub(super) title: &'static str,
    pub(super) message: String,
}

/// Prepares outgoing PDF attachments in `history` for the target provider and model.
///
/// Stored messages in SQLite remain untouched so switching back to a native-PDF provider
/// sends the original document bytes. Walks newest-to-oldest so newer PDFs keep native
/// fidelity when combined provider limits are reached.
pub(super) fn prepare_history_pdfs(
    history: &mut [shale_core::Message],
    provider_kind: shale_core::ProviderKind,
    base_url: &str,
    model_id: &str,
    context_window: Option<u32>,
    vision_support: Option<bool>,
) -> Vec<PdfNotice> {
    let native_supported = shale_core::supports_native_pdf(provider_kind, model_id, vision_support);
    let pdf_limits = native_supported
        .then(|| shale_core::pdf_limits(provider_kind, base_url, context_window))
        .flatten();
    let max_body_bytes =
        shale_core::request_limits(provider_kind, base_url, context_window).max_body_bytes;
    let mut total_pages: usize = 0;
    let mut total_raw_bytes: usize = 0;
    let mut total_encoded_bytes: usize = 0;
    let mut notices = Vec::new();

    for message in history.iter_mut().rev() {
        if message.role != shale_core::Role::User {
            continue;
        }
        let mut notes = Vec::new();
        for att in message.attachments.iter_mut().rev() {
            if !att.has_pdf_data() {
                continue;
            }
            let Some(raw_b64) = att.data_base64.as_deref() else {
                continue;
            };
            let encoded_len = raw_b64
                .trim()
                .len()
                .saturating_add(shale_core::DOCUMENT_JSON_BYTES);
            let Some(bytes) = shale_core::decode_base64(raw_b64.trim()) else {
                let name = att.name.clone();
                att.data_base64 = None;
                notes.push(format!(
                    "[PDF attachment `{name}` has invalid base64 data.]"
                ));
                notices.push(PdfNotice {
                    title: "PDF Not Sent",
                    message: format!("{name}: PDF data could not be decoded."),
                });
                continue;
            };

            let fallback_reason = if let Some(limits) = pdf_limits {
                match shale_store::inspect_pdf(&bytes) {
                    Err(err) => {
                        let name = att.name.clone();
                        att.data_base64 = None;
                        notes.push(format!(
                            "[PDF attachment `{name}` could not be read: {err}.]"
                        ));
                        notices.push(PdfNotice {
                            title: "PDF Not Sent",
                            message: format!("{name}: {err}."),
                        });
                        continue;
                    }
                    Ok(info) if info.is_encrypted => {
                        let name = att.name.clone();
                        att.data_base64 = None;
                        notes.push(format!(
                            "[PDF attachment `{name}` is encrypted and could not be sent.]"
                        ));
                        notices.push(PdfNotice {
                            title: "PDF Not Sent",
                            message: format!(
                                "{name}: PDF is encrypted (password-protected PDFs are not supported)."
                            ),
                        });
                        continue;
                    }
                    Ok(info) => {
                        let next_pages = total_pages.saturating_add(info.page_count);
                        let next_raw = total_raw_bytes.saturating_add(bytes.len());
                        let next_encoded = total_encoded_bytes.saturating_add(encoded_len);
                        let exceeds_combined_raw = provider_kind
                            == shale_core::ProviderKind::OpenAi
                            && next_raw > limits.max_bytes;
                        let exceeds_body = max_body_bytes.is_some_and(|cap| next_encoded > cap);
                        if bytes.len() > limits.max_bytes || exceeds_combined_raw || exceeds_body {
                            Some(format!(
                                "exceeds {}'s {} MB native PDF limit",
                                provider_kind.display_name(),
                                limits.max_bytes / 1_000_000
                            ))
                        } else if next_pages > limits.max_pages {
                            Some(format!(
                                "exceeds {}'s {}-page native PDF limit ({} pages)",
                                provider_kind.display_name(),
                                limits.max_pages,
                                info.page_count
                            ))
                        } else {
                            total_pages = next_pages;
                            total_raw_bytes = next_raw;
                            total_encoded_bytes = next_encoded;
                            None
                        }
                    }
                }
            } else {
                Some(String::new())
            };

            let Some(reason) = fallback_reason else {
                continue;
            };
            match extract_pdf_for_fallback(&bytes, att) {
                Ok(extracted_att) => {
                    if !reason.is_empty() {
                        notices.push(PdfNotice {
                            title: "PDF Sent as Text Only",
                            message: format!(
                                "{}: {reason}; extracted text was sent instead.",
                                att.name
                            ),
                        });
                    }
                    *att = extracted_att;
                }
                Err(err) => {
                    let name = att.name.clone();
                    att.data_base64 = None;
                    let scanned_hint = if err == shale_store::PdfTextError::NoText {
                        " Switch to a model with native PDF support (Anthropic, Gemini, or OpenAI) to read scanned PDFs."
                    } else {
                        ""
                    };
                    let detail = if reason.is_empty() {
                        format!("{err}.{scanned_hint}")
                    } else {
                        format!("{reason}, and text extraction failed: {err}.{scanned_hint}")
                    };
                    notes.push(format!(
                        "[PDF text could not be extracted from {name}: {detail}]"
                    ));
                    notices.push(PdfNotice {
                        title: "PDF Text Extraction Failed",
                        message: format!("{name}: {detail}"),
                    });
                }
            }
        }
        if !notes.is_empty() {
            notes.reverse();
            for note in notes {
                if !message.content.is_empty() {
                    message.content.push_str("\n\n");
                }
                message.content.push_str(&note);
            }
        }
    }
    notices.reverse();
    notices
}

fn extract_pdf_for_fallback(
    bytes: &[u8],
    original: &Attachment,
) -> Result<Attachment, shale_store::PdfTextError> {
    let pdf = shale_store::read_pdf_text(bytes)?;
    let mut extracted = pdf.text;
    if extracted.len() > shale_providers::MAX_INLINE_TEXT_BYTES {
        let mut end = shale_providers::MAX_INLINE_TEXT_BYTES;
        while end > 0 && !extracted.is_char_boundary(end) {
            end -= 1;
        }
        extracted.truncate(end);
        extracted.push_str("\n\n[Truncated at 512 KiB limit]");
    }
    if pdf.is_incomplete {
        // Tell the model too, so that it does not treat the gaps as the document.
        // The notes come first, because the end of a long text is cut off again
        // when the request is built.
        let mut notes = String::new();
        if pdf.undecodable_chars > 0 {
            notes.push_str(&format!(
                "[About {} characters are missing: this PDF uses embedded font encodings Shale can't decode]\n\n",
                pdf.undecodable_chars
            ));
        }
        if pdf.exceeds_limits {
            notes.push_str(
                "[Some content may be missing: this PDF unpacks to more data than Shale can read]\n\n",
            );
        }
        extracted.insert_str(0, &notes);
    }
    let size_bytes = extracted.len() as u64;
    Ok(Attachment {
        id: original.id,
        name: original.name.clone(),
        mime_type: "text/plain".into(),
        kind: shale_core::AttachmentKind::File,
        size_bytes,
        path: original.path.clone(),
        data_base64: Some(shale_core::encode_base64(extracted.as_bytes())),
        blob_sha256: None,
    })
}

pub(super) fn infer_text_mime_for_extension(ext: &str) -> &'static str {
    match ext {
        "md" | "markdown" => "text/markdown",
        "rs" => "text/x-rust",
        "py" => "text/x-python",
        "ts" | "tsx" => "text/typescript",
        "js" | "jsx" | "mjs" | "cjs" => "text/javascript",
        "json" => "application/json",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "xml" => "application/xml",
        "sql" => "application/sql",
        "csv" => "text/csv",
        _ => "text/plain",
    }
}

/// Builds the attachment for a fetched `@url` page.
///
/// The final URL can be a secret link whose path or query is a credential, so
/// only its host is kept, both in `path` and in the name.
fn attachment_from_fetched_url(fetched: shale_providers::FetchedUrlContext) -> Attachment {
    let mut attachment = Attachment {
        id: shale_core::AttachmentId::new(),
        name: fetched.label,
        mime_type: "text/plain".into(),
        kind: shale_core::AttachmentKind::TextSnippet,
        size_bytes: fetched.size_bytes,
        path: Some(fetched.url),
        data_base64: Some(shale_core::encode_base64(fetched.content.as_bytes())),
        blob_sha256: None,
    };
    attachment.redact_source();
    attachment
}

pub(super) async fn handle_fetch_url_context(
    state: &Arc<EngineState>,
    window_id: WindowId,
    url: String,
) {
    match shale_providers::fetch_url_context(&url).await {
        Ok(fetched) => publish_url_context(state, window_id, fetched, url),
        Err(err) => {
            state.emit(CoreEvent::ContextAttachmentFailed {
                window_id,
                // `source_url` stays complete: the UI matches it with its pending fetch.
                label: shale_core::web_origin(&url).unwrap_or_else(|| "Web page".into()),
                error: err,
                source_url: Some(url),
            });
        }
    }
}

/// Attaches a fetched page and tells the user if its text is probably incomplete.
pub(super) fn publish_url_context(
    state: &EngineState,
    window_id: WindowId,
    mut fetched: shale_providers::FetchedUrlContext,
    source_url: String,
) {
    let warning = fetched.warning.take();
    state.emit(CoreEvent::ContextAttachmentReady {
        window_id,
        target: None,
        attachment: attachment_from_fetched_url(fetched),
        source_url: Some(source_url),
    });
    if let Some(warning) = warning {
        state.notify_window(
            window_id,
            NotificationLevel::Warning,
            "Little Text on Page",
            warning,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_attachments_do_not_record_where_the_file_was() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = b"%PDF-1.4\n1 0 obj\n<< /Length 33 >>\nstream\nBT (Quarterly report) Tj ET\nendstream\nendobj\n%%EOF\n";
        // A complete picture, because a damaged one is refused.
        let mut png = Vec::new();
        image::GrayImage::new(1, 1)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let files: [(&str, &[u8]); 3] = [
            ("scan.png", &png),
            ("report.pdf", pdf),
            ("notes.md", b"# Notes\n"),
        ];
        for (name, bytes) in files {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let attachment = ingest_local_file(&path.to_string_lossy())
                .unwrap()
                .attachment;
            assert_eq!(attachment.name, name);
            assert_eq!(attachment.path, None, "{name}");
        }
    }

    #[test]
    fn fetched_url_attachment_keeps_only_the_host() {
        let cases = [
            (
                "https://bucket.example.com/report?X-Amz-Signature=s3cr3t#token=fr4g",
                "bucket.example.com/report",
                "bucket.example.com",
            ),
            // Secret calendar address: the secret and an email are in the path.
            (
                "https://calendar.example.com/ical/alice%40example.com/private-s3cr3t/basic.ics",
                "calendar.example.com/ical/alice%40example…",
                "calendar.example.com",
            ),
            // Short enough for the label to hold the whole link.
            (
                "https://files.example.com/s/s3cr3t/a.txt",
                "files.example.com/s/s3cr3t/a.txt",
                "files.example.com",
            ),
        ];
        for (url, label, host) in cases {
            let attachment = attachment_from_fetched_url(shale_providers::FetchedUrlContext {
                url: url.into(),
                label: label.into(),
                content: "Body".into(),
                size_bytes: 4,
                truncated: false,
                warning: None,
            });
            // The composer picks the globe icon from the `https://` prefix.
            assert_eq!(attachment.path, Some(format!("https://{host}")));
            assert_eq!(attachment.name, format!("{host}/…"));
        }
    }

    fn pdf_with_pages(page_count: usize) -> Vec<u8> {
        let mut out =
            String::from("%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let kids: Vec<String> = (0..page_count).map(|i| format!("{} 0 R", i + 3)).collect();
        out.push_str(&format!(
            "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {page_count} >>\nendobj\n",
            kids.join(" ")
        ));
        for i in 0..page_count {
            out.push_str(&format!(
                "{} 0 obj\n<< /Type /Page /Parent 2 0 R >>\nendobj\n",
                i + 3
            ));
        }
        out.push_str("trailer\n<< /Root 1 0 R >>\n%%EOF\n");
        out.into_bytes()
    }

    #[test]
    fn ingest_pdf_keeps_raw_bytes_over_2_mib_and_allows_scanned_pdfs() {
        let dir = tempfile::tempdir().unwrap();

        // Scanned / image-only PDF (no BT..ET text objects).
        let scanned_pdf = pdf_with_pages(1);
        let scanned_path = dir.path().join("scanned.pdf");
        std::fs::write(&scanned_path, &scanned_pdf).unwrap();
        let scanned = ingest_local_file(&scanned_path.to_string_lossy())
            .unwrap()
            .attachment;
        assert_eq!(scanned.mime_type, shale_core::PDF_MIME_TYPE);
        assert_eq!(scanned.kind, shale_core::AttachmentKind::File);
        assert_eq!(scanned.size_bytes, scanned_pdf.len() as u64);
        assert_eq!(
            shale_core::decode_base64(scanned.data_base64.as_deref().unwrap()).unwrap(),
            scanned_pdf
        );

        // >2 MiB PDF (would previously fail the 2 MiB Knowledge extraction cap).
        let mut big_pdf = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        big_pdf.extend(std::iter::repeat_n(b'%', 3 * 1024 * 1024));
        big_pdf.extend_from_slice(b"\n%%EOF\n");
        let big_path = dir.path().join("paper.pdf");
        std::fs::write(&big_path, &big_pdf).unwrap();
        let big = ingest_local_file(&big_path.to_string_lossy())
            .unwrap()
            .attachment;
        assert_eq!(big.mime_type, shale_core::PDF_MIME_TYPE);
        assert_eq!(big.size_bytes, big_pdf.len() as u64);

        // Encrypted PDF is rejected cleanly.
        let encrypted =
            b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R /Encrypt 2 0 R >>\n%%EOF\n";
        let enc_path = dir.path().join("locked.pdf");
        std::fs::write(&enc_path, encrypted).unwrap();
        let err = ingest_local_file(&enc_path.to_string_lossy()).unwrap_err();
        assert!(err.contains("encrypted"), "unexpected error: {err}");

        // Non-PDF file with .pdf extension is rejected.
        let fake_path = dir.path().join("fake.pdf");
        std::fs::write(&fake_path, b"not a pdf").unwrap();
        assert!(ingest_local_file(&fake_path.to_string_lossy()).is_err());
    }

    #[test]
    fn prepare_history_pdfs_preserves_native_and_falls_back_for_unsupported_or_oversized() {
        let text_pdf = b"%PDF-1.4\n1 0 obj\n<< /Length 33 >>\nstream\nBT (Quarterly report) Tj ET\nendstream\nendobj\n%%EOF\n";
        let make_msg = |bytes: &[u8]| {
            let mut msg =
                shale_core::Message::user(shale_core::ConversationId::new(), None, "Check.");
            msg.attachments.push(Attachment {
                id: shale_core::AttachmentId::new(),
                name: "report.pdf".into(),
                mime_type: shale_core::PDF_MIME_TYPE.into(),
                kind: shale_core::AttachmentKind::File,
                size_bytes: bytes.len() as u64,
                path: None,
                data_base64: Some(shale_core::encode_base64(bytes)),
                blob_sha256: None,
            });
            msg
        };

        // Native providers keep application/pdf untouched.
        let mut native_hist = vec![make_msg(text_pdf)];
        let notices = prepare_history_pdfs(
            &mut native_hist,
            shale_core::ProviderKind::Anthropic,
            shale_core::ProviderKind::Anthropic.default_base_url(),
            "claude-opus-5-5",
            Some(1_000_000),
            Some(true),
        );
        assert!(notices.is_empty());
        assert!(native_hist[0].attachments[0].has_pdf_data());

        // Fallback provider extracts text into text/plain without modifying the original bytes.
        let mut ollama_hist = vec![make_msg(text_pdf)];
        let notices = prepare_history_pdfs(
            &mut ollama_hist,
            shale_core::ProviderKind::Ollama,
            shale_core::ProviderKind::Ollama.default_base_url(),
            "qwen4:35b-a3b",
            Some(128_000),
            Some(true),
        );
        assert!(notices.is_empty());
        assert_eq!(ollama_hist[0].attachments[0].mime_type, "text/plain");
        let extracted = shale_core::decode_base64_utf8(
            ollama_hist[0].attachments[0]
                .data_base64
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert!(extracted.contains("Quarterly report"), "got: {extracted}");

        // Scanned PDF on fallback provider clears binary payload and surfaces a helpful notice.
        let scanned_pdf = pdf_with_pages(1);
        let mut scanned_hist = vec![make_msg(&scanned_pdf)];
        let notices = prepare_history_pdfs(
            &mut scanned_hist,
            shale_core::ProviderKind::OpenAiCompatible,
            "https://example.com/v1",
            "local-model",
            None,
            None,
        );
        assert_eq!(notices.len(), 1);
        assert!(notices[0].message.contains("scanned PDFs"));
        assert!(scanned_hist[0].attachments[0].data_base64.is_none());
        assert!(scanned_hist[0].content.contains("no extractable text"));

        // Over-page-limit PDF on OpenAI (100-page cap) falls back with warning notice.
        let long_pdf = pdf_with_pages(101);
        let mut long_hist = vec![make_msg(&long_pdf)];
        let notices = prepare_history_pdfs(
            &mut long_hist,
            shale_core::ProviderKind::OpenAi,
            shale_core::ProviderKind::OpenAi.default_base_url(),
            "gpt-4o",
            Some(128_000),
            Some(true),
        );
        assert_eq!(notices.len(), 1);
        assert!(notices[0].message.contains("100-page native PDF limit"));
        assert!(long_hist[0].attachments[0].data_base64.is_none());

        // The same 101-page PDF stays native on Anthropic with a 1M context window (600-page cap).
        let mut claude_hist = vec![make_msg(&long_pdf)];
        let notices = prepare_history_pdfs(
            &mut claude_hist,
            shale_core::ProviderKind::Anthropic,
            shale_core::ProviderKind::Anthropic.default_base_url(),
            "claude-opus-5-5",
            Some(1_000_000),
            Some(true),
        );
        assert!(notices.is_empty());
        assert!(claude_hist[0].attachments[0].has_pdf_data());
    }

    #[test]
    fn pdf_attachment_round_trips_through_sqlite_store() {
        let store =
            shale_store::Store::open_in_memory(Arc::new(shale_store::MemorySecretStore::new()))
                .unwrap();
        let conv = shale_core::Conversation::new("PDF Chat");
        store.create_conversation(&conv).unwrap();
        let pdf_bytes = pdf_with_pages(2);
        let b64 = shale_core::encode_base64(&pdf_bytes);
        let mut user = shale_core::Message::user(conv.id, None, "See attached.");
        user.attachments.push(Attachment {
            id: shale_core::AttachmentId::new(),
            name: "spec.pdf".into(),
            mime_type: shale_core::PDF_MIME_TYPE.into(),
            kind: shale_core::AttachmentKind::File,
            size_bytes: pdf_bytes.len() as u64,
            path: None,
            data_base64: Some(b64.clone()),
            blob_sha256: None,
        });
        let assistant = shale_core::Message::assistant(
            conv.id,
            Some(user.id),
            shale_core::ProviderKind::Anthropic,
            "claude-opus-5-5",
            "Got it.",
            shale_core::MessageStatus::Complete,
        );
        store.insert_turn(&user, &assistant).unwrap();
        let loaded_user = store.get_message(user.id).unwrap();
        assert_eq!(loaded_user.attachments.len(), 1);
        assert_eq!(loaded_user.attachments[0].mime_type, "application/pdf");
        assert_eq!(
            loaded_user.attachments[0].data_base64.as_deref(),
            Some(b64.as_str())
        );
        assert_eq!(
            shale_core::decode_base64(loaded_user.attachments[0].data_base64.as_deref().unwrap())
                .unwrap(),
            pdf_bytes
        );
    }
}
