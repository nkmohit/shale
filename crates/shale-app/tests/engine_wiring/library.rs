//! Export and import of the whole library through the engine (#565).

use std::path::PathBuf;

use shale_core::library::{LibraryImportChoices, LibraryTransferUpdate};
use shale_core::{Conversation, ConversationTree, Folder, Message};

use shale_app::EngineHandle;

use super::*;

struct App {
    handle: EngineHandle,
    events: CoreEventReceiver,
    store: Arc<Store>,
    window_id: WindowId,
    _dir: tempfile::TempDir,
}

impl App {
    async fn start() -> Self {
        let dir = tempdir().unwrap();
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open(dir.path().join("shale.db"), secrets.clone()).unwrap());
        let (handle, mut events) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets,
            base_test_config(),
        );
        wait_bootstrap(&mut events).await;
        Self {
            handle,
            events,
            store,
            window_id: WindowId::new(),
            _dir: dir,
        }
    }

    async fn answer(&mut self, command: AppCommand) -> LibraryTransferUpdate {
        self.handle.send(command).unwrap();
        let own_id = self.window_id;
        recv_until(
            &mut self.events,
            Duration::from_secs(20),
            |event| match event {
                CoreEvent::LibraryTransferUpdated { window_id, update } => {
                    assert_eq!(window_id, own_id);
                    Some(*update)
                }
                _ => None,
            },
        )
        .await
    }

    async fn export(
        &mut self,
        destination: PathBuf,
        permission: SavePermission,
    ) -> LibraryTransferUpdate {
        let window_id = self.window_id;
        self.answer(AppCommand::ExportLibrary {
            window_id,
            destination,
            permission,
        })
        .await
    }

    async fn import(
        &mut self,
        source: PathBuf,
        choices: LibraryImportChoices,
    ) -> LibraryTransferUpdate {
        let window_id = self.window_id;
        let preview = self
            .answer(AppCommand::PreviewLibraryImport { window_id, source })
            .await;
        let LibraryTransferUpdate::Previewed { source, file, .. } = preview else {
            panic!("a preview was expected: {preview:?}");
        };
        self.answer(AppCommand::ImportLibrary {
            window_id,
            source,
            file,
            choices,
        })
        .await
    }
}

