//! Lists, downloads and deletes models on the user's own Ollama or LM Studio server.
//!
//! Only documented endpoints are used:
//!
//! - Ollama: `GET /api/tags`, `GET /api/ps`, `POST /api/pull`, `DELETE /api/delete`
//!   (<https://github.com/ollama/ollama/blob/main/docs/api.md>).
//! - LM Studio 0.4.0 or newer: `GET /api/v1/models`, `POST /api/v1/models/download`,
//!   `GET /api/v1/models/download/status/:job_id`
//!   (<https://lmstudio.ai/docs/developer/rest>). It has no endpoint to stop a download
//!   or to delete a model.
//!
//! Neither server reports free disk space, or a model's size before its download starts.

use std::collections::HashMap;
use std::time::Duration;

use futures::StreamExt as _;
use reqwest::header::{AUTHORIZATION, HeaderMap};
use serde_json::{Value, json};
use shale_core::local_models::{InstalledLocalModel, LocalModelPullProgress, LocalModelPullStage};
use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};
use thiserror::Error;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{ProviderError, extract_error_message, redact, truncate_message};
use crate::http::{
    DEFAULT_IDLE_TIMEOUT, HardenedClient, HardenedRequest, HostClass, HttpClientPool, ReqCtx,
    byte_stream, get_json, join_url, send_request, sensitive_header, validate_base_url,
};

/// Longest accepted model name. Hugging Face links are the longest names in use.
const MAX_MODEL_NAME_BYTES: usize = 512;
/// Longest accepted line of Ollama's download progress.
const MAX_PROGRESS_LINE_BYTES: usize = 1024 * 1024;
/// How often LM Studio is asked about a download.
const LM_STUDIO_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// First wait before resuming a download after a lost connection. It doubles every time.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);
/// Attempts in a row without any new data before a download is given up (about 4 minutes).
const MAX_RECONNECTS: u32 = 12;

