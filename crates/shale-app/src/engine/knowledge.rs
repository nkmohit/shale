use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Component, Path};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use shale_core::{
    AppPreferences, ConversationId, CoreEvent, KnowledgeCitation, KnowledgeEmbeddingConfig,
    KnowledgeFolderSummary, Message, MessageId, ModelParams, NotificationLevel, Role,
};
use shale_providers::{OpenAiEmbeddingClient, ProviderError, resolve_embeddings_url};
use shale_store::{EmbedError, IndexControl, KnowledgeEmbedder, StoreError, format_cited_context};
use tokio::runtime::Handle as RuntimeHandle;
use tokio_util::sync::CancellationToken;

use super::*;

/// Minimum time between two progress events of one index run.
const INDEX_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Queued and running knowledge index jobs.
///
/// Every index event except completion is emitted while the registry lock is
/// held, so a late progress event can never follow the `KnowledgeIndexEnded`
/// that a cancellation emitted.
#[derive(Default)]
pub(super) struct KnowledgeIndexJobs {
    next_id: u64,
    jobs: Vec<KnowledgeIndexJobEntry>,
}

struct KnowledgeIndexJobEntry {
    id: u64,
    folder_id: String,
    cancel: CancellationToken,
}

impl KnowledgeIndexJobs {
    fn has_live_job(&self, folder_id: &str) -> bool {
        self.jobs
            .iter()
            .any(|job| job.folder_id == folder_id && !job.cancel.is_cancelled())
    }
}

/// One registered index job. Dropping it (on completion, on panic, or when the
/// lane discards it at shutdown) removes it from the registry.
pub(super) struct KnowledgeIndexJob {
    state: Arc<EngineState>,
    id: u64,
    folder_id: String,
    cancel: CancellationToken,
}

impl KnowledgeIndexJob {
    fn register(state: &Arc<EngineState>, folder_id: String) -> Option<Self> {
        let Ok(mut registry) = state.knowledge_index_jobs.lock() else {
            tracing::error!("knowledge index registry mutex poisoned");
            return None;
        };
        let id = registry.next_id;
        registry.next_id = registry.next_id.wrapping_add(1);
        // A child of the shutdown token, so quitting also stops a long run.
        let cancel = state.shutdown.child_token();
        // Do not reset the displayed progress of a run already under way.
        if !registry.has_live_job(&folder_id) {
            state.emit(CoreEvent::KnowledgeIndexProgress {
                folder_id: folder_id.clone(),
                done: 0,
                total: 0,
            });
        }
        registry.jobs.push(KnowledgeIndexJobEntry {
            id,
            folder_id: folder_id.clone(),
            cancel: cancel.clone(),
        });
        Some(Self {
            state: Arc::clone(state),
            id,
            folder_id,
            cancel,
        })
    }

    fn emit_progress(&self, done: usize, total: usize) {
        let Ok(_registry) = self.state.knowledge_index_jobs.lock() else {
            return;
        };
        if !self.cancel.is_cancelled() {
            self.state.emit(CoreEvent::KnowledgeIndexProgress {
                folder_id: self.folder_id.clone(),
                done,
                total,
            });
        }
    }
}

impl Drop for KnowledgeIndexJob {
    fn drop(&mut self) {
        let Ok(mut registry) = self.state.knowledge_index_jobs.lock() else {
            return;
        };
        registry.jobs.retain(|job| job.id != self.id);
        if !registry.has_live_job(&self.folder_id) {
            self.state.emit(CoreEvent::KnowledgeIndexEnded {
                folder_id: self.folder_id.clone(),
            });
        }
    }
}

pub(super) fn knowledge_folder_to_summary(
    f: shale_store::KnowledgeFolder,
    semantic_chunk_count: Option<u64>,
) -> KnowledgeFolderSummary {
    KnowledgeFolderSummary {
        id: f.id,
        name: f.name,
        root_path: f.root_path,
        enabled: f.enabled,
        doc_count: f.doc_count,
        chunk_count: f.chunk_count,
        semantic_chunk_count,
        last_indexed_at: f.last_indexed_at,
        index_report: f.index_report,
    }
}

