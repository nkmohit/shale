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
        })
        .unwrap();
    let conversation_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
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