/// Failure while managing the models of a local server. Messages carry no secrets.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LocalModelError {
    /// The configured server is not on this computer or the local network.
    #[error(
        "{0} models can only be managed on this computer or your local network. The base URL of this provider points to another server."
    )]
    NotLocal(&'static str),
    /// The provider is not a local runtime with model management.
    #[error("{0} does not let other apps manage its models.")]
    UnsupportedProvider(&'static str),
    /// The typed model name cannot be downloaded.
    #[error("{0}")]
    InvalidName(&'static str),
    /// The server has no such model.
    #[error("{server} has no model named \"{model}\".")]
    NotFound { server: &'static str, model: String },
    /// LM Studio is too old for its v1 REST API.
    #[error("This needs LM Studio 0.4.0 or newer.")]
    LmStudioTooOld,
    /// LM Studio offers no way to delete a model.
    #[error("LM Studio does not let other apps delete models. Delete it in LM Studio itself.")]
    DeleteInLmStudio,
    /// The server reported that the download failed.
    #[error("{server}: {message}")]
    Server {
        server: &'static str,
        message: String,
    },
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

impl LocalModelError {
    fn is_transient(&self) -> bool {
        matches!(self, Self::Provider(err) if err.is_transient())
    }
}

/// Manages the models of one local server.
#[derive(Debug)]
pub struct LocalModelClient {
    kind: ProviderKind,
    /// Server root without an API path.
    root: String,
    headers: HeaderMap,
    api_key: Option<SecretKey>,
    stream_client: HardenedClient,
    meta_client: HardenedClient,
    /// Longest silence of Ollama while it still downloads.
    idle_timeout: Duration,
    reconnect_delay: Duration,
    poll_interval: Duration,
}

impl LocalModelClient {
    /// Builds a client for the server in `config`.
    ///
    /// # Errors
    /// Returns [`LocalModelError::NotLocal`] unless the server is on this computer or the
    /// local network, and [`LocalModelError::UnsupportedProvider`] for other providers.
    pub fn new(
        config: &ProviderConfig,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
    ) -> Result<Self, LocalModelError> {
        let kind = config.kind;
        if !kind.is_local() {
            return Err(LocalModelError::UnsupportedProvider(kind.display_name()));
        }
        let base = validate_base_url(kind, &config.base_url, api_key.is_some())?;
        if base.host_class == HostClass::Public {
            return Err(LocalModelError::NotLocal(kind.display_name()));
        }
        // The DNS policy also refuses a local-looking name that resolves to a public address.
        let (stream_client, meta_client) =
            pool.get_or_build(base.bypass_proxy(), base.dns_policy(kind))?;
        let mut headers = HeaderMap::new();
        if let Some(key) = &api_key {
            headers.insert(
                AUTHORIZATION,
                sensitive_header("Bearer ", key, kind.display_name())?,
            );
        }
        Ok(Self {
            kind,
            root: server_root(&base.url).to_owned(),
            headers,
            api_key,
            stream_client,
            meta_client,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            reconnect_delay: RECONNECT_DELAY,
            poll_interval: LM_STUDIO_POLL_INTERVAL,
        })
    }

    /// Lists the installed models, sorted by name.
    ///
    /// # Errors
    /// Fails when the server cannot be reached or does not offer the listing.
    pub async fn list(&self) -> Result<Vec<InstalledLocalModel>, LocalModelError> {
        let mut models = if self.kind == ProviderKind::Ollama {
            let tags = self.get("api/tags").await?;
            // A missing `/api/ps` only means that nobody knows what is loaded.
            let loaded = self.get("api/ps").await.ok();
            parse_ollama_models(&tags, loaded.as_ref())
        } else {
            let listed = self.get("api/v1/models").await.map_err(|err| match err {
                LocalModelError::Provider(ProviderError::Http { status: 404, .. }) => {
                    LocalModelError::LmStudioTooOld
                }
                other => other,
            })?;
            parse_lm_studio_models(&listed)
        };
        models.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(models)
    }

    /// Deletes an installed model.
    ///
    /// # Errors
    /// Returns [`LocalModelError::DeleteInLmStudio`] for LM Studio, and otherwise fails when
    /// the server does not have the model or cannot be reached.
    pub async fn delete(&self, model: &str) -> Result<(), LocalModelError> {
        if self.kind != ProviderKind::Ollama {
            return Err(LocalModelError::DeleteInLmStudio);
        }
        let url = join_url(&self.root, "api/delete");
        let body = json!({ "model": model });
        let make = || self.prepare(self.meta_client.delete(&url)).json(&body);
        match send_request(make, &self.context(), &CancellationToken::new(), None).await {
            Ok(_) => Ok(()),
            Err(ProviderError::Http { status: 404, .. }) => Err(self.not_found(model)),
            Err(err) => Err(err.into()),
        }
    }

    /// Downloads a model and reports into `progress` until it is installed.
    ///
    /// Goes on by itself after a lost connection. Dropping the future stops an Ollama
    /// download. Ollama goes on from the finished part at the next attempt, unless it has
    /// removed that part by then (it cleans up when it starts). LM Studio downloads in
    /// its own app and offers no way to stop it, so there it only stops the reports.
    ///
    /// # Errors
    /// Fails when the name is not accepted, the server reports an error, or the connection
    /// stays lost.
    pub async fn pull(
        &self,
        model: &str,
        progress: &watch::Sender<LocalModelPullProgress>,
    ) -> Result<(), LocalModelError> {
        let model = self.check_name(model)?;
        if self.kind == ProviderKind::Ollama {
            self.pull_with_ollama(model, progress).await
        } else {
            self.pull_with_lm_studio(model, progress).await
        }
    }

    fn check_name<'a>(&self, raw: &'a str) -> Result<&'a str, LocalModelError> {
        let name = raw.trim();
        if name.is_empty() {
            return Err(LocalModelError::InvalidName("Enter a model name."));
        }
        if name.len() > MAX_MODEL_NAME_BYTES
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(LocalModelError::InvalidName(
                "A model name has no spaces and at most 512 characters.",
            ));
        }
        if self.kind == ProviderKind::Ollama && is_ollama_cloud_name(name) {
            return Err(LocalModelError::InvalidName(
                "This model runs on Ollama's servers, not on your computer. Add it in Ollama itself.",
            ));
        }
        Ok(name)
    }

    async fn pull_with_ollama(
        &self,
        model: &str,
        progress: &watch::Sender<LocalModelPullProgress>,
    ) -> Result<(), LocalModelError> {
        let mut download = OllamaDownload::default();
        let mut reconnects = 0;
        loop {
            let err = match self
                .follow_ollama_pull(model, &mut download, progress)
                .await
            {
                Ok(()) => return Ok(()),
                Err(err) => err,
            };
            if !download.can_resume(&err) {
                return Err(err);
            }
            if std::mem::take(&mut download.advanced) {
                reconnects = 0;
            }
            // Ollama keeps the finished part, so asking again goes on from there.
            self.wait_to_reconnect(&mut reconnects, err, progress)
                .await?;
        }
    }

    /// Sends one `/api/pull` request and follows it to the end of its reports.
    async fn follow_ollama_pull(
        &self,
        model: &str,
        download: &mut OllamaDownload,
        progress: &watch::Sender<LocalModelPullProgress>,
    ) -> Result<(), LocalModelError> {
        let url = join_url(&self.root, "api/pull");
        let body = json!({ "model": model, "stream": true });
        let resp = send_request(
            || self.prepare(self.stream_client.post(&url)).json(&body),
            &self.context(),
            &CancellationToken::new(),
            Some(DEFAULT_IDLE_TIMEOUT),
        )
        .await?;
        download.reached_server = true;
        download.stage = LocalModelPullStage::Preparing;

        let mut bytes = byte_stream(resp, self.label(), self.api_key.clone());
        let mut lines = LineBuffer::default();
        loop {
            let chunk = if download.stage == LocalModelPullStage::Finishing {
                // Ollama says nothing while it checks a file, which can take minutes on a slow
                // disk. Hanging up and asking again would make it skip that check, so only the
                // end of the connection counts. TCP keepalive notices a server that is gone.
                bytes.next().await
            } else {
                tokio::time::timeout(self.idle_timeout, bytes.next())
                    .await
                    .map_err(|_| {
                        ProviderError::Network(format!(
                            "{}: no data received for {}s",
                            self.label(),
                            self.idle_timeout.as_secs()
                        ))
                    })?
            }
            .transpose()?;
            let ended = chunk.is_none();
            match chunk {
                Some(chunk) => lines.push(&chunk),
                None => lines.push(b"\n"),
            }
            while let Some(line) = lines.next_line() {
                if self.apply_ollama_line(model, &line, download, progress)? {
                    return Ok(());
                }
            }
            if lines.pending.len() > MAX_PROGRESS_LINE_BYTES {
                return Err(self.protocol_error("a progress line is too long"));
            }
            if ended {
                return Err(ProviderError::Truncated(format!(
                    "{}: the connection closed before the download was complete",
                    self.label()
                ))
                .into());
            }
        }
    }

    /// Applies one line of `/api/pull`. Returns `true` when the model is installed.
    fn apply_ollama_line(
        &self,
        model: &str,
        line: &[u8],
        download: &mut OllamaDownload,
        progress: &watch::Sender<LocalModelPullProgress>,
    ) -> Result<bool, LocalModelError> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(false);
        }
        let report: Value = serde_json::from_slice(line)
            .map_err(|_| self.protocol_error("a progress line is not JSON"))?;
        if let Some(message) = report.get("error").and_then(Value::as_str) {
            // Ollama has already answered 200 when its library turns out not to know the name.
            if message.contains("file does not exist") {
                return Err(self.not_found(model));
            }
            return Err(self.server_error(message));
        }
        if report.get("status").and_then(Value::as_str) == Some("success") {
            return Ok(true);
        }
        publish(progress, download.apply(&report));
        Ok(false)
    }

    async fn pull_with_lm_studio(
        &self,
        model: &str,
        progress: &watch::Sender<LocalModelPullProgress>,
    ) -> Result<(), LocalModelError> {
        let url = join_url(&self.root, "api/v1/models/download");
        let body = json!({ "model": model });
        let mut job = self
            .json(|| self.prepare(self.meta_client.post(&url)).json(&body))
            .await?;
        let mut status_path = None;
        let mut reconnects = 0;
        loop {
            let stage = match job.get("status").and_then(Value::as_str) {
                Some("completed" | "already_downloaded") => return Ok(()),
                Some("downloading") => LocalModelPullStage::Downloading,
                Some("paused") => LocalModelPullStage::Paused,
                Some("failed") => {
                    return Err(self.server_error("the download failed. LM Studio shows why."));
                }
                _ => return Err(self.protocol_error("unknown download status")),
            };
            let known = *progress.borrow();
            let bytes = |key: &str| job.get(key).and_then(Value::as_u64);
            publish(
                progress,
                LocalModelPullProgress {
                    stage,
                    completed_bytes: bytes("downloaded_bytes").unwrap_or(known.completed_bytes),
                    total_bytes: bytes("total_size_bytes").or(known.total_bytes),
                },
            );

            if status_path.is_none() {
                let id = job
                    .get("job_id")
                    .and_then(Value::as_str)
                    .filter(|id| is_plain_job_id(id))
                    .ok_or_else(|| self.protocol_error("no usable download job"))?;
                status_path = Some(format!("api/v1/models/download/status/{id}"));
            }
            let path = status_path.as_deref().unwrap_or_default();
            tokio::time::sleep(self.poll_interval).await;
            job = loop {
                match self.get(path).await {
                    Ok(job) => {
                        reconnects = 0;
                        break job;
                    }
                    Err(err) if err.is_transient() => {
                        self.wait_to_reconnect(&mut reconnects, err, progress)
                            .await?;
                    }
                    Err(err) => return Err(err),
                }
            };
        }
    }

    /// Waits before another attempt, or returns `err` once there have been too many.
    async fn wait_to_reconnect(
        &self,
        reconnects: &mut u32,
        err: LocalModelError,
        progress: &watch::Sender<LocalModelPullProgress>,
    ) -> Result<(), LocalModelError> {
        if *reconnects >= MAX_RECONNECTS {
            return Err(err);
        }
        tracing::debug!(error = %err, attempt = *reconnects, "model download lost its connection");
        let known = *progress.borrow();
        publish(
            progress,
            LocalModelPullProgress {
                stage: LocalModelPullStage::Reconnecting,
                ..known
            },
        );
        let delay = self
            .reconnect_delay
            .saturating_mul(1 << *reconnects)
            .min(MAX_RECONNECT_DELAY);
        *reconnects += 1;
        tokio::time::sleep(delay).await;
        Ok(())
    }

    async fn get(&self, path: &str) -> Result<Value, LocalModelError> {
        let url = join_url(&self.root, path);
        self.json(|| self.prepare(self.meta_client.get(&url))).await
    }

    async fn json(&self, make: impl Fn() -> HardenedRequest) -> Result<Value, LocalModelError> {
        let value = get_json(make, &self.context()).await?;
        // LM Studio can answer 200 with an error, such as for an endpoint it does not know.
        if value.get("error").is_some_and(|error| !error.is_null()) {
            let message = extract_error_message(&value.to_string()).unwrap_or_default();
            if self.kind == ProviderKind::LmStudio && message.contains("Unexpected endpoint") {
                return Err(LocalModelError::LmStudioTooOld);
            }
            return Err(self.server_error(&message));
        }
        Ok(value)
    }

    fn prepare(&self, request: HardenedRequest) -> HardenedRequest {
        request.headers(self.headers.clone())
    }

    fn label(&self) -> &'static str {
        self.kind.display_name()
    }

    fn context(&self) -> ReqCtx<'_> {
        ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
        }
    }

    fn not_found(&self, model: &str) -> LocalModelError {
        LocalModelError::NotFound {
            server: self.label(),
            model: model.to_owned(),
        }
    }

    fn server_error(&self, message: &str) -> LocalModelError {
        LocalModelError::Server {
            server: self.label(),
            message: truncate_message(&redact(message, self.api_key.as_ref())),
        }
    }

    fn protocol_error(&self, what: &str) -> LocalModelError {
        ProviderError::Protocol(format!("{}: {what}", self.label())).into()
    }
}

