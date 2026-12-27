//! Arena runs that continue a conversation (#544) and per-column Stop and Retry (#545).

use std::sync::Mutex;

use serde_json::{Value, json};
use shale_core::{
    ArenaSessionId, Conversation, ConversationTree, CostSummary, Message, MessageId, TokenUsage,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::helpers::*;
use super::*;

/// Model whose first request streams one token and then hangs until the client disconnects.
const STALLS_ONCE: &str = "stalls-once";
/// Model that streams one token and finishes once [`RecordingServer::release`] is notified.
const WAITS: &str = "waits-for-release";
/// Model whose first request is rejected.
const FAILS_ONCE: &str = "fails-once";

/// OpenAI-compatible server that records every request body.
struct RecordingServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    release: Arc<tokio::sync::Notify>,
}

impl RecordingServer {
    async fn spawn() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let release = Arc::new(tokio::sync::Notify::new());
        let released = Arc::clone(&release);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(answer(socket, Arc::clone(&recorded), Arc::clone(&released)));
            }
        });
        Self {
            base_url,
            requests,
            release,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

async fn answer(
    mut socket: tokio::net::TcpStream,
    recorded: Arc<Mutex<Vec<Value>>>,
    release: Arc<tokio::sync::Notify>,
) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let body = loop {
        let Ok(n @ 1..) = socket.read(&mut chunk).await else {
            return;
        };
        raw.extend_from_slice(&chunk[..n]);
        let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
        let length: usize = headers
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
        if raw.len() >= header_end + 4 + length {
            break raw[header_end + 4..].to_vec();
        }
    };
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        // Model discovery and health probes carry no body.
        let _ = socket
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };
    let model = body["model"].as_str().unwrap_or_default().to_owned();
    let first_request = {
        let mut requests = recorded.lock().unwrap();
        let first = requests.iter().all(|r| r["model"] != body["model"]);
        requests.push(body);
        first
    };

    if first_request && model == FAILS_ONCE {
        let _ = socket
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .await;
        return;
    }
    let delta = json!({"choices": [{"index": 0, "delta": {
        "content": format!("answer from {model}"),
        "reasoning_content": format!("thoughts of {model}"),
    }}]});
    let _ = socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n"
            )
            .as_bytes(),
        )
        .await;
    if first_request && model == STALLS_ONCE {
        // Returns once the client hangs up.
        let _ = socket.read(&mut chunk).await;
        return;
    }
    if model == WAITS {
        release.notified().await;
    }
    let end = json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10},
    });
    let _ = socket
        .write_all(format!("data: {end}\n\ndata: [DONE]\n\n").as_bytes())
        .await;
    let _ = socket.shutdown().await;
}

fn target(model_id: &str) -> ArenaTarget {
    ArenaTarget::new(
        ProviderKind::OpenAiCompatible,
        model_id,
        ModelParams::default(),
    )
}

/// Stores a conversation of `turns` question and answer pairs without usage.
fn seed_conversation(store: &Store, turns: usize) -> ConversationTree {
    let conv = Conversation::new("Seeded");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let mut parent = None;
    for turn in 0..turns {
        let question = Message::user(conv_id, parent, format!("question {turn}"));
        parent = Some(tree.insert_message(question).unwrap());
        let reply = Message::assistant(
            conv_id,
            parent,
            ProviderKind::OpenAiCompatible,
            "original",
            format!("reply {turn}"),
            MessageStatus::Complete,
        );
        parent = Some(tree.insert_message(reply).unwrap());
    }
    store.save_tree(&tree).unwrap();
    tree
}

struct Harness {
    store: Arc<Store>,
    handle: shale_app::EngineHandle,
    rx: shale_app::CoreEventReceiver,
}

