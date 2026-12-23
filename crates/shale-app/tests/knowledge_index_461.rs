//! Regression tests for issue #461: folder toggles and removals must not wait
//! behind a long index run, which itself reports progress and can be cancelled.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, AppPreferences, CoreEvent, KnowledgeEmbeddingConfig, NotificationLevel,
};
use shale_store::{MemorySecretStore, Store};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;

const TIMEOUT: Duration = Duration::from_secs(20);
const FILES: usize = 40;
/// Requests answered before the run stalls: past the first committed batch of
/// 32 documents, short of the whole folder. Each file is one request.
const ANSWERED: usize = 35;

async fn recv_until<F, T>(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> T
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

/// Mock `/v1/embeddings` server that answers one request per permit in `gate`
/// and leaves the others hanging, so a test can hold an index run mid-flight.
/// `received` counts every request that arrived, answered or not.
async fn spawn_gated_embedding_server(
    gate: Arc<Semaphore>,
    received: Arc<AtomicUsize>,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let gate = Arc::clone(&gate);
            let received = Arc::clone(&received);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
                let header_end = loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };

                let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                let content_len: usize = headers_str
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);

                while buf.len() < header_end + content_len {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }

                let body_bytes = &buf[header_end..buf.len().min(header_end + content_len)];
                let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or_default();
                let inputs = parsed
                    .get("input")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);

                received.fetch_add(1, Ordering::SeqCst);
                let Ok(permit) = gate.acquire().await else {
                    return;
                };
                permit.forget();

                let data: Vec<Value> = (0..inputs)
                    .map(|idx| json!({"object": "embedding", "index": idx, "embedding": [1.0, 0.5, 0.25]}))
                    .collect();
                let resp_body = serde_json::to_vec(&json!({
                    "object": "list",
                    "data": data
                }))
                .unwrap_or_default();
                let resp_head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(resp_head.as_bytes()).await;
                let _ = stream.write_all(&resp_body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}/v1"), handle)
}

struct Fixture {
    _dir: TempDir,
    store: Arc<Store>,
    handle: EngineHandle,
    rx: mpsc::UnboundedReceiver<CoreEvent>,
    gate: Arc<Semaphore>,
    server: JoinHandle<()>,
    folder_id: String,
}

fn write_docs(root: &Path) {
    fs::create_dir_all(root).expect("mkdir");
    for i in 0..FILES {
        fs::write(
            root.join(format!("doc_{i:02}.md")),
            format!("Zirconium reactor manual, section {i}.\n"),
        )
        .expect("write doc");
    }
}

