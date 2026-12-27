//! End-to-end engine regression tests for issue #136:
//! Incremental in-memory `ConversationTree` caching in `ShaleEngine` avoids
//! reloading and deserializing the entire conversation tree from SQLite on
//! send, branch switch, edit-and-branch, regenerate, fork, export, and
//! re-selection, while staying strictly consistent across delete, folder
//! deletion, and bulk imports.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Conversation, ConversationTree, CoreEvent, ExportFormat, Message, MessageStatus,
    ModelParams, ProviderConfig, ProviderKind, SecretKey,
};
use shale_store::{MemorySecretStore, Store, export_conversation_json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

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

fn test_engine_config(export_dir: Option<std::path::PathBuf>) -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 3,
        coalesce_window: Duration::from_millis(5),
        rss_poll_interval: Duration::from_secs(60),
        export_dir_override: export_dir,
        ..EngineConfig::default()
    }
}

async fn wait_bootstrap(rx: &mut CoreEventReceiver) {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
}

async fn read_http_request(socket: &mut TcpStream) -> (String, Value) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut tmp).await.expect("read http headers");
        assert!(n > 0, "unexpected EOF reading HTTP request");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_line = headers_str.lines().next().unwrap_or_default().to_string();
    let content_length = headers_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = socket.read(&mut tmp).await.expect("read http body");
        assert!(n > 0, "unexpected EOF reading HTTP body");
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = if content_length == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&buf[header_end..header_end + content_length])
            .expect("valid JSON body")
    };
    (request_line, body)
}

async fn write_sse_reply(socket: &mut TcpStream, reply_text: &str) {
    let chunk = json!({
        "id": "chatcmpl-cache-136",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": reply_text },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 12,
            "completion_tokens": 6,
            "total_tokens": 18
        }
    });
    let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
        sse.len()
    );
    socket
        .write_all(resp.as_bytes())
        .await
        .expect("write SSE response");
    let _ = socket.shutdown().await;
}

async fn spawn_mock_openai_server() -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let recorded_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded_requests);
    let reply_counter = Arc::new(AtomicUsize::new(0));

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded_clone);
            let counter = Arc::clone(&reply_counter);
            tokio::spawn(async move {
                let (_req_line, body) = read_http_request(&mut socket).await;
                let turn_num = counter.fetch_add(1, Ordering::SeqCst) + 1;
                recorded.lock().await.push(body);
                write_sse_reply(&mut socket, &format!("Assistant reply #{turn_num}")).await;
            });
        }
    });

    (format!("http://{addr}/v1"), recorded_requests)
}

