use super::*;

#[tokio::test]
async fn multi_instance_provider_routing_presets_and_delete() {
    let (url_a, cap_a, task_a) = spawn_capturing_openai_mock("alpha-1", "reply-from-alpha").await;
    let (url_b, cap_b, task_b) = spawn_capturing_openai_mock("beta-2", "reply-from-beta").await;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    // 1. Install two built-in OpenAI-compatible presets (Groq & DeepSeek) and verify both coexist.
    handle
        .send(AppCommand::InstallProviderPreset {
            preset_id: "groq".into(),
        })
        .unwrap();
    let groq_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|p| p.keychain_account == "provider:groq")
            .map(|p| p.id),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::InstallProviderPreset {
            preset_id: "deepseek".into(),
        })
        .unwrap();
    let deepseek_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => {
            let has_groq = providers.iter().any(|p| p.id == groq_id);
            let ds = providers
                .iter()
                .find(|p| p.keychain_account == "provider:deepseek")
                .map(|p| p.id);
            if has_groq { ds } else { None }
        }
        _ => None,
    })
    .await;
    assert_ne!(groq_id, deepseek_id);

    // 2. Save two custom OpenAiCompatible providers pointing at distinct loopback servers.
    let id_a = ProviderId::new();
    let id_b = ProviderId::new();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: id_a,
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Custom Alpha".into(),
                base_url: url_a.clone(),
                enabled: true,
                keychain_account: "provider:custom-alpha".into(),
            },
        })
        .unwrap();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: id_b,
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Custom Beta".into(),
                base_url: url_b.clone(),
                enabled: true,
                keychain_account: "provider:custom-beta".into(),
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == id_a) && providers.iter().any(|p| p.id == id_b) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // 3. Store distinct API keys by provider_id (empty account resolves from ProviderConfig).
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(id_a),
            provider: ProviderKind::OpenAiCompatible,
            account: String::new(),
            api_key: SecretKey::new("sk-alpha-secret-111"),
        })
        .unwrap();
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(id_b),
            provider: ProviderKind::OpenAiCompatible,
            account: String::new(),
            api_key: SecretKey::new("sk-beta-secret-222"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_provider_ids,
            ..
        } if configured_provider_ids.contains(&id_a) && configured_provider_ids.contains(&id_b) => {
            Some(())
        }
        _ => None,
    })
    .await;

    // 4. RefreshModels by provider_id hits the respective server and tags ModelsUpdated with provider_id.
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(id_a),
            provider: ProviderKind::OpenAiCompatible,
        })
        .unwrap();
    let models_a = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id,
            models,
            ..
        } if provider_id == Some(id_a) => Some(models),
        _ => None,
    })
    .await;
    assert!(models_a.iter().any(|m| m.id == "alpha-1"));

    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(id_b),
            provider: ProviderKind::OpenAiCompatible,
        })
        .unwrap();
    let models_b = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id,
            models,
            ..
        } if provider_id == Some(id_b) => Some(models),
        _ => None,
    })
    .await;
    assert!(models_b.iter().any(|m| m.id == "beta-2"));

    // 5. Send messages routed explicitly to id_a and id_b and verify separate endpoints + Bearer keys.
    let conv_a = ConversationId::new();
    let conv_b = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_a,
            parent_id: None,
            content: "Hello Alpha".into(),
            attachments: vec![],
            provider_id: Some(id_a),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "alpha-1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let mut text_a = String::new();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_a => {
            text_a.push_str(&text_delta);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_a => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected error on A: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(text_a, "reply-from-alpha");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_b,
            parent_id: None,
            content: "Hello Beta".into(),
            attachments: vec![],
            provider_id: Some(id_b),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "beta-2".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let mut text_b = String::new();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_b => {
            text_b.push_str(&text_delta);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_b => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected error on B: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(text_b, "reply-from-beta");

    assert!(
        cap_a
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.auth_header.as_deref() == Some("Bearer sk-alpha-secret-111"))
    );
    assert!(
        cap_b
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.auth_header.as_deref() == Some("Bearer sk-beta-secret-222"))
    );

    // 6. DeleteProviderConfig removes id_a without touching id_b.
    handle
        .send(AppCommand::DeleteProviderConfig { provider_id: id_a })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if !providers.iter().any(|p| p.id == id_a)
                && providers.iter().any(|p| p.id == id_b) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle.shutdown();
    task_a.abort();
    task_b.abort();
}