#[tokio::test]
async fn library_moves_to_another_profile_and_every_view_is_updated_565() {
    let files = tempdir().unwrap();
    let path = files.path().join("mine.shalelibrary");

    let mut source = App::start().await;
    let folder = Folder::new("Work", 0);
    source.store.create_folder(&folder).unwrap();
    let mut conversation = Conversation::new("Plan");
    conversation.folder_id = Some(folder.id);
    let id = conversation.id;
    let message = Message::user(id, None, "question");
    let tree = ConversationTree::from_messages(conversation, vec![message]).unwrap();
    source.store.save_tree(&tree).unwrap();
    source
        .store
        .upsert_mcp_server(&McpServerConfig {
            id: "files".into(),
            name: "Files".into(),
            transport: McpTransport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "@scope/files".into()],
                env: BTreeMap::from([("API_TOKEN".into(), "SECRETENV".into())]),
            },
            enabled: false,
            tool_timeout_secs: None,
        })
        .unwrap();
    let preferences = AppPreferences {
        monthly_budget_usd: 70.0,
        ..AppPreferences::default()
    };
    source
        .store
        .set_setting_json("ui.preferences.v1", &preferences)
        .unwrap();

    // A file with that name is kept until the user agrees.
    std::fs::write(&path, "other").unwrap();
    let update = source
        .export(path.clone(), SavePermission::CreateOnly)
        .await;
    let LibraryTransferUpdate::NeedsReplaceConfirmation { existing, .. } = update else {
        panic!("a question was expected: {update:?}");
    };
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "other");
    let update = source
        .export(path.clone(), SavePermission::Replace(existing))
        .await;
    assert!(
        matches!(update, LibraryTransferUpdate::Exported(_)),
        "{update:?}"
    );
    assert!(!std::fs::read_to_string(&path).unwrap().contains("SECRET"));
    source.handle.shutdown();

    let mut target = App::start().await;
    let choices = LibraryImportChoices {
        apply_settings: true,
        ..Default::default()
    };
    target
        .handle
        .send(AppCommand::PreviewLibraryImport {
            window_id: target.window_id,
            source: path.clone(),
        })
        .unwrap();
    let (source_path, file) =
        recv_until(
            &mut target.events,
            Duration::from_secs(20),
            |event| match event {
                CoreEvent::LibraryTransferUpdated { update, .. } => match *update {
                    LibraryTransferUpdate::Previewed { source, file, .. } => Some((source, file)),
                    other => panic!("a preview was expected: {other:?}"),
                },
                _ => None,
            },
        )
        .await;
    assert!(target.store.list_conversations().unwrap().is_empty());
    target
        .handle
        .send(AppCommand::ImportLibrary {
            window_id: target.window_id,
            source: source_path,
            file,
            choices,
        })
        .unwrap();
    let (mut chats, mut servers, mut budget, mut done) = (None, None, None, false);
    recv_until(&mut target.events, Duration::from_secs(20), |event| {
        match event {
            CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            } => chats = Some((conversations[0].folder_id, folders[0].id)),
            CoreEvent::McpServersUpdated {
                servers: updated, ..
            } => servers = Some(updated),
            CoreEvent::PreferencesLoaded { preferences } => {
                budget = Some(preferences.monthly_budget_usd);
            }
            CoreEvent::LibraryTransferUpdated { update, .. } => {
                assert!(matches!(*update, LibraryTransferUpdate::Imported(_)));
                done = true;
            }
            _ => {}
        }
        (done && budget.is_some()).then_some(())
    })
    .await;
    assert_eq!(chats, Some((Some(folder.id), folder.id)));
    assert_eq!(budget, Some(70.0));
    let servers = servers.unwrap();
    let (files, _) = servers
        .iter()
        .find(|(server, _)| server.name == "Files")
        .unwrap();
    assert!(!files.enabled);

    // It has a variable without a value, so it cannot be turned on.
    target
        .handle
        .send(AppCommand::SetMcpServerEnabled {
            server_id: files.id.clone(),
            enabled: true,
        })
        .unwrap();
    let refusal = recv_until(
        &mut target.events,
        Duration::from_secs(20),
        |event| match event {
            CoreEvent::Notification { title, message, .. } if title.starts_with("MCP") => {
                Some((title, message))
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(refusal.0, "MCP Server Not Complete");
    assert!(refusal.1.contains("variable API_TOKEN"), "{}", refusal.1);
    assert!(!target.store.get_mcp_server(&files.id).unwrap().enabled);
    target.handle.shutdown();
}

#[tokio::test]
async fn library_import_answers_every_failure_565() {
    let files = tempdir().unwrap();
    let mut app = App::start().await;
    let window_id = app.window_id;
    let source = files.path().join("missing.shalelibrary");
    let update = app
        .answer(AppCommand::PreviewLibraryImport { window_id, source })
        .await;
    assert!(
        matches!(update, LibraryTransferUpdate::Failed { .. }),
        "{update:?}"
    );

    // Importing its own library finds everything here already.
    let path = files.path().join("own.shalelibrary");
    app.export(path.clone(), SavePermission::CreateOnly).await;
    let update = app.import(path, LibraryImportChoices::default()).await;
    let LibraryTransferUpdate::Imported(report) = update else {
        panic!("an import was expected: {update:?}");
    };
    assert_eq!(report.added, Default::default());
    app.handle.shutdown();
}

/// A chat that is local only through its parameters is refused by a hosted model after an
/// import, both for a message and for an Arena run, for which the engine reads the mark itself.
#[tokio::test]
async fn an_imported_local_chat_never_goes_to_a_hosted_default() {
    let files = tempdir().unwrap();
    let path = files.path().join("mine.shalelibrary");
    let mut source = App::start().await;
    let mut conversation = Conversation::new("Private");
    conversation.model_params = Some(ModelParams {
        local_only: true,
        ..ModelParams::default()
    });
    let message = Message::user(conversation.id, None, "secret");
    let (chat, leaf_id) = (conversation.id.to_foreign(), message.id.to_foreign());
    let tree = ConversationTree::from_messages(conversation, vec![message]).unwrap();
    source.store.save_tree(&tree).unwrap();
    let update = source
        .export(path.clone(), SavePermission::CreateOnly)
        .await;
    assert!(matches!(update, LibraryTransferUpdate::Exported(_)));
    source.handle.shutdown();

    let mut target = App::start().await;
    let mut card = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    card.display_name = "Hosted".into();
    card.base_url = "https://api.example.invalid/v1".into();
    target
        .handle
        .send(AppCommand::SaveProviderConfig {
            config: card.clone(),
        })
        .unwrap();
    recv_until(&mut target.events, Duration::from_secs(20), |event| {
        matches!(event, CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == card.id))
        .then_some(())
    })
    .await;
    let update = target.import(path, LibraryImportChoices::default()).await;
    assert!(matches!(update, LibraryTransferUpdate::Imported(_)));

    // The window sends the parameters of the chat, and its own where the chat has none.
    let stored = target.store.get_conversation(chat).unwrap().model_params;
    let send = AppCommand::SendMessage {
        preset_id: shale_core::ActivePreset::None,
        conversation_id: chat,
        parent_id: Some(leaf_id),
        content: "go on".into(),
        attachments: Vec::new(),
        provider_id: Some(card.id),
        provider: card.kind,
        model_id: "hosted-default".into(),
        params: stored.unwrap_or_default(),
        use_knowledge: false,
    };
    let arena = AppCommand::RunArenaFromConversation {
        window_id: target.window_id,
        conversation_id: chat,
        leaf_id,
        prompt: "go on".into(),
        targets: vec![shale_core::ArenaTarget {
            provider_id: Some(card.id),
            provider_kind: card.kind,
            model_id: "hosted-default".into(),
            params: ModelParams::default(),
        }],
        use_knowledge: false,
        may_leave_device: vec![0],
    };
    for command in [send, arena] {
        target.handle.send(command).unwrap();
        recv_until(
            &mut target.events,
            Duration::from_secs(20),
            |event| match event {
                CoreEvent::Notification { title, .. } if title == "Choose a Provider" => Some(()),
                CoreEvent::ArenaStarted { .. }
                | CoreEvent::StreamFinished { .. }
                | CoreEvent::StreamError { .. } => {
                    panic!("the private chat was sent")
                }
                _ => None,
            },
        )
        .await;
    }
    assert_eq!(target.store.load_tree(chat).unwrap().len(), 1);
    target.handle.shutdown();
}
