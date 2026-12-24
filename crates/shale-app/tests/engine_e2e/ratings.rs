//! Issue #656: ratings reach every window and stay out of provider requests.

use std::sync::Mutex;

use shale_core::{
    ArenaColumn, ArenaSession, Conversation, ConversationId, ConversationTree, Message,
    ModelRatings, RatedReply, ReplyRating, Thumb,
};

use super::helpers::*;
use super::*;

const MODEL: &str = "rated-model";
const NOTE: &str = "PRIVATE-RATING-NOTE";

/// Answers every request with a short reply and keeps what was sent.
async fn spawn_recording_server() -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>)
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut received = Vec::new();
            let mut chunk = [0u8; 4096];
            // The body is JSON with a `messages` array, so it ends with a closing brace.
            while let Ok(n) = socket.read(&mut chunk).await {
                received.extend_from_slice(&chunk[..n]);
                if n == 0 || received.ends_with(b"}") || received.starts_with(b"GET") {
                    break;
                }
            }
            sink.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&received).into_owned());
            let sse = "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Sure.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (base_url, requests, server)
}

fn save_chat(store: &Store) -> (ConversationId, RatedReply, shale_core::MessageId) {
    let conv = Conversation::new("Rated");
    let conversation_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let question = tree
        .insert_message(Message::user(conversation_id, None, "How long is a mile?"))
        .unwrap();
    let message_id = tree
        .insert_message(Message::assistant(
            conversation_id,
            Some(question),
            ProviderKind::OpenAiCompatible,
            MODEL,
            "1.6 metres.",
            MessageStatus::Complete,
        ))
        .unwrap();
    store.save_tree(&tree).unwrap();
    let reply = RatedReply::Message {
        conversation_id,
        message_id,
    };
    (conversation_id, reply, message_id)
}

async fn next_summary(rx: &mut CoreEventReceiver) -> Vec<ModelRatings> {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RatingSummaryUpdated { by_model, .. } => Some(by_model),
        _ => None,
    })
    .await
}

/// Waits for the stored rating of `reply` and returns it.
async fn next_rating(rx: &mut CoreEventReceiver, reply: RatedReply) -> Option<ReplyRating> {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ReplyRated {
            reply: rated,
            rating,
        } if rated == reply => Some(rating),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn ratings_reach_all_windows_survive_reloads_and_stay_out_of_requests() {
    let (base_url, requests, server) = spawn_recording_server().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (conversation_id, reply, message_id) = save_chat(&store);
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    let mut other_window = handle.subscribe();

    // Opened first, so that the rating also has to update the cached tree.
    let select = || {
        handle
            .send(AppCommand::SelectConversation { conversation_id })
            .unwrap();
    };
    let loaded_rating = |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.rating(message_id).cloned()),
        _ => None,
    };
    select();
    let before = recv_until(&mut rx, Duration::from_secs(5), loaded_rating).await;
    assert_eq!(before, None);

    let rating = ReplyRating::new(Thumb::Down, Some(NOTE));
    handle
        .send(AppCommand::RateReply {
            reply,
            rating: Some(rating.clone()),
        })
        .unwrap();
    assert_eq!(next_rating(&mut rx, reply).await, Some(rating.clone()));
    let summary = next_summary(&mut rx).await;
    assert_eq!(summary.len(), 1);
    assert_eq!((summary[0].model_id.as_str(), summary[0].down), (MODEL, 1));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(
            other_window.recv().await.unwrap(),
            CoreEvent::ReplyRated { rating: Some(seen), .. } if seen == rating
        ) {}
    })
    .await
    .expect("the other window hears about the rating");

    select();
    let after = recv_until(&mut rx, Duration::from_secs(5), loaded_rating).await;
    assert_eq!(after, Some(rating));

    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: Some(message_id),
            content: "Are you sure?".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MODEL.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished { status, .. } => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        _ => None,
    })
    .await;
    let sent = requests.lock().unwrap().join("\n");
    assert!(sent.contains("1.6 metres."), "the rated reply is replayed");
    assert!(!sent.contains(NOTE) && !sent.contains("thumb"), "{sent}");

    // Deleting the chat takes the rating with it, also in Usage & Cost.
    handle
        .send(AppCommand::DeleteConversation { conversation_id })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::ConversationDeleted { .. }).then_some(())
    })
    .await;
    assert!(next_summary(&mut rx).await.is_empty());

    handle.shutdown();
    server.abort();
}

#[tokio::test]
async fn arena_ratings_are_stored_changed_and_taken_back() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut column = ArenaColumn::new(ProviderKind::OpenAi, MODEL, ModelParams::default());
    column.content = "An answer".into();
    column.status = MessageStatus::Complete;
    let session = ArenaSession::new("Compare", vec![column]).unwrap();
    store.save_arena_session(&session).unwrap();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let reply = RatedReply::ArenaColumn {
        session_id: session.id,
        column_index: 0,
    };
    for rating in [
        Some(ReplyRating::new(Thumb::Up, None)),
        Some(ReplyRating::new(Thumb::Down, Some(NOTE))),
        None,
    ] {
        handle
            .send(AppCommand::RateReply {
                reply,
                rating: rating.clone(),
            })
            .unwrap();
        assert_eq!(next_rating(&mut rx, reply).await, rating);
        let stored = store.load_arena_session(session.id).unwrap();
        assert_eq!(stored.ratings.get(&0), rating.as_ref());
        assert_eq!(stored.winner, None);
    }
    handle.shutdown();
}

/// Two windows can show different periods, and a new window asks for none.
#[tokio::test]
async fn ratings_are_published_for_every_period() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (_, reply, _) = save_chat(&store);
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let rating = Some(ReplyRating::new(Thumb::Up, None));
    handle
        .send(AppCommand::RateReply { reply, rating })
        .unwrap();
    assert!(next_rating(&mut rx, reply).await.is_some());

    let mut waiting = CostPeriod::ALL.to_vec();
    while !waiting.is_empty() {
        let period = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RatingSummaryUpdated { period, by_model } if !by_model.is_empty() => {
                Some(period)
            }
            _ => None,
        })
        .await;
        waiting.retain(|other| *other != period);
    }
    handle.shutdown();
}

/// Closing the last window saves its open note and stops the engine right after.
#[tokio::test]
async fn ratings_sent_right_before_shutdown_are_stored() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (conversation_id, reply, message_id) = save_chat(&store);
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    let last = ReplyRating::new(Thumb::Down, Some(NOTE));
    for rating in [ReplyRating::new(Thumb::Up, None), last.clone()] {
        let rating = Some(rating);
        handle
            .send(AppCommand::RateReply { reply, rating })
            .unwrap();
    }
    // Nothing yields between the commands and the stop, so the engine sees the stop first.
    handle.shutdown_and_wait().await;
    let tree = store.load_tree(conversation_id).unwrap();
    assert_eq!(tree.rating(message_id), Some(&last));
}