/// Retrieved passages change with every question, so an Anthropic request must not pay
/// for caching anything that follows them.
#[tokio::test]
async fn retrieved_passages_stay_outside_the_anthropic_prompt_cache() {
    let kb_dir = tempdir().unwrap();
    std::fs::write(
        kb_dir.path().join("notes.md"),
        "The ZirconiumWarpEngine processes 42-byte ring frames.\n",
    )
    .unwrap();

    // Only the captured request matters, not how the client reads this mock's reply.
    let (mock_url, captured, mock_task) = spawn_capturing_openai_mock("unused", "unused").await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = mock_url.clone();
    cfg.enabled = true;
    let account = cfg.keychain_account.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    // Provider and key saves run in separate lanes, so wait for each of them. The store
    // may keep an existing row's id for this kind, so take the id from the event.
    let provider_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|p| p.kind == ProviderKind::Anthropic && p.base_url == mock_url)
            .map(|p| p.id),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider_id),
            provider: ProviderKind::Anthropic,
            account,
            api_key: SecretKey::new("sk-ant-test"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::Anthropic) => Some(()),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: kb_dir.path().to_string_lossy().into_owned(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::KnowledgeFolderIndexed { .. }).then_some(())
    })
    .await;

    for use_knowledge in [true, false] {
        let conv_id = ConversationId::new();
        handle
            .send(AppCommand::SendMessage {
                conversation_id: conv_id,
                parent_id: None,
                content: "How large are ZirconiumWarpEngine ring frames?".into(),
                attachments: vec![],
                provider_id: Some(provider_id),
                provider: ProviderKind::Anthropic,
                model_id: "claude-opus-5-6".into(),
                params: ModelParams {
                    system_prompt: Some("You are concise.".into()),
                    ..ModelParams::default()
                },
                use_knowledge,
                preset_id: shale_core::ActivePreset::None,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamFinished {
                conversation_id, ..
            }
            | CoreEvent::StreamError {
                conversation_id, ..
            } if conversation_id == conv_id => Some(()),
            _ => None,
        })
        .await;
    }

    // Auto-title requests on the same mock carry no system prompt.
    let chats: Vec<serde_json::Value> = captured
        .lock()
        .unwrap()
        .iter()
        .filter_map(|r| serde_json::from_str::<serde_json::Value>(&r.body).ok())
        .filter(|body| body["system"].is_array())
        .collect();
    assert_eq!(chats.len(), 2, "both turns must reach the mock");

    let with_passages = &chats[0];
    assert_eq!(with_passages["system"][0]["text"], "You are concise.");
    assert!(with_passages["system"][0]["cache_control"].is_object());
    // Passages are outside text, so they go into the user's message and never into
    // the system prompt.
    assert_eq!(with_passages["system"].as_array().unwrap().len(), 1);
    let question = with_passages["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(question["role"], "user");
    let text = question["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("<untrusted_text source=\"knowledge\">"));
    assert!(text.contains("<retrieved_document"));
    assert!(text.ends_with("</untrusted_text>\n\nHow large are ZirconiumWarpEngine ring frames?"));
    assert!(
        !with_passages["messages"]
            .to_string()
            .contains("cache_control")
    );

    // Without passages the next turn repeats the whole prompt, so it is cached. Its
    // system block matches the one above and can be read from the cache.
    assert_eq!(chats[1]["system"].as_array().unwrap().len(), 1);
    assert_eq!(chats[1]["system"][0], with_passages["system"][0]);
    assert!(chats[1]["messages"].to_string().contains("cache_control"));

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn knowledge_citations_event_lists_only_passages_in_the_prompt() {
    // Six matching files of about 2,000 characters do not fit the 8,000-character context.
    let kb_dir = tempdir().unwrap();
    for file_ix in 1..=6 {
        let body = (0..40)
            .map(|line| format!("zirconium f{file_ix} l{line:02} {}", "x".repeat(33)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.chars().count() >= 2_000);
        std::fs::write(kb_dir.path().join(format!("part{file_ix}.md")), body).unwrap();
    }

    let (mock_url, captured, mock_task) =
        spawn_capturing_openai_mock("rag-model", "Answer [1].").await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let folder = store
        .add_knowledge_folder("Reactor Notes", kb_dir.path())
        .unwrap();
    store.index_knowledge_folder(&folder.id).unwrap();
    assert_eq!(
        store
            .query_knowledge(None, "zirconium", 6)
            .unwrap()
            .passages
            .len(),
        6
    );

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = mock_url;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: ConversationId::new(),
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
    let mut citations = Vec::new();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeCitationsLoaded { citations: got, .. } => {
            citations = got;
            None
        }
        CoreEvent::StreamFinished {
            status: MessageStatus::Complete,
            ..
        } => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    // The request body is JSON, so prompt newlines appear as a literal `\n`.
    let body = captured.lock().unwrap().last().unwrap().body.clone();
    let prompt_headers: Vec<&str> = body
        .split("\\n")
        .filter(|line| line.starts_with('[') && line.contains("] part"))
        .collect();
    let event_headers: Vec<String> = citations
        .iter()
        .map(|c| {
            format!(
                "[{}] {}:{}-{}",
                c.citation_index, c.relative_path, c.start_line, c.end_line
            )
        })
        .collect();
    assert!(!citations.is_empty() && citations.len() < 6);
    assert_eq!(prompt_headers, event_headers);
    assert!(citations.iter().all(|c| c.folder_name == "Reactor Notes"));

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn local_knowledge_rag_indexes_injects_cited_context_and_respects_toggles() {
    let kb_dir = tempdir().unwrap();
    std::fs::write(
        kb_dir.path().join("architecture.md"),
        "# Warp Engine\n\nThe ZirconiumWarpEngine processes 42-byte ring frames with zero heap allocation.\n",
    )
    .unwrap();
    std::fs::write(kb_dir.path().join("binary.txt"), b"bin\0ary").unwrap();

    let (mock_url, captured, mock_task) =
        spawn_capturing_openai_mock("rag-model", "Ring frames are 42 bytes [1].").await;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = mock_url;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    // 1. Add and index local knowledge folder.
    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: kb_dir.path().to_string_lossy().into_owned(),
        })
        .unwrap();
    let (folder_id, files_indexed, chunks_indexed) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::KnowledgeFolderIndexed {
                folder_id,
                files_indexed,
                chunks_indexed,
                ..
            } => Some((folder_id, files_indexed, chunks_indexed)),
            _ => None,
        })
        .await;
    assert_eq!(files_indexed, 1);
    assert!(chunks_indexed >= 1);

    let folders = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders }
            if folders
                .iter()
                .any(|f| f.id == folder_id && f.doc_count == 1) =>
        {
            Some(folders)
        }
        _ => None,
    })
    .await;
    assert_eq!(folders.len(), 1);
    let report = folders[0].index_report.as_ref().expect("index report");
    assert_eq!(report.failed_count, 1);
    assert_eq!(report.skipped_files[0].relative_path, "binary.txt");

    // 2. Send a RAG-enabled message and verify citations event + injected system context.
    let conv_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "How large are ZirconiumWarpEngine ring frames?".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "rag-model".into(),
            params: ModelParams {
                system_prompt: Some("You are concise.".into()),
                ..ModelParams::default()
            },
            use_knowledge: true,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let mut got_citations = Vec::new();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeCitationsLoaded {
            conversation_id,
            citations,
            ..
        } if conversation_id == conv_id => {
            got_citations = citations;
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    assert!(
        !got_citations.is_empty(),
        "expected KnowledgeCitationsLoaded with retrieved passages"
    );
    assert_eq!(got_citations[0].relative_path, "architecture.md");
    assert!(got_citations[0].excerpt.contains("42-byte ring frames"));

    let last_body = captured.lock().unwrap().last().unwrap().body.clone();
    assert!(
        last_body.contains("You are concise.")
            && last_body.contains("<retrieved_document")
            && last_body.contains("42-byte ring frames"),
        "expected framed retrieved_document citations in the request, got: {last_body}"
    );

    // The reply can quote the passages, so it says where they came from.
    let reply_origins = |id| {
        let tree = store.load_tree(id).unwrap();
        let reply = tree.current_active_path().last().copied().unwrap();
        assert_eq!(reply.role, shale_core::Role::Assistant);
        reply.outside_origins.clone()
    };
    assert_eq!(
        reply_origins(conv_id),
        Some(vec![shale_core::TextOrigin::Knowledge])
    );

    // 3. Toggle folder OFF -> next RAG query retrieves zero passages.
    handle
        .send(AppCommand::ToggleKnowledgeFolder {
            folder_id: folder_id.clone(),
            enabled: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders }
            if folders.iter().any(|f| f.id == folder_id && !f.enabled) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_off = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_off,
            parent_id: None,
            content: "How large are ZirconiumWarpEngine ring frames?".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "rag-model".into(),
            params: ModelParams::default(),
            use_knowledge: true,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let mut saw_citations_when_disabled = false;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeCitationsLoaded {
            conversation_id, ..
        } if conversation_id == conv_off => {
            saw_citations_when_disabled = true;
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_off => Some(()),
        _ => None,
    })
    .await;
    assert!(!saw_citations_when_disabled);
    let disabled_body = captured.lock().unwrap().last().unwrap().body.clone();
    assert!(!disabled_body.contains("<retrieved_document"));
    assert_eq!(reply_origins(conv_off), None);

    // 4. Reindex and remove folder.
    std::fs::write(
        kb_dir.path().join("notes.md"),
        "Second indexed knowledge file for reindex check.\n",
    )
    .unwrap();
    handle
        .send(AppCommand::ReindexKnowledgeFolder {
            folder_id: folder_id.clone(),
        })
        .unwrap();
    let new_files = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed {
            folder_id: fid,
            files_indexed,
            ..
        } if fid == folder_id => Some(files_indexed),
        _ => None,
    })
    .await;
    assert_eq!(new_files, 1);

    handle
        .send(AppCommand::RemoveKnowledgeFolder {
            folder_id: folder_id.clone(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders } if folders.is_empty() => Some(()),
        _ => None,
    })
    .await;

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn manual_update_checker_never_pings_on_startup_and_verifies_loopback_release() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let target = current_platform_target();
    let asset_name = format!("shale-v9.9.9-{target}.tar.gz");
    let expected_digest = sha256_hex(b"synthetic-release-archive");
    let release_endpoint = format!("http://{addr}/releases/latest");
    let asset_url = format!("http://{addr}/assets/{asset_name}");
    let sums_url = format!("http://{addr}/assets/SHA256SUMS.txt");
    let signature_url = format!("{sums_url}.minisig");
    let html_url = format!("http://{addr}/releases/tag/v9.9.9");

    let release_json = serde_json::json!({
        "tag_name": "v9.9.9",
        "html_url": html_url,
        "body": "Major update with faster rendering.",
        "draft": false,
        "prerelease": false,
        "assets": [
            { "name": asset_name, "browser_download_url": asset_url },
            { "name": "SHA256SUMS.txt", "browser_download_url": sums_url },
            { "name": "SHA256SUMS.txt.minisig", "browser_download_url": signature_url }
        ]
    })
    .to_string();
    let sums_body = format!("{expected_digest}  {asset_name}\n");
    let release_key =
        minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .expect("throwaway key pair");
    let signature_body = minisign::sign(
        Some(&release_key.pk),
        &release_key.sk,
        sums_body.as_bytes(),
        Some(&shale_providers::release_trusted_comment("v9.9.9")),
        None,
    )
    .expect("sign manifest")
    .into_string();

    let srv_task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits_c = Arc::clone(&hits_srv);
            let rel_json = release_json.clone();
            let sums = sums_body.clone();
            let signature = signature_body.clone();
            tokio::spawn(async move {
                let (req_line, _, _) = read_http_request(&mut socket).await;
                hits_c.fetch_add(1, Ordering::SeqCst);
                let (ctype, body) = if req_line.contains("SHA256SUMS.txt.minisig") {
                    ("text/plain", signature)
                } else if req_line.contains("SHA256SUMS.txt") {
                    ("text/plain", sums)
                } else {
                    ("application/json", rel_json)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config()
        .with_update_endpoint(release_endpoint.clone())
        .with_update_public_key(release_key.pk.to_base64());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    // Wait briefly after bootstrap to confirm zero automatic startup pings!
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "UpdateChecker must NEVER run automatically on startup"
    );

    // Explicitly request manual update check.
    handle.send(AppCommand::CheckForUpdates).unwrap();
    let status = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::UpdateCheckCompleted { status } => Some(status),
        _ => None,
    })
    .await;

    match status {
        UpdateCheckStatus::UpdateAvailable {
            latest_version,
            tag,
            expected_sha256,
            ..
        } => {
            assert_eq!(latest_version, "9.9.9");
            assert_eq!(tag, "v9.9.9");
            assert_eq!(expected_sha256.as_deref(), Some(expected_digest.as_str()));
        }
        other => panic!("expected UpdateAvailable, got {other:?}"),
    }
    assert!(hits.load(Ordering::SeqCst) >= 1);
    handle.shutdown();

    // A build that trusts another key must still name the newer version, but
    // must not report it as an available update.
    let other_key =
        minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .expect("throwaway key pair");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config()
        .with_update_endpoint(release_endpoint)
        .with_update_public_key(other_key.pk.to_base64());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;
    handle.send(AppCommand::CheckForUpdates).unwrap();
    let status = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::UpdateCheckCompleted { status } => Some(status),
        _ => None,
    })
    .await;
    match status {
        UpdateCheckStatus::Error { message } => assert!(
            message.contains("Shale v9.9.9") && message.contains("could not be verified"),
            "unverified update must be named, got `{message}`"
        ),
        other => panic!("expected Error, got {other:?}"),
    }

    handle.shutdown();
    srv_task.abort();
}

