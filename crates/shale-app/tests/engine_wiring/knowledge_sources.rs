use super::*;
use shale_core::{ConversationTree, KnowledgeCitation, KnowledgeFileStatus, MessageId};

/// Opens `conversation_id` and returns its tree and the citations reported for each reply
/// once `expected` replies have been reported.
async fn open_cited_conversation(
    handle: &shale_app::EngineHandle,
    rx: &mut shale_app::CoreEventReceiver,
    conversation_id: ConversationId,
    expected: usize,
) -> (ConversationTree, Vec<(MessageId, Vec<KnowledgeCitation>)>) {
    handle
        .send(AppCommand::SelectConversation { conversation_id })
        .unwrap();
    let mut tree = None;
    let mut reported = Vec::new();
    recv_until(rx, Duration::from_secs(5), |ev| {
        match ev {
            CoreEvent::ConversationLoaded { tree: loaded }
                if loaded.conversation().id == conversation_id =>
            {
                tree = Some(*loaded);
            }
            CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: id,
                message_id,
                citations,
            } if id == conversation_id && tree.is_some() => {
                reported.push((message_id, citations));
            }
            _ => {}
        }
        (reported.len() == expected).then_some(())
    })
    .await;
    (tree.unwrap(), reported)
}

#[tokio::test]
async fn sources_of_a_reply_survive_restart_regenerate_compaction_and_fork_633() {
    let dir = tempdir().unwrap();
    let kb = dir.path().join("reactor");
    std::fs::create_dir(&kb).unwrap();
    // Longer than a saved excerpt.
    let body = format!(
        "zirconium ring frames\n{}",
        "are 42 bytes each\n".repeat(50)
    );
    std::fs::write(kb.join("frames.md"), &body).unwrap();
    let db = dir.path().join("shale.db");

    let (mock_url, _captured, mock_task) =
        spawn_capturing_openai_mock("rag-model", "They are 42 bytes [1].").await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db, secrets.clone()).unwrap());
    let folder = store.add_knowledge_folder("", &kb).unwrap();
    store.index_knowledge_folder(&folder.id).unwrap();
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.base_url = mock_url;
    let conversation_id = ConversationId::new();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    handle
        .send(AppCommand::SaveProviderConfig { config: provider })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::ProvidersUpdated { .. }).then_some(())
    })
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "zirconium".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "rag-model".into(),
            params: ModelParams::default(),
            use_knowledge: true,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let finished = |ev: CoreEvent| match ev {
        CoreEvent::StreamFinished {
            message_id,
            status: MessageStatus::Complete,
            ..
        } => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    };
    let reply = recv_until(&mut rx, Duration::from_secs(5), finished).await;

    // A regenerated reply without Local Knowledge has no sources, and compaction starts a
    // new branch. Neither may touch the sources of the first reply.
    handle
        .send(AppCommand::Regenerate {
            conversation_id,
            assistant_message_id: reply,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "rag-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let regenerated = recv_until(&mut rx, Duration::from_secs(5), finished).await;
    assert_ne!(regenerated, reply);
    let mut pivot = reply;
    for i in 0..3 {
        handle
            .send(AppCommand::SendMessage {
                conversation_id,
                parent_id: Some(pivot),
                content: format!("follow-up {i}"),
                attachments: vec![],
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "rag-model".into(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            })
            .unwrap();
        pivot = recv_until(&mut rx, Duration::from_secs(5), finished).await;
    }
    handle
        .send(AppCommand::CompactBranch {
            conversation_id,
            pivot_message_id: Some(pivot),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "rag-model".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::BranchCompacted { .. }).then_some(())
    })
    .await;
    handle.shutdown();
    drop(rx);
    drop(store);

    // Restart.
    let store = Arc::new(Store::open(&db, secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            initial_conversation: shale_app::engine::InitialConversation::NewChat,
            ..base_test_config()
        },
    );
    wait_bootstrap(&mut rx).await;
    let (tree, reported) = open_cited_conversation(&handle, &mut rx, conversation_id, 1).await;
    let saved = &tree.get(reply).unwrap().citations;
    assert!(!saved.is_empty());
    assert_eq!(saved[0].folder_name, "reactor");
    assert_eq!(saved[0].relative_path, "frames.md");
    assert_eq!(saved[0].start_line, 1);
    assert_eq!(
        saved[0].excerpt.chars().count(),
        KnowledgeCitation::MAX_SAVED_EXCERPT_CHARS
    );
    assert!(tree.get(regenerated).unwrap().citations.is_empty());
    assert_eq!(reported[0].0, reply);
    assert_eq!(reported[0].1.len(), saved.len());
    assert_eq!(reported[0].1[0].file_status, KnowledgeFileStatus::Unchanged);

    std::fs::write(kb.join("frames.md"), "zirconium was removed\n").unwrap();
    let (_, reported) = open_cited_conversation(&handle, &mut rx, conversation_id, 1).await;
    assert_eq!(reported[0].1[0].file_status, KnowledgeFileStatus::Changed);

    // A fork has new message ids, so its sources are reported for those.
    std::fs::remove_file(kb.join("frames.md")).unwrap();
    handle
        .send(AppCommand::ForkConversation {
            conversation_id,
            pivot_message_id: reply,
            new_title: None,
        })
        .unwrap();
    let (forked_reply, citations) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: id,
            message_id,
            citations,
        } if id != conversation_id => Some((message_id, citations)),
        _ => None,
    })
    .await;
    assert_ne!(forked_reply, reply);
    assert_eq!(citations[0].file_status, KnowledgeFileStatus::Missing);

    handle.shutdown();
    mock_task.abort();
}