/// Publishes `next` and wakes the reader only if something changed.
fn publish(progress: &watch::Sender<LocalModelPullProgress>, next: LocalModelPullProgress) {
    progress.send_if_modified(|current| {
        let changed = *current != next;
        *current = next;
        changed
    });
}

/// Strips the API path that a base URL may carry (`/v1`, `/api/v1`).
fn server_root(base_url: &str) -> &str {
    let base = base_url.trim_end_matches('/');
    let base = base
        .strip_suffix("/api/v1")
        .or_else(|| base.strip_suffix("/v1"))
        .unwrap_or(base);
    base.trim_end_matches('/')
}

/// Whether two base URLs lead to the same server. They are compared as parsed URLs, so the case
/// of the host, a default port, a slash at the end and the API path make no difference.
/// `localhost` and `127.0.0.1` do: they can be two servers.
#[must_use]
pub fn is_same_server(a: &str, b: &str) -> bool {
    let parse = |url: &str| Url::parse(server_root(url.trim())).ok();
    parse(a).is_some_and(|a| parse(b) == Some(a))
}

/// Whether Ollama would run `name` on its own servers (`gpt-oss:cloud`, `x:120b-cloud`).
fn is_ollama_cloud_name(name: &str) -> bool {
    name.rsplit_once(':').is_some_and(|(_, tag)| {
        let tag = tag.to_ascii_lowercase();
        tag == "cloud" || tag.ends_with("-cloud")
    })
}