/// Path components used to tell folders apart. The home directory becomes `~`, so a
/// label never shows the full home path.
fn folder_label_components(root_path: &str, home: Option<&Path>) -> Vec<String> {
    let path = Path::new(root_path);
    let (prefix, rest) = match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) => (Some("~".to_owned()), rest),
        None => (None, path),
    };
    prefix
        .into_iter()
        .chain(rest.components().filter_map(|part| match part {
            // Windows canonical paths start with `\\?\`, which means nothing to a reader.
            Component::Prefix(drive) => {
                let drive = drive.as_os_str().to_string_lossy();
                Some(drive.trim_start_matches(r"\\?\").to_owned())
            }
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        }))
        .collect()
}

/// Maps folder ids to display names. Folders that share a name get as many parent
/// directories as it takes to tell them apart, for example `project-a/docs`.
fn distinct_folder_names(
    folders: Vec<shale_store::KnowledgeFolder>,
    home: Option<&Path>,
) -> HashMap<String, String> {
    let mut same_name: HashMap<String, Vec<(String, Vec<String>)>> = HashMap::new();
    for folder in folders {
        let components = folder_label_components(&folder.root_path, home);
        same_name
            .entry(folder.name)
            .or_default()
            .push((folder.id, components));
    }

    let tail = |parts: &[String], depth: usize| parts[parts.len().saturating_sub(depth)..].to_vec();
    let mut names = HashMap::new();
    for (name, group) in same_name {
        for (id, parts) in &group {
            if group.len() == 1 {
                names.insert(id.clone(), name.clone());
                continue;
            }
            let depth = (1..=parts.len())
                .find(|&depth| {
                    let own = tail(parts, depth);
                    group
                        .iter()
                        .all(|(other_id, other)| other_id == id || tail(other, depth) != own)
                })
                .unwrap_or(parts.len());
            let location = tail(parts, depth).join("/");
            // A name that is not the directory name was chosen by the user, so keep it.
            let label = if parts.last() == Some(&name) {
                location
            } else {
                format!("{name} ({location})")
            };
            names.insert(id.clone(), label);
        }
    }
    names
}

/// Maps knowledge folder ids to distinct display names. Performs a blocking SQLite read.
fn knowledge_folder_names(store: &shale_store::Store) -> HashMap<String, String> {
    match store.list_knowledge_folders() {
        Ok(folders) => {
            // Stored folder paths are canonical, so the home directory must be too.
            let home = dirs::home_dir().map(|home| home.canonicalize().unwrap_or(home));
            distinct_folder_names(folders, home.as_deref())
        }
        Err(err) => {
            tracing::warn!(error = %err, "could not read knowledge folder names");
            HashMap::new()
        }
    }
}

/// Display name for `folder_id`, or a generic label if the folder is no longer registered.
fn knowledge_folder_name(names: &HashMap<String, String>, folder_id: &str) -> String {
    names
        .get(folder_id)
        .cloned()
        .unwrap_or_else(|| "Knowledge".into())
}

fn cited_passage_to_citation(
    p: shale_store::CitedPassage,
    folder_names: &HashMap<String, String>,
) -> KnowledgeCitation {
    KnowledgeCitation {
        citation_index: p.citation_index,
        folder_name: knowledge_folder_name(folder_names, &p.folder_id),
        folder_id: p.folder_id,
        relative_path: p.relative_path,
        start_line: p.start_line,
        end_line: p.end_line,
        excerpt: p.excerpt,
        score: p.score,
    }
}

pub(super) struct TokioEmbeddingAdapter {
    client: Arc<OpenAiEmbeddingClient>,
    handle: RuntimeHandle,
    cancel: CancellationToken,
}

impl KnowledgeEmbedder for TokioEmbeddingAdapter {
    fn model_id(&self) -> &str {
        self.client.model_id()
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let owned: Vec<String> = texts.iter().map(|s| (*s).to_owned()).collect();
        let client = Arc::clone(&self.client);
        self.handle.block_on(async move {
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => {
                    Err(EmbedError::Unavailable("indexing cancelled".to_owned()))
                }
                res = client.embed(&refs) => res.map_err(|e| embed_error(&e)),
            }
        })
    }
}

/// Separates an endpoint that refused the input from one that gave no usable
/// answer, which decides whether indexing keeps calling it.
///
/// HTTP 500 counts as a refusal because some servers report an oversized input
/// that way.
pub(super) fn embed_error(err: &ProviderError) -> EmbedError {
    let message = err.to_string();
    match err {
        ProviderError::Protocol(_) => EmbedError::Rejected(message),
        ProviderError::Http { status, .. } if !matches!(status, 408 | 502..=504 | 529) => {
            EmbedError::Rejected(message)
        }
        _ => EmbedError::Unavailable(message),
    }
}