impl Harness {
    async fn new(base_url: String) -> Self {
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets,
            test_engine_config(),
        );
        wait_bootstrap(&mut rx).await;
        configure_openai_compat_provider(
            &handle,
            &mut rx,
            base_url,
            ProviderKind::OpenAiCompatible,
        )
        .await;
        Self { store, handle, rx }
    }

    async fn started(&mut self) -> ArenaSessionId {
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ArenaStarted { session, .. } => Some(session.id),
            _ => None,
        })
        .await
    }

    /// Waits until each of `columns` has finished and returns the final statuses.
    async fn finished(&mut self, columns: &[usize]) -> HashMap<usize, MessageStatus> {
        let mut done = HashMap::new();
        recv_until(&mut self.rx, Duration::from_secs(10), |ev| {
            if let CoreEvent::ArenaColumnFinished {
                column_index,
                status,
                ..
            } = ev
            {
                done.insert(column_index, status);
            }
            columns.iter().all(|c| done.contains_key(c)).then_some(())
        })
        .await;
        done
    }

    async fn branches_added(&mut self) -> (usize, Option<MessageId>) {
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::BranchesAdded {
                messages,
                active_leaf,
                ..
            } => Some((messages.len(), active_leaf)),
            _ => None,
        })
        .await
    }

    fn pick(&self, session_id: ArenaSessionId, column_index: usize) {
        self.handle
            .send(AppCommand::PickArenaWinner {
                session_id,
                column_index,
                blind: false,
            })
            .unwrap();
    }

    fn costs(&self) -> CostSummary {
        self.store.compute_cost_summary().unwrap()
    }
}

#[tokio::test]
async fn arena_from_conversation_sends_history_and_keeps_answers_as_siblings() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let seeded = seed_conversation(&h.store, 2);
    let conversation_id = seeded.conversation().id;
    let leaf_id = seeded.conversation().active_leaf.unwrap();

    let models = ["model-a", "model-b", "model-c", "model-d"];
    h.handle
        .send(AppCommand::RunArenaFromConversation {
            window_id: shale_core::WindowId::new(),
            conversation_id,
            leaf_id,
            prompt: "follow-up".into(),
            targets: models.map(target).to_vec(),
            use_knowledge: false,
            may_leave_device: Vec::new(),
        })
        .unwrap();
    let session_id = h.started().await;
    h.finished(&[0, 1, 2, 3]).await;

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    for request in &requests {
        let sent: Vec<(&str, &str)> = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
            .collect();
        assert_eq!(
            sent,
            [
                ("user", "question 0"),
                ("assistant", "reply 0"),
                ("user", "question 1"),
                ("assistant", "reply 1"),
                ("user", "follow-up"),
            ]
        );
    }
    assert_eq!(
        h.store.load_tree(conversation_id).unwrap().len(),
        4,
        "nothing joins the conversation before a winner is picked"
    );
    let cost_before = h.costs();
    assert_eq!(cost_before.total_requests, 4);

    h.pick(session_id, 2);
    assert_eq!(h.branches_added().await.0, 5);
    let tree = h.store.load_tree(conversation_id).unwrap();
    let winner = tree
        .get(tree.conversation().active_leaf.unwrap())
        .expect("active leaf exists");
    assert_eq!(winner.model_id.as_deref(), Some("model-c"));
    assert_eq!(winner.content, "answer from model-c");
    let (winner_idx, total, siblings) = tree.siblings(winner.id);
    assert_eq!((winner_idx, total), (2, 4));
    for (id, model) in siblings.iter().zip(models) {
        let msg = tree.get(*id).unwrap();
        assert_eq!(msg.model_id.as_deref(), Some(model));
        assert_eq!(msg.reasoning, Some(format!("thoughts of {model}")));
        assert_eq!(msg.usage.unwrap().output_tokens, 10);
        assert!(msg.latency.is_some());
    }
    let user_turn = tree.get(winner.parent_id.unwrap()).unwrap();
    assert_eq!(user_turn.content, "follow-up");
    assert_eq!(user_turn.parent_id, Some(leaf_id));
    assert_eq!(h.costs(), cost_before, "answers must not be billed twice");

    // Another winner only moves the active branch.
    let first_answer = siblings[0];
    h.pick(session_id, 0);
    assert_eq!(h.branches_added().await, (0, Some(first_answer)));
    let tree = h.store.load_tree(conversation_id).unwrap();
    assert_eq!(tree.len(), 9);
    assert_eq!(tree.conversation().active_leaf, Some(first_answer));

    // The spend belongs to the Arena session, so it outlives the conversation.
    h.handle
        .send(AppCommand::DeleteConversation { conversation_id })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ConversationDeleted { .. }).then_some(())
    })
    .await;
    assert_eq!(h.costs(), cost_before);
    h.handle.shutdown();
}