#[tokio::test]
async fn interrupted_first_index_continues_at_the_next_launch() {
    let kb_dir = tempfile::tempdir().unwrap();
    std::fs::write(kb_dir.path().join("a.md"), "resumed content\n").unwrap();
    let off_dir = tempfile::tempdir().unwrap();
    std::fs::write(off_dir.path().join("b.md"), "not wanted now\n").unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    // Registered, but the app was closed before the first index was complete.
    let folder = store.add_knowledge_folder("Notes", kb_dir.path()).unwrap();
    let off = store.add_knowledge_folder("Off", off_dir.path()).unwrap();
    store.toggle_knowledge_folder(&off.id, false).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    let mut states = Vec::new();
    let mut runs = Vec::new();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed {
            folder_id,
            doc_count,
            ..
        } => {
            runs.push((folder_id, doc_count));
            None
        }
        CoreEvent::KnowledgeFoldersUpdated { folders } => {
            let state_of = |id: &str| {
                let folder = folders.iter().find(|f| f.id == id).unwrap();
                folder.index_state.clone()
            };
            assert_eq!(state_of(&off.id), KnowledgeIndexState::Never);
            states.push(state_of(&folder.id));
            states.dedup();
            // Shown as waiting only if the run does not start at once.
            states.retain(|state| *state != KnowledgeIndexState::Queued);
            (states.last() == Some(&KnowledgeIndexState::Ready)).then_some(())
        }
        _ => None,
    })
    .await;
    assert_eq!(runs, [(folder.id.clone(), 1)]);
    assert_eq!(
        states,
        [
            KnowledgeIndexState::Never,
            KnowledgeIndexState::Indexing,
            KnowledgeIndexState::Ready
        ]
    );

    // A folder that disappeared keeps its index, and the list says why it is old.
    drop(kb_dir);
    handle
        .send(AppCommand::ReindexKnowledgeFolder {
            folder_id: folder.id.clone(),
        })
        .unwrap();
    let doc_count = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders } => folders
            .iter()
            .find(|f| f.index_state == KnowledgeIndexState::Unreachable)
            .map(|f| f.doc_count),
        _ => None,
    })
    .await;
    assert_eq!(doc_count, 1);
    handle.shutdown();
}

