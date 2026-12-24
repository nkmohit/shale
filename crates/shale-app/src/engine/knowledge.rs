use std::collections::HashMap;
use std::path::{Component, Path};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::{
    AppPreferences, ConversationId, CoreEvent, KnowledgeCitation, KnowledgeEmbeddingConfig,
    KnowledgeFolderProposal, KnowledgeFolderSummary, KnowledgeIndexState, Message, MessageId,
    ModelParams, NotificationLevel, Role, WindowId,
};
use shale_providers::{OpenAiEmbeddingClient, ProviderError, resolve_embeddings_url};
use shale_store::{
    EmbedError, IndexControl, IndexStats, KnowledgeEmbedder, format_cited_context,
    strip_verbatim_prefix,
};
use tokio::runtime::Handle as RuntimeHandle;
use tokio_util::sync::CancellationToken;

use super::web_tools::last_web_source_number;
use super::*;

pub(super) fn knowledge_folder_to_summary(
    f: shale_store::KnowledgeFolder,
    semantic_chunk_count: Option<u64>,
    activity: Option<KnowledgeIndexState>,
) -> KnowledgeFolderSummary {
    let index_state = match (f.index_state(), activity) {
        // More precise than the error message of the run that found this out.
        (KnowledgeIndexState::Unreachable, Some(KnowledgeIndexState::Failed(_))) => {
            KnowledgeIndexState::Unreachable
        }
        (stored, activity) => activity.unwrap_or(stored),
    };
    KnowledgeFolderSummary {
        index_state,
        storage_bytes: f.index_report.as_ref().and_then(|r| r.storage_bytes),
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
    // Labels are never opened, so both sides can lose the Windows `\\?\` prefix. A long
    // path would otherwise keep it and not be recognized as below the home directory.
    let root_path = strip_verbatim_prefix(root_path);
    let home = home.map(|home| home.to_string_lossy());
    let home = home.as_deref().map(strip_verbatim_prefix);
    let path = Path::new(&*root_path);
    let (prefix, rest) = match home.and_then(|home| path.strip_prefix(&*home).ok()) {
        Some(rest) => (Some("~".to_owned()), rest),
        None => (None, path),
    };
    prefix
        .into_iter()
        .chain(rest.components().filter_map(|part| match part {
            Component::Prefix(drive) => Some(drive.as_os_str().to_string_lossy().into_owned()),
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
        url: None,
    }
}

pub(super) struct TokioEmbeddingAdapter {
    client: Arc<OpenAiEmbeddingClient>,
    handle: RuntimeHandle,
    /// Ends a request in progress when the index run is stopped.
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
                    Err(EmbedError::Unavailable("indexing was stopped".into()))
                }
                vectors = client.embed(&refs) => vectors.map_err(|e| embed_error(&e)),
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

/// What to do with a folder that was dropped or pasted into the chat.
enum DroppedFolder {
    /// Home folder, drive root or similar: never offered for indexing.
    TooBroad(shale_store::BroadRoot),
    AlreadyRegistered(String),
    Eligible(shale_store::KnowledgeFolderPreview),
}

/// Inspects a dropped or pasted folder and asks the UI to confirm it.
///
/// This must stay free of side effects on the store and the embedding endpoint:
/// dropping a folder is not consent to search it in every chat or to upload it.
/// Only [`handle_add_knowledge_folder`], sent once the user confirms, does that.
pub(super) async fn propose_knowledge_folder(
    state: &Arc<EngineState>,
    window_id: WindowId,
    path: String,
) {
    let store = Arc::clone(&state.store);
    let label = std::path::Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let inspected =
        tokio::task::spawn_blocking(move || {
            let canonical = std::fs::canonicalize(&path)?;
            // Checked before counting, so that a whole disk is never walked.
            if let Some(reason) = shale_store::broad_root(&canonical, dirs::home_dir().as_deref()) {
                return Ok(DroppedFolder::TooBroad(reason));
            }
            let canonical_str = canonical.to_string_lossy();
            if let Some(existing) = store.list_knowledge_folders()?.into_iter().find(|folder| {
                folder.root_path == shale_store::simplify_windows_path(&canonical_str)
            }) {
                return Ok(DroppedFolder::AlreadyRegistered(existing.name));
            }
            shale_store::preview_knowledge_folder(&canonical).map(DroppedFolder::Eligible)
        })
        .await;

    match inspected {
        Ok(Ok(DroppedFolder::TooBroad(reason))) => state.notify_window(
            window_id,
            NotificationLevel::Warning,
            "Folder Not Added",
            match reason {
                shale_store::BroadRoot::Home => format!(
                    "`{label}` is or contains your home folder. \
                     Drop a more specific folder instead."
                ),
                shale_store::BroadRoot::Volume => format!(
                    "`{label}` is the top folder of a separate drive, mount or subvolume. \
                     To index all of it, use Settings > Data > Add folder, \
                     or drop a folder inside it."
                ),
            },
        ),
        Ok(Ok(DroppedFolder::AlreadyRegistered(name))) => state.notify_window(
            window_id,
            NotificationLevel::Info,
            "Already a Knowledge Source",
            format!("Use Reindex in Settings > Data to pick up changes in `{name}`."),
        ),
        Ok(Ok(DroppedFolder::Eligible(preview))) if preview.file_count == 0 => state.notify_window(
            window_id,
            NotificationLevel::Warning,
            "Folder Not Added",
            format!("`{label}` contains no files that Shale can index."),
        ),
        Ok(Ok(DroppedFolder::Eligible(preview))) => {
            state.emit(CoreEvent::KnowledgeFolderProposed {
                window_id,
                proposal: KnowledgeFolderProposal {
                    path: preview.root_path,
                    name: preview.name,
                    file_count: preview.file_count,
                    file_limit_reached: preview.file_limit_reached,
                },
            });
        }
        Ok(Err(err)) => state.notify_window(
            window_id,
            NotificationLevel::Error,
            "Knowledge Folder Error",
            format!("Could not read `{label}`: {err}"),
        ),
        Err(err) => tracing::error!(error = %err, "propose_knowledge_folder panicked"),
    }
}

/// What the index of a folder is doing, as far as the database cannot tell.
pub(super) struct KnowledgeIndexActivity {
    state: KnowledgeIndexState,
    /// Stops the run that waits or is in progress. `None` after a failed run.
    cancel: Option<CancellationToken>,
}

/// Why a folder is indexed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexRunKind {
    /// The user added the folder or asked for a new run.
    Requested,
    /// The user confirmed that the folder may be empty or hold other files.
    AsIs,
    /// A first index that was cut off continues at launch.
    Resumed,
}

/// Queues an index run, unless the folder already has one that waits or is in progress.
pub(super) fn enqueue_knowledge_index(
    state: &Arc<EngineState>,
    folder_id: String,
    kind: IndexRunKind,
) {
    let Some(cancel) = state.register_knowledge_index(&folder_id) else {
        return;
    };
    let run_state = Arc::clone(state);
    state.enqueue_lane(LaneKey::KnowledgeIndex, async move {
        index_folder(&run_state, folder_id, kind, cancel).await;
    });
    // Shows the folder as waiting. Another folder may be in progress for a long time.
    let list_state = Arc::clone(state);
    tokio::spawn(async move { list_state.emit_knowledge_folders_updated().await });
}

/// Indexes `folder_id`, keeping its state in the folder list current, and reports
/// the outcome once. Says nothing if the run is stopped.
async fn index_folder(
    state: &Arc<EngineState>,
    folder_id: String,
    kind: IndexRunKind,
    cancel: CancellationToken,
) {
    let indexing = KnowledgeIndexActivity {
        state: KnowledgeIndexState::Indexing,
        cancel: Some(cancel.clone()),
    };
    if !state.update_knowledge_index(&folder_id, &cancel, Some(indexing)) {
        return;
    }
    // Written before the run, because a run that is cut off cannot write it afterwards.
    if kind == IndexRunKind::Resumed && !store_resume_tried(state, &folder_id, true).await {
        // Without the mark, a folder that ends the app would do so at every launch.
        state.update_knowledge_index(&folder_id, &cancel, None);
        state.emit_knowledge_folders_updated().await;
        return;
    }
    state.emit_knowledge_folders_updated().await;
    let embedder = resolve_indexing_embedder(state, &cancel).await;

    let store = Arc::clone(&state.store);
    let fid = folder_id.clone();
    let run_cancel = cancel.clone();
    let result = tokio::task::spawn_blocking(move || {
        let embedder_ref: Option<&dyn KnowledgeEmbedder> =
            embedder.as_ref().map(|e| e as &dyn KnowledgeEmbedder);
        let control = IndexControl {
            is_cancelled: &|| run_cancel.is_cancelled(),
            accept_missing_files: kind == IndexRunKind::AsIs,
        };
        store.index_knowledge_folder_with_control(&fid, embedder_ref, &control)
    })
    .await;
    let (result, ended_by_itself): (Result<IndexStats, String>, bool) = match result {
        Ok(outcome) => (outcome.map_err(|err| err.to_string()), true),
        Err(err) => {
            tracing::error!(error = %err, "knowledge folder index task panicked");
            (Err("indexing stopped unexpectedly".into()), false)
        }
    };

    let failure = result.as_ref().err().map(|message| KnowledgeIndexActivity {
        state: KnowledgeIndexState::Failed(message.clone()),
        cancel: None,
    });
    // A run that was stopped has no outcome to report, whatever it returned.
    if state.update_knowledge_index(&folder_id, &cancel, failure) {
        match result {
            Ok(stats) => state.emit(CoreEvent::KnowledgeFolderIndexed {
                folder_id,
                files_indexed: stats.files_indexed,
                chunks_indexed: stats.chunks_written,
                semantic_chunks_embedded: stats.semantic_chunks_embedded,
                semantic_chunks_failed: stats.semantic_chunks_failed,
                files_skipped: stats.skipped_files.len(),
                files_removed: stats.files_removed,
                doc_count: stats.total_documents,
                chunk_count: stats.total_chunks,
                elapsed_ms: stats.elapsed_ms,
            }),
            Err(message) => {
                // An ordinary error, such as a missing drive, may be gone at the next
                // launch. A crash in the middle of a file would only repeat.
                if kind == IndexRunKind::Resumed && ended_by_itself {
                    store_resume_tried(state, &folder_id, false).await;
                }
                state.notify(NotificationLevel::Error, "Indexing Failed", message);
            }
        }
    }
    state.emit_knowledge_folders_updated().await;
}

/// Records whether the first index of a folder must not start by itself again.
async fn store_resume_tried(state: &Arc<EngineState>, folder_id: &str, tried: bool) -> bool {
    let store = Arc::clone(&state.store);
    let folder_id = folder_id.to_owned();
    match tokio::task::spawn_blocking(move || store.set_first_index_resume_tried(&folder_id, tried))
        .await
    {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "could not store the state of an interrupted index");
            false
        }
        Err(err) => {
            tracing::error!(error = %err, "set_first_index_resume_tried panicked");
            false
        }
    }
}