#[tokio::test]
async fn column_finishing_after_the_pick_joins_as_a_branch_without_taking_over() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let seeded = seed_conversation(&h.store, 1);
    let conversation_id = seeded.conversation().id;
    h.handle
        .send(AppCommand::RunArenaFromConversation {
            window_id: shale_core::WindowId::new(),
            conversation_id,
            leaf_id: seeded.conversation().active_leaf.unwrap(),
            prompt: "follow-up".into(),
            targets: vec![target("model-a"), target(STALLS_ONCE)],
            use_knowledge: false,
            may_leave_device: Vec::new(),
        })
        .unwrap();
    let session_id = h.started().await;
    h.finished(&[0]).await;

    h.pick(session_id, 0);
    let (added, winner) = h.branches_added().await;
    assert_eq!(added, 2, "the streaming column is not added yet");

    h.handle
        .send(AppCommand::StopArenaColumn {
            session_id,
            column_index: 1,
        })
        .unwrap();
    assert_eq!(h.finished(&[1]).await[&1], MessageStatus::Cancelled);
    let stopped = h.store.load_arena_session(session_id).unwrap().columns[1].usage;
    let prompt_only = shale_core::estimate_tokens("follow-up") as u64;
    assert!(
        stopped.unwrap().input_tokens > 2 * prompt_only,
        "a stopped column is billed for the conversation it sent: {stopped:?}"
    );
    let rated = shale_core::RatedReply::ArenaColumn {
        session_id,
        column_index: 1,
    };
    let rating = shale_core::ReplyRating::new(shale_core::Thumb::Down, Some("Stopped too early"));
    h.store.set_reply_rating(rated, Some(&rating)).unwrap();
    h.handle
        .send(AppCommand::RetryArenaColumn {
            window_id: shale_core::WindowId::new(),
            session_id,
            column_index: 1,
            target: target(STALLS_ONCE),
            may_leave_device: false,
        })
        .unwrap();
    assert_eq!(h.branches_added().await, (1, None));
    let session = h.store.load_arena_session(session_id).unwrap();
    assert!(
        session.ratings.is_empty(),
        "the rating of the first answer must not stay on the new one"
    );

    let tree = h.store.load_tree(conversation_id).unwrap();
    assert_eq!(tree.conversation().active_leaf, winner);
    assert_eq!(tree.siblings(winner.unwrap()).1, 2);
    let retried = server.requests().pop().unwrap();
    assert_eq!(
        retried["messages"].as_array().unwrap().len(),
        3,
        "a retry sends the conversation again"
    );
    h.handle.shutdown();
}