/// Embedding requests that never get an answer keep the first index busy.
#[tokio::test]
async fn remove_and_turn_off_stop_an_index_and_a_stopped_one_waits_for_the_user() {
    use shale_core::KnowledgeFolderSummary;

    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint_url = format!("http://{}/v1", server.local_addr().unwrap());
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let server_task = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((mut socket, _)) = server.accept().await {
            read_http_request(&mut socket).await;
            open.push(socket);
            let _ = request_tx.send(());
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let prefs = AppPreferences {
        knowledge_embeddings: shale_core::KnowledgeEmbeddingConfig {
            enabled: true,
            endpoint_url,
            model: "test-model".into(),
        },
        ..Default::default()
    };
    store.set_setting_json("ui.preferences.v1", &prefs).unwrap();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [first, second] = [("A", &dirs[0]), ("B", &dirs[1])].map(|(name, dir)| {
        std::fs::write(dir.path().join("a.md"), "some text\n").unwrap();
        store.add_knowledge_folder(name, dir.path()).unwrap().id
    });

    async fn wait_for_folders(
        rx: &mut shale_app::CoreEventReceiver,
        is_expected: impl Fn(&[KnowledgeFolderSummary]) -> bool,
    ) {
        recv_until(rx, Duration::from_secs(10), |ev| match ev {
            CoreEvent::KnowledgeFoldersUpdated { folders } => is_expected(&folders).then_some(()),
            CoreEvent::KnowledgeFolderIndexed { .. } => panic!("no run can complete"),
            _ => None,
        })
        .await;
    }
    let spawn_engine = || {
        ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets.clone(),
            base_test_config(),
        )
    };

    let (handle, mut rx) = spawn_engine();
    wait_for_folders(&mut rx, |folders| {
        folders[0].index_state == KnowledgeIndexState::Indexing
            && folders[1].index_state == KnowledgeIndexState::Queued
    })
    .await;
    request_rx.recv().await.unwrap();
    // If the run ended the app now, the first folder would not be tried a third time.
    let resume_tried = |id: &str| {
        let folder = store.get_knowledge_folder(id).unwrap();
        folder.index_report.is_some_and(|r| r.resume_tried)
    };
    assert!(resume_tried(&first) && !resume_tried(&second));

    // Neither command waits for the run of the first folder.
    let turn_off = AppCommand::ToggleKnowledgeFolder {
        folder_id: second.clone(),
        enabled: false,
    };
    handle.send(turn_off).unwrap();
    wait_for_folders(&mut rx, |folders| {
        folders[0].index_state == KnowledgeIndexState::Indexing
            && folders[1].index_state == KnowledgeIndexState::Stopped
            && !folders[1].enabled
    })
    .await;
    let remove = |folder_id: &String| AppCommand::RemoveKnowledgeFolder {
        folder_id: folder_id.clone(),
    };
    handle.send(remove(&first)).unwrap();
    wait_for_folders(&mut rx, |folders| {
        folders.len() == 1 && folders[0].id == second
    })
    .await;

    // The stopped run has made room for the next one, which is then cut off by quitting.
    let reindex = AppCommand::ReindexKnowledgeFolder {
        folder_id: second.clone(),
    };
    handle.send(reindex).unwrap();
    request_rx.recv().await.unwrap();
    store.toggle_knowledge_folder(&second, true).unwrap();
    handle.shutdown();

    // It does not start by itself again, and can be removed.
    let (handle, mut rx) = spawn_engine();
    let mut states = Vec::new();
    let mut removal_sent = false;
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders } => {
            let Some(folder) = folders.first() else {
                return Some(());
            };
            states.push(folder.index_state.clone());
            if !removal_sent {
                handle.send(remove(&second)).unwrap();
                removal_sent = true;
            }
            None
        }
        _ => None,
    })
    .await;
    assert!(
        states.iter().all(|s| *s == KnowledgeIndexState::Stopped),
        "{states:?}"
    );
    handle.shutdown();
    server_task.abort();
}

