//! End-to-end engine tests for Issue #42:
//! - Off-thread `AttachFiles` (text, PNG image, binary rejection, folder consent)
//! - SSRF-hardened `FetchUrlContext`
//! - Live `SearchKnowledgePreview` & `ListIndexedFiles`
//! - `@folder` RAG grounding injecting `[1]` cited passages into outgoing `ChatRequest`

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, AttachmentKind, CoreEvent, MessageStatus, ModelParams, ProviderConfig,
    ProviderKind, SecretKey, WindowId,
};
use shale_store::{MemorySecretStore, Store};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

async fn recv_until<F, T>(rx: &mut CoreEventReceiver, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(timeout, async {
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

async fn wait_bootstrap(rx: &mut CoreEventReceiver) {
    let mut got_convs = false;
    let mut got_providers = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
}

fn base_test_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

#[tokio::test]
async fn attach_files_ingests_text_and_png_rejects_binary_and_asks_before_adding_a_folder() {
    let dir = tempdir().expect("tempdir");
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));
    let (engine, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let window_id = WindowId::new();

    // 1. Text file ingestion
    let rust_file = dir.path().join("sample.rs");
    std::fs::write(&rust_file, "pub fn answer() -> u32 { 42 }\n").expect("write rust file");

    engine
        .send(AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id,
                conversation_id: None,
            },
            paths: vec![rust_file.to_string_lossy().into_owned()],
        })
        .expect("send attach rust file");
    let text_att = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ContextAttachmentReady {
            window_id: target,
            attachment,
            ..
        } if target == window_id && attachment.name == "sample.rs" => Some(attachment),
        _ => None,
    })
    .await;
    assert_eq!(text_att.kind, AttachmentKind::File);
    assert_eq!(text_att.mime_type, "text/x-rust");
    assert!(text_att.data_base64.is_some());

    // 2. PNG image ingestion (a complete 1x1 PNG: damaged images are refused)
    let png_file = dir.path().join("shot.png");
    let mut png_bytes = Vec::new();
    image::GrayImage::new(1, 1)
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode png");
    std::fs::write(&png_file, &png_bytes).expect("write png");

    engine
        .send(AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id,
                conversation_id: None,
            },
            paths: vec![png_file.to_string_lossy().into_owned()],
        })
        .expect("send attach png");
    let img_att = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ContextAttachmentReady {
            window_id: target,
            attachment,
            ..
        } if target == window_id && attachment.name == "shot.png" => Some(attachment),
        _ => None,
    })
    .await;
    assert_eq!(img_att.kind, AttachmentKind::Image);
    assert_eq!(img_att.mime_type, "image/png");
    assert_eq!(img_att.size_bytes, png_bytes.len() as u64);

    // 3. Unsupported binary file rejected with a window-scoped ContextAttachmentFailed
    let bin_file = dir.path().join("blob.bin");
    std::fs::write(&bin_file, [0x00, 0xFF, 0xFE, 0x01, 0x00]).expect("write bin");

    engine
        .send(AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id,
                conversation_id: None,
            },
            paths: vec![bin_file.to_string_lossy().into_owned()],
        })
        .expect("send attach binary");
    let fail_err = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ContextAttachmentFailed {
            window_id: target,
            label,
            error,
            ..
        } if target == window_id && label == "blob.bin" => Some(error),
        _ => None,
    })
    .await;
    assert!(
        fail_err.contains("unsupported binary"),
        "unexpected error: {fail_err}"
    );

    // 4. A dropped directory is only proposed. It is registered and indexed after confirmation.
    let kb_dir = dir.path().join("docs");
    std::fs::create_dir_all(&kb_dir).expect("mkdir docs");
    std::fs::write(
        kb_dir.join("architecture.md"),
        "# SumTree Layout\nVirtual scrolling keeps frame time under 4ms for 10k rows.\n",
    )
    .expect("write doc");

    engine
        .send(AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id,
                conversation_id: None,
            },
            paths: vec![kb_dir.to_string_lossy().into_owned()],
        })
        .expect("send attach folder");
    // The window that attached the binary file in step 3 raises its own warning toast. A
    // `Notification` sent along with that failure would show it in every window, and would
    // arrive here, before the folder is proposed.
    let proposal = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderProposed { proposal, .. } => Some(proposal),
        CoreEvent::KnowledgeFolderIndexed { .. } => {
            panic!("a dropped folder must not be indexed before confirmation")
        }
        CoreEvent::Notification { title, .. } if title == "Attachment Skipped" => {
            panic!("a skipped file was announced in every window")
        }
        _ => None,
    })
    .await;
    assert_eq!(proposal.name, "docs");
    assert_eq!(proposal.file_count, 1);
    assert!(!proposal.file_limit_reached);
    assert!(
        store
            .list_knowledge_folders()
            .expect("list folders")
            .is_empty(),
        "a dropped folder must not be registered before confirmation"
    );
    assert!(
        store
            .list_indexed_files("", 10)
            .expect("list files")
            .is_empty()
    );

    // The UI sends this once the user confirms the proposal.
    engine
        .send(AppCommand::AddKnowledgeFolder {
            path: proposal.path,
        })
        .expect("send confirmed folder");
    let files = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::IndexedFilesLoaded { files } if !files.is_empty() => Some(files),
        _ => None,
    })
    .await;
    assert!(
        files
            .iter()
            .any(|f| f.relative_path.ends_with("architecture.md")),
        "expected architecture.md in indexed files, got {files:?}"
    );

    // 5. Live @knowledge preview search returns matching passage
    engine
        .send(AppCommand::SearchKnowledgePreview {
            query: "SumTree virtual scrolling".into(),
            folder_ids: Vec::new(),
            limit: 5,
        })
        .expect("send knowledge preview search");
    let hits = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgePreviewResults { hits, .. } if !hits.is_empty() => Some(hits),
        _ => None,
    })
    .await;
    assert!(
        hits.iter().any(|h| h.relative_path == "architecture.md"),
        "expected architecture.md hit, got {hits:?}"
    );
}