/// Picking a winner only changes the viewed branch, so like any other branch switch (#463) it must
/// not stop a reply that is still streaming elsewhere in the conversation.
#[tokio::test]
async fn picking_a_winner_keeps_a_running_reply_in_the_same_chat() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let seeded = seed_conversation(&h.store, 1);
    let conversation_id = seeded.conversation().id;
    let leaf_id = seeded.conversation().active_leaf.unwrap();
    h.handle
        .send(AppCommand::RunArenaFromConversation {
            window_id: shale_core::WindowId::new(),
            conversation_id,
            leaf_id,
            prompt: "follow-up".into(),
            targets: vec![target("model-a"), target("model-b")],
            use_knowledge: false,
            may_leave_device: Vec::new(),
        })
        .unwrap();
    let session_id = h.started().await;
    h.finished(&[0, 1]).await;

    h.handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "meanwhile in chat".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: WAITS.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let reply_id = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamDelta { message_id, .. } => Some(message_id),
        _ => None,
    })
    .await;

    h.pick(session_id, 1);
    let winner = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::BranchesAdded { active_leaf, .. } => Some(active_leaf),
        CoreEvent::StreamFinished { status, .. } => {
            panic!("the pick must not end the running reply, got {status:?}")
        }
        _ => None,
    })
    .await;
    assert!(winner.is_some());

    server.release.notify_one();
    let status = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            message_id, status, ..
        } if message_id == reply_id => Some(status),
        _ => None,
    })
    .await;
    assert_eq!(status, MessageStatus::Complete);

    let tree = h.store.load_tree(conversation_id).unwrap();
    assert_eq!(
        tree.conversation().active_leaf,
        winner,
        "the finishing reply must not take the branch back from the winner"
    );
    assert_eq!(tree.len(), 7);
    let reply = tree.get(reply_id).unwrap();
    assert_eq!(reply.status, MessageStatus::Complete);
    assert_eq!(reply.content, format!("answer from {WAITS}"));

    // The cached tree that serves the next branch switch holds both the reply and the winner.
    h.handle
        .send(AppCommand::SelectBranchNode {
            conversation_id,
            message_id: reply_id,
        })
        .unwrap();
    let shown = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree }
            if tree.conversation().active_leaf == Some(reply_id) =>
        {
            Some(tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(shown.len(), 7);
    assert_eq!(shown.get(reply_id).unwrap().content, reply.content);
    assert!(shown.get(winner.unwrap()).is_some());
    h.handle.shutdown();
}

#[tokio::test]
async fn stopping_one_column_leaves_the_others_and_retry_sends_one_request() {
    // About one second per answer, so every column is still streaming when column 1 is stopped.
    let mock = spawn_mock_server(MockServerConfig::ephemeral(40.0, 5, 40))
        .await
        .unwrap();
    let mut h = Harness::new(mock.base_url_v1()).await;
    let models: Vec<&str> = MOCK_ARENA_MODELS.iter().map(|m| m.0).collect();
    h.handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "compare".into(),
            targets: models.iter().map(|m| target(m)).collect(),
        })
        .unwrap();
    let session_id = h.started().await;
    let mut streaming = std::collections::HashSet::new();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| {
        if let CoreEvent::ArenaDelta { column_index, .. } = ev {
            streaming.insert(column_index);
        }
        (streaming.len() == 4).then_some(())
    })
    .await;

    h.handle
        .send(AppCommand::StopArenaColumn {
            session_id,
            column_index: 1,
        })
        .unwrap();
    let statuses = h.finished(&[0, 1, 2, 3]).await;
    assert_eq!(statuses[&1], MessageStatus::Cancelled);
    for idx in [0, 2, 3] {
        assert_eq!(statuses[&idx], MessageStatus::Complete, "column {idx}");
    }
    assert_eq!(h.handle.active_arena_count(), 0);

    let before = h.store.load_arena_session(session_id).unwrap();
    let served = mock.requests_served();
    // The second command arrives while the column is already running again.
    for _ in 0..2 {
        h.handle
            .send(AppCommand::RetryArenaColumn {
                window_id: shale_core::WindowId::new(),
                session_id,
                column_index: 1,
                target: target(models[1]),
                may_leave_device: false,
            })
            .unwrap();
    }
    assert_eq!(h.finished(&[1]).await[&1], MessageStatus::Complete);
    assert_eq!(mock.requests_served(), served + 1);

    let after = h.store.load_arena_session(session_id).unwrap();
    for idx in [0, 2, 3] {
        assert_eq!(after.columns[idx], before.columns[idx]);
    }
    let expected = expected_response_tokens(models[1], 40, DEFAULT_SEED).concat();
    assert_eq!(after.columns[1].content, expected);
    assert_eq!(h.handle.active_arena_count(), 0);
    h.handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn failed_column_can_be_retried_while_another_column_streams() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    h.handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "compare".into(),
            targets: vec![target(STALLS_ONCE), target(FAILS_ONCE)],
        })
        .unwrap();
    let session_id = h.started().await;
    assert!(matches!(
        h.finished(&[1]).await[&1],
        MessageStatus::Error(_)
    ));

    h.handle
        .send(AppCommand::RetryArenaColumn {
            window_id: shale_core::WindowId::new(),
            session_id,
            column_index: 1,
            target: target(FAILS_ONCE),
            may_leave_device: false,
        })
        .unwrap();
    let statuses = h.finished(&[1]).await;
    assert_eq!(statuses[&1], MessageStatus::Complete);
    assert!(
        !statuses.contains_key(&0),
        "column 0 must still be streaming"
    );
    assert_eq!(h.handle.active_arena_count(), 1);

    h.handle.send(AppCommand::StopArena { session_id }).unwrap();
    assert_eq!(h.finished(&[0]).await[&0], MessageStatus::Cancelled);
    assert_eq!(h.handle.active_arena_count(), 0);
    let saved = h.store.load_arena_session(session_id).unwrap();
    assert_eq!(
        saved.columns[1].usage,
        Some(TokenUsage {
            input_tokens: 100,
            output_tokens: 10,
            ..TokenUsage::default()
        })
    );
    h.handle.shutdown();
}

