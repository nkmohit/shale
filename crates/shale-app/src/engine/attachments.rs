use std::sync::Arc;

use shale_core::{Attachment, CoreEvent, NotificationLevel};
use tokio_util::sync::CancellationToken;

use super::foreign_image::{ForeignFormat, max_image_file_bytes};
use super::image_metadata::strip_image_metadata;
use super::images::{SizeChange, SmallerImage, convert_foreign_image, fit_image_attachment};
use super::knowledge::handle_add_knowledge_folder;
use super::*;

/// An attachment made from a local file.
pub(super) struct IngestedFile {
    pub(super) attachment: Attachment,
    /// Set for an image that was made smaller.
    pub(super) smaller_image: Option<SmallerImage>,
}

impl From<Attachment> for IngestedFile {
    fn from(attachment: Attachment) -> Self {
        Self {
            attachment,
            smaller_image: None,
        }
    }
}

pub(super) async fn handle_attach_files(state: &Arc<EngineState>, paths: Vec<String>) {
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
                handle_add_knowledge_folder(state, trimmed).await;
                continue;
            }
            Ok(Err(err)) => {
                let label = std::path::Path::new(&trimmed)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| trimmed.clone());
                let msg = format!("Could not read `{label}`: {err}");
                state.emit(CoreEvent::ContextAttachmentFailed {
                    label,
                    error: msg.clone(),
                    source_url: None,
                });
                state.notify(NotificationLevel::Warning, "Attachment Skipped", msg);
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
            Ok(Ok(file)) => {
                smaller_images.extend(file.smaller_image);
                state.emit(CoreEvent::ContextAttachmentReady {
                    attachment: file.attachment,
                    source_url: None,
                });
            }
            Ok(Err(err)) => {
                let label = std::path::Path::new(&trimmed)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| trimmed.clone());
                state.emit(CoreEvent::ContextAttachmentFailed {
                    label: label.clone(),
                    error: err.clone(),
                    source_url: None,
                });
                state.notify(
                    NotificationLevel::Warning,
                    "Attachment Skipped",
                    format!("{label}: {err}"),
                );
            }
            Err(err) => tracing::error!(error = %err, "attach_files ingestion task panicked"),
        }
    }
    state.notify_images_made_smaller(&smaller_images);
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
            smaller_image,
        });
    }

    // 2. PDF documents via shale-store's pure-Rust text extractor
    if ext == "pdf" {
        let max_pdf = shale_store::MAX_INDEXABLE_FILE_BYTES;
        if meta.len() > max_pdf {
            return Err(format!(
                "PDF exceeds the {} MiB extraction limit",
                max_pdf / (1024 * 1024)
            ));
        }
        let file = std::fs::File::open(path).map_err(|err| format!("unable to open PDF: {err}"))?;
        let mut bytes =
            Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(512 * 1024));
        file.take(max_pdf + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("unable to read PDF: {err}"))?;
        if bytes.len() as u64 > max_pdf {
            return Err(format!(
                "PDF exceeds the {} MiB extraction limit",
                max_pdf / (1024 * 1024)
            ));
        }
        let Some(mut extracted) = shale_store::extract_pdf_text(&bytes) else {
            return Err("PDF contains no extractable text".into());
        };
        if extracted.len() > shale_providers::MAX_INLINE_TEXT_BYTES {
            let mut end = shale_providers::MAX_INLINE_TEXT_BYTES;
            while end > 0 && !extracted.is_char_boundary(end) {
                end -= 1;
            }
            extracted.truncate(end);
            extracted.push_str("\n\n[Truncated at 512 KiB limit]");
        }
        let size_bytes = extracted.len() as u64;
        let data_base64 = shale_core::encode_base64(extracted.as_bytes());
        return Ok(Attachment {
            id: shale_core::AttachmentId::new(),
            name,
            mime_type: "text/plain".into(),
            kind: shale_core::AttachmentKind::File,
            size_bytes,
            path: None,
            data_base64: Some(data_base64),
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

    let truncated = bytes.len() > max_text;
    if truncated {
        bytes.truncate(max_text);
    }

    if bytes.contains(&0) {
        return Err("unsupported binary file (only text, code, Markdown, PDF, and PNG/JPEG/WebP/GIF/BMP/TIFF/HEIC/AVIF images are supported)".into());
    }

    let mut text = if truncated {
        match std::str::from_utf8(&bytes) {
            Ok(s) => s.to_owned(),
            Err(err) if err.error_len().is_none() => bytes
                .get(..err.valid_up_to())
                .and_then(|valid| std::str::from_utf8(valid).ok())
                .map(str::to_owned)
                .ok_or_else(|| "unsupported non-UTF-8 binary file".to_owned())?,
            Err(_) => return Err("unsupported non-UTF-8 binary file".into()),
        }
    } else {
        String::from_utf8(bytes).map_err(|_| "unsupported non-UTF-8 binary file".to_owned())?
    };

    if truncated {
        text.push_str("\n\n[Truncated at 512 KiB limit]");
    }

    let size_bytes = text.len() as u64;
    let data_base64 = shale_core::encode_base64(text.as_bytes());
    Ok(Attachment {
        id: shale_core::AttachmentId::new(),
        name,
        mime_type: infer_text_mime_for_extension(&ext).to_owned(),
        kind: shale_core::AttachmentKind::File,
        size_bytes,
        path: None,
        data_base64: Some(data_base64),
    }
    .into())
}

fn is_image_extension(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "gif")
        || ForeignFormat::from_extension(ext).is_some()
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
    };
    attachment.redact_source();
    attachment
}

pub(super) async fn handle_fetch_url_context(state: &Arc<EngineState>, url: String) {
    match shale_providers::fetch_url_context(&url).await {
        Ok(fetched) => publish_url_context(state, fetched, url),
        Err(err) => {
            state.emit(CoreEvent::ContextAttachmentFailed {
                label: url.clone(),
                error: err.clone(),
                source_url: Some(url),
            });
            state.notify(NotificationLevel::Warning, "URL Context Error", err);
        }
    }
}

/// Attaches a fetched page and tells the user if its text is probably incomplete.
pub(super) fn publish_url_context(
    state: &EngineState,
    mut fetched: shale_providers::FetchedUrlContext,
    source_url: String,
) {
    let warning = fetched.warning.take();
    state.emit(CoreEvent::ContextAttachmentReady {
        attachment: attachment_from_fetched_url(fetched),
        source_url: Some(source_url),
    });
    if let Some(warning) = warning {
        state.notify(NotificationLevel::Warning, "Little Text on Page", warning);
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
}
