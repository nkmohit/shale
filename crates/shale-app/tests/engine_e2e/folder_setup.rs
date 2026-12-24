//! Issue #593: chats in a folder are sent the folder's instructions and default preset.

use std::sync::Mutex;

use serde_json::Value;
use shale_core::{ConversationId, FolderId, MessageId, PresetId, builtin_presets};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::helpers::*;
use super::*;

/// Answers every chat request with a short reply and keeps the request bodies.
async fn spawn_recording_server() -> (String, Arc<Mutex<Vec<Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&bytes);
                    if let Some((_, body)) = text.split_once("\r\n\r\n")
                        && let Ok(json) = serde_json::from_str::<Value>(body)
                    {
                        break json;
                    }
                };
                recorded.lock().unwrap().push(body);
                let sse = concat!(
                    "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"content\":\"Understood.\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (base_url, requests)
}

struct Fixture {
    engine: shale_app::EngineHandle,
    events: mpsc::UnboundedReceiver<CoreEvent>,
    store: Arc<Store>,
    requests: Arc<Mutex<Vec<Value>>>,
    preset_id: PresetId,
    preset_prompt: String,
}

impl Fixture {
    async fn new() -> Self {
        let (base_url, requests) = spawn_recording_server().await;
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
        let (engine, mut events) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets,
            test_engine_config(),
        );
        wait_bootstrap(&mut events).await;
        configure_openai_compat_provider(
            &engine,
            &mut events,
            base_url,
            ProviderKind::OpenAiCompatible,
        )
        .await;
        let preset = builtin_presets().remove(1);
        store.upsert_preset(&preset).unwrap();
        Self {
            engine,
            events,
            store,
            requests,
            preset_id: preset.id,
            preset_prompt: preset.system_prompt,
        }
    }

    async fn folder(
        &mut self,
        name: &str,
        text: Option<&str>,
        preset: Option<PresetId>,
    ) -> FolderId {
        let folder = shale_core::Folder::new(name, 0);
        self.store.create_folder(&folder).unwrap();
        self.save_folder(folder.id, text, preset).await;
        folder.id
    }

    async fn save_folder(
        &mut self,
        folder_id: FolderId,
        text: Option<&str>,
        preset: Option<PresetId>,
    ) {
        self.engine
            .send(AppCommand::SaveFolderSetup {
                folder_id,
                instructions: text.map(str::to_owned),
                default_preset_id: preset,
            })
            .unwrap();
        let text = text.map(str::to_owned);
        self.wait(move |ev| match ev {
            CoreEvent::ConversationsLoaded { folders, .. } => folders
                .iter()
                .any(|f| f.id == folder_id && f.instructions == text)
                .then_some(()),
            _ => None,
        })
        .await;
    }

    async fn wait<T>(&mut self, pred: impl FnMut(CoreEvent) -> Option<T>) -> T {
        recv_until(&mut self.events, Duration::from_secs(10), pred).await
    }

    async fn new_chat(&mut self, folder_id: Option<FolderId>) -> ConversationId {
        self.engine
            .send(AppCommand::CreateConversation {
                title: Some("Folder chat".into()),
                folder_id,
                preset_id: None,
            })
            .unwrap();
        self.wait(|ev| match ev {
            CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
            _ => None,
        })
        .await
    }

    fn send(&self, conversation_id: ConversationId, content: &str) {
        self.engine
            .send(AppCommand::SendMessage {
                conversation_id,
                parent_id: None,
                content: content.into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "mock-model".into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .unwrap();
    }

    async fn finished(&mut self) -> MessageId {
        self.wait(|ev| match ev {
            CoreEvent::StreamFinished { message_id, .. } => Some(message_id),
            _ => None,
        })
        .await
    }

    /// System prompt of the newest request that ends with the user message `content`.
    fn system_prompt_sent_with(&self, content: &str) -> Option<String> {
        let requests = self.requests.lock().unwrap();
        let messages = requests
            .iter()
            .rev()
            .filter_map(|request| request["messages"].as_array())
            .find(|messages| messages.last().is_some_and(|m| m["content"] == content))
            .unwrap_or_else(|| panic!("no request for {content:?}: {requests:?}"));
        messages
            .iter()
            .find(|message| message["role"] == "system")
            .and_then(|message| Some(message["content"].as_str()?.to_owned()))
    }

    async fn ask(&mut self, conversation_id: ConversationId, content: &str) -> Option<String> {
        self.send(conversation_id, content);
        self.finished().await;
        self.system_prompt_sent_with(content)
    }

    async fn move_chat(&mut self, conversation_id: ConversationId, folder_id: Option<FolderId>) {
        self.engine
            .send(AppCommand::MoveConversationToFolder {
                conversation_id,
                folder_id,
            })
            .unwrap();
    }

    async fn move_notice(&mut self) -> String {
        self.wait(|ev| match ev {
            CoreEvent::Notification { title, message, .. }
                if title == "Chat Instructions Changed" =>
            {
                Some(message)
            }
            _ => None,
        })
        .await
    }
}

#[tokio::test]
async fn folder_chat_keeps_its_instructions_through_every_kind_of_turn() {
    let mut fx = Fixture::new().await;
    let (preset_id, prompt) = (fx.preset_id, fx.preset_prompt.clone());
    let folder = fx
        .folder("Client X", Some("Folder rules."), Some(preset_id))
        .await;
    let expected = Some(format!("Folder rules.\n\n{prompt}"));

    let unfiled = fx.new_chat(None).await;
    assert_eq!(fx.ask(unfiled, "outside").await, None);

    let chat = fx.new_chat(Some(folder)).await;
    let header = fx.store.get_conversation(chat).unwrap();
    assert_eq!(header.preset_id, Some(preset_id));
    assert_eq!(fx.ask(chat, "first").await, expected);

    // Neither an edit nor the deletion of the folder changes what the chat is told.
    fx.save_folder(folder, Some("New rules."), None).await;
    assert_eq!(fx.ask(chat, "after edit").await, expected);
    fx.engine
        .send(AppCommand::DeleteFolder { folder_id: folder })
        .unwrap();
    fx.wait(|ev| match ev {
        CoreEvent::ConversationsLoaded { folders, .. } => folders.is_empty().then_some(()),
        _ => None,
    })
    .await;
    assert_eq!(fx.store.get_conversation(chat).unwrap().folder_id, None);
    assert_eq!(fx.ask(chat, "after delete").await, expected);

    // Regenerate and edit.
    let leaf = fx.store.get_conversation(chat).unwrap().active_leaf;
    fx.requests.lock().unwrap().clear();
    fx.engine
        .send(AppCommand::Regenerate {
            conversation_id: chat,
            assistant_message_id: leaf.unwrap(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    let reply = fx.finished().await;
    assert_eq!(fx.system_prompt_sent_with("after delete"), expected);
    let question = fx.store.get_message(reply).unwrap().parent_id.unwrap();
    fx.engine
        .send(AppCommand::EditAndBranch {
            conversation_id: chat,
            target_message_id: question,
            new_content: "edited".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    let reply = fx.finished().await;
    assert_eq!(fx.system_prompt_sent_with("edited"), expected);

    // A fork takes the instructions along.
    fx.engine
        .send(AppCommand::ForkConversation {
            conversation_id: chat,
            pivot_message_id: reply,
            new_title: Some("Fork".into()),
        })
        .unwrap();
    let fork = fx
        .wait(|ev| match ev {
            CoreEvent::ConversationLoaded { tree } => {
                (tree.conversation().title == "Fork").then_some(tree.conversation().id)
            }
            _ => None,
        })
        .await;
    assert_eq!(fx.ask(fork, "in the fork").await, expected);

    // The summary request does not contain them, and the compacted branch still uses them.
    fx.requests.lock().unwrap().clear();
    fx.engine
        .send(AppCommand::CompactBranch {
            conversation_id: chat,
            pivot_message_id: None,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    fx.wait(|ev| matches!(ev, CoreEvent::BranchCompacted { .. }).then_some(()))
        .await;
    let summary_request = format!("{:?}", fx.requests.lock().unwrap());
    assert!(!summary_request.contains("Folder rules."));
    let compacted = fx.ask(chat, "after compaction").await.unwrap();
    assert!(
        compacted.starts_with(&expected.unwrap()),
        "sent: {compacted}"
    );
    fx.engine.shutdown();
}

#[tokio::test]
async fn moving_a_chat_changes_only_later_replies_and_says_so() {
    let mut fx = Fixture::new().await;
    let preset_id = fx.preset_id;
    let first = fx.folder("First", Some("First rules."), None).await;
    let second = fx.folder("Second", None, Some(preset_id)).await;
    let plain = fx.folder("Plain", None, None).await;

    let chat = fx.new_chat(Some(first)).await;
    // The move arrives while the reply is being written.
    fx.send(chat, "running");
    fx.move_chat(chat, Some(second)).await;
    let notice = fx.move_notice().await;
    assert!(notice.contains("preset of folder \"Second\""), "{notice}");
    recv_until(&mut fx.events, Duration::from_secs(10), |ev| {
        matches!(ev, CoreEvent::StreamFinished { .. }).then_some(())
    })
    .await;
    assert_eq!(
        fx.system_prompt_sent_with("running").as_deref(),
        Some("First rules.")
    );
    let prompt = fx.preset_prompt.clone();
    assert_eq!(fx.ask(chat, "moved").await, Some(prompt));

    fx.move_chat(chat, Some(plain)).await;
    let notice = fx.move_notice().await;
    assert!(notice.contains("no longer uses"), "{notice}");
    // Leaving the folder can send the history to another provider, so the notice names it.
    let workspace = shale_core::AppPreferences::default();
    let model = format!(
        "the model of your other chats, {} ({})",
        workspace.active_model_id,
        workspace.active_provider.display_name()
    );
    assert!(notice.contains(&model), "{notice}");
    assert_eq!(fx.ask(chat, "plain").await, None);
    assert_eq!(fx.store.get_conversation(chat).unwrap().preset_id, None);
    fx.engine.shutdown();
}