/// Runs two quick columns and one that waits for the server, and picks the first one.
async fn pick_while_a_column_runs(h: &mut Harness) -> (ArenaSessionId, ConversationTree) {
    let seeded = seed_conversation(&h.store, 1);
    let conversation_id = seeded.conversation().id;
    h.handle
        .send(AppCommand::RunArenaFromConversation {
            window_id: shale_core::WindowId::new(),
            conversation_id,
            leaf_id: seeded.conversation().active_leaf.unwrap(),
            prompt: "follow-up".into(),
            targets: vec![target("model-a"), target("model-b"), target(WAITS)],
            use_knowledge: false,
            may_leave_device: Vec::new(),
        })
        .unwrap();
    let session_id = h.started().await;
    h.finished(&[0, 1]).await;
    h.pick(session_id, 0);
    assert_eq!(h.branches_added().await.0, 3);
    (session_id, h.store.load_tree(conversation_id).unwrap())
}

async fn delete_message(h: &mut Harness, tree: &ConversationTree, message_id: MessageId) {
    h.handle
        .send(AppCommand::DeleteMessage {
            conversation_id: tree.conversation().id,
            message_id,
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::MessageDeleted { .. }).then_some(())
    })
    .await;
}

async fn branch_error(h: &mut Harness) -> String {
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, message, .. } if title == "Arena Branches" => {
            Some(message)
        }
        _ => None,
    })
    .await
}

#[tokio::test]
async fn a_late_column_does_not_bring_a_deleted_answer_back() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let (session_id, tree) = pick_while_a_column_runs(&mut h).await;
    let loser = tree
        .all_messages()
        .find(|m| m.model_id.as_deref() == Some("model-b"))
        .unwrap()
        .id;
    delete_message(&mut h, &tree, loser).await;

    server.release.notify_one();
    assert_eq!(h.branches_added().await, (1, None));
    h.pick(session_id, 1);
    assert!(branch_error(&mut h).await.contains("was deleted"));

    let after = h.store.load_tree(tree.conversation().id).unwrap();
    assert!(after.get(loser).is_none());
    assert_eq!(after.len(), tree.len());
    h.handle.shutdown();
}

#[tokio::test]
async fn a_late_column_does_not_bring_a_deleted_prompt_back() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let (session_id, tree) = pick_while_a_column_runs(&mut h).await;
    let winner = tree.get(tree.conversation().active_leaf.unwrap()).unwrap();
    delete_message(&mut h, &tree, winner.parent_id.unwrap()).await;

    server.release.notify_one();
    h.finished(&[2]).await;
    // Runs behind the late column, so its error shows that both have been handled.
    h.pick(session_id, 0);
    assert!(branch_error(&mut h).await.contains("was deleted"));

    let after = h.store.load_tree(tree.conversation().id).unwrap();
    assert_eq!(after.len(), 2, "only the seeded messages are left");
    h.handle.shutdown();
}

/// Another spelling of 127.0.0.1. It is not plainly local, so it counts as hosted.
fn hosted_card(server: &RecordingServer) -> shale_core::ProviderConfig {
    let mut card = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    card.display_name = "Hosted".into();
    card.base_url = server.base_url.replace("127.0.0.1", "2130706433");
    assert_eq!(card.endpoint_class(), shale_core::EndpointClass::Hosted);
    card
}