/// Normalizes an embedding or provider base URL for keychain matching by
/// trimming whitespace/trailing slashes and stripping an optional trailing
/// `/embeddings` path segment (case-insensitively).
pub(super) fn normalize_embedding_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let suffix = "/embeddings";
    let base = if trimmed.len() >= suffix.len()
        && trimmed[trimmed.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
    {
        &trimmed[..trimmed.len() - suffix.len()]
    } else {
        trimmed
    };
    base.trim_end_matches('/').to_owned()
}

/// Whether an embedding endpoint and a provider base URL name the same API, so
/// the provider's stored key applies. Compares the URLs as typed and as they
/// resolve, because either side may omit the `/v1` that requests are sent to.
pub(super) fn embedding_endpoint_matches_provider(endpoint: &str, provider_base: &str) -> bool {
    let provider_norm = normalize_embedding_base_url(provider_base);
    if provider_norm.is_empty() {
        return false;
    }
    if provider_norm.eq_ignore_ascii_case(&normalize_embedding_base_url(endpoint)) {
        return true;
    }
    match (
        resolve_embeddings_url(endpoint),
        resolve_embeddings_url(provider_base),
    ) {
        (Ok(endpoint_url), Ok(provider_url)) => endpoint_url.eq_ignore_ascii_case(&provider_url),
        _ => false,
    }
}

/// Builds an embedding client for `config`, attaching the keychain secret of
/// the first provider that shares its endpoint and has one.
async fn build_embedding_client(
    state: &Arc<EngineState>,
    config: KnowledgeEmbeddingConfig,
) -> Result<Arc<OpenAiEmbeddingClient>, ProviderError> {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let endpoint_url = config.endpoint_url.clone();
    let api_key = tokio::task::spawn_blocking(move || {
        store.list_provider_configs().ok().and_then(|configs| {
            configs.into_iter().find_map(|cfg| {
                let provider_base = if cfg.base_url.trim().is_empty() {
                    cfg.kind.default_base_url()
                } else {
                    cfg.base_url.as_str()
                };
                if !embedding_endpoint_matches_provider(&endpoint_url, provider_base) {
                    return None;
                }
                secrets.get(&cfg.keychain_account).ok().flatten()
            })
        })
    })
    .await
    .unwrap_or_else(|err| {
        tracing::error!(error = %err, "embedding key lookup task panicked");
        None
    });

    OpenAiEmbeddingClient::new_with_pool(
        &config.endpoint_url,
        &config.model,
        api_key,
        &state.http_client_pool,
    )
    .map(Arc::new)
}

/// Builds the embedding client for persisted user preferences
/// (`ui.preferences.v1`). Returns `Ok(None)` when semantic embeddings are
/// disabled or unconfigured, and an error when the configuration is invalid.
async fn configured_knowledge_embedder(
    state: &Arc<EngineState>,
) -> Result<Option<Arc<OpenAiEmbeddingClient>>, ProviderError> {
    let store = Arc::clone(&state.store);
    let loaded = tokio::task::spawn_blocking(move || {
        store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
    })
    .await;
    let mut config = match loaded {
        Ok(Ok(Some(prefs))) => prefs.knowledge_embeddings,
        Ok(_) => return Ok(None),
        Err(err) => {
            tracing::error!(error = %err, "embedding preferences task panicked");
            return Ok(None);
        }
    };
    config.sanitize();
    if !config.is_configured() {
        return Ok(None);
    }
    build_embedding_client(state, config).await.map(Some)
}

/// Resolves the optional embedding client for a chat turn. An invalid
/// configuration is only logged, triggering automatic lexical fallback.
pub(super) async fn resolve_knowledge_embedder(
    state: &Arc<EngineState>,
) -> Option<Arc<OpenAiEmbeddingClient>> {
    configured_knowledge_embedder(state)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(
                error = %err,
                "invalid semantic embedding configuration; falling back to built-in lexical retrieval"
            );
            None
        })
}

