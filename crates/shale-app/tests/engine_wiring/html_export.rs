use super::*;
use shale_core::{HtmlExportOptions, HtmlExportReport};

async fn recv_report(rx: &mut CoreEventReceiver) -> HtmlExportReport {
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

/// Since #812 a chat keeps its own prompt, and since #889 the text of its folder comes first.
#[tokio::test]
async fn html_export_shows_the_instructions_that_the_chat_uses() {
    let export_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut preset = shale_core::builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.system_prompt = "Edited later".into();
    store.upsert_preset(&preset).unwrap();
    let mut folder = shale_core::Folder::new("Client X", 0);
    folder.instructions = Some("Folder rules".into());
    store.create_folder(&folder).unwrap();

    let mut with_prompt = shale_core::Conversation::new("Own prompt");
    with_prompt.preset_id = Some(preset.id);
    with_prompt.model_params = Some(ModelParams {
        system_prompt: Some("Prompt of the chat".into()),
        ..ModelParams::default()
    });
    let mut without_prompt = shale_core::Conversation::new("Empty prompt");
    without_prompt.preset_id = Some(preset.id);
    without_prompt.model_params = Some(ModelParams::default());
    let mut in_folder = shale_core::Conversation::new("Folder chat");
    in_folder.join_folder(Some(&folder));
    // Nobody accepted what came with this file.
    let mut imported = in_folder.clone();
    imported.id = shale_core::ConversationId::new();
    imported.folder_context.as_mut().unwrap().imported = true;

    let cases = [
        (&with_prompt, Some("Prompt of the chat")),
        (&without_prompt, None),
        (&in_folder, Some("Folder rules")),
        (&imported, None),
    ];
    for (conversation, _) in &cases {
        store.create_conversation(conversation).unwrap();
    }
    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        cfg,
    );
    wait_bootstrap(&mut rx).await;

    for (conversation, expected) in cases {
        for system_prompt in [true, false] {
            handle
                .send(AppCommand::ExportConversation {
                    conversation_id: conversation.id,
                    format: ExportFormat::Html(HtmlExportOptions {
                        system_prompt,
                        ..HtmlExportOptions::default()
                    }),
                    destination_path: String::new(),
                })
                .unwrap();
            let report = recv_report(&mut rx).await;
            let html = std::fs::read_to_string(report.saved_path.unwrap()).unwrap();
            let title = &conversation.title;
            assert!(!html.contains("Edited later"), "{title}");
            if let Some(text) = expected {
                assert_eq!(html.contains(text), system_prompt, "{title}");
            }
            let names_it = html
                .split("Not included")
                .nth(1)
                .is_some_and(|rest| rest.contains("system prompt"));
            assert_eq!(names_it, expected.is_some() && !system_prompt, "{title}");
            // The finished task leaves the registry just after its last event.
            tokio::time::sleep(Duration::from_millis(100)).await;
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
            blob_sha256: None,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_html_export_reports_aggregated_redactions_and_review_reminder() {
    let export_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());

    let c1 = shale_core::Conversation::new("Notes for alice@example.com");
    store.create_conversation(&c1).unwrap();
    store
        .insert_message(&shale_core::Message::user(
            c1.id,
            None,
            "Look in /Users/alice/work",
        ))
        .unwrap();

    let c2 = shale_core::Conversation::new("Summary for bob@example.com");
    store.create_conversation(&c2).unwrap();
    store
        .insert_message(&shale_core::Message::user(
            c2.id,
            None,
            "Connect postgres://app:hunter2@db.example.com/main and https://example.com/item?token=abc",
        ))
        .unwrap();

    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    // Redacted bulk HTML export aggregates counts across chats and reminds the user to review.
    handle
        .send(AppCommand::BulkExportConversations {
            conversation_ids: vec![c1.id, c2.id],
            format: ExportFormat::Html(HtmlExportOptions::default()),
        })
        .unwrap();
    let message = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            message,
        } if title == "Bulk export complete" => Some(message),
        _ => None,
    })
    .await;
    assert!(message.contains("Exported 2 chats"), "{message}");
    assert!(
        message.contains(
            "Redaction replaced: 1 key or token, 1 folder path, 2 mail addresses, 1 web address detail."
        ),
        "{message}"
    );
    assert!(
        message.contains("Read the files before you share them."),
        "{message}"
    );

    let batch_dirs: Vec<_> = std::fs::read_dir(export_dir.path())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(batch_dirs.len(), 1);
    let html_files: Vec<_> = std::fs::read_dir(batch_dirs[0].path())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(html_files.len(), 2);
    for entry in html_files {
        let html = std::fs::read_to_string(entry.path()).unwrap();
        assert!(!html.contains("alice@example.com"));
        assert!(!html.contains("bob@example.com"));
        assert!(!html.contains("hunter2"));
    }

    // Unredacted bulk HTML export omits the redaction summary and review reminder.
    handle
        .send(AppCommand::BulkExportConversations {
            conversation_ids: vec![c1.id, c2.id],
            format: ExportFormat::Html(HtmlExportOptions {
                redact: false,
                ..HtmlExportOptions::default()
            }),
        })
        .unwrap();
    let unredacted_message = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            message,
        } if title == "Bulk export complete" => Some(message),
        _ => None,
    })
    .await;
    assert!(
        !unredacted_message.contains("Redaction replaced:"),
        "{unredacted_message}"
    );
    assert!(
        !unredacted_message.contains("before you share"),
        "{unredacted_message}"
    );

    // Partial failure with one exported chat still reports that chat's redactions and reminder.
    handle
        .send(AppCommand::BulkExportConversations {
            conversation_ids: vec![c1.id, ConversationId::new()],
            format: ExportFormat::Html(HtmlExportOptions::default()),
        })
        .unwrap();
    let partial_message = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } if title == "Bulk export finished with errors" => Some(message),
        _ => None,
    })
    .await;
    assert!(
        partial_message.contains("Exported 1 chat"),
        "{partial_message}"
    );
    assert!(partial_message.contains("failed 1"), "{partial_message}");
    assert!(
        partial_message.contains("Redaction replaced: 1 folder path, 1 mail address."),
        "{partial_message}"
    );
    assert!(
        partial_message.contains("Read the file before you share it."),
        "{partial_message}"
    );
    assert!(
        partial_message.contains("First error:"),
        "{partial_message}"
    );

    // All-failed export writes no files, so it omits the redaction summary.
    handle
        .send(AppCommand::BulkExportConversations {
            conversation_ids: vec![ConversationId::new()],
            format: ExportFormat::Html(HtmlExportOptions::default()),
        })
        .unwrap();
    let all_failed_message = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } if title == "Bulk export finished with errors" => Some(message),
        _ => None,
    })
    .await;
    assert!(
        all_failed_message.contains("Exported 0 chats"),
        "{all_failed_message}"
    );
    assert!(
        !all_failed_message.contains("Redaction replaced:"),
        "{all_failed_message}"
    );

    handle.shutdown_and_wait().await;
}