/// A retry sends the messages of the chat again, so it follows what the chat promises now.
#[tokio::test]
async fn retry_respects_a_chat_that_was_marked_local_after_the_run() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let card = hosted_card(&server);
    h.store.upsert_provider_config(&card).unwrap();
    let hosted_target = ArenaTarget {
        provider_id: Some(card.id),
        ..target("model-a")
    };
    let mut conversation = Conversation::new("Hosted so far");
    let conversation_id = conversation.id;
    let binding = shale_core::ModelBinding {
        provider_id: Some(card.id),
        provider: ProviderKind::OpenAiCompatible,
        model_id: "model-a".into(),
        endpoint: Some(shale_core::EndpointClass::Hosted),
        scanned_url: None,
        chosen_by_user: true,
    };
    conversation.model_binding = Some(binding.clone());
    conversation.model_params = Some(ModelParams::default());
    let mut tree = ConversationTree::new(conversation);
    let leaf_id = tree
        .insert_message(Message::user(conversation_id, None, "secret"))
        .unwrap();
    h.store.save_tree(&tree).unwrap();
    // The engine read the cards before this one was added.
    h.handle
        .send(AppCommand::SaveProviderConfig {
            config: card.clone(),
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == card.id))
        .then_some(())
    })
    .await;
    h.handle
        .send(AppCommand::RunArenaFromConversation {
            window_id: WindowId::new(),
            conversation_id,
            leaf_id,
            prompt: "follow-up".into(),
            targets: vec![hosted_target.clone()],
            use_knowledge: false,
            may_leave_device: Vec::new(),
        })
        .unwrap();
    let session_id = h.started().await;
    h.finished(&[0]).await;
    assert_eq!(server.requests().len(), 1);

    h.handle
        .send(AppCommand::SetConversationSelection {
            conversation_id,
            preset_id: Some(shale_core::LOCAL_PRIVATE_PRESET_ID),
            model: binding,
            params: ModelParams {
                local_only: true,
                ..ModelParams::default()
            },
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ConversationUpdated { conversation }
            if conversation.model_params.as_ref().is_some_and(|p| p.local_only))
        .then_some(())
    })
    .await;
    h.handle
        .send(AppCommand::RetryArenaColumn {
            window_id: WindowId::new(),
            session_id,
            column_index: 0,
            target: hosted_target,
            may_leave_device: false,
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Choose a Provider" => Some(()),
        CoreEvent::ArenaColumnRestarted { .. } => panic!("the private chat was sent"),
        _ => None,
    })
    .await;
    assert_eq!(server.requests().len(), 1);
    let kept = h.store.load_arena_session(session_id).unwrap();
    assert_eq!(kept.columns[0].content, "answer from model-a");
    h.handle.shutdown();
}

/// A move into a folder leaves the chat with nothing but the preset of that folder. Only what the
/// preset promises now counts, not whether it is the built-in one.
#[tokio::test]
async fn retry_respects_the_preset_that_a_chat_got_from_its_folder() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let card = hosted_card(&server);
    h.handle
        .send(AppCommand::SaveProviderConfig {
            config: card.clone(),
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == card.id))
        .then_some(())
    })
    .await;
    let builtin = shale_core::builtin_presets()
        .into_iter()
        .find(|p| p.id == shale_core::LOCAL_PRIVATE_PRESET_ID)
        .unwrap();
    let copy = shale_core::AssistantPreset {
        id: shale_core::PresetId::new(),
        name: "My private chats".into(),
        default_params: ModelParams {
            local_only: true,
            ..builtin.default_params.clone()
        },
        ..builtin.clone()
    };
    // Edited to a provider that is always hosted, which ends the promise.
    let edited_builtin = shale_core::AssistantPreset {
        default_provider: Some(ProviderKind::Anthropic),
        ..builtin
    };
    for preset in [&copy, &edited_builtin] {
        h.store.upsert_preset(preset).unwrap();
    }
    let deleted_id = shale_core::PresetId::new();

    let mut sent = 0;
    for (preset_id, stays_local) in [
        (copy.id, true),
        (edited_builtin.id, false),
        (deleted_id, false),
    ] {
        let mut folder = shale_core::Folder::new("Client", 0);
        folder.default_preset_id = Some(preset_id);
        h.store.create_folder(&folder).unwrap();
        let mut conversation = Conversation::new("Hosted so far");
        let conversation_id = conversation.id;
        conversation.model_binding = Some(shale_core::ModelBinding {
            provider_id: Some(card.id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "model-a".into(),
            endpoint: Some(shale_core::EndpointClass::Hosted),
            scanned_url: None,
            chosen_by_user: true,
        });
        conversation.model_params = Some(ModelParams::default());
        let mut tree = ConversationTree::new(conversation);
        let leaf_id = tree
            .insert_message(Message::user(conversation_id, None, "secret"))
            .unwrap();
        h.store.save_tree(&tree).unwrap();
        let hosted_target = ArenaTarget {
            provider_id: Some(card.id),
            ..target("model-a")
        };
        h.handle
            .send(AppCommand::RunArenaFromConversation {
                window_id: WindowId::new(),
                conversation_id,
                leaf_id,
                prompt: "follow-up".into(),
                targets: vec![hosted_target.clone()],
                use_knowledge: false,
                may_leave_device: Vec::new(),
            })
            .unwrap();
        let session_id = h.started().await;
        h.finished(&[0]).await;
        sent += 1;
        assert_eq!(server.requests().len(), sent);

        h.handle
            .send(AppCommand::MoveConversationToFolder {
                conversation_id,
                folder_id: Some(folder.id),
            })
            .unwrap();
        recv_until(&mut h.rx, Duration::from_secs(5), |ev| {
            matches!(ev, CoreEvent::ConversationUpdated { conversation }
                if conversation.id == conversation_id
                    && conversation.preset_id == Some(preset_id)
                    && conversation.model_params.is_none())
            .then_some(())
        })
        .await;
        h.handle
            .send(AppCommand::RetryArenaColumn {
                window_id: WindowId::new(),
                session_id,
                column_index: 0,
                target: hosted_target,
                may_leave_device: true,
            })
            .unwrap();
        let was_refused = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, .. } if title == "Choose a Provider" => Some(true),
            CoreEvent::ArenaColumnRestarted { .. } => Some(false),
            _ => None,
        })
        .await;
        assert_eq!(was_refused, stays_local, "{preset_id}");
        if !stays_local {
            h.finished(&[0]).await;
            sent += 1;
        }
        assert_eq!(server.requests().len(), sent);
    }
    h.handle.shutdown();
}