/// Resolves the optional embedder for indexing a folder. Unlike a chat turn,
/// this is an explicit request for vectors, so an invalid configuration is
/// reported to the user before indexing continues without them.
async fn resolve_indexing_embedder(
    state: &Arc<EngineState>,
    cancel: &CancellationToken,
) -> Option<TokioEmbeddingAdapter> {
    match configured_knowledge_embedder(state).await {
        Ok(client) => client.map(|client| TokioEmbeddingAdapter {
            client,
            handle: RuntimeHandle::current(),
            cancel: cancel.clone(),
        }),
        Err(err) => {
            state.notify(
                NotificationLevel::Warning,
                "Semantic Embeddings Unavailable",
                format!("Indexing without semantic vectors: {err}"),
            );
            None
        }
    }
}

/// Embeds one short text with `config` and reports the vector dimensions or the
/// error, without saving the configuration or touching the index.
pub(super) async fn handle_test_knowledge_embeddings(
    state: &Arc<EngineState>,
    mut config: KnowledgeEmbeddingConfig,
) {
    config.sanitize();
    let outcome = match build_embedding_client(state, config).await {
        Ok(client) => client
            .embed(&["Shale embeddings test"])
            .await
            .map(|vectors| (vectors.first().map_or(0, Vec::len), client)),
        Err(err) => Err(err),
    };
    match outcome {
        Ok((dimensions, client)) => state.notify(
            NotificationLevel::Success,
            "Embeddings Test Passed",
            format!(
                "{} returned {dimensions}-dimensional vectors from {}.",
                client.model_id(),
                client.endpoint_url()
            ),
        ),
        Err(err) => state.notify(
            NotificationLevel::Error,
            "Embeddings Test Failed",
            format!("{err}"),
        ),
    }
}

/// Registers a knowledge folder and queues its first index. Registration is
/// quick, so the folder is listed (and can be toggled, cancelled, or removed)
/// even while another folder is being indexed.
pub(super) async fn handle_add_knowledge_folder(state: &Arc<EngineState>, path: String) {
    let store = Arc::clone(&state.store);
    let res = tokio::task::spawn_blocking(move || {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "knowledge folder path must not be empty",
            )));
        }
        store.add_knowledge_folder("", trimmed)
    })
    .await;

    match res {
        Ok(Ok(folder)) => {
            state.emit_knowledge_folders_updated().await;
            enqueue_knowledge_index(state, folder.id, Some(folder.name));
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Knowledge Folder Error",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "add_knowledge_folder panicked"),
    }
}

/// Queues an index run. `added_name` is the folder name when this is the index
/// that follows adding a folder, and `None` for a manual reindex.
pub(super) fn enqueue_knowledge_index(
    state: &Arc<EngineState>,
    folder_id: String,
    added_name: Option<String>,
) {
    let Some(job) = KnowledgeIndexJob::register(state, folder_id) else {
        return;
    };
    state.enqueue_lane(LaneKey::KnowledgeIndex, async move {
        run_knowledge_index(job, added_name).await;
    });
}