/// Issue #464: Quick Ask answers with the parameters the window shows, not with those of the
/// default preset for new chats.
#[tokio::test]
async fn quick_ask_uses_the_prompt_of_the_window() {
    let (mock_url, captured, mock_task) = spawn_capturing_openai_mock("m", "Answer").await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    let mut card = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    card.base_url = mock_url;
    let default_preset = &shale_core::builtin_presets()[0];
    handle
        .send(AppCommand::SaveProviderConfig { config: card })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::SelectPreset {
            preset_id: default_preset.id,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::PresetsUpdated {
            active_preset_id, ..
        } if active_preset_id == Some(default_preset.id) => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::RunQuickAsk {
            window_id: shale_core::WindowId::new(),
            request_id: 1,
            prompt: "Question".into(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "m".into(),
            params: ModelParams {
                system_prompt: Some("Prompt of the open chat".into()),
                ..ModelParams::default()
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskCompleted { .. } => Some(()),
        CoreEvent::QuickAskError { error, .. } => panic!("unexpected error: {error}"),
        _ => None,
    })
    .await;
    let body = captured.lock().unwrap().last().unwrap().body.clone();
    assert!(body.contains("Prompt of the open chat"), "{body}");
    assert!(!body.contains(&default_preset.system_prompt));
    handle.shutdown();
    mock_task.abort();
}