/// Every message of the chat goes to every column. A chat that ran locally therefore reaches a
/// hosted column only after the user agreed to exactly that column.
#[tokio::test]
async fn arena_asks_before_a_chat_that_ran_locally_reaches_a_hosted_column() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let card = hosted_card(&server);
    h.handle
        .send(AppCommand::SaveProviderConfig {
            config: card.clone(),
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == card.id))
        .then_some(())
    })
    .await;
    let local_id = h
        .store
        .list_provider_configs()
        .unwrap()
        .into_iter()
        .find(|c| c.base_url == server.base_url)
        .map(|c| c.id);
    assert!(local_id.is_some());
    let on_card = |provider_id, model_id: &str| ArenaTarget {
        provider_id,
        ..target(model_id)
    };
    // An older version stored only the answer, which may come from a local server.
    let seeded = seed_conversation(&h.store, 1);
    let conversation_id = seeded.conversation().id;
    let run = |may_leave_device| AppCommand::RunArenaFromConversation {
        window_id: WindowId::new(),
        conversation_id,
        leaf_id: seeded.conversation().active_leaf.unwrap(),
        prompt: "follow-up".into(),
        targets: vec![
            on_card(local_id, "local-model"),
            on_card(Some(card.id), "hosted-model"),
        ],
        use_knowledge: false,
        may_leave_device,
    };
    async fn asked(h: &mut Harness) -> (shale_core::ArenaRequest, Vec<usize>) {
        recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ArenaLeavesDevice {
                request, columns, ..
            } => Some((request, columns)),
            CoreEvent::ArenaStarted { .. } | CoreEvent::ArenaColumnRestarted { .. } => {
                panic!("the chat was sent without a question")
            }
            _ => None,
        })
        .await
    }

    // Agreeing to another column does not count.
    for agreed in [vec![], vec![0]] {
        h.handle.send(run(agreed)).unwrap();
        let request = shale_core::ArenaRequest::Run {
            conversation_id,
            prompt: "follow-up".into(),
        };
        assert_eq!(asked(&mut h).await, (request, vec![1]));
        assert!(
            server.requests().is_empty(),
            "nothing is sent, not even locally"
        );
    }
    h.handle.send(run(vec![1])).unwrap();
    let session_id = h.started().await;
    h.finished(&[0, 1]).await;
    assert_eq!(server.requests().len(), 2);

    // The first column became hosted while the question about the second one was open. The new
    // question names both, so that agreeing to it is enough.
    let both_hosted = |may_leave_device| AppCommand::RunArenaFromConversation {
        window_id: WindowId::new(),
        conversation_id,
        leaf_id: seeded.conversation().active_leaf.unwrap(),
        prompt: "follow-up".into(),
        targets: vec![
            on_card(Some(card.id), "moved-model"),
            on_card(Some(card.id), "hosted-model"),
        ],
        use_knowledge: false,
        may_leave_device,
    };
    h.handle.send(both_hosted(vec![1])).unwrap();
    let (_, columns) = asked(&mut h).await;
    assert_eq!(columns, vec![0, 1]);
    assert_eq!(server.requests().len(), 2);
    h.handle.send(both_hosted(columns)).unwrap();
    h.started().await;
    h.finished(&[0, 1]).await;
    assert_eq!(server.requests().len(), 4);

    // The agreement was for that run only.
    let retry = |may_leave_device| AppCommand::RetryArenaColumn {
        window_id: WindowId::new(),
        session_id,
        column_index: 1,
        target: on_card(Some(card.id), "hosted-model"),
        may_leave_device,
    };
    h.handle.send(retry(false)).unwrap();
    let request = shale_core::ArenaRequest::Retry { session_id };
    assert_eq!(asked(&mut h).await, (request, vec![1]));
    assert_eq!(server.requests().len(), 4);
    h.handle.send(retry(true)).unwrap();
    h.finished(&[1]).await;
    assert_eq!(server.requests().len(), 5);

    // "Local Private" cannot be overruled here.
    let mut private = Conversation::new("Private");
    private.preset_id = Some(shale_core::LOCAL_PRIVATE_PRESET_ID);
    let private_id = private.id;
    let mut tree = ConversationTree::new(private);
    let leaf_id = tree
        .insert_message(Message::user(private_id, None, "secret"))
        .unwrap();
    h.store.save_tree(&tree).unwrap();
    h.handle
        .send(AppCommand::RunArenaFromConversation {
            window_id: WindowId::new(),
            conversation_id: private_id,
            leaf_id,
            prompt: "follow-up".into(),
            targets: vec![on_card(Some(card.id), "hosted-model")],
            use_knowledge: false,
            may_leave_device: vec![0],
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Choose a Provider" => Some(()),
        CoreEvent::ArenaStarted { .. } | CoreEvent::ArenaLeavesDevice { .. } => {
            panic!("a private chat must not be offered to a hosted model")
        }
        _ => None,
    })
    .await;
    assert_eq!(server.requests().len(), 5);
    h.handle.shutdown();
}