async fn run_knowledge_index(job: KnowledgeIndexJob, added_name: Option<String>) {
    if job.cancel.is_cancelled() {
        return;
    }
    let job = Arc::new(job);
    let state = &job.state;
    let embedder = resolve_indexing_embedder(state, &job.cancel).await;
    let store = Arc::clone(&state.store);
    let blocking_job = Arc::clone(&job);
    let res = tokio::task::spawn_blocking(move || {
        let embedder_ref: Option<&dyn KnowledgeEmbedder> =
            embedder.as_ref().map(|e| e as &dyn KnowledgeEmbedder);
        let last_emitted: Cell<Option<Instant>> = Cell::new(None);
        let on_progress = |done: usize, total: usize| {
            let due = last_emitted
                .get()
                .is_none_or(|at| at.elapsed() >= INDEX_PROGRESS_INTERVAL);
            if due || done == total {
                last_emitted.set(Some(Instant::now()));
                blocking_job.emit_progress(done, total);
            }
        };
        store.index_knowledge_folder_with_control(
            &blocking_job.folder_id,
            embedder_ref,
            &IndexControl {
                is_cancelled: &|| blocking_job.cancel.is_cancelled(),
                on_progress: &on_progress,
            },
        )
    })
    .await;

    match res {
        // The files committed before the stop changed the folder's counts.
        Ok(Ok(stats)) if stats.cancelled => state.emit_knowledge_folders_updated().await,
        Ok(Ok(stats)) => {
            state.emit(CoreEvent::KnowledgeFolderIndexed {
                folder_id: job.folder_id.clone(),
                files_indexed: stats.files_indexed,
                chunks_indexed: stats.chunks_written,
                semantic_chunks_embedded: stats.semantic_chunks_embedded,
                semantic_chunks_failed: stats.semantic_chunks_failed,
                elapsed_ms: stats.elapsed_ms,
            });
            state.emit_knowledge_folders_updated().await;
            if let Some(name) = added_name {
                let mut body = format!(
                    "Indexed {name} ({} files, {} chunks in {} ms).",
                    stats.files_indexed, stats.chunks_written, stats.elapsed_ms
                );
                let level = if stats.semantic_chunks_failed > 0 {
                    body.push_str(&format!(
                        " Semantic embedding: {} chunks succeeded, {} failed and fall back to lexical search.",
                        stats.semantic_chunks_embedded, stats.semantic_chunks_failed
                    ));
                    NotificationLevel::Warning
                } else {
                    NotificationLevel::Success
                };
                state.notify(level, "Knowledge Folder Indexed", body);
            }
        }
        // Removing a folder cancels its index and deletes the row under it.
        Ok(Err(StoreError::NotFound { .. })) if job.cancel.is_cancelled() => {}
        Ok(Err(err)) => {
            let title = if added_name.is_some() {
                "Knowledge Folder Error"
            } else {
                "Reindex Failed"
            };
            state.notify(NotificationLevel::Error, title, format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "knowledge folder index panicked"),
    }
}

/// Stops the index of `folder_id` immediately, without waiting in a lane.
pub(super) fn dispatch_cancel_knowledge_index(state: &Arc<EngineState>, folder_id: &str) {
    if state.cancel_knowledge_index(folder_id) {
        state.notify(
            NotificationLevel::Info,
            "Indexing Stopped",
            "Files indexed so far are kept. Reindex the folder to finish.",
        );
    }
}

pub(super) async fn handle_remove_knowledge_folder(state: &Arc<EngineState>, folder_id: String) {
    let store = Arc::clone(&state.store);
    let fid = folder_id.clone();
    match tokio::task::spawn_blocking(move || store.remove_knowledge_folder(&fid)).await {
        Ok(Ok(_)) => {
            // Catches an index queued after dispatch cancelled the earlier ones,
            // by an Add of the same path that was still ahead in this lane.
            state.cancel_knowledge_index(&folder_id);
            state.emit_knowledge_folders_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Knowledge Folder Error",
                format!("Could not remove folder: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "remove_knowledge_folder panicked"),
    }
}

pub(super) async fn handle_toggle_knowledge_folder(
    state: &Arc<EngineState>,
    folder_id: String,
    enabled: bool,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.toggle_knowledge_folder(&folder_id, enabled))
        .await
    {
        Ok(Ok(())) => {
            state.emit_knowledge_folders_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Knowledge Folder Error",
                format!("Could not update folder state: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "toggle_knowledge_folder panicked"),
    }
}

pub(super) async fn handle_search_knowledge_preview(
    state: &Arc<EngineState>,
    query: String,
    folder_ids: Vec<String>,
    limit: usize,
) {
    let store = Arc::clone(&state.store);
    let q = query.clone();
    let capped = limit.clamp(1, 20);
    match tokio::task::spawn_blocking(move || {
        let filter = (!folder_ids.is_empty()).then_some(folder_ids.as_slice());
        let res = store.query_knowledge(filter, &q, capped)?;
        let folder_names = knowledge_folder_names(&store);
        Ok::<_, shale_store::StoreError>((res, folder_names))
    })
    .await
    {
        Ok(Ok((res, folder_names))) => {
            let hits = res
                .passages
                .into_iter()
                .map(|p| {
                    let folder_name = knowledge_folder_name(&folder_names, &p.folder_id);
                    shale_core::KnowledgePreviewHit {
                        folder_id: p.folder_id,
                        folder_name,
                        relative_path: p.relative_path,
                        start_line: p.start_line,
                        end_line: p.end_line,
                        excerpt: p.excerpt,
                        score: p.score,
                    }
                })
                .collect();
            state.emit(CoreEvent::KnowledgePreviewResults { query, hits });
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "search_knowledge_preview failed");
            state.emit(CoreEvent::KnowledgePreviewResults {
                query,
                hits: Vec::new(),
            });
        }
        Err(err) => tracing::error!(error = %err, "search_knowledge_preview task panicked"),
    }
}

pub(super) async fn handle_list_indexed_files(
    state: &Arc<EngineState>,
    query: String,
    limit: usize,
) {
    let store = Arc::clone(&state.store);
    let capped = limit.clamp(1, 200);
    match tokio::task::spawn_blocking(move || store.list_indexed_files(&query, capped)).await {
        Ok(Ok(files)) => {
            state.emit(CoreEvent::IndexedFilesLoaded { files });
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "list_indexed_files failed");
        }
        Err(err) => tracing::error!(error = %err, "list_indexed_files task panicked"),
    }
}

impl EngineState {
    /// Cancels every queued and running index of `folder_id`, returning whether
    /// there was one to cancel.
    pub(super) fn cancel_knowledge_index(&self, folder_id: &str) -> bool {
        let Ok(registry) = self.knowledge_index_jobs.lock() else {
            return false;
        };
        if !registry.has_live_job(folder_id) {
            return false;
        }
        for job in registry.jobs.iter().filter(|j| j.folder_id == folder_id) {
            job.cancel.cancel();
        }
        self.emit(CoreEvent::KnowledgeIndexEnded {
            folder_id: folder_id.to_owned(),
        });
        true
    }

    /// Waits until every folder change queued so far has been persisted, so a
    /// message sent right after a toggle or removal does not cite that folder.
    async fn wait_for_knowledge_folder_changes(&self) {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        self.enqueue_lane(LaneKey::KnowledgeFolders, async move {
            let _ = done_tx.send(());
        });
        // An error means the lane was dropped at shutdown; there is nothing to wait for.
        let _ = done_rx.await;
    }

    pub(super) async fn emit_knowledge_folders_updated(self: &Arc<Self>) {
        let _emit_order = self.knowledge_folders_emit.lock().await;
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || {
            let folders = store.list_knowledge_folders()?;
            // Unreadable preferences mean no embedder, as in `resolve_knowledge_embedder`.
            let semantic_counts = match store
                .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
                .ok()
                .flatten()
                .map(|mut prefs| {
                    prefs.sanitize();
                    prefs.knowledge_embeddings
                })
                .filter(|embeddings| embeddings.is_configured())
            {
                Some(embeddings) => Some(store.semantic_chunk_counts(&embeddings.model)?),
                None => None,
            };
            let summaries: Vec<KnowledgeFolderSummary> = folders
                .into_iter()
                .map(|folder| {
                    let semantic_chunk_count = semantic_counts
                        .as_ref()
                        .map(|counts| counts.get(&folder.id).copied().unwrap_or(0));
                    knowledge_folder_to_summary(folder, semantic_chunk_count)
                })
                .collect();
            let files = store.list_indexed_files("", 200).unwrap_or_default();
            Ok::<_, shale_store::StoreError>((summaries, files))
        })
        .await
        {
            Ok(Ok((folders, files))) => {
                self.emit(CoreEvent::KnowledgeFoldersUpdated { folders });
                self.emit(CoreEvent::IndexedFilesLoaded { files });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Knowledge Base Error",
                    format!("Failed to load knowledge folders: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading knowledge folders");
            }
        }
    }
}

/// Performs optional Local Knowledge RAG retrieval for a streaming turn.
///
/// Injects prompt-injection-hardened `<retrieved_document>` citations into
/// `params.system_prompt` and emits `KnowledgeCitationsLoaded`. Returns
/// `false` if `cancel` fired while waiting for semantic query embeddings.
pub(super) async fn inject_knowledge_context(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    history: &[Message],
    params: &mut ModelParams,
    cancel: &CancellationToken,
    suppress_events: &AtomicBool,
) -> bool {
    let Some(query_text) = history
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map(|m| m.content.clone())
    else {
        return true;
    };
    if query_text.trim().is_empty() {
        return true;
    }

    tokio::select! {
        biased;
        () = cancel.cancelled() => return false,
        () = state.wait_for_knowledge_folder_changes() => {}
    }

    let store_check = Arc::clone(&state.store);
    let has_enabled_chunks =
        tokio::task::spawn_blocking(move || store_check.has_enabled_knowledge_chunks(None))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);

    if !has_enabled_chunks {
        return true;
    }

    let semantic_query: Option<(String, Vec<f32>)> = if let Some(client) =
        resolve_knowledge_embedder(state).await
    {
        let store_sem = Arc::clone(&state.store);
        let model_id_check = client.model_id().to_owned();
        let has_matching_semantic = tokio::task::spawn_blocking(move || {
            store_sem.has_enabled_semantic_chunks(None, &model_id_check)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);

        if has_matching_semantic {
            let query_slice = [query_text.as_str()];
            let embed_outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                res = client.embed(&query_slice) => Some(res),
            };
            if cancel.is_cancelled() {
                return false;
            }
            match embed_outcome {
                Some(Ok(mut vecs)) if vecs.len() == 1 => {
                    Some((client.model_id().to_owned(), vecs.remove(0)))
                }
                Some(Ok(_)) => {
                    tracing::warn!(
                        model = client.model_id(),
                        "semantic embedding endpoint returned unexpected batch size; falling back to lexical RAG"
                    );
                    None
                }
                Some(Err(err)) => {
                    tracing::warn!(
                        model = client.model_id(),
                        error = %err,
                        "semantic query embedding failed; falling back to lexical RAG"
                    );
                    None
                }
                None => None,
            }
        } else {
            None
        }
    } else {
        None
    };

    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let sem_ref = semantic_query
            .as_ref()
            .map(|(model, vec)| (model.as_str(), vec.as_slice()));
        let search_res = store.query_knowledge_with_semantic_vector(
            None,
            &query_text,
            DEFAULT_KNOWLEDGE_TOP_K,
            sem_ref,
        )?;
        let cited = format_cited_context(&search_res.passages, DEFAULT_KNOWLEDGE_CONTEXT_CHARS);
        let folder_names = if cited.passages.is_empty() {
            HashMap::new()
        } else {
            knowledge_folder_names(&store)
        };
        Ok::<_, shale_store::StoreError>((cited, folder_names))
    })
    .await
    {
        Ok(Ok((cited, folder_names))) if !cited.passages.is_empty() => {
            match &mut params.system_prompt {
                Some(existing) if !existing.trim().is_empty() => {
                    existing.push_str("\n\n");
                    existing.push_str(&cited.text);
                }
                _ => {
                    params.system_prompt = Some(cited.text);
                }
            }
            if !suppress_events.load(Ordering::SeqCst)
                && !state.is_conversation_deleted(conversation_id)
            {
                // Only passages that made it into the prompt are sources of the answer.
                let citations: Vec<KnowledgeCitation> = cited
                    .passages
                    .into_iter()
                    .map(|p| cited_passage_to_citation(p, &folder_names))
                    .collect();
                state.emit(CoreEvent::KnowledgeCitationsLoaded {
                    conversation_id,
                    message_id,
                    citations,
                });
            }
        }
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "local knowledge RAG query failed; continuing without citations");
        }
        Err(err) => {
            tracing::error!(error = %err, "local knowledge RAG query task panicked");
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_labels(folders: &[(&str, &str)]) -> Vec<String> {
        let stored = folders
            .iter()
            .enumerate()
            .map(|(ix, (name, root_path))| shale_store::KnowledgeFolder {
                id: ix.to_string(),
                name: (*name).into(),
                root_path: (*root_path).into(),
                enabled: true,
                doc_count: 0,
                chunk_count: 0,
                last_indexed_at: None,
                index_report: None,
            })
            .collect();
        let names = distinct_folder_names(stored, Some(Path::new("/Users/sam")));
        (0..folders.len())
            .map(|ix| names[&ix.to_string()].clone())
            .collect()
    }

    #[test]
    fn folders_with_the_same_name_get_only_the_parents_they_need() {
        assert_eq!(
            folder_labels(&[
                ("docs", "/Users/sam/project-a/docs"),
                ("docs", "/Users/sam/project-b/docs"),
                ("notes", "/Users/sam/notes"),
            ]),
            ["project-a/docs", "project-b/docs", "notes"]
        );
        assert_eq!(
            folder_labels(&[
                ("docs", "/Users/sam/a/app/docs"),
                ("docs", "/Users/sam/b/app/docs"),
                ("docs", "/Users/sam/site/docs"),
            ]),
            ["a/app/docs", "b/app/docs", "site/docs"]
        );
    }

    #[test]
    fn folder_labels_never_show_the_home_path() {
        assert_eq!(
            folder_labels(&[("docs", "/Users/sam/docs"), ("docs", "/Volumes/sam/docs")]),
            ["~/docs", "sam/docs"]
        );
    }

    #[test]
    fn folders_with_the_same_custom_name_keep_it() {
        assert_eq!(
            folder_labels(&[("Manuals", "/data/printer"), ("Manuals", "/data/router")]),
            ["Manuals (printer)", "Manuals (router)"]
        );
    }
}