#[tokio::test]
async fn dropped_folders_that_cannot_be_added_explain_why_and_change_nothing() {
    let dir = tempdir().expect("tempdir");
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));
    let registered = dir.path().join("registered");
    std::fs::create_dir_all(&registered).expect("mkdir registered");
    std::fs::write(registered.join("notes.md"), "# Notes\n").expect("write notes");
    let folder = store
        .add_knowledge_folder("", &registered)
        .expect("register folder");
    // Otherwise the engine indexes the folder by itself when it starts.
    store
        .set_first_index_resume_tried(&folder.id, true)
        .expect("mark folder");
    let (engine, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let empty = dir.path().join("empty");
    std::fs::create_dir_all(&empty).expect("mkdir empty");
    let filesystem_root = dir.path().ancestors().last().expect("filesystem root");

    let mut cases = vec![
        (filesystem_root, "Folder Not Added", ""),
        (empty.as_path(), "Folder Not Added", "contains no files"),
        (
            registered.as_path(),
            "Already a Knowledge Source",
            "Use Reindex in Settings > Data",
        ),
    ];
    // `/dev` is a filesystem of its own on Linux and macOS, like a mounted drive.
    if cfg!(unix) {
        cases.push((
            std::path::Path::new("/dev"),
            "Folder Not Added",
            "separate drive, mount or subvolume. To index all of it, use Settings > Data > Add folder",
        ));
    }
    let window_id = WindowId::new();
    for (folder, expected_title, expected_message) in cases {
        engine
            .send(AppCommand::AttachFiles {
                target: shale_core::ComposerTarget {
                    window_id,
                    conversation_id: None,
                },
                paths: vec![folder.to_string_lossy().into_owned()],
            })
            .expect("send attach folder");
        let message = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::WindowNotification {
                window_id: target,
                title,
                message,
                ..
            } if target == window_id && title == expected_title => Some(message),
            CoreEvent::KnowledgeFolderProposed { proposal, .. } => {
                panic!("unexpected proposal for {}", proposal.path)
            }
            _ => None,
        })
        .await;
        assert!(message.contains(expected_message), "got {message:?}");
    }

    let folders = store.list_knowledge_folders().expect("list folders");
    assert_eq!(folders.len(), 1);

    // Folders are indexed one after another, so a run that a drop had queued would be
    // finished before the run of this folder.
    let added = dir.path().join("added");
    std::fs::create_dir_all(&added).expect("mkdir added");
    std::fs::write(added.join("more.md"), "# More\n").expect("write more");
    engine
        .send(AppCommand::AddKnowledgeFolder {
            path: added.to_string_lossy().into_owned(),
        })
        .expect("send add folder");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed { folder_id, .. } => {
            assert_ne!(folder_id, folder.id, "a drop must not reindex either");
            Some(())
        }
        _ => None,
    })
    .await;
    let registered = store.get_knowledge_folder(&folder.id).expect("folder");
    assert_eq!(registered.doc_count, 0, "a drop must not reindex either");
}