/// A chat from an older version or an import follows its last answer. Taking a hosted answer over
/// into such a chat must not count as choosing a hosted model for it.
#[tokio::test]
async fn picking_a_hosted_answer_keeps_a_chat_without_a_recorded_model_local() {
    let server = RecordingServer::spawn().await;
    let mut h = Harness::new(server.base_url.clone()).await;
    let mut conversation = Conversation::new("From an import");
    // Recording the model must leave the preset and the missing parameters as they are.
    let imported_preset = shale_core::PresetId::new();
    conversation.preset_id = Some(imported_preset);
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let question = tree
        .insert_message(Message::user(conversation_id, None, "question"))
        .unwrap();
    let leaf_id = tree
        .insert_message(Message::assistant(
            conversation_id,
            Some(question),
            ProviderKind::Ollama,
            "llama",
            "local answer",
            MessageStatus::Complete,
        ))
        .unwrap();
    h.store.save_tree(&tree).unwrap();

    let columns = [
        (ProviderKind::Anthropic, "claude"),
        (ProviderKind::OpenAi, "gpt"),
    ]
    .map(|(kind, model_id)| {
        let mut column = shale_core::ArenaColumn::new(kind, model_id, ModelParams::default());
        column.content = format!("answer from {model_id}");
        column.status = MessageStatus::Complete;
        column
    });
    let session = shale_core::ArenaSession::new("follow-up", columns.to_vec())
        .unwrap()
        .with_context(shale_core::ArenaContext {
            conversation_id,
            leaf_id,
            user_message_id: MessageId::new(),
            use_knowledge: false,
        });
    h.store.save_arena_session(&session).unwrap();
    h.pick(session.id, 0);
    let updated = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation } => Some(conversation),
        _ => None,
    })
    .await;
    assert_eq!(updated.active_leaf, session.columns[0].message_id);
    let stored = h.store.get_conversation(conversation_id).unwrap();
    assert_eq!(stored, updated);
    let model = stored.model_binding.unwrap();
    assert_eq!(
        (model.provider, model.model_id.as_str()),
        (ProviderKind::Ollama, "llama")
    );
    assert_eq!(stored.preset_id, Some(imported_preset));
    assert_eq!(stored.model_params, None);

    h.handle
        .send(AppCommand::RetryArenaColumn {
            window_id: WindowId::new(),
            session_id: session.id,
            column_index: 1,
            target: ArenaTarget::new(ProviderKind::OpenAi, "gpt", ModelParams::default()),
            may_leave_device: false,
        })
        .unwrap();
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaLeavesDevice { columns, .. } => {
            assert_eq!(columns, [1]);
            Some(())
        }
        CoreEvent::ArenaColumnRestarted { .. } => panic!("the chat was sent without a question"),
        _ => None,
    })
    .await;
    h.handle.shutdown();
}
