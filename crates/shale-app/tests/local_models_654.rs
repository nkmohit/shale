//! End-to-end engine tests for issue #654: listing, downloading and deleting models on a
//! local Ollama server, driven by [`AppCommand`]s against a mock server.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shale_app::{CoreEventReceiver, EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, CoreEvent, LocalModelPullOutcome, LocalModelPullStage, ProviderConfig, ProviderId,
    ProviderKind,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;

const TIMEOUT: Duration = Duration::from_secs(15);

/// Mock Ollama. `tiny` installs after about a second, `stalled` stops sending at 40%, and any
/// other download never ends. The lines follow `PullModel` in Ollama's `server/images.go`.
#[derive(Default)]
struct MockOllama {
    installed: Mutex<Vec<String>>,
    requests: Mutex<Vec<String>>,
    /// The client closed the connection of an endless download.
    download_dropped: AtomicBool,
    /// Lists wait while a test holds this for writing, like on a server that does not answer.
    list_gate: RwLock<()>,
}

impl MockOllama {
    async fn start() -> (String, Arc<Self>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let mock = Arc::new(Self::default());
        let server = Arc::clone(&mock);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let server = Arc::clone(&server);
                tokio::spawn(async move { server.answer(stream).await });
            }
        });
        (base, mock)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests").clone()
    }

    async fn answer(&self, mut stream: TcpStream) {
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        let (line, body) = loop {
            let text = String::from_utf8_lossy(&request).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let expected = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if body.len() >= expected {
                    let line = head.lines().next().unwrap_or_default().to_owned();
                    break (line, body.to_owned());
                }
            }
            match stream.read(&mut buf).await {
                Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                _ => return,
            }
        };
        self.requests
            .lock()
            .expect("requests")
            .push(line.trim_end_matches(" HTTP/1.1").to_owned());
        let model = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|json| Some(json.get("model")?.as_str()?.to_owned()))
            .unwrap_or_default();

        if line.starts_with("POST /api/pull") {
            self.download(stream, &model).await;
            return;
        }
        let reply = if line.starts_with("GET /api/tags") {
            drop(self.list_gate.read().await);
            let installed = self.installed.lock().expect("installed").clone();
            let models: Vec<_> = installed
                .iter()
                .map(|name| serde_json::json!({ "name": name, "size": 1000 }))
                .collect();
            serde_json::json!({ "models": models }).to_string()
        } else if line.starts_with("GET /api/ps") {
            r#"{"models":[]}"#.to_owned()
        } else {
            // Any other request, such as a lookup of model details, gets an empty answer.
            if line.starts_with("DELETE /api/delete") {
                self.installed
                    .lock()
                    .expect("installed")
                    .retain(|name| *name != model);
            }
            "{}".to_owned()
        };
        let _ = stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}",
                    reply.len()
                )
                .as_bytes(),
            )
            .await;
    }

    async fn download(&self, mut stream: TcpStream, model: &str) {
        let head =
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"status\":\"pulling manifest\"}\n";
        if stream.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for step in 1_u64.. {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let (completed, total) = if model == "tiny" {
                (step, 100)
            } else {
                (step, if model == "stalled" { 100 } else { 1_000_000 })
            };
            if model == "stalled" && step == 40 {
                // Says nothing more until the client hangs up.
                let _ = stream.read(&mut [0u8; 1]).await;
                return;
            }
            // The ticker behind these reports stops with the file, short of its total.
            if model == "tiny" && step == 98 {
                break;
            }
            let line = format!(
                "{{\"status\":\"pulling a\",\"digest\":\"sha256:a\",\"total\":{total},\"completed\":{completed}}}\n"
            );
            if stream.write_all(line.as_bytes()).await.is_err() {
                self.download_dropped.store(true, Ordering::SeqCst);
                return;
            }
        }
        let _ = stream
            .write_all(
                b"{\"status\":\"pulling b\",\"digest\":\"sha256:b\",\"total\":20}\n\
                  {\"status\":\"verifying sha256 digest\"}\n{\"status\":\"writing manifest\"}\n",
            )
            .await;
        self.installed
            .lock()
            .expect("installed")
            .push(model.to_owned());
        let _ = stream.write_all(b"{\"status\":\"success\"}\n").await;
    }
}

async fn next_event<T>(
    rx: &mut CoreEventReceiver,
    mut pick: impl FnMut(CoreEvent) -> Option<T>,
) -> T {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Some(found) = pick(rx.recv().await.expect("engine is running")) {
                return found;
            }
        }
    })
    .await
    .expect("event in time")
}

/// Points the Ollama provider at `base_url` and returns its ID.
async fn use_ollama_at(
    handle: &EngineHandle,
    rx: &mut CoreEventReceiver,
    base_url: &str,
) -> ProviderId {
    let config = ProviderConfig::for_kind(ProviderKind::Ollama);
    save_address(handle, rx, config, base_url).await
}

