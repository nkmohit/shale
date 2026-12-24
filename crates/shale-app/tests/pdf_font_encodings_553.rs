//! End-to-end engine tests for Issue #553: PDF text that cannot be decoded is
//! reported to the user instead of being attached or indexed as glyph codes.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use shale_app::{EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{AppCommand, CoreEvent, NotificationLevel};
use shale_store::{MemorySecretStore, Store};

async fn recv_until<F, T>(rx: &mut shale_app::CoreEventReceiver, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

/// A page showing `opaque` in a font without any usable encoding, then `plain`.
fn write_pdf(path: &Path, opaque: &str, plain: &str) {
    let codes: String = opaque
        .chars()
        .map(|ch| format!("{:04X}", u32::from(ch) - 29))
        .collect();
    let content = format!("BT /F1 12 Tf <{codes}> Tj T* /F2 12 Tf ({plain}) Tj ET");
    let pdf = format!(
        "%PDF-1.7\n1 0 obj\n<< /Type /Page /Contents 2 0 R /Resources << /Font << \
         /F1 << /Type /Font /Subtype /Type0 /Encoding /Identity-H >> \
         /F2 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >>\nendobj\n\
         2 0 obj\n<< /Length {} >>\nstream\n{content}\nendstream\nendobj\n%%EOF\n",
        content.len()
    );
    std::fs::write(path, pdf).expect("write pdf");
}

fn spawn_engine() -> (EngineHandle, shale_app::CoreEventReceiver) {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));
    ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig::default(),
    )
}

#[tokio::test]
async fn attaching_a_pdf_reports_text_it_cannot_decode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let opaque = dir.path().join("opaque.pdf");
    let partial = dir.path().join("partial.pdf");
    write_pdf(&opaque, "Quarterly revenue grew", "p. 1");
    write_pdf(&partial, "Quarterly", "Readable caption text");
    let (engine, mut rx) = spawn_engine();

    let attach = |path: &Path| AppCommand::AttachFiles {
        target: shale_core::ComposerTarget {
            window_id: shale_core::WindowId::new(),
            conversation_id: None,
        },
        paths: vec![path.to_string_lossy().into_owned()],
    };
    engine.send(attach(&opaque)).expect("send");
    let error = recv_until(&mut rx, |ev| match ev {
        CoreEvent::ContextAttachmentFailed { error, .. } => Some(error),
        CoreEvent::ContextAttachmentReady { .. } => panic!("glyph codes were attached"),
        _ => None,
    })
    .await;
    assert_eq!(error, "PDF uses embedded font encodings Shale can't decode");

    engine.send(attach(&partial)).expect("send");
    let attachment = recv_until(&mut rx, |ev| match ev {
        CoreEvent::ContextAttachmentReady { attachment, .. } => Some(attachment),
        _ => None,
    })
    .await;
    let expected = "[About 9 characters are missing: this PDF uses embedded font \
         encodings Shale can't decode]\n\nReadable caption text";
    assert_eq!(
        attachment.data_base64,
        Some(shale_core::encode_base64(expected.as_bytes()))
    );
}

#[tokio::test]
async fn note_about_missing_text_survives_the_size_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("long.pdf");
    let limit = shale_providers::MAX_INLINE_TEXT_BYTES;
    write_pdf(
        &path,
        &"Quarterly".repeat(limit / 90),
        &"readable ".repeat(limit / 8),
    );
    let (engine, mut rx) = spawn_engine();
    engine
        .send(AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id: shale_core::WindowId::new(),
                conversation_id: None,
            },
            paths: vec![path.to_string_lossy().into_owned()],
        })
        .expect("send");
    let attachment = recv_until(&mut rx, |ev| match ev {
        CoreEvent::ContextAttachmentReady { attachment, .. } => Some(attachment),
        CoreEvent::ContextAttachmentFailed { error, .. } => panic!("not attached: {error}"),
        _ => None,
    })
    .await;
    assert!(attachment.size_bytes > limit as u64);
    // Requests keep only the first `limit` bytes, so the note has to be at the start.
    // Nine bytes encode without padding, so their Base64 form is a prefix as well.
    let note_start = shale_core::encode_base64(b"[About 52");
    let data = attachment.data_base64.expect("data");
    assert!(data.starts_with(&note_start), "{}", &data[..80]);
}

#[tokio::test]
async fn indexing_a_folder_warns_about_unreadable_pdfs() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_pdf(&dir.path().join("opaque.pdf"), "Quarterly revenue", "p. 1");
    let (engine, mut rx) = spawn_engine();

    engine
        .send(AppCommand::AddKnowledgeFolder {
            path: dir.path().to_string_lossy().into_owned(),
        })
        .expect("send");
    let message = recv_until(&mut rx, |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } if title == "Some PDF Text Not Indexed" => Some(message),
        _ => None,
    })
    .await;
    assert!(message.starts_with("1 PDF could not"), "{message}");
}
