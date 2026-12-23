use shale_core::{Attachment, ConversationId, CostSummary, Message, Role};

use super::helpers::*;
use super::*;

fn send(conversation_id: ConversationId, model_id: &str) -> AppCommand {
    AppCommand::SendMessage {
        conversation_id,
        parent_id: None,
        content: "a paper boat on a quiet lake at sunset".into(),
        attachments: Vec::new(),
        provider_id: None,
        provider: ProviderKind::OpenAiCompatible,
        model_id: model_id.into(),
        params: ModelParams::default(),
        use_knowledge: false,
    }
}

/// Waits for the turn to finish and returns the images announced on the way.
async fn finish_turn(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) -> Vec<Attachment> {
    let mut images = Vec::new();
    recv_until(rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::MessageAttachmentAdded { attachment, .. } => {
            images.push(*attachment);
            None
        }
        CoreEvent::StreamFinished { status, .. } => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("image turn failed: {error}"),
        _ => None,
    })
    .await;
    images
}

async fn next_cost_summary(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) -> CostSummary {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } => Some(summary),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn generated_images_are_stored_priced_shown_in_arena_and_saved() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(400.0, 5, 8))
        .await
        .expect("spawn mock server");
    let export_dir = tempfile::tempdir().expect("export dir");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        EngineConfig {
            export_dir_override: Some(export_dir.path().to_path_buf()),
            ..test_engine_config()
        },
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    // Inline base64 reply, billed by the reported tokens.
    let conversation_id = ConversationId::new();
    handle.send(send(conversation_id, "gpt-image-1")).unwrap();
    let images = finish_turn(&mut rx).await;
    assert_eq!(images.len(), 1);
    let summary = next_cost_summary(&mut rx).await;
    assert!((summary.total_cost_usd - 0.045).abs() < 1e-9, "{summary:?}");

    // URL reply without usage, billed per image.
    handle.send(send(conversation_id, "dall-e-3")).unwrap();
    assert_eq!(finish_turn(&mut rx).await.len(), 1);
    let summary = next_cost_summary(&mut rx).await;
    assert!((summary.total_cost_usd - 0.085).abs() < 1e-9, "{summary:?}");
    assert_eq!(summary.unpriced_requests, 0);

    // The images are on the stored assistant messages, and SQL agrees on the price.
    let tree = store.load_tree(conversation_id).unwrap();
    let replies: Vec<&Message> = tree
        .all_messages()
        .filter(|m| m.role == Role::Assistant)
        .collect();
    assert_eq!(replies.len(), 2);
    assert!(replies.iter().all(|m| m.generated_image_count() == 1));
    let stored = store.compute_cost_summary().unwrap();
    assert!((stored.total_cost_usd - 0.085).abs() < 1e-9, "{stored:?}");

    // Arena columns hold the image and its price.
    handle
        .send(AppCommand::RunArena {
            prompt: "a paper boat".into(),
            targets: vec![ArenaTarget::new(
                ProviderKind::OpenAiCompatible,
                "dall-e-3",
                ModelParams::default(),
            )],
        })
        .unwrap();
    let mut arena_images = 0;
    let session_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ArenaAttachmentAdded { .. } => {
            arena_images += 1;
            None
        }
        CoreEvent::ArenaColumnFinished {
            session_id,
            cost_usd,
            status,
            ..
        } => {
            assert_eq!(status, MessageStatus::Complete);
            assert_eq!(cost_usd, Some(0.04));
            Some(session_id)
        }
        _ => None,
    })
    .await;
    assert_eq!(arena_images, 1);
    let session = store.load_arena_session(session_id).unwrap();
    assert_eq!(session.columns[0].generated_image_count(), 1);

    // Saving writes the image bytes under a name whose extension matches its type, and a
    // second image with the same name does not replace the first.
    let first = images[0].clone();
    let first_bytes = shale_core::decode_base64(first.data_base64.as_deref().unwrap()).unwrap();
    let mut second = first.clone();
    second.id = shale_core::AttachmentId::new();
    second.data_base64 = Some("AAAA".into());
    for mut image in [first, second] {
        image.name = "../boat.command".into();
        handle
            .send(AppCommand::SaveImage {
                attachment: Box::new(image),
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title.starts_with("Image Save") => {
                assert_eq!(title, "Image Saved", "{message}");
                Some(())
            }
            _ => None,
        })
        .await;
    }
    let read = |name: &str| std::fs::read(export_dir.path().join(name)).expect(name);
    assert_eq!(read("boat.png"), first_bytes);
    assert_eq!(read("boat (2).png"), [0, 0, 0]);

    // Deleting the conversation takes its image cost out again.
    handle
        .send(AppCommand::DeleteConversation { conversation_id })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. }
            if (summary.total_cost_usd - 0.04).abs() < 1e-9 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // Titles and Quick Ask never send their prompts to an image model: the only
    // requests were the two chat turns and the Arena column.
    handle
        .send(AppCommand::RunQuickAsk {
            request_id: 7,
            prompt: "hello".into(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "dall-e-3".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskError { request_id: 7, .. } => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(mock.requests_served(), 3);

    handle.shutdown();
    mock.shutdown().await;
}