/// Whether an ID can go into a URL path as it is.
fn is_plain_job_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn array<'a>(json: &'a Value, key: &str) -> &'a [Value] {
    json.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn ollama_model_name(entry: &Value) -> Option<&str> {
    entry
        .get("name")
        .or_else(|| entry.get("model"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

/// Reads `/api/tags`, and `/api/ps` for what is loaded. Unlike the model picker's listing
/// this keeps embedding models, because they take up space too.
fn parse_ollama_models(tags: &Value, loaded: Option<&Value>) -> Vec<InstalledLocalModel> {
    let loaded: Option<Vec<&str>> = loaded.map(|ps| {
        array(ps, "models")
            .iter()
            .filter_map(ollama_model_name)
            .collect()
    });
    array(tags, "models")
        .iter()
        .filter_map(|entry| {
            let name = ollama_model_name(entry)?;
            Some(InstalledLocalModel {
                name: name.to_owned(),
                size_bytes: entry.get("size").and_then(Value::as_u64),
                in_use: loaded.as_ref().map(|names| names.contains(&name)),
                hosted: entry
                    .get("remote_host")
                    .and_then(Value::as_str)
                    .is_some_and(|host| !host.is_empty()),
            })
        })
        .collect()
}

fn parse_lm_studio_models(listed: &Value) -> Vec<InstalledLocalModel> {
    array(listed, "models")
        .iter()
        .filter_map(|entry| {
            let name = entry.get("key").and_then(Value::as_str)?;
            Some(InstalledLocalModel {
                name: name.to_owned(),
                size_bytes: entry.get("size_bytes").and_then(Value::as_u64),
                in_use: entry
                    .get("loaded_instances")
                    .and_then(Value::as_array)
                    .map(|instances| !instances.is_empty()),
                hosted: false,
            })
        })
        .collect()
}

/// What is known about an Ollama download across all its connections.
#[derive(Debug, Default)]
struct OllamaDownload {
    /// What Ollama is doing, as far as its last line says.
    stage: LocalModelPullStage,
    /// Completed and total bytes of each file, by digest.
    files: HashMap<String, (u64, u64)>,
    reached_server: bool,
    most_completed: u64,
    /// New data has arrived since the last reconnect.
    advanced: bool,
}

impl OllamaDownload {
    /// Adds one report, in the order in which Ollama's `PullModel` (`server/images.go`) sends
    /// them: `pulling manifest`, then `pulling <digest>` with sizes for one file after the
    /// other, `verifying sha256 digest`, `writing manifest`, `removing unused layers`.
    ///
    /// The sizes come from a ticker that stops with the file, so the last report of a new file
    /// is usually short of its total. Only the status text tells that all files have arrived.
    fn apply(&mut self, report: &Value) -> LocalModelPullProgress {
        let status = report
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let bytes = |key: &str| report.get(key).and_then(Value::as_u64).unwrap_or(0);
        let total = bytes("total");
        if total > 0 {
            let digest = report
                .get("digest")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let completed = bytes("completed").min(total);
            self.files.insert(digest.to_owned(), (completed, total));
            self.stage = if completed == total {
                LocalModelPullStage::Finishing
            } else {
                LocalModelPullStage::Downloading
            };
        } else if status == "pulling manifest" {
            self.stage = LocalModelPullStage::Preparing;
        } else if ["verifying", "writing manifest", "removing"]
            .iter()
            .any(|step| status.starts_with(step))
        {
            self.stage = LocalModelPullStage::Finishing;
            for (completed, total) in self.files.values_mut() {
                *completed = *total;
            }
        }
        let (completed, total) = self.sums();
        if completed > self.most_completed {
            self.most_completed = completed;
            self.advanced = true;
        }
        LocalModelPullProgress {
            stage: self.stage,
            completed_bytes: completed,
            total_bytes: (total > 0).then_some(total),
        }
    }

    fn sums(&self) -> (u64, u64) {
        self.files
            .values()
            .fold((0, 0), |(done, all), (completed, total)| {
                (done.saturating_add(*completed), all.saturating_add(*total))
            })
    }

    /// Whether asking again can go on with the download after `err`.
    fn can_resume(&self, err: &LocalModelError) -> bool {
        match err {
            // Before the first answer, a dead connection means that Ollama is not running.
            LocalModelError::Provider(_) => self.reached_server && err.is_transient(),
            // Ollama reports its own lost connection to the library as an error. Once data
            // has arrived the model exists, so only a full disk or damaged data is final.
            LocalModelError::Server { message, .. } => {
                let message = message.to_ascii_lowercase();
                self.most_completed > 0
                    && ![
                        "no space left",
                        "not enough space",
                        // The same limit on Linux, macOS and Windows.
                        "disk quota exceeded",
                        "disc quota exceeded",
                        "storage quota was exceeded",
                        "digest mismatch",
                        "permission denied",
                        "access is denied",
                    ]
                    .iter()
                    .any(|cause| message.contains(cause))
            }
            _ => false,
        }
    }
}

/// Splits a byte stream into lines.
#[derive(Debug, Default)]
struct LineBuffer {
    pending: Vec<u8>,
}

impl LineBuffer {
    fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    fn next_line(&mut self) -> Option<Vec<u8>> {
        let end = self.pending.iter().position(|b| *b == b'\n')?;
        let rest = self.pending.split_off(end + 1);
        let mut line = std::mem::replace(&mut self.pending, rest);
        line.pop();
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    /// Longest silence that the test client accepts while a file is downloading.
    const TEST_IDLE_TIMEOUT: Duration = Duration::from_millis(300);
    /// Makes the mock server say nothing for several times that long.
    const SILENCE: &str = "<silence>";

    /// Serves one scripted response per connection, repeating the last, and records each
    /// request as `METHOD path body`. An empty response closes the connection unanswered.
    async fn serve(responses: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            let mut served = 0;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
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
                            let line = head.lines().next().unwrap_or_default();
                            let line = line.trim_end_matches(" HTTP/1.1");
                            log.lock().expect("log").push(format!("{line} {body}"));
                            break;
                        }
                    }
                    match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let response = &responses[served.min(responses.len() - 1)];
                served += 1;
                for (index, part) in response.split(SILENCE).enumerate() {
                    if index > 0 {
                        tokio::time::sleep(TEST_IDLE_TIMEOUT * 4).await;
                    }
                    if stream.write_all(part.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
        });
        (base, seen)
    }

    fn reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// A streamed body that promises more than it sends, like a connection that is cut.
    fn cut_reply(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Length: 9999\r\n\r\n{body}")
    }

    /// A streamed body that ends with its connection, like the ones Ollama sends.
    fn stream_reply(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}")
    }

    /// What Ollama sends for two new files up to the check: the ticker's last report of `a` is
    /// short of its total, and `b` was done before the ticker saw any of it (`completed` is
    /// left out when it is 0).
    const NEW_FILES_UP_TO_THE_CHECK: &str = "{\"status\":\"pulling manifest\"}\n\
         {\"status\":\"pulling a\",\"digest\":\"sha256:a\",\"total\":100,\"completed\":40}\n\
         {\"status\":\"pulling a\",\"digest\":\"sha256:a\",\"total\":100,\"completed\":97}\n\
         {\"status\":\"pulling b\",\"digest\":\"sha256:b\",\"total\":20}\n\
         {\"status\":\"verifying sha256 digest\"}\n";
    const AFTER_THE_CHECK: &str = "{\"status\":\"writing manifest\"}\n\
         {\"status\":\"removing unused layers\"}\n\
         {\"status\":\"success\"}\n";

    fn client(kind: ProviderKind, base_url: &str) -> Result<LocalModelClient, LocalModelError> {
        let config = ProviderConfig {
            base_url: base_url.to_owned(),
            ..ProviderConfig::for_kind(kind)
        };
        let mut client = LocalModelClient::new(&config, None, &HttpClientPool::new())?;
        client.idle_timeout = TEST_IDLE_TIMEOUT;
        client.reconnect_delay = Duration::from_millis(1);
        client.poll_interval = Duration::from_millis(1);
        Ok(client)
    }

    fn progress() -> watch::Sender<LocalModelPullProgress> {
        watch::Sender::new(LocalModelPullProgress::default())
    }

    #[test]
    fn only_servers_on_this_computer_or_the_local_network_are_managed() {
        for url in [
            "http://localhost:11434",
            "http://127.0.0.1:11434/v1",
            "http://192.168.1.20:11434",
            "http://studio.local:11434",
        ] {
            assert!(client(ProviderKind::Ollama, url).is_ok(), "{url}");
        }
        for url in ["https://ollama.com", "https://8.8.8.8"] {
            assert_eq!(
                client(ProviderKind::Ollama, url).err(),
                Some(LocalModelError::NotLocal("Ollama")),
                "{url}"
            );
        }
        assert_eq!(
            client(ProviderKind::OpenAi, "https://api.openai.com/v1").err(),
            Some(LocalModelError::UnsupportedProvider("OpenAI"))
        );
    }

    #[test]
    fn same_server_compares_parsed_addresses() {
        for same in [
            "http://studio.local:80",
            " HTTP://Studio.LOCAL/ ",
            "http://studio.local/v1/",
        ] {
            assert!(is_same_server("http://studio.local", same), "{same}");
        }
        for other in [
            "http://studio.local:11434",
            "https://studio.local",
            "http://studio2.local",
            "http://studio.local/ollama",
            "",
        ] {
            assert!(!is_same_server("http://studio.local", other), "{other}");
        }
    }

    #[test]
    fn server_root_drops_the_api_path() {
        for url in [
            "http://localhost:1234",
            "http://localhost:1234/",
            "http://localhost:1234/v1",
            "http://localhost:1234/api/v1/",
        ] {
            assert_eq!(server_root(url), "http://localhost:1234", "{url}");
        }
    }

    #[tokio::test]
    async fn bad_names_are_refused_before_any_request() {
        let (base, seen) = serve(vec![reply("200 OK", "{}")]).await;
        let ollama = client(ProviderKind::Ollama, &base).expect("client");
        for name in ["", "  ", "llama 3", "gpt-oss:cloud", "gpt-oss:120b-cloud"] {
            assert!(
                matches!(
                    ollama.pull(name, &progress()).await,
                    Err(LocalModelError::InvalidName(_))
                ),
                "{name:?}"
            );
        }
        assert!(seen.lock().expect("log").is_empty());
    }

    #[tokio::test]
    async fn ollama_listing_has_sizes_and_what_is_loaded() {
        let tags = reply(
            "200 OK",
            r#"{"models":[{"name":"qwen3:8b","size":5200000000},
                {"name":"nomic-embed-text:latest","size":274000000},
                {"name":"gpt-oss:120b-cloud","size":384,"remote_host":"https://ollama.com:443"}]}"#,
        );
        let ps = reply("200 OK", r#"{"models":[{"name":"qwen3:8b"}]}"#);
        let (base, seen) = serve(vec![tags.clone(), ps]).await;
        let models = client(ProviderKind::Ollama, &base)
            .expect("client")
            .list()
            .await
            .expect("list");
        let rows: Vec<_> = models
            .iter()
            .map(|m| (m.name.as_str(), m.size_bytes, m.in_use, m.hosted))
            .collect();
        assert_eq!(
            rows,
            [
                ("gpt-oss:120b-cloud", Some(384), Some(false), true),
                (
                    "nomic-embed-text:latest",
                    Some(274_000_000),
                    Some(false),
                    false
                ),
                ("qwen3:8b", Some(5_200_000_000), Some(true), false),
            ]
        );
        assert_eq!(
            *seen.lock().expect("log"),
            ["GET /api/tags ", "GET /api/ps "]
        );

        // Without `/api/ps` the models are still listed, but nothing is claimed about them.
        let (base, _) = serve(vec![tags, reply("404 Not Found", "")]).await;
        let models = client(ProviderKind::Ollama, &base)
            .expect("client")
            .list()
            .await
            .expect("list");
        assert!(models.iter().all(|m| m.in_use.is_none()));
    }

    #[tokio::test]
    async fn ollama_pull_adds_up_files_and_goes_on_after_a_lost_connection() {
        let first = cut_reply(
            "{\"status\":\"pulling manifest\"}\n\
             {\"status\":\"pulling a\",\"digest\":\"sha256:a\",\"total\":100}\n\
             {\"status\":\"pulling a\",\"digest\":\"sha256:a\",\"total\":100,\"completed\":40}\n",
        );
        // The server is away, then its own connection fails, then the rest arrives.
        let offline = String::new();
        let library_lost = reply(
            "200 OK",
            "{\"status\":\"pulling manifest\"}\n{\"error\":\"max retries exceeded: EOF\"}\n",
        );
        let last = reply(
            "200 OK",
            "{\"status\":\"pulling a\",\"digest\":\"sha256:a\",\"total\":100,\"completed\":100}\n\
             {\"status\":\"pulling b\",\"digest\":\"sha256:b\",\"total\":20,\"completed\":20}\n\
             {\"status\":\"verifying sha256 digest\"}\n{\"status\":\"success\"}",
        );
        let (base, seen) = serve(vec![first, offline, library_lost, last]).await;
        let tx = progress();
        client(ProviderKind::Ollama, &base)
            .expect("client")
            .pull(" qwen3:8b ", &tx)
            .await
            .expect("the download goes on");
        assert_eq!(
            *tx.borrow(),
            LocalModelPullProgress {
                stage: LocalModelPullStage::Finishing,
                completed_bytes: 120,
                total_bytes: Some(120),
            }
        );
        let seen = seen.lock().expect("log");
        assert_eq!(seen.len(), 4);
        for request in seen.iter() {
            assert_eq!(
                request,
                r#"POST /api/pull {"model":"qwen3:8b","stream":true}"#
            );
        }
    }

    /// Follows a download of `base` and returns what was shown once it reached the check.
    async fn pull_through_the_check(base: &str) -> LocalModelPullProgress {
        let tx = progress();
        let mut shown = tx.subscribe();
        let ollama = client(ProviderKind::Ollama, base).expect("client");
        let (pulled, checking) = tokio::join!(ollama.pull("qwen3:8b", &tx), async {
            *shown
                .wait_for(|now| now.stage == LocalModelPullStage::Finishing)
                .await
                .expect("the download reaches the check")
        });
        pulled.expect("installed");
        checking
    }

    const ALL_ARRIVED: LocalModelPullProgress = LocalModelPullProgress {
        stage: LocalModelPullStage::Finishing,
        completed_bytes: 120,
        total_bytes: Some(120),
    };

    #[tokio::test]
    async fn a_long_silent_check_is_shown_and_not_taken_for_a_lost_connection() {
        let (base, seen) = serve(vec![stream_reply(&format!(
            "{NEW_FILES_UP_TO_THE_CHECK}{SILENCE}{AFTER_THE_CHECK}"
        ))])
        .await;
        assert_eq!(pull_through_the_check(&base).await, ALL_ARRIVED);
        // A second request would make Ollama skip the check.
        assert_eq!(seen.lock().expect("log").len(), 1);
    }

    #[tokio::test]
    async fn a_connection_that_ends_during_the_check_is_asked_for_again() {
        // Files that are on Ollama's disk are reported once, as complete.
        let resumed = format!(
            "{{\"status\":\"pulling manifest\"}}\n\
             {{\"status\":\"pulling a\",\"digest\":\"sha256:a\",\"total\":100,\"completed\":100}}\n\
             {{\"status\":\"pulling b\",\"digest\":\"sha256:b\",\"total\":20,\"completed\":20}}\n\
             {{\"status\":\"verifying sha256 digest\"}}\n{AFTER_THE_CHECK}"
        );
        let (base, seen) = serve(vec![
            stream_reply(NEW_FILES_UP_TO_THE_CHECK),
            String::new(),
            stream_reply(&resumed),
        ])
        .await;
        assert_eq!(pull_through_the_check(&base).await, ALL_ARRIVED);
        assert_eq!(seen.lock().expect("log").len(), 3);
    }

    #[tokio::test]
    async fn silence_in_the_middle_of_a_file_is_a_lost_connection() {
        let (base, seen) = serve(vec![
            stream_reply(&format!(
                "{{\"digest\":\"sha256:a\",\"total\":100,\"completed\":40}}\n{SILENCE}"
            )),
            stream_reply(&format!("{NEW_FILES_UP_TO_THE_CHECK}{AFTER_THE_CHECK}")),
        ])
        .await;
        assert_eq!(pull_through_the_check(&base).await, ALL_ARRIVED);
        assert_eq!(seen.lock().expect("log").len(), 2);
    }

    #[test]
    fn the_stage_follows_the_status_text() {
        let mut download = OllamaDownload::default();
        let mut stage = |report: Value| download.apply(&report).stage;
        let file = |completed: u64| json!({ "status": "pulling a", "digest": "a", "total": 9, "completed": completed });
        for (report, expected) in [
            (
                json!({ "status": "pulling manifest" }),
                LocalModelPullStage::Preparing,
            ),
            (file(8), LocalModelPullStage::Downloading),
            // The last bytes are there, and Ollama may say nothing for a while.
            (file(9), LocalModelPullStage::Finishing),
            (
                json!({ "status": "verifying sha256 digest" }),
                LocalModelPullStage::Finishing,
            ),
            (
                json!({ "status": "writing manifest" }),
                LocalModelPullStage::Finishing,
            ),
            (
                json!({ "status": "removing unused layers" }),
                LocalModelPullStage::Finishing,
            ),
            (
                json!({ "status": "couldn't remove unused layers: busy" }),
                LocalModelPullStage::Finishing,
            ),
            // Asked again after a lost connection.
            (
                json!({ "status": "pulling manifest" }),
                LocalModelPullStage::Preparing,
            ),
        ] {
            assert_eq!(stage(report.clone()), expected, "{report}");
        }
    }

    #[test]
    fn a_full_disk_or_quota_is_final() {
        let download = OllamaDownload {
            most_completed: 1,
            ..OllamaDownload::default()
        };
        let error = |message: &str| LocalModelError::Server {
            server: "Ollama",
            message: message.to_owned(),
        };
        for message in [
            "write blob: no space left on device",
            "max retries exceeded: write blob: disk quota exceeded",
            "max retries exceeded: write blob: disc quota exceeded",
            "The requested file operation failed because the storage quota was exceeded.",
        ] {
            assert!(!download.can_resume(&error(message)), "{message}");
        }
        assert!(download.can_resume(&error("max retries exceeded: EOF")));
    }

    #[tokio::test]
    async fn ollama_errors_that_a_retry_cannot_fix_end_the_download() {
        let cases = [
            (
                reply("400 Bad Request", r#"{"error":"invalid model name"}"#),
                "invalid model name",
            ),
            (
                reply(
                    "200 OK",
                    "{\"status\":\"pulling manifest\"}\n\
                     {\"error\":\"pull model manifest: file does not exist\"}\n",
                ),
                "Ollama has no model named \"nope\".",
            ),
            (
                reply(
                    "200 OK",
                    "{\"digest\":\"sha256:a\",\"total\":100,\"completed\":40}\n\
                     {\"error\":\"write blob: no space left on device\"}\n",
                ),
                "no space left on device",
            ),
        ];
        for (response, expected) in cases {
            let (base, seen) = serve(vec![response]).await;
            let err = client(ProviderKind::Ollama, &base)
                .expect("client")
                .pull("nope", &progress())
                .await
                .expect_err("must fail");
            assert!(err.to_string().contains(expected), "{err}");
            assert_eq!(seen.lock().expect("log").len(), 1, "{err}");
        }
    }

    #[tokio::test]
    async fn a_download_that_never_gets_further_is_given_up() {
        let stuck = cut_reply("{\"digest\":\"sha256:a\",\"total\":100,\"completed\":40}\n");
        let (base, seen) = serve(vec![stuck]).await;
        let mut ollama = client(ProviderKind::Ollama, &base).expect("client");
        ollama.reconnect_delay = Duration::ZERO;
        let err = ollama
            .pull("qwen3:8b", &progress())
            .await
            .expect_err("must give up");
        assert!(err.is_transient(), "{err}");
        // The first attempt made progress, so the count starts after it.
        let attempts = seen.lock().expect("log").len();
        assert_eq!(attempts, MAX_RECONNECTS as usize + 1);
    }

    #[tokio::test]
    async fn delete_names_the_model_and_reports_a_missing_one() {
        let (base, seen) = serve(vec![
            reply("200 OK", ""),
            reply("404 Not Found", r#"{"error":"model 'x' not found"}"#),
        ])
        .await;
        let ollama = client(ProviderKind::Ollama, &base).expect("client");
        ollama.delete("qwen3:8b").await.expect("deleted");
        assert!(matches!(
            ollama.delete("x").await,
            Err(LocalModelError::NotFound { .. })
        ));
        assert_eq!(
            seen.lock().expect("log")[0],
            r#"DELETE /api/delete {"model":"qwen3:8b"}"#
        );

        let (base, seen) = serve(vec![reply("200 OK", "{}")]).await;
        let lm_studio = client(ProviderKind::LmStudio, &base).expect("client");
        assert_eq!(
            lm_studio.delete("x").await,
            Err(LocalModelError::DeleteInLmStudio)
        );
        assert!(seen.lock().expect("log").is_empty());
    }

    #[tokio::test]
    async fn lm_studio_download_is_followed_through_its_job() {
        let (base, seen) = serve(vec![
            reply(
                "200 OK",
                r#"{"job_id":"job_1","status":"downloading","total_size_bytes":200}"#,
            ),
            String::new(),
            reply(
                "200 OK",
                r#"{"job_id":"job_1","status":"paused","total_size_bytes":200,"downloaded_bytes":50}"#,
            ),
            reply(
                "200 OK",
                r#"{"job_id":"job_1","status":"completed","total_size_bytes":200,"downloaded_bytes":200}"#,
            ),
        ])
        .await;
        let tx = progress();
        client(ProviderKind::LmStudio, &format!("{base}/v1"))
            .expect("client")
            .pull("ibm/granite-4-micro", &tx)
            .await
            .expect("completed");
        assert_eq!(
            *tx.borrow(),
            LocalModelPullProgress {
                stage: LocalModelPullStage::Paused,
                completed_bytes: 50,
                total_bytes: Some(200),
            }
        );
        let status = "GET /api/v1/models/download/status/job_1 ";
        assert_eq!(
            *seen.lock().expect("log"),
            [
                r#"POST /api/v1/models/download {"model":"ibm/granite-4-micro"}"#,
                status,
                status,
                status,
            ]
        );
    }

    #[tokio::test]
    async fn lm_studio_listing_and_old_versions() {
        let (base, _) = serve(vec![reply(
            "200 OK",
            r#"{"models":[{"type":"llm","key":"google/gemma","size_bytes":17990911801,"loaded_instances":[{"id":"a"}]},
                {"type":"embedding","key":"embed","size_bytes":5,"loaded_instances":[]}]}"#,
        )])
        .await;
        let models = client(ProviderKind::LmStudio, &base)
            .expect("client")
            .list()
            .await
            .expect("list");
        assert_eq!(models[0].in_use, Some(false));
        assert_eq!(models[1].name, "google/gemma");
        assert_eq!(models[1].size_bytes, Some(17_990_911_801));
        assert_eq!(models[1].in_use, Some(true));

        for old in [
            reply("404 Not Found", ""),
            reply(
                "200 OK",
                r#"{"error":"Unexpected endpoint or method. (GET /api/v1/models)"}"#,
            ),
        ] {
            let (base, _) = serve(vec![old]).await;
            assert_eq!(
                client(ProviderKind::LmStudio, &base)
                    .expect("client")
                    .list()
                    .await,
                Err(LocalModelError::LmStudioTooOld)
            );
        }
    }
}