async fn configure_provider(
    handle: &shale_app::EngineHandle,
    rx: &mut CoreEventReceiver,
    base_url: String,
) {
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = base_url;
    cfg.enabled = true;
    let account = cfg.keychain_account.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .expect("save provider config");
    recv_until(rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            account,
            api_key: SecretKey::new("test-key-136"),
        })
        .expect("save api key");
    recv_until(rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_tree_eliminates_reloads_across_send_branch_edit_regenerate_fork_and_export() {
    let (base_url, recorded_requests) = spawn_mock_openai_server().await;
    let export_dir = tempfile::tempdir().expect("temp export dir");
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store"));

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        Arc::clone(&secrets),
        test_engine_config(Some(export_dir.path().to_path_buf())),
    );
    wait_bootstrap(&mut rx).await;
    configure_provider(&handle, &mut rx, base_url).await;

    assert_eq!(store.load_tree_call_count(), 0);

    // 1. CreateConversation caches the new empty tree immediately.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("New Chat".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("create conversation");
    let created_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(*tree),
        _ => None,
    })
    .await;
    let conv_id = created_tree.conversation().id;
    assert_eq!(store.load_tree_call_count(), 0);

    // 2. Send turn 1 -> 0 load_tree calls.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "First question".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send turn 1");

    let mut user1_id = None;
    let mut asst1_id = None;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::MessageAdded {
            conversation_id,
            message,
        } if conversation_id == conv_id => {
            if message.role == shale_core::Role::User {
                user1_id = Some(message.id);
            } else {
                asst1_id = Some(message.id);
            }
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        _ => None,
    })
    .await;
    let user1_id = user1_id.expect("user1 id");
    let asst1_id = asst1_id.expect("asst1 id");
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "send turn 1 must hit in-memory tree cache"
    );

    // 3. Send turn 2 -> verifies turn 1 finalized assistant content was synced into cache.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: Some(asst1_id),
            content: "Second question".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send turn 2");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "send turn 2 must hit in-memory tree cache"
    );

    {
        let reqs = recorded_requests.lock().await;
        assert_eq!(reqs.len(), 2);
        let turn2_msgs = reqs[1]["messages"]
            .as_array()
            .expect("messages array in turn 2 request");
        assert!(
            turn2_msgs.iter().any(|m| {
                m["role"] == "assistant"
                    && m["content"]
                        .as_str()
                        .is_some_and(|c| c.contains("Assistant reply #1"))
            }),
            "turn 2 history must include finalized turn 1 assistant reply from cached tree"
        );
    }

    // 4. EditAndBranch on user1 -> 0 load_tree calls.
    handle
        .send(AppCommand::EditAndBranch {
            conversation_id: conv_id,
            target_message_id: user1_id,
            new_content: "First question edited".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("edit and branch");
    let tree_after_edit = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;
    let edited_asst_id = tree_after_edit
        .conversation()
        .active_leaf
        .expect("active leaf after edit");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id && message_id == edited_asst_id => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "edit_and_branch must hit in-memory tree cache"
    );

    // 5. Regenerate edited assistant message -> 0 load_tree calls.
    handle
        .send(AppCommand::Regenerate {
            conversation_id: conv_id,
            assistant_message_id: edited_asst_id,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("regenerate");
    let tree_after_regen = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;
    let regen_asst_id = tree_after_regen
        .conversation()
        .active_leaf
        .expect("active leaf after regenerate");
    assert_ne!(regen_asst_id, edited_asst_id);
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id && message_id == regen_asst_id => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "regenerate must hit in-memory tree cache"
    );

    // 6. SwitchBranch (sibling delta -1) and SelectBranchNode -> 0 load_tree calls.
    handle
        .send(AppCommand::SwitchBranch {
            conversation_id: conv_id,
            message_id: regen_asst_id,
            delta: -1,
        })
        .expect("switch sibling");
    let tree_after_switch = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;
    assert_eq!(
        tree_after_switch.conversation().active_leaf,
        Some(edited_asst_id)
    );
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "switch_branch must hit in-memory tree cache"
    );

    handle
        .send(AppCommand::SelectBranchNode {
            conversation_id: conv_id,
            message_id: asst1_id,
        })
        .expect("select branch node");
    let tree_after_select_node = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;
    assert!(
        tree_after_select_node
            .current_active_path()
            .iter()
            .any(|m| m.id == asst1_id)
    );
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "select_branch_node must hit in-memory tree cache"
    );

    // 7. ForkConversation -> 0 load_tree calls.
    handle
        .send(AppCommand::ForkConversation {
            conversation_id: conv_id,
            pivot_message_id: asst1_id,
            new_title: Some("Cached Fork".into()),
        })
        .expect("fork");
    let forked_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().title == "Cached Fork" => {
            Some(*tree)
        }
        _ => None,
    })
    .await;
    let fork_id = forked_tree.conversation().id;
    assert_eq!(forked_tree.len(), 2);
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "fork_conversation must hit in-memory tree cache"
    );

    // 8. SelectConversation back and forth between original and fork -> 0 load_tree calls.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_id,
        })
        .expect("select original");
    let cached_original = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: fork_id,
        })
        .expect("select fork");
    let _cached_fork = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == fork_id => Some(*tree),
        _ => None,
    })
    .await;
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "select_conversation on cached trees must not reload SQLite"
    );

    // 9. ExportConversation -> 0 load_tree calls.
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Json,
            destination_path: "cached-export.json".into(),
        })
        .expect("export");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Export Complete" => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        store.load_tree_call_count(),
        0,
        "export_conversation on cached tree must not reload SQLite"
    );
    assert!(export_dir.path().join("cached-export.json").exists());

    // 10. Ground-truth parity check: cached tree matches fresh SQLite reload.
    let db_tree = store.load_tree(conv_id).expect("ground-truth load_tree");
    assert_eq!(store.load_tree_call_count(), 1);
    assert_eq!(
        cached_original.conversation().title,
        db_tree.conversation().title
    );
    assert_eq!(
        cached_original.conversation().active_leaf,
        db_tree.conversation().active_leaf
    );
    assert_eq!(cached_original.len(), db_tree.len());
    for db_msg in db_tree.all_messages() {
        let cached_msg = cached_original
            .get(db_msg.id)
            .expect("cached tree must contain every persisted message");
        assert_eq!(cached_msg.parent_id, db_msg.parent_id);
        assert_eq!(cached_msg.role, db_msg.role);
        assert_eq!(cached_msg.content, db_msg.content);
        assert_eq!(cached_msg.status, db_msg.status);
    }

    handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tree_cache_invalidation_on_delete_folder_delete_and_import() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store"));

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        Arc::clone(&secrets),
        test_engine_config(None),
    );
    wait_bootstrap(&mut rx).await;

    // Create a folder and a conversation inside it.
    handle
        .send(AppCommand::CreateFolder {
            name: "Work".into(),
        })
        .expect("create folder");
    let folder_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { folders, .. } => {
            folders.into_iter().find(|f| f.name == "Work").map(|f| f.id)
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Folder Chat".into()),
            folder_id: Some(folder_id),
            preset_id: None,
            request_id: None,
        })
        .expect("create conv");
    let conv_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(*tree),
        _ => None,
    })
    .await;
    let conv_id = conv_tree.conversation().id;
    assert_eq!(conv_tree.conversation().folder_id, Some(folder_id));

    // Delete the folder -> cached tree must clear folder_id without reloading SQLite.
    handle
        .send(AppCommand::DeleteFolder { folder_id })
        .expect("delete folder");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { folders, .. }
            if folders.iter().all(|f| f.id != folder_id) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_id,
        })
        .expect("reselect after folder delete");
    let reloaded = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(*tree),
        _ => None,
    })
    .await;
    assert_eq!(reloaded.conversation().folder_id, None);
    assert_eq!(store.load_tree_call_count(), 0);

    // Delete the conversation -> cache must be evicted so SelectConversation does not emit a ghost tree.
    handle
        .send(AppCommand::DeleteConversation {
            conversation_id: conv_id,
        })
        .expect("delete conv");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationDeleted { conversation_id } if conversation_id == conv_id => {
            Some(())
        }
        _ => None,
    })
    .await;

    // Import a Shale JSON conversation via AppCommand::ImportAuto.
    let tmp = tempfile::tempdir().expect("temp import dir");
    let import_path = tmp.path().join("imported.json");
    let import_conv = Conversation::new("Imported Conversation");
    let import_conv_id = import_conv.id;
    let mut import_tree = ConversationTree::new(import_conv);
    let u = Message::user(import_conv_id, None, "Hello from import");
    let u_id = import_tree.insert_message(u).expect("insert user");
    let a = Message::assistant(
        import_conv_id,
        Some(u_id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Imported reply",
        MessageStatus::Complete,
    );
    import_tree.insert_message(a).expect("insert assistant");
    let json_payload = export_conversation_json(&import_tree).expect("export json");
    std::fs::write(&import_path, json_payload).expect("write import file");

    handle
        .send(AppCommand::ImportAuto {
            source_path: import_path.to_string_lossy().into_owned(),
            expected_file: None,
        })
        .expect("import auto");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ImportCompleted { summary } if summary.conversations_imported == 1 => Some(()),
        _ => None,
    })
    .await;

    let imported_id = store
        .list_conversations()
        .expect("list convs")
        .into_iter()
        .find(|c| c.title == "Imported Conversation")
        .expect("imported conversation exists")
        .id;

    let loads_before = store.load_tree_call_count();
    // First select is a cold cache miss (+1 load_tree).
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: imported_id,
        })
        .expect("select imported cold");
    let loaded_once = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == imported_id => {
            Some(*tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(loaded_once.len(), 2);
    assert_eq!(store.load_tree_call_count(), loads_before + 1);

    // Second select is a cache hit (+0 load_tree).
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: imported_id,
        })
        .expect("select imported warm");
    let loaded_twice = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == imported_id => {
            Some(*tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(loaded_twice.len(), 2);
    assert_eq!(store.load_tree_call_count(), loads_before + 1);

    // A newer export of the same conversation adds its new turn, names the
    // conversation in the summary, and must not leave the old tree in the cache.
    let mut follow_up = Message::user(
        import_tree.conversation().id,
        import_tree.conversation().active_leaf,
        "Asked on another machine",
    );
    follow_up.created_at += chrono::Duration::seconds(5);
    import_tree.conversation_mut().updated_at = follow_up.created_at;
    import_tree
        .insert_message(follow_up)
        .expect("insert follow-up");
    let newer = export_conversation_json(&import_tree).expect("export newer json");
    std::fs::write(&import_path, newer).expect("write newer import file");
    handle
        .send(AppCommand::ImportAuto {
            source_path: import_path.to_string_lossy().into_owned(),
            expected_file: None,
        })
        .expect("import newer export");
    let summary = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ImportCompleted { summary } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(summary.conversations_imported, 0);
    assert_eq!(summary.messages_merged, 1);
    assert_eq!(summary.merged_conversations, [imported_id]);

    handle
        .send(AppCommand::SelectConversation {
            conversation_id: imported_id,
        })
        .expect("select merged");
    let merged = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == imported_id => {
            Some(*tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(merged.current_active_path().len(), 3);

    // An import can fail after some of its batches were saved, so a failure must drop
    // cached trees and refresh the sidebar as well.
    let loads_before = store.load_tree_call_count();
    std::fs::write(&import_path, "{ broken").expect("write broken import file");
    handle
        .send(AppCommand::ImportAuto {
            source_path: import_path.to_string_lossy().into_owned(),
            expected_file: None,
        })
        .expect("import broken file");
    let mut sidebar_refreshed = false;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationsLoaded { .. } => {
            sidebar_refreshed = true;
            None
        }
        CoreEvent::Notification { title, .. } if title == "Import Failed" => Some(()),
        _ => None,
    })
    .await;
    assert!(sidebar_refreshed);
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: imported_id,
        })
        .expect("select after failed import");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == imported_id => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(store.load_tree_call_count(), loads_before + 1);

    handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn immediate_followup_send_after_stream_finished_preserves_complete_status_and_full_history()
{
    let (base_url, recorded_requests) = spawn_mock_openai_server().await;
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store"));

    // Use a long stream_persist_interval so short replies are never checkpointed before
    // finalization — maximizing exposure to stale `Streaming` cache entries if finalization
    // ever emitted `StreamFinished` before updating `tree_cache`.
    let mut cfg = test_engine_config(None);
    cfg.stream_persist_interval = Duration::from_secs(30);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        Arc::clone(&secrets),
        cfg,
    );
    wait_bootstrap(&mut rx).await;
    configure_provider(&handle, &mut rx, base_url).await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Rapid Turns".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("create conversation");
    let created = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(*tree),
        _ => None,
    })
    .await;
    let conv_id = created.conversation().id;

    let mut parent_id = None;
    let mut assistant_ids = Vec::new();
    for turn in 1..=5 {
        handle
            .send(AppCommand::SendMessage {
                conversation_id: conv_id,
                parent_id,
                content: format!("User turn #{turn}"),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "gpt-4.1".into(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            })
            .expect("send turn");

        let finished_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                status: MessageStatus::Complete,
                ..
            } if conversation_id == conv_id => Some(message_id),
            _ => None,
        })
        .await;
        assistant_ids.push(finished_id);
        parent_id = Some(finished_id);
    }

    assert_eq!(
        store.load_tree_call_count(),
        0,
        "rapid back-to-back turns must stay entirely on cached tree"
    );

    // Every assistant message in SQLite must remain Complete with its full reply text
    // (never overwritten back to Cancelled by stale Streaming cache reconciliation).
    let db_tree = store.load_tree(conv_id).expect("load ground-truth tree");
    for (idx, asst_id) in assistant_ids.iter().enumerate() {
        let msg = db_tree.get(*asst_id).expect("assistant message in SQLite");
        assert_eq!(
            msg.status,
            MessageStatus::Complete,
            "turn {} assistant message must remain Complete in SQLite",
            idx + 1
        );
        assert_eq!(msg.content, format!("Assistant reply #{}", idx + 1));
    }

    // The final turn's LLM request must include all 4 prior assistant replies intact.
    let reqs = recorded_requests.lock().await;
    assert_eq!(reqs.len(), 5);
    let last_msgs = reqs[4]["messages"]
        .as_array()
        .expect("messages array on turn 5");
    for prior in 1..=4 {
        let expected = format!("Assistant reply #{prior}");
        assert!(
            last_msgs.iter().any(|m| {
                m["role"].as_str() == Some("assistant") && m["content"].as_str() == Some(&expected)
            }),
            "turn 5 prompt history missing full prior reply `{expected}`: {last_msgs:?}"
        );
    }

    handle.shutdown();
}