#[tokio::test]
async fn fetch_url_context_blocks_ssrf_targets_and_reports_to_requesting_window() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));
    let (engine, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let window_id = WindowId::new();
    for (blocked, expected_label) in [
        ("http://127.0.0.1/admin?sig=s3cr3t", "http://127.0.0.1"),
        (
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.169.254",
        ),
        ("file:///etc/passwd", "Web page"),
        ("https://user:pass@example.com/docs", "https://example.com"),
    ] {
        engine
            .send(AppCommand::FetchUrlContext {
                window_id,
                url: blocked.to_owned(),
            })
            .expect("send fetch url context");
        // The requesting window raises the warning toast from this event. A `Notification`
        // would be shown by every window, so the engine must not send one before it.
        let (target, label, err) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ContextAttachmentFailed {
                window_id,
                label,
                error,
                source_url: Some(u),
            } if u == blocked => Some((window_id, label, error)),
            CoreEvent::Notification { title, .. } if title == "URL Context Error" => {
                panic!("URL failure for {blocked} was broadcast to every window")
            }
            _ => None,
        })
        .await;
        assert_eq!(target, window_id);
        assert_eq!(label, expected_label);
        assert!(!err.is_empty(), "expected non-empty error for {blocked}");
    }
}

#[tokio::test]
async fn folder_rag_grounding_injects_cited_passages_into_chat_request() {
    let dir = tempdir().expect("tempdir");
    let kb_dir = dir.path().join("notes");
    std::fs::create_dir_all(&kb_dir).expect("mkdir");
    std::fs::write(
        kb_dir.join("consensus.md"),
        "# Raft Consensus\nLeader election uses randomized election timeouts between 150ms and 300ms.\n",
    )
    .expect("write consensus.md");

    // Ephemeral local OpenAI-compatible mock server that captures the request body
    let captured_body = Arc::new(Mutex::new(String::new()));
    let captured_clone = Arc::clone(&captured_body);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let server = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0u8; 64 * 1024];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            if let Ok(mut guard) = captured_clone.lock() {
                *guard = req;
            }
            let sse = concat!(
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"content\":\"Randomized timeouts [1].\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });

    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));
    let (engine, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Configure local OpenAI-compatible mock endpoint
    let cfg = ProviderConfig {
        id: shale_core::ProviderId::new(),
        kind: ProviderKind::OpenAi,
        display_name: "Mock OpenAI".into(),
        base_url: format!("http://{addr}/v1"),
        enabled: true,
        keychain_account: "provider:openai".into(),
    };
    engine
        .send(AppCommand::SaveProviderConfig {
            config: cfg.clone(),
        })
        .expect("send save provider config");
    engine
        .send(AppCommand::SaveApiKey {
            provider_id: Some(cfg.id),
            provider: ProviderKind::OpenAi,
            account: cfg.keychain_account.clone(),
            api_key: SecretKey::new("sk-test-local-mock"),
        })
        .expect("send save api key");

    // Index knowledge folder and ensure it is enabled (as @folder does)
    engine
        .send(AppCommand::AddKnowledgeFolder {
            path: kb_dir.to_string_lossy().into_owned(),
        })
        .expect("send add knowledge folder");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed { files_indexed, .. } if files_indexed >= 1 => Some(()),
        _ => None,
    })
    .await;

    // Create conversation and send a message with use_knowledge = true
    engine
        .send(AppCommand::CreateConversation {
            title: Some("RAG Test".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("send create conversation");
    let conv_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    engine
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "How does Raft leader election work?".into(),
            attachments: Vec::new(),
            provider_id: Some(cfg.id),
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: true,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send message");

    let citations = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeCitationsLoaded { citations, .. } => Some(citations),
        _ => None,
    })
    .await;
    assert!(!citations.is_empty(), "expected [1] citation loaded");
    assert_eq!(citations[0].citation_index, 1);

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            status: MessageStatus::Complete,
            ..
        } => Some(()),
        _ => None,
    })
    .await;

    let body = captured_body.lock().expect("lock").clone();
    assert!(
        body.contains("[1]") && body.contains("consensus.md"),
        "outgoing ChatRequest must include formatted [1] cited passage, got: {body}"
    );

    server.abort();
}
