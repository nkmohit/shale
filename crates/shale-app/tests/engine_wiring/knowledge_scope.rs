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

    fn set_folder(&self, conversation_id: ConversationId, folder_id: &str, enabled: bool) {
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
            CoreEvent::Notification { title, .. }
                if title == "Knowledge Excerpts Leave This Device" =>
            {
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
    ws.set_folder(first, &alpha, false);
    let (first_cited, first_notices) = ws.ask(first).await;
    let first_body = captured.lock().unwrap().last().unwrap().body.clone();
    ws.set_folder(second, &beta, false);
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
async fn remote_provider_disclosure_is_shown_once_and_only_when_excerpts_are_sent() {
    let dir = tempdir().unwrap();
    // `.invalid` never resolves (RFC 2606), so nothing leaves the test machine.
    let mut ws = workspace(dir.path(), "https://provider.invalid/v1".into()).await;
    let (alpha, beta) = (ws.alpha.clone(), ws.beta.clone());

    let no_folders = ws.new_conversation();
    ws.set_folder(no_folders, &alpha, false);
    ws.set_folder(no_folders, &beta, false);
    assert_eq!(ws.ask(no_folders).await, (files(&[]), 0));

    let first = ws.new_conversation();
    assert_eq!(ws.ask(first).await, (files(&["alpha.md", "beta.md"]), 1));
    let second = ws.new_conversation();
    assert_eq!(ws.ask(second).await, (files(&["alpha.md", "beta.md"]), 0));

    ws.handle.shutdown();
}