/// Queues first index runs that never completed, for example because the app was closed.
///
/// Each folder gets one such attempt. If that is cut off too, the files may be what ends
/// the app, so the folder waits for the user. So does a folder that is turned off.
pub(super) async fn resume_interrupted_indexing(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    let folders = match tokio::task::spawn_blocking(move || store.list_knowledge_folders()).await {
        Ok(Ok(folders)) => folders,
        // Already reported when the folder list was loaded.
        Ok(Err(_)) => return,
        Err(err) => {
            tracing::error!(error = %err, "blocking task panicked while loading knowledge folders");
            return;
        }
    };
    for folder in folders {
        let resume_tried = folder.index_report.is_some_and(|r| r.resume_tried);
        if folder.enabled && folder.last_indexed_at.is_none() && !resume_tried {
            enqueue_knowledge_index(state, folder.id, IndexRunKind::Resumed);
        }
    }
}

pub(super) async fn handle_add_knowledge_folder(state: &Arc<EngineState>, path: String) {
    let store = Arc::clone(&state.store);
    let registered = tokio::task::spawn_blocking(move || {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(shale_store::StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "knowledge folder path must not be empty",
            )));
        }
        // Returns the existing folder if the path is already registered.
        store.add_knowledge_folder("", trimmed)
    })
    .await;

    match registered {
        Ok(Ok(folder)) => enqueue_knowledge_index(state, folder.id, IndexRunKind::Requested),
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

pub(super) async fn handle_remove_knowledge_folder(state: &Arc<EngineState>, folder_id: String) {
    let store = Arc::clone(&state.store);
    let fid = folder_id.clone();
    match tokio::task::spawn_blocking(move || store.remove_knowledge_folder(&fid)).await {
        // Also stops a run that was requested after the removal was.
        Ok(Ok(_)) => state.forget_knowledge_index(&folder_id),
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Knowledge Folder Error",
                format!("Could not remove folder: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "remove_knowledge_folder panicked"),
    }
    // Also after a failure: the interface has already hidden a folder that still exists.
    state.emit_knowledge_folders_updated().await;
}

/// `index_stopped` says that turning the folder off stopped its index run.
pub(super) async fn handle_toggle_knowledge_folder(
    state: &Arc<EngineState>,
    folder_id: String,
    enabled: bool,
    index_stopped: bool,
) {
    if index_stopped {
        // The user stopped it, so it does not start by itself at the next launch.
        store_resume_tried(state, &folder_id, true).await;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.toggle_knowledge_folder(&folder_id, enabled))
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Knowledge Folder Error",
                format!("Could not update folder state: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "toggle_knowledge_folder panicked"),
    }
    state.emit_knowledge_folders_updated().await;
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
    fn lock_knowledge_index_activity(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, KnowledgeIndexActivity>> {
        // Each update is a single map operation, so a poisoned map is still valid.
        self.knowledge_index_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Marks the folder as waiting for its index and returns the token that stops the
    /// run, or `None` if a run already waits or is in progress.
    fn register_knowledge_index(&self, folder_id: &str) -> Option<CancellationToken> {
        let mut activities = self.lock_knowledge_index_activity();
        if activities
            .get(folder_id)
            .is_some_and(|activity| activity.cancel.is_some())
        {
            return None;
        }
        // A child of the shutdown token, so that quitting ends a long run as well.
        let cancel = self.shutdown.child_token();
        activities.insert(
            folder_id.to_owned(),
            KnowledgeIndexActivity {
                state: KnowledgeIndexState::Queued,
                cancel: Some(cancel.clone()),
            },
        );
        Some(cancel)
    }

    /// Replaces the activity of the run that `cancel` belongs to. Returns `false`, and
    /// changes nothing, if that run was stopped: a newer one may have taken its place.
    fn update_knowledge_index(
        &self,
        folder_id: &str,
        cancel: &CancellationToken,
        activity: Option<KnowledgeIndexActivity>,
    ) -> bool {
        let mut activities = self.lock_knowledge_index_activity();
        if cancel.is_cancelled() {
            return false;
        }
        match activity {
            Some(activity) => activities.insert(folder_id.to_owned(), activity),
            None => activities.remove(folder_id),
        };
        true
    }

    /// Stops the index run of a folder that waits or is in progress, without waiting for
    /// it to end. Returns whether there was one.
    pub(super) fn cancel_knowledge_index(&self, folder_id: &str) -> bool {
        let mut activities = self.lock_knowledge_index_activity();
        let Some(cancel) = activities.get(folder_id).and_then(|a| a.cancel.clone()) else {
            return false;
        };
        cancel.cancel();
        activities.remove(folder_id);
        true
    }

    /// Drops everything known about the index of a removed folder.
    fn forget_knowledge_index(&self, folder_id: &str) {
        self.cancel_knowledge_index(folder_id);
        self.lock_knowledge_index_activity().remove(folder_id);
    }

    pub(super) async fn emit_knowledge_folders_updated(self: &Arc<Self>) {
        let _emit_order = self.knowledge_folders_emit_lock.lock().await;
        let store = Arc::clone(&self.store);
        let state = Arc::clone(self);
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
            let summaries: Vec<KnowledgeFolderSummary> = {
                let activities = state.lock_knowledge_index_activity();
                folders
                    .into_iter()
                    .map(|folder| {
                        let semantic_chunk_count = semantic_counts
                            .as_ref()
                            .map(|counts| counts.get(&folder.id).copied().unwrap_or(0));
                        let activity = activities.get(&folder.id).map(|a| a.state.clone());
                        knowledge_folder_to_summary(folder, semantic_chunk_count, activity)
                    })
                    .collect()
            };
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
/// `params.system_prompt`, emits `KnowledgeCitationsLoaded`, and returns those
/// citations. Returns `None` if `cancel` fired while waiting for semantic query
/// embeddings.
pub(super) async fn inject_knowledge_context(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    history: &[Message],
    params: &mut ModelParams,
    cancel: &CancellationToken,
    suppress_events: &AtomicBool,
) -> Option<Vec<KnowledgeCitation>> {
    let Some(query_text) = history
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map(|m| m.content.clone())
    else {
        return Some(Vec::new());
    };
    if query_text.trim().is_empty() {
        return Some(Vec::new());
    }

    let store_check = Arc::clone(&state.store);
    let has_enabled_chunks =
        tokio::task::spawn_blocking(move || store_check.has_enabled_knowledge_chunks(None))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);

    if !has_enabled_chunks {
        return Some(Vec::new());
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
                return None;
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

    // Web sources of earlier messages are sent again with their numbers, so this
    // message's passages continue after them.
    let numbers_in_use = last_web_source_number(history);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let sem_ref = semantic_query
            .as_ref()
            .map(|(model, vec)| (model.as_str(), vec.as_slice()));
        let mut search_res = store.query_knowledge_with_semantic_vector(
            None,
            &query_text,
            DEFAULT_KNOWLEDGE_TOP_K,
            sem_ref,
        )?;
        for passage in &mut search_res.passages {
            passage.citation_index += numbers_in_use;
        }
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
            // Only passages that made it into the prompt are sources of the answer.
            let citations: Vec<KnowledgeCitation> = cited
                .passages
                .into_iter()
                .map(|p| cited_passage_to_citation(p, &folder_names))
                .collect();
            if !suppress_events.load(Ordering::SeqCst)
                && !state.is_conversation_deleted(conversation_id)
            {
                state.emit(CoreEvent::KnowledgeCitationsLoaded {
                    conversation_id,
                    message_id,
                    citations: citations.clone(),
                });
            }
            return Some(citations);
        }
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "local knowledge RAG query failed; continuing without citations");
        }
        Err(err) => {
            tracing::error!(error = %err, "local knowledge RAG query task panicked");
        }
    }

    Some(Vec::new())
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