/// Adds a folder and returns once its index is stalled on the embedding server
/// with exactly `ANSWERED` files processed.
async fn start_stalled_index() -> Fixture {
    let dir = TempDir::new().expect("tempdir");
    let docs = dir.path().join("docs");
    write_docs(&docs);
    let gate = Arc::new(Semaphore::new(ANSWERED));
    let received = Arc::new(AtomicUsize::new(0));
    let (endpoint_url, server) =
        spawn_gated_embedding_server(Arc::clone(&gate), Arc::clone(&received)).await;

    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(
        Store::open(dir.path().join("shale.db"), Arc::clone(&secrets)).expect("open store"),
    );
    store
        .set_setting_json(
            "ui.preferences.v1",
            &AppPreferences {
                knowledge_embeddings: KnowledgeEmbeddingConfig {
                    enabled: true,
                    endpoint_url,
                    model: "mock-embed".into(),
                },
                ..AppPreferences::default()
            },
        )
        .expect("save preferences");
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );

    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: docs.to_string_lossy().into_owned(),
        })
        .expect("send add");
    let folder_id = recv_until(&mut rx, TIMEOUT, |ev| match ev {
        CoreEvent::KnowledgeIndexProgress {
            folder_id, total, ..
        } if total == FILES => Some(folder_id),
        _ => None,
    })
    .await;
    tokio::time::timeout(TIMEOUT, async {
        // The next file is only sent once the last answered one was processed.
        while received.load(Ordering::SeqCst) <= ANSWERED {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("index never reached the stalled request");

    Fixture {
        _dir: dir,
        store,
        handle,
        rx,
        gate,
        server,
        folder_id,
    }
}

#[tokio::test]
async fn toggle_applies_during_index_and_cancel_leaves_a_consistent_resumable_index() {
    let mut f = start_stalled_index().await;
    let hits = |store: &Store| {
        store
            .query_knowledge(None, "zirconium reactor manual", 5)
            .expect("query")
            .passages
            .len()
    };
    assert!(
        hits(&f.store) > 0,
        "the first batch should be searchable before the run ends"
    );

    // Toggle takes effect while the index is still stalled.
    f.handle
        .send(AppCommand::ToggleKnowledgeFolder {
            folder_id: f.folder_id.clone(),
            enabled: false,
        })
        .expect("send toggle");
    recv_until(&mut f.rx, TIMEOUT, |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders } if folders.iter().all(|x| !x.enabled) => {
            Some(())
        }
        CoreEvent::KnowledgeFolderIndexed { .. } | CoreEvent::KnowledgeIndexEnded { .. } => {
            panic!("the index ended before the toggle was applied")
        }
        _ => None,
    })
    .await;
    assert_eq!(hits(&f.store), 0, "a disabled folder must not be retrieved");

    // Cancel ends the run although the embedding request never returns.
    f.handle
        .send(AppCommand::CancelKnowledgeIndex {
            folder_id: f.folder_id.clone(),
        })
        .expect("send cancel");
    recv_until(&mut f.rx, TIMEOUT, |ev| match ev {
        CoreEvent::KnowledgeIndexEnded { .. } => Some(()),
        _ => None,
    })
    .await;
    let summary = recv_until(&mut f.rx, TIMEOUT, |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { mut folders } => folders.pop(),
        CoreEvent::KnowledgeFolderIndexed { .. } => panic!("cancelled run reported completion"),
        CoreEvent::KnowledgeIndexProgress { .. } => panic!("progress after the run ended"),
        _ => None,
    })
    .await;
    assert!(!summary.enabled);
    assert_eq!(summary.doc_count, ANSWERED as u64);
    assert_eq!(summary.chunk_count, ANSWERED as u64);
    assert_eq!(summary.last_indexed_at, None);
    assert_eq!(
        f.store
            .list_indexed_files("", 200)
            .expect("list files")
            .len(),
        ANSWERED
    );

    // A reindex picks up only the files the cancelled run did not reach.
    f.gate.add_permits(FILES);
    f.handle
        .send(AppCommand::ReindexKnowledgeFolder {
            folder_id: f.folder_id.clone(),
        })
        .expect("send reindex");
    let files_indexed = recv_until(&mut f.rx, TIMEOUT, |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed { files_indexed, .. } => Some(files_indexed),
        _ => None,
    })
    .await;
    assert_eq!(files_indexed, FILES - ANSWERED);
    let folder = f
        .store
        .get_knowledge_folder(&f.folder_id)
        .expect("get folder");
    assert_eq!(folder.doc_count, FILES as u64);
    assert!(!folder.enabled, "indexing must not re-enable the folder");

    f.handle.shutdown_and_wait().await;
    f.server.abort();
}

#[tokio::test]
async fn removing_a_folder_stops_its_index_without_an_error() {
    let mut f = start_stalled_index().await;
    f.handle
        .send(AppCommand::RemoveKnowledgeFolder {
            folder_id: f.folder_id.clone(),
        })
        .expect("send remove");

    // The first `KnowledgeIndexEnded` comes from the cancellation, the second
    // from the job itself once its worker has stopped.
    let mut ended = 0;
    let mut removed = false;
    recv_until(&mut f.rx, TIMEOUT, |ev| {
        match ev {
            CoreEvent::KnowledgeIndexEnded { .. } => ended += 1,
            CoreEvent::KnowledgeFoldersUpdated { folders } => removed = folders.is_empty(),
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                title,
                message,
            } => panic!("unexpected error notification: {title}: {message}"),
            _ => {}
        }
        (ended >= 2 && removed).then_some(())
    })
    .await;
    assert!(
        f.store
            .list_knowledge_folders()
            .expect("list folders")
            .is_empty()
    );
    assert!(
        f.store
            .list_indexed_files("", 200)
            .expect("list files")
            .is_empty()
    );

    f.handle.shutdown_and_wait().await;
    f.server.abort();
}
