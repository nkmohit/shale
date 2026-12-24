//! Per-conversation knowledge folder selection and remote disclosure (#460).

use std::collections::BTreeSet;
use std::path::Path;

use shale_app::EngineHandle;
use shale_core::Conversation;

use super::*;

const QUESTION: &str = "What does SHARED_TOKEN mean?";

struct Workspace {
    store: Arc<Store>,
    alpha: String,
    beta: String,
    handle: EngineHandle,
    rx: mpsc::UnboundedReceiver<CoreEvent>,
}

/// Starts an engine over folders `alpha` and `beta`, both matching [`QUESTION`],
/// with one OpenAI-compatible provider at `base_url`.
async fn workspace(root: &Path, base_url: String) -> Workspace {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let ids: Vec<String> = ["alpha", "beta"]
        .iter()
        .map(|name| {
            let folder_dir = root.join(name);
            std::fs::create_dir_all(&folder_dir).unwrap();
            std::fs::write(
                folder_dir.join(format!("{name}.md")),
                format!("SHARED_TOKEN as described by {name}.\n"),
            )
            .unwrap();
            let folder = store.add_knowledge_folder(name, &folder_dir).unwrap();
            store.index_knowledge_folder(&folder.id).unwrap();
            folder.id
        })
        .collect();
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = base_url;
    store.upsert_provider_config(&cfg).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;
    Workspace {
        store,
        alpha: ids[0].clone(),
        beta: ids[1].clone(),
        handle,
        rx,
    }
}

impl Workspace {
    fn new_conversation(&self) -> ConversationId {
        let conversation = Conversation::new("Chat");
        self.store.create_conversation(&conversation).unwrap();
        conversation.id
    }

    fn set_folder(&self, conversation_id: ConversationId, folder_id: &str, enabled: Option<bool>) {
        self.handle
            .send(AppCommand::SetConversationKnowledgeFolder {
                conversation_id,
                folder_id: folder_id.to_owned(),
                enabled,
            })
            .unwrap();
    }

    /// Sends [`QUESTION`] and returns the cited files plus the number of remote
    /// disclosure notices seen before the turn ended, successfully or not.
    async fn ask(&mut self, conversation_id: ConversationId) -> (BTreeSet<String>, usize) {
        self.send_question(conversation_id);
        self.answer(conversation_id).await
    }

    fn send_question(&self, conversation_id: ConversationId) {
        self.handle
            .send(AppCommand::SendMessage {
                conversation_id,
                parent_id: None,
                content: QUESTION.into(),
                attachments: vec![],
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "scope-model".into(),
                params: ModelParams::default(),
                use_knowledge: true,
            })
            .unwrap();
    }

    /// Waits for the end of the turn that [`Workspace::send_question`] started.
    async fn answer(&mut self, conversation_id: ConversationId) -> (BTreeSet<String>, usize) {
        let mut cited = BTreeSet::new();
        let mut disclosures = 0;
        recv_until(&mut self.rx, Duration::from_secs(20), |ev| match ev {
            CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: id,
                citations,
                ..
            } if id == conversation_id => {
                cited.extend(citations.into_iter().map(|c| c.relative_path));
                None
            }
            CoreEvent::KnowledgeDisclosureRequired { .. } => {
                disclosures += 1;
                None
            }
            CoreEvent::StreamFinished {
                conversation_id: id,
                ..
            }
            | CoreEvent::StreamError {
                conversation_id: id,
                ..
            } if id == conversation_id => Some(()),
            _ => None,
        })
        .await;
        (cited, disclosures)
    }
}

/// An embedding server that answers with equal vectors, but only while it is not
/// held. A held request keeps a reindex or a chat turn waiting.
struct EmbeddingServer {
    held: tokio::sync::watch::Sender<bool>,
    requests: mpsc::UnboundedReceiver<()>,
    task: tokio::task::JoinHandle<()>,
}

