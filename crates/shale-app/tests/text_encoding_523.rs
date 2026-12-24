//! Attaching text files that are not plain UTF-8 (issue #523).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{AppCommand, CoreEvent, NotificationLevel, WindowId, decode_base64_utf8};
use shale_store::{MemorySecretStore, Store};
use tempfile::tempdir;

const TEXT_LIMIT: usize = 512 * 1024;
const TRUNCATION_NOTE: &str = "\n\n[Truncated at 512 KiB limit]";

/// Spawns an engine, sends `command` and passes events to `on_event` until it
/// returns `false`.
async fn run_command(command: AppCommand, mut on_event: impl FnMut(CoreEvent) -> bool) {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));
    let (engine, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    engine.send(command).expect("send command");
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("timed out waiting for an engine event")
            .expect("engine event channel closed");
        if !on_event(event) {
            break;
        }
    }
}

/// Attaches each path in turn and returns the decoded text or the error.
async fn attach_all(paths: &[&Path]) -> Vec<Result<String, String>> {
    let command = AppCommand::AttachFiles {
        target: shale_core::ComposerTarget {
            window_id: WindowId::new(),
            conversation_id: None,
        },
        paths: paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
    };
    let mut results = Vec::new();
    run_command(command, |event| {
        match event {
            CoreEvent::ContextAttachmentReady { attachment, .. } => {
                let data = attachment.data_base64.expect("text attachment has data");
                let text = decode_base64_utf8(&data).expect("attachment is UTF-8");
                assert_eq!(attachment.size_bytes, text.len() as u64);
                results.push(Ok(text));
            }
            CoreEvent::ContextAttachmentFailed { error, .. } => results.push(Err(error)),
            _ => {}
        }
        results.len() < paths.len()
    })
    .await;
    results
}

/// Runs `command` until the first warning and returns its message.
async fn first_warning(command: AppCommand) -> String {
    let mut warning = String::new();
    run_command(command, |event| match event {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            message,
            ..
        }
        | CoreEvent::WindowNotification {
            level: NotificationLevel::Warning,
            message,
            ..
        } => {
            warning = message;
            false
        }
        _ => true,
    })
    .await;
    warning
}

fn utf16le_with_bom(text: &str) -> Vec<u8> {
    std::iter::once(0xFEFF)
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[tokio::test]
async fn non_utf8_text_attaches_and_binary_is_rejected() {
    let dir = tempdir().expect("tempdir");
    let text = "Name “quoted”\r\n";
    let utf16be: Vec<u8> = std::iter::once(0xFEFF)
        .chain(text.encode_utf16())
        .flat_map(u16::to_be_bytes)
        .collect();
    let text_fixtures = [
        ("utf16le.txt", utf16le_with_bom(text)),
        ("utf16be.reg", utf16be),
        ("utf8bom.md", format!("\u{FEFF}{text}").into_bytes()),
        ("windows1252.md", b"Name \x93quoted\x94\r\n".to_vec()),
    ];
    let binary_fixtures = [
        ("nul.bin", b"text\0\x01\x02\xFF".to_vec()),
        ("no_nul.bin", vec![0x89, 0x01, 0xC3, 0x28, 0x1F, 0x8B]),
        ("marked.bin", vec![0xFF, 0xFE, 0x01, 0x00, 0x00, 0x00]),
    ];

    let mut paths = Vec::new();
    for (name, bytes) in text_fixtures.iter().chain(&binary_fixtures) {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write fixture");
        paths.push(path);
    }
    let path_refs: Vec<&Path> = paths.iter().map(|p| p.as_path()).collect();
    let results = attach_all(&path_refs).await;

    let (text_results, binary_results) = results.split_at(text_fixtures.len());
    for ((name, _), result) in text_fixtures.iter().zip(text_results) {
        assert_eq!(result.as_deref(), Ok(text), "{name}");
    }
    for ((name, _), result) in binary_fixtures.iter().zip(binary_results) {
        assert!(
            matches!(result, Err(err) if err.contains("unsupported binary")),
            "{name}: {result:?}"
        );
    }
}

#[tokio::test]
async fn text_that_grows_when_decoded_stays_within_the_inline_limit() {
    let dir = tempdir().expect("tempdir");
    // Two bytes per character in UTF-16 become three in UTF-8, so this file is
    // under the limit on disk and over it once decoded.
    let path = dir.path().join("japanese.txt");
    std::fs::write(&path, utf16le_with_bom(&"語".repeat(200 * 1024))).expect("write fixture");

    let results = attach_all(&[&path]).await;
    let text = results[0].as_deref().expect("attached");
    let body = text.strip_suffix(TRUNCATION_NOTE).expect("truncation note");
    assert_eq!(body.chars().count(), TEXT_LIMIT / 3);
    assert!(body.chars().all(|c| c == '語'));
}

#[tokio::test]
async fn guessed_encoding_is_reported_to_the_user() {
    let dir = tempdir().expect("tempdir");
    let utf16 = dir.path().join("certain.txt");
    std::fs::write(&utf16, utf16le_with_bom("Name “quoted”\r\n")).expect("write fixture");
    let legacy = dir.path().join("legacy.md");
    std::fs::write(&legacy, b"Name \x93quoted\x94\r\n").expect("write fixture");
    let path_text = |path: &Path| path.to_string_lossy().into_owned();

    // The marked file comes first, so a warning about it would be seen first.
    let attached = first_warning(AppCommand::AttachFiles {
        target: shale_core::ComposerTarget {
            window_id: WindowId::new(),
            conversation_id: None,
        },
        paths: vec![path_text(&utf16), path_text(&legacy)],
    })
    .await;
    assert!(
        attached.starts_with("legacy.md: ") && attached.contains("guessed (windows-1252)"),
        "{attached}"
    );

    let indexed = first_warning(AppCommand::AddKnowledgeFolder {
        path: path_text(dir.path()),
    })
    .await;
    assert!(
        indexed.contains("legacy.md") && !indexed.contains("certain.txt"),
        "{indexed}"
    );
}

#[tokio::test]
async fn files_attached_together_share_one_warning() {
    let dir = tempdir().expect("tempdir");
    let folder = dir.path().join("folder");
    std::fs::create_dir(&folder).expect("create folder");
    std::fs::write(folder.join("notes.md"), "Notes\n").expect("write fixture");
    let mut paths = vec![folder.to_string_lossy().into_owned()];
    for index in 1..=5 {
        let path = dir.path().join(format!("legacy{index}.md"));
        std::fs::write(&path, b"Name \x93quoted\x94\r\n").expect("write fixture");
        paths.push(path.to_string_lossy().into_owned());
    }

    // The folder is proposed last, so its proposal shows that no more warnings
    // about the files can follow.
    let mut warnings = Vec::new();
    run_command(
        AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id: WindowId::new(),
                conversation_id: None,
            },
            paths,
        },
        |event| match event {
            CoreEvent::Notification {
                level: NotificationLevel::Warning,
                message,
                ..
            }
            | CoreEvent::WindowNotification {
                level: NotificationLevel::Warning,
                message,
                ..
            } => {
                warnings.push(message);
                true
            }
            CoreEvent::KnowledgeFolderProposed { .. } => false,
            _ => true,
        },
    )
    .await;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("in 5 files")
            && warnings[0].ends_with("legacy1.md, legacy2.md, legacy3.md and 2 more."),
        "{warnings:?}"
    );
}
