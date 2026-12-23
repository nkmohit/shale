use std::sync::Arc;

use shale_core::{Attachment, CoreEvent, NotificationLevel};
use tokio_util::sync::CancellationToken;

use super::images::fit_image_attachment;
use super::knowledge::handle_add_knowledge_folder;
use super::*;

pub(super) async fn handle_attach_files(state: &Arc<EngineState>, paths: Vec<String>) {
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
            Ok(Ok(attachment)) => {
                state.emit(CoreEvent::ContextAttachmentReady {
                    attachment,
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
}

pub(super) fn ingest_local_file(raw_path: &str) -> Result<Attachment, String> {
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

    let canonical_str = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();

    // 1. Supported raster images. The extension only selects this branch; the MIME type
    //    comes from the bytes because providers reject a type that does not match them.
    if is_image_extension(&ext) {
        let max_bytes = shale_core::MAX_IMAGE_BYTES as u64;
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
        let image_mime = shale_core::sniff_image_mime(&bytes)
            .ok_or("file content is not a PNG, JPEG, WebP, or GIF image")?;
        let size_bytes = bytes.len() as u64;
        let data_base64 = shale_core::encode_base64(&bytes);
        let mut attachment = Attachment {
            id: shale_core::AttachmentId::new(),
            name,
            mime_type: image_mime.to_owned(),
            kind: shale_core::AttachmentKind::Image,
            size_bytes,
            path: Some(canonical_str),
            data_base64: Some(data_base64),
        };
        fit_image_attachment(
            &mut attachment,
            shale_providers::PORTABLE_IMAGE_LIMITS,
            &CancellationToken::new(),
        )
        .map_err(|reason| format!("image cannot be sent: {reason}"))?;
        return Ok(attachment);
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
            path: Some(canonical_str),
            data_base64: Some(data_base64),
        });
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
        return Err("unsupported binary file (only text, code, Markdown, PDF, and PNG/JPEG/WebP/GIF images are supported)".into());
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
        path: Some(canonical_str),
        data_base64: Some(data_base64),
    })
}

fn is_image_extension(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "gif")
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

pub(super) async fn handle_fetch_url_context(state: &Arc<EngineState>, url: String) {
    match shale_providers::fetch_url_context(&url).await {
        Ok(fetched) => {
            let attachment = Attachment {
                id: shale_core::AttachmentId::new(),
                name: fetched.label,
                mime_type: "text/plain".into(),
                kind: shale_core::AttachmentKind::TextSnippet,
                size_bytes: fetched.size_bytes,
                path: Some(fetched.url),
                data_base64: Some(shale_core::encode_base64(fetched.content.as_bytes())),
            };
            state.emit(CoreEvent::ContextAttachmentReady {
                attachment,
                source_url: Some(url),
            });
        }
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
