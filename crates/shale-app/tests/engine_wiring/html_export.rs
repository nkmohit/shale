use super::*;
use shale_core::{HtmlExportOptions, HtmlExportReport};

async fn recv_report(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) -> HtmlExportReport {
    recv_until(rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::HtmlExportReported { report } => Some(report),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("export failed: {message}"),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn html_export_counts_first_then_saves_without_replacing_a_file_655() {
    let export_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut preset = shale_core::builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.system_prompt = "Prompt for /Users/jane/work".into();
    store.upsert_preset(&preset).unwrap();
    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Notes for jane@example.com".into()),
            folder_id: None,
            preset_id: Some(preset.id),
            request_id: None,
        })
        .unwrap();
    let conversation_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    let options = HtmlExportOptions {
        system_prompt: true,
        ..HtmlExportOptions::default()
    };
    handle
        .send(AppCommand::CountHtmlExportRedactions {
            conversation_id,
            options,
        })
        .unwrap();
    let count = recv_report(&mut rx).await;
    assert_eq!(count.saved_path, None);
    assert_eq!(count.redactions.folder_paths, 1);
    assert_eq!(count.redactions.mail_addresses, 1);
    assert_eq!(std::fs::read_dir(export_dir.path()).unwrap().count(), 0);

    let mut saved = Vec::new();
    for _ in 0..2 {
        handle
            .send(AppCommand::ExportConversation {
                conversation_id,
                format: ExportFormat::Html(options),
                destination_path: String::new(),
                overwrite_existing: false,
            })
            .unwrap();
        let report = recv_report(&mut rx).await;
        assert_eq!(report.redactions, count.redactions);
        // The notification is the last thing that the export does.
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title == "Export Complete" => {
                assert!(
                    message.contains("1 folder path, 1 mail address"),
                    "{message}"
                );
                Some(())
            }
            _ => None,
        })
        .await;
        saved.push(std::path::PathBuf::from(report.saved_path.unwrap()));
        // The finished task leaves the registry just after its last event.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_ne!(saved[0], saved[1]);
    for path in &saved {
        assert_eq!(path.extension().unwrap(), "html");
        assert!(!path.to_string_lossy().contains("jane"), "{path:?}");
        let html = std::fs::read_to_string(path).unwrap();
        assert!(html.contains("Prompt for ‹path-removed›"));
        assert!(!html.contains("jane"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
    handle.shutdown();
}

/// Pictures from before #855, or from an import, still have the metadata of the camera.
#[tokio::test]
async fn html_export_removes_metadata_from_older_pictures_655() {
    use shale_core::{Attachment, AttachmentId, AttachmentKind, encode_base64};

    let mut photo = Vec::new();
    image::RgbImage::new(8, 8)
        .write_to(
            &mut std::io::Cursor::new(&mut photo),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
    let clean_photo = encode_base64(&photo);
    let mut segment = vec![0xFF, 0xE1, 0, 28];
    segment.extend_from_slice(b"Exif\0\0GPS 52.52N, 13.40E");
    segment.resize(2 + 28, 0);
    photo.splice(2..2, segment);
    let photo = encode_base64(&photo);
    let damaged = encode_base64(b"\x89PNG\r\n\x1a\n GPS 52.52N, 13.40E");

    let export_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let conversation = shale_core::Conversation::new("Photos");
    store.create_conversation(&conversation).unwrap();
    let mut message = shale_core::Message::user(conversation.id, None, "Look");
    message.attachments = [&photo, &damaged]
        .into_iter()
        .map(|data| Attachment {
            id: AttachmentId::new(),
            name: "photo.jpg".into(),
            mime_type: "image/jpeg".into(),
            kind: AttachmentKind::Image,
            size_bytes: 1,
            path: None,
            data_base64: Some(data.clone()),
        })
        .collect();
    store.insert_message(&message).unwrap();

    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conversation.id,
            format: ExportFormat::Html(HtmlExportOptions {
                attachments: true,
                ..HtmlExportOptions::default()
            }),
            destination_path: String::new(),
            overwrite_existing: false,
        })
        .unwrap();
    let report = recv_report(&mut rx).await;
    let html = std::fs::read_to_string(report.saved_path.unwrap()).unwrap();
    assert!(html.contains(&format!("data:image/jpeg;base64,{clean_photo}")));
    assert!(!html.contains(&photo) && !html.contains(&damaged));
    assert_eq!(html.matches("<img").count(), 1);
    assert!(
        html.contains("(not included: it is damaged, so private details"),
        "{html}"
    );
    handle.shutdown();
}