impl EmbeddingServer {
    /// Starts the server and selects it in the saved preferences of `store`.
    async fn start(store: &Store, held: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let preferences = AppPreferences {
            knowledge_embeddings: shale_core::KnowledgeEmbeddingConfig {
                enabled: true,
                endpoint_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                model: "held-embed".into(),
            },
            ..AppPreferences::default()
        };
        store
            .set_setting_json("ui.preferences.v1", &preferences)
            .unwrap();
        let (request_tx, requests) = mpsc::unbounded_channel();
        let (held, held_rx) = tokio::sync::watch::channel(held);
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let request_tx = request_tx.clone();
                let mut held_rx = held_rx.clone();
                tokio::spawn(async move {
                    let (_, _, body) = read_http_request(&mut socket).await;
                    let _ = request_tx.send(());
                    if held_rx.wait_for(|held| !held).await.is_err() {
                        return;
                    }
                    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let inputs = body["input"].as_array().map_or(1, Vec::len);
                    let data: Vec<_> = (0..inputs)
                        .map(|index| serde_json::json!({ "index": index, "embedding": [1.0, 0.5] }))
                        .collect();
                    let payload = serde_json::json!({ "data": data }).to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len(),
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            held,
            requests,
            task,
        }
    }

    async fn next_request(&mut self) {
        tokio::time::timeout(Duration::from_secs(20), self.requests.recv())
            .await
            .expect("embeddings must be requested")
            .unwrap();
    }
}

async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

fn files(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[tokio::test]
async fn conversations_with_different_folders_retrieve_disjoint_citations() {
    let dir = tempdir().unwrap();
    let (url, captured, mock) = spawn_capturing_openai_mock("scope-model", "ok").await;
    let mut ws = workspace(dir.path(), url).await;
    let (alpha, beta) = (ws.alpha.clone(), ws.beta.clone());
    let first = ws.new_conversation();
    let second = ws.new_conversation();
    let untouched = ws.new_conversation();

    // Sent back to back with the question: the change must already apply to it.
    ws.set_folder(first, &alpha, Some(false));
    let (first_cited, first_notices) = ws.ask(first).await;
    let first_body = captured.lock().unwrap().last().unwrap().body.clone();
    ws.set_folder(second, &beta, Some(false));
    let (second_cited, _) = ws.ask(second).await;

    assert_eq!(first_cited, files(&["beta.md"]));
    assert_eq!(second_cited, files(&["alpha.md"]));
    assert!(first_body.contains("described by beta") && !first_body.contains("described by alpha"));
    assert_eq!(
        ws.ask(untouched).await.0,
        files(&["alpha.md", "beta.md"]),
        "a conversation without overrides must follow the folder defaults"
    );
    assert!(
        ws.store
            .list_knowledge_folders()
            .unwrap()
            .iter()
            .all(|f| f.enabled),
        "per-conversation changes must not touch the defaults"
    );
    assert_eq!(first_notices, 0, "loopback providers need no disclosure");

    // A fork keeps the folder selection of its source.
    let pivot_message_id = ws
        .store
        .get_conversation(first)
        .unwrap()
        .active_leaf
        .unwrap();
    ws.handle
        .send(AppCommand::ForkConversation {
            conversation_id: first,
            pivot_message_id,
            new_title: None,
        })
        .unwrap();
    let forked = recv_until(&mut ws.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
        _ => None,
    })
    .await;
    assert_ne!(forked, first);
    assert_eq!(ws.ask(forked).await.0, files(&["beta.md"]));

    ws.handle.shutdown();
    mock.abort();
}

#[tokio::test]
async fn remote_provider_disclosure_repeats_until_acknowledged_and_only_when_excerpts_are_sent() {
    let dir = tempdir().unwrap();
    // `.invalid` never resolves (RFC 2606), so nothing leaves the test machine.
    let mut ws = workspace(dir.path(), "https://provider.invalid/v1".into()).await;
    let (alpha, beta) = (ws.alpha.clone(), ws.beta.clone());

    let no_folders = ws.new_conversation();
    ws.set_folder(no_folders, &alpha, Some(false));
    ws.set_folder(no_folders, &beta, Some(false));
    assert_eq!(ws.ask(no_folders).await, (files(&[]), 0));

    let first = ws.new_conversation();
    assert_eq!(ws.ask(first).await, (files(&["alpha.md", "beta.md"]), 1));
    // Nobody has closed the notice yet, so it may not have been seen.
    let second = ws.new_conversation();
    assert_eq!(ws.ask(second).await, (files(&["alpha.md", "beta.md"]), 1));

    ws.handle
        .send(AppCommand::AcknowledgeKnowledgeDisclosure)
        .unwrap();
    let store = Arc::clone(&ws.store);
    wait_until("the closed notice is recorded", || {
        store
            .get_setting("knowledge.remote_disclosure_acknowledged.v1")
            .unwrap()
            .is_some()
    })
    .await;
    let third = ws.new_conversation();
    assert_eq!(ws.ask(third).await, (files(&["alpha.md", "beta.md"]), 0));

    ws.handle.shutdown();
}

/// A choice made while another folder is being indexed must be saved even when it
/// equals the stored default, because a default change made in Settings can still
/// be waiting for the index run to end.
#[tokio::test]
async fn folder_choices_made_while_indexing_hold_for_the_next_send_and_afterwards() {
    let dir = tempdir().unwrap();
    let (url, _captured, mock) = spawn_capturing_openai_mock("scope-model", "ok").await;
    let mut ws = workspace(dir.path(), url).await;
    let (alpha, beta) = (ws.alpha.clone(), ws.beta.clone());
    ws.store.toggle_knowledge_folder(&alpha, false).unwrap();
    let chat = ws.new_conversation();
    let follows_defaults = ws.new_conversation();

    // Keeps the reindex of `beta` running for as long as the test needs.
    let mut embeddings = EmbeddingServer::start(&ws.store, true).await;
    ws.handle
        .send(AppCommand::ReindexKnowledgeFolder {
            folder_id: beta.clone(),
        })
        .unwrap();
    embeddings.next_request().await;

    // Settings turns `alpha` on and `beta` off by default; this chat wants the opposite.
    for (folder_id, enabled) in [(&alpha, true), (&beta, false)] {
        ws.handle
            .send(AppCommand::ToggleKnowledgeFolder {
                folder_id: folder_id.clone(),
                enabled,
            })
            .unwrap();
    }
    ws.set_folder(chat, &alpha, Some(false));
    ws.set_folder(chat, &beta, Some(true));
    assert_eq!(
        ws.ask(chat).await.0,
        files(&["beta.md"]),
        "a message sent right after the choice must not use the folder turned off"
    );
    let saved = ws.store.list_conversation_knowledge_overrides().unwrap();
    assert_eq!(saved.len(), 2, "both choices must be saved: {saved:?}");

    embeddings.held.send_replace(false);
    let store = Arc::clone(&ws.store);
    wait_until("the new defaults are saved", || {
        store.get_knowledge_folder(&alpha).unwrap().enabled
            && !store.get_knowledge_folder(&beta).unwrap().enabled
    })
    .await;
    assert_eq!(ws.ask(chat).await.0, files(&["beta.md"]));
    assert_eq!(ws.ask(follows_defaults).await.0, files(&["alpha.md"]));

    ws.handle.shutdown();
    embeddings.task.abort();
    mock.abort();
}

/// Removing a folder waits for a running index, but the folder is gone from the
/// interface at once, so messages sent in the meantime must not search it.
#[tokio::test]
async fn folder_removed_while_another_is_indexed_is_not_searched_anymore() {
    let dir = tempdir().unwrap();
    let (url, captured, mock) = spawn_capturing_openai_mock("scope-model", "ok").await;
    let mut ws = workspace(dir.path(), url).await;
    let (alpha, beta) = (ws.alpha.clone(), ws.beta.clone());
    let chat = ws.new_conversation();
    let mut embeddings = EmbeddingServer::start(&ws.store, true).await;
    ws.handle
        .send(AppCommand::ReindexKnowledgeFolder { folder_id: beta })
        .unwrap();
    embeddings.next_request().await;

    ws.handle
        .send(AppCommand::RemoveKnowledgeFolder {
            folder_id: alpha.clone(),
        })
        .unwrap();
    assert_eq!(ws.ask(chat).await.0, files(&["beta.md"]));
    let body = captured.lock().unwrap().last().unwrap().body.clone();
    assert!(body.contains("described by beta") && !body.contains("described by alpha"));
    assert!(
        ws.store.get_knowledge_folder(&alpha).is_ok(),
        "the message must have been answered before the removal ran"
    );

    embeddings.held.send_replace(false);
    let store = Arc::clone(&ws.store);
    wait_until("the folder is removed", || {
        store.get_knowledge_folder(&alpha).is_err()
    })
    .await;
    assert_eq!(ws.ask(chat).await.0, files(&["beta.md"]));

    ws.handle.shutdown();
    embeddings.task.abort();
    mock.abort();
}

/// Embedding the query can take long, so a folder that is turned off or removed
/// in that time must stay out of the message that is waiting.
#[tokio::test]
async fn folder_turned_off_or_removed_during_query_embedding_is_not_sent() {
    let dir = tempdir().unwrap();
    let (url, captured, mock) = spawn_capturing_openai_mock("scope-model", "ok").await;
    let mut ws = workspace(dir.path(), url).await;
    let (alpha, beta) = (ws.alpha.clone(), ws.beta.clone());
    let chat = ws.new_conversation();
    let mut embeddings = EmbeddingServer::start(&ws.store, false).await;
    for folder_id in [&alpha, &beta] {
        ws.handle
            .send(AppCommand::ReindexKnowledgeFolder {
                folder_id: folder_id.clone(),
            })
            .unwrap();
        recv_until(&mut ws.rx, Duration::from_secs(20), |ev| {
            matches!(ev, CoreEvent::KnowledgeFolderIndexed { .. }).then_some(())
        })
        .await;
        embeddings.next_request().await;
    }

    embeddings.held.send_replace(true);
    ws.send_question(chat);
    embeddings.next_request().await;
    ws.set_folder(chat, &alpha, Some(false));
    let store = Arc::clone(&ws.store);
    wait_until("the choice is saved", || {
        !store
            .list_conversation_knowledge_overrides()
            .unwrap()
            .is_empty()
    })
    .await;
    embeddings.held.send_replace(false);
    assert_eq!(ws.answer(chat).await.0, files(&["beta.md"]));
    let body = captured.lock().unwrap().last().unwrap().body.clone();
    assert!(body.contains("described by beta") && !body.contains("described by alpha"));

    embeddings.held.send_replace(true);
    ws.send_question(chat);
    embeddings.next_request().await;
    ws.handle
        .send(AppCommand::RemoveKnowledgeFolder {
            folder_id: beta.clone(),
        })
        .unwrap();
    wait_until("the folder is removed", || {
        store.get_knowledge_folder(&beta).is_err()
    })
    .await;
    embeddings.held.send_replace(false);
    assert_eq!(ws.answer(chat).await.0, files(&[]));
    let body = captured.lock().unwrap().last().unwrap().body.clone();
    assert!(!body.contains("described by"));

    ws.handle.shutdown();
    embeddings.task.abort();
    mock.abort();
}