async fn save_address(
    handle: &EngineHandle,
    rx: &mut CoreEventReceiver,
    mut config: ProviderConfig,
    base_url: &str,
) -> ProviderId {
    config.base_url = base_url.to_owned();
    handle
        .send(AppCommand::SaveProviderConfig { config })
        .expect("send");
    next_event(rx, |event| match event {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|config| config.base_url == base_url)
            .map(|config| config.id),
        _ => None,
    })
    .await
}

async fn start_engine() -> (EngineHandle, CoreEventReceiver) {
    let secrets = Arc::new(MemorySecretStore::new());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::new(Store::open_in_memory(secrets.clone()).expect("store")),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut got_prefs = false;
    tokio::time::timeout(TIMEOUT, async {
        while !(got_convs && got_providers && got_cost && got_prefs) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::PreferencesLoaded { .. } => got_prefs = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
    (handle, rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_is_downloaded_offered_and_deleted() {
    let (base, mock) = MockOllama::start().await;
    let (handle, mut rx) = start_engine().await;
    let provider_id = use_ollama_at(&handle, &mut rx, &base).await;
    assert_eq!(mock.requests(), Vec::<String>::new(), "nothing by itself");

    let started = tokio::time::Instant::now();
    handle
        .send(AppCommand::PullLocalModel {
            provider_id,
            base_url: base.clone(),
            model: "tiny".into(),
        })
        .expect("send");
    let mut progress_events = 0;
    let outcome = next_event(&mut rx, |event| match event {
        CoreEvent::LocalModelPullProgressed { .. } => {
            progress_events += 1;
            None
        }
        CoreEvent::LocalModelPullEnded { outcome, .. } => Some(outcome),
        _ => None,
    })
    .await;
    assert_eq!(outcome, LocalModelPullOutcome::Completed);
    // The server sent about 100 reports. At most four per second may reach the windows.
    let most = started.elapsed().as_millis() / 250 + 1;
    assert!(
        progress_events > 1 && progress_events <= most,
        "{progress_events} progress events, at most {most} expected"
    );

    // The model picker is updated without a restart, then the list in Settings.
    let offered = next_event(&mut rx, |event| match event {
        CoreEvent::ModelsUpdated {
            provider_id: Some(id),
            models,
            ..
        } if id == provider_id => Some(models),
        _ => None,
    })
    .await;
    assert_eq!(offered.len(), 1);
    assert_eq!(offered[0].id, "tiny");
    let listed = |event| match event {
        CoreEvent::LocalModelsListed { models, .. } => Some(models),
        _ => None,
    };
    let models = next_event(&mut rx, listed).await;
    assert_eq!(models[0].name, "tiny");
    assert_eq!(models[0].size_bytes, Some(1000));

    handle
        .send(AppCommand::DeleteLocalModel {
            provider_id,
            base_url: base.clone(),
            model: "tiny".into(),
        })
        .expect("send");
    assert_eq!(next_event(&mut rx, listed).await, Vec::new());
    assert!(mock.requests().contains(&"DELETE /api/delete".to_owned()));
    handle.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_a_download_closes_its_connection() {
    let (base, mock) = MockOllama::start().await;
    let (handle, mut rx) = start_engine().await;
    let provider_id = use_ollama_at(&handle, &mut rx, &base).await;
    handle
        .send(AppCommand::PullLocalModel {
            provider_id,
            base_url: base.clone(),
            model: "endless".into(),
        })
        .expect("send");
    next_event(&mut rx, |event| match event {
        CoreEvent::LocalModelPullProgressed { progress, .. } => {
            (progress.stage == LocalModelPullStage::Downloading).then_some(())
        }
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::StopLocalModelPull { provider_id })
        .expect("send");
    let outcome = next_event(&mut rx, |event| match event {
        CoreEvent::LocalModelPullEnded { outcome, .. } => Some(outcome),
        _ => None,
    })
    .await;
    assert_eq!(outcome, LocalModelPullOutcome::Stopped);
    tokio::time::timeout(TIMEOUT, async {
        while !mock.download_dropped.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the server sees the closed connection");
    assert_eq!(mock.requests(), ["POST /api/pull"], "it does not resume");
    handle.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_window_sees_a_download_that_stands_still() {
    let (base, _mock) = MockOllama::start().await;
    let (handle, mut rx) = start_engine().await;
    let provider_id = use_ollama_at(&handle, &mut rx, &base).await;
    handle
        .send(AppCommand::PullLocalModel {
            provider_id,
            base_url: base.clone(),
            model: "stalled".into(),
        })
        .expect("send");
    let progress = |event| match event {
        CoreEvent::LocalModelPullProgressed {
            model, progress, ..
        } => Some((model, progress.completed_bytes)),
        CoreEvent::LocalModelPullEnded { outcome, .. } => {
            panic!("download ended unexpectedly: {outcome:?}")
        }
        _ => None,
    };
    // Nothing is sent after this one, because nothing changes any more.
    while next_event(&mut rx, progress).await.1 < 39 {}

    // A window sends this when it opens.
    handle.send(AppCommand::SyncWindowState).expect("send");
    assert_eq!(
        next_event(&mut rx, progress).await,
        ("stalled".to_owned(), 39)
    );
    // `ConversationsLoaded` is emitted strictly after `resend_local_model_pulls` in the same
    // task; `PresetsUpdated` runs on a separate lane and can arrive before the progress event.
    let synced = |event| matches!(event, CoreEvent::ConversationsLoaded { .. }).then_some(());
    next_event(&mut rx, synced).await;

    // Once the download has ended, there is nothing left to repeat.
    handle
        .send(AppCommand::StopLocalModelPull { provider_id })
        .expect("send");
    next_event(&mut rx, |event| {
        matches!(event, CoreEvent::LocalModelPullEnded { .. }).then_some(())
    })
    .await;
    handle.send(AppCommand::SyncWindowState).expect("send");
    let repeated = next_event(&mut rx, |event| match event {
        CoreEvent::LocalModelPullProgressed { .. } => Some(true),
        // Emitted strictly after `resend_local_model_pulls` in the same task.
        CoreEvent::ConversationsLoaded { .. } => Some(false),
        _ => None,
    })
    .await;
    assert!(!repeated);
    handle.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_server_is_refused() {
    let base = "https://ollama.com".to_owned();
    let (handle, mut rx) = start_engine().await;
    let provider_id = use_ollama_at(&handle, &mut rx, &base).await;
    handle
        .send(AppCommand::ListLocalModels { provider_id })
        .expect("send");
    let error = next_event(&mut rx, |event| match event {
        CoreEvent::LocalModelsListFailed { error, .. } => Some(error),
        _ => None,
    })
    .await;
    assert!(error.contains("your local network"), "{error}");

    handle
        .send(AppCommand::PullLocalModel {
            provider_id,
            base_url: base.clone(),
            model: "tiny".into(),
        })
        .expect("send");
    let outcome = next_event(&mut rx, |event| match event {
        CoreEvent::LocalModelPullEnded { outcome, .. } => Some(outcome),
        _ => None,
    })
    .await;
    assert!(
        matches!(&outcome, LocalModelPullOutcome::Failed { error } if error.contains("your local network")),
        "{outcome:?}"
    );
    handle.shutdown_and_wait().await;
}

/// Two Ollama servers have the same model. The user agrees to delete it from the first one, but
/// the card gets the address of the second one before the engine has sent anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_sent_to_a_server_that_the_user_did_not_see() {
    let (old_base, old) = MockOllama::start().await;
    let (new_base, new) = MockOllama::start().await;
    for mock in [&old, &new] {
        mock.installed
            .lock()
            .expect("installed")
            .push("tiny".into());
    }
    let (handle, mut rx) = start_engine().await;
    let config = ProviderConfig::for_kind(ProviderKind::Ollama);
    let provider_id = save_address(&handle, &mut rx, config.clone(), &old_base).await;
    let delete_at = |base_url: &str| {
        handle
            .send(AppCommand::DeleteLocalModel {
                provider_id,
                base_url: base_url.to_owned(),
                model: "tiny".into(),
            })
            .expect("send");
    };
    let refusal = |event| match event {
        CoreEvent::Notification { title, message, .. } if title == "Model Not Deleted" => {
            Some(message)
        }
        _ => None,
    };

    // The delete waits behind a list that the server does not answer yet.
    let unanswered = old.list_gate.write().await;
    handle
        .send(AppCommand::ListLocalModels { provider_id })
        .expect("send");
    tokio::time::timeout(TIMEOUT, async {
        while old.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the list is requested");
    delete_at(&old_base);
    save_address(&handle, &mut rx, config, &new_base).await;
    drop(unanswered);
    let message = next_event(&mut rx, refusal).await;
    assert!(message.contains("address"), "{message}");

    // Another window that has not noticed the new address yet sends the old one.
    delete_at(&old_base);
    let message = next_event(&mut rx, refusal).await;
    assert!(message.contains("address"), "{message}");
    handle
        .send(AppCommand::PullLocalModel {
            provider_id,
            base_url: old_base.clone(),
            model: "tiny".into(),
        })
        .expect("send");
    let outcome = next_event(&mut rx, |event| match event {
        CoreEvent::LocalModelPullEnded { outcome, .. } => Some(outcome),
        _ => None,
    })
    .await;
    assert!(
        matches!(&outcome, LocalModelPullOutcome::Failed { error } if error.contains("address")),
        "{outcome:?}"
    );
    for mock in [&old, &new] {
        let requests = mock.requests();
        assert!(
            requests.iter().all(|request| request.starts_with("GET ")),
            "{requests:?}"
        );
    }

    // The same address in another spelling is no change.
    delete_at(&format!("{new_base}/v1/"));
    next_event(&mut rx, |event| {
        matches!(event, CoreEvent::Notification { title, .. } if title == "Model Deleted")
            .then_some(())
    })
    .await;
    assert!(new.requests().contains(&"DELETE /api/delete".to_owned()));
    assert!(!old.requests().contains(&"DELETE /api/delete".to_owned()));
    handle.shutdown_and_wait().await;
}
