use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use shale_core::{
    ConversationId, ConversationKnowledgeOverride, ConversationTree, CoreEvent, KnowledgeCitation,
    KnowledgeEmbeddingConfig, KnowledgeFileStatus, KnowledgeFolderProposal, KnowledgeFolderSummary,
    KnowledgeIndexRun, KnowledgeIndexState, Message, MessageId, NotificationLevel, OutsideText,
    ProviderConfig, Role, TextOrigin, WindowId, clean_outside_text,
};
use shale_providers::{
    OpenAiEmbeddingClient, ProviderError, is_loopback_base_url, resolve_embeddings_url,
};
use shale_store::{
    EmbedError, IndexControl, KnowledgeEmbedder, StoreError, StoreResult, format_cited_context,
    resolve_knowledge_root, simplify_windows_path, strip_verbatim_prefix,
};
use tokio::runtime::Handle as RuntimeHandle;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::preferences::read_preferences;
use super::web_tools::last_web_source_number;
use super::*;

/// Minimum time between two progress events of one index run.
const INDEX_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Minimum time between two folder list updates of one index run. They keep the
/// file counts current while batches are committed.
const INDEX_FOLDER_LIST_INTERVAL: Duration = Duration::from_secs(1);

/// Queued and running knowledge index jobs.
///
/// Every index event except completion is emitted while the registry lock is
/// held, so a late progress event can never follow the `KnowledgeIndexEnded`
/// that a cancellation emitted.
#[derive(Default)]
pub(super) struct KnowledgeIndexJobs {
    next_id: u64,
    jobs: Vec<KnowledgeIndexJobEntry>,
    /// Error messages of the last runs that failed in this session, by folder id.
    failures: HashMap<String, String>,
}

struct KnowledgeIndexJobEntry {
    id: u64,
    folder_id: String,
    cancel: CancellationToken,
    /// Whether the run has begun, instead of waiting for others.
    running: bool,
    /// Last progress sent to the windows.
    done: usize,
    total: usize,
}

impl KnowledgeIndexJobs {
    fn has_live_job(&self, folder_id: &str) -> bool {
        self.jobs
            .iter()
            .any(|job| job.folder_id == folder_id && !job.cancel.is_cancelled())
    }

    /// What the index of a folder is doing, as far as the database cannot tell.
    fn activity(&self, folder_id: &str) -> Option<KnowledgeIndexState> {
        let is_running = |job: &KnowledgeIndexJobEntry| {
            job.folder_id == folder_id && job.running && !job.cancel.is_cancelled()
        };
        if self.jobs.iter().any(is_running) {
            Some(KnowledgeIndexState::Indexing)
        } else if self.has_live_job(folder_id) {
            Some(KnowledgeIndexState::Queued)
        } else {
            let message = self.failures.get(folder_id)?;
            Some(KnowledgeIndexState::Failed(message.clone()))
        }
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
        registry.failures.remove(&folder_id);
        registry.jobs.push(KnowledgeIndexJobEntry {
            id,
            folder_id: folder_id.clone(),
            cancel: cancel.clone(),
            running: false,
            done: 0,
            total: 0,
        });
        Some(Self {
            state: Arc::clone(state),
            id,
            folder_id,
            cancel,
        })
    }

    /// Marks the run as begun. Returns `false` if it was stopped while it waited.
    fn start(&self) -> bool {
        let Ok(mut registry) = self.state.knowledge_index_jobs.lock() else {
            return false;
        };
        if self.cancel.is_cancelled() {
            return false;
        }
        if let Some(entry) = registry.jobs.iter_mut().find(|job| job.id == self.id) {
            entry.running = true;
        }
        true
    }

    /// Keeps the error message of a failed run for the folder list. Returns `false`, and
    /// keeps nothing, if the run was stopped.
    fn finish(&self, failure: Option<&String>) -> bool {
        let Ok(mut registry) = self.state.knowledge_index_jobs.lock() else {
            return false;
        };
        if self.cancel.is_cancelled() {
            return false;
        }
        if let Some(message) = failure {
            registry
                .failures
                .insert(self.folder_id.clone(), message.clone());
        }
        true
    }

    fn emit_progress(&self, done: usize, total: usize) {
        let Ok(mut registry) = self.state.knowledge_index_jobs.lock() else {
            return;
        };
        if !self.cancel.is_cancelled() {
            if let Some(entry) = registry.jobs.iter_mut().find(|job| job.id == self.id) {
                (entry.done, entry.total) = (done, total);
            }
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
        excerpt: clean_outside_text(&p.excerpt),
        score: p.score,
        file_hash: Some(p.content_hash),
        file_status: KnowledgeFileStatus::Unknown,
        url: None,
    }
}

/// Copy of `citation` to save with the reply. Its folder name has none of the parent
/// directories that [`distinct_folder_names`] may add for display, because the saved
/// name is also written to exports. Performs a blocking SQLite read.
fn citation_to_save(store: &shale_store::Store, citation: &KnowledgeCitation) -> KnowledgeCitation {
    let mut saved = citation.clone();
    if let Ok(folder) = store.get_knowledge_folder(&citation.folder_id) {
        saved.folder_name = saved_folder_name(folder, dirs::home_dir().as_deref());
    }
    saved.shorten_excerpt();
    saved
}

/// Plain name of `folder`. The home directory is `~`, since its name is the user's.
fn saved_folder_name(folder: shale_store::KnowledgeFolder, home: Option<&Path>) -> String {
    // The stored path usually has no Windows `\\?\` prefix, but a canonical one always does.
    let root = strip_verbatim_prefix(&folder.root_path);
    let is_root = |home: &Path| {
        Path::new(&*root) == Path::new(&*strip_verbatim_prefix(&home.to_string_lossy()))
    };
    let is_home = home
        .is_some_and(|home| is_root(home) || home.canonicalize().is_ok_and(|home| is_root(&home)));
    if is_home { "~".into() } else { folder.name }
}

/// Saves the citations of a reply before the text that uses them is generated, so that
/// they survive a crash or a restart during the reply.
pub(super) async fn save_message_citations(
    state: &Arc<EngineState>,
    message: &Message,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let (conversation_id, message_id) = (message.conversation_id, message.id);
    let is_discarded =
        || suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id);
    let _persist_guard = persist_lock.lock().await;
    if is_discarded() {
        return;
    }
    let store = Arc::clone(&state.store);
    let citations = message.citations.clone();
    match tokio::task::spawn_blocking(move || {
        store.update_message_citations(message_id, &citations)
    })
    .await
    {
        Ok(Ok(())) => {
            state.update_cached_message_citations(conversation_id, message_id, &message.citations);
        }
        Ok(Err(shale_store::StoreError::NotFound { .. })) if is_discarded() => {}
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to save the sources of a reply", err)
        }
        Err(err) => state.report_persistence_error("Saving the sources of a reply failed", err),
    }
}

/// Citations of every finished reply in `tree` that has some, oldest reply first.
///
/// A reply that is still being written can get more web sources while its files are
/// compared, so the result would replace the newer list with an old one.
pub(super) fn cited_messages(tree: &ConversationTree) -> Vec<(MessageId, Vec<KnowledgeCitation>)> {
    let mut cited: Vec<&Message> = tree
        .all_messages()
        .filter(|message| !message.citations.is_empty() && !message.status.is_in_progress())
        .collect();
    cited.sort_by_key(|message| (message.created_at, message.id));
    cited
        .into_iter()
        .map(|message| (message.id, message.citations.clone()))
        .collect()
}

/// Compares the files cited in a conversation that was just opened with the files on
/// disk, and emits one `KnowledgeCitationsLoaded` per reply. Runs in the background,
/// because reading the files can take a while; the opened conversation already shows its
/// saved citations.
pub(super) fn spawn_citation_check(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    cited: Vec<(MessageId, Vec<KnowledgeCitation>)>,
) {
    let _ = spawn_citation_check_inner(
        state,
        conversation_id,
        cited,
        #[cfg(test)]
        None,
    );
}

pub(super) fn spawn_citation_check_inner(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    mut cited: Vec<(MessageId, Vec<KnowledgeCitation>)>,
    #[cfg(test)] after_check: Option<Box<dyn FnOnce() + Send>>,
) -> Option<tokio::task::JoinHandle<()>> {
    // Advance even when empty so an earlier in-flight check for this conversation
    // cannot emit after citations are cleared.
    let generation = state.begin_citation_check(conversation_id);
    if cited.is_empty() {
        return None;
    }
    let state = Arc::clone(state);
    Some(tokio::task::spawn_blocking(move || {
        let all_citations = cited.iter_mut().flat_map(|(_, citations)| citations);
        if let Err(err) = state.store.check_citation_files(all_citations) {
            tracing::warn!(error = %err, "could not compare cited files with the files on disk");
        }
        #[cfg(test)]
        if let Some(hook) = after_check {
            hook();
        }
        if state.is_conversation_deleted(conversation_id)
            || !state.is_current_citation_check(conversation_id, generation)
        {
            return;
        }
        let folder_names = knowledge_folder_names(&state.store);
        for (message_id, mut citations) in cited {
            for citation in &mut citations {
                if let Some(name) = folder_names.get(&citation.folder_id) {
                    citation.folder_name.clone_from(name);
                }
            }
            if !state.emit_citations_if_current(conversation_id, generation, message_id, citations)
            {
                return;
            }
        }
    }))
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
        ProviderError::Protocol(_) | ProviderError::ContextLength { .. } => {
            EmbedError::Rejected(message)
        }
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
    let http_pool = Arc::clone(&state.http_client_pool);
    tokio::task::spawn_blocking(move || {
        let api_key = store.list_provider_configs().ok().and_then(|configs| {
            configs.into_iter().find_map(|cfg| {
                let provider_base = if cfg.base_url.trim().is_empty() {
                    cfg.kind.default_base_url()
                } else {
                    cfg.base_url.as_str()
                };
                if !embedding_endpoint_matches_provider(&config.endpoint_url, provider_base) {
                    return None;
                }
                secrets.get(&cfg.keychain_account).ok().flatten()
            })
        });
        // Built here as well: reading the OS proxy settings and certificate
        // store blocks.
        OpenAiEmbeddingClient::new_with_pool(
            &config.endpoint_url,
            &config.model,
            api_key,
            &http_pool,
        )
        .map(Arc::new)
    })
    .await
    .unwrap_or_else(|err| {
        tracing::error!(error = %err, "embedding client task panicked");
        Err(ProviderError::InvalidConfig(
            "the embedding client could not be built".to_owned(),
        ))
    })
}

/// Builds the embedding client for persisted user preferences
/// (`ui.preferences.v1`). Returns `Ok(None)` when semantic embeddings are
/// disabled or unconfigured, and an error when the configuration is invalid.
async fn configured_knowledge_embedder(
    state: &Arc<EngineState>,
) -> Result<Option<Arc<OpenAiEmbeddingClient>>, ProviderError> {
    let store = Arc::clone(&state.store);
    let loaded = tokio::task::spawn_blocking(move || read_preferences(&store)).await;
    let mut config = match loaded {
        Ok(Ok(Some(decoded))) => decoded.preferences.knowledge_embeddings,
        Ok(Ok(None)) => return Ok(None),
        Ok(Err(err)) => {
            return Err(ProviderError::InvalidConfig(format!(
                "could not read the embedding settings: {err}"
            )));
        }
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
/// configuration is reported once and triggers automatic lexical fallback.
///
/// A `local_only` turn (see [`ModelParams::local_only`]) also gets no client for a hosted
/// endpoint, which would receive the text of the message.
pub(super) async fn resolve_knowledge_embedder(
    state: &Arc<EngineState>,
    local_only: bool,
) -> Option<Arc<OpenAiEmbeddingClient>> {
    configured_knowledge_embedder(state)
        .await
        .unwrap_or_else(|err| {
            let model = state.current_preferences().knowledge_embeddings.model;
            warn_semantic_fallback(state, &model, &err.to_string());
            None
        })
        .filter(|client| {
            !local_only
                || shale_core::endpoint_class(client.endpoint_url())
                    == shale_core::EndpointClass::Local
        })
}

/// Tells the user that a chat turn searched Local Knowledge by keywords only, although semantic
/// embeddings are configured. Every message would repeat the same problem, so it is shown again
/// only after a different problem or a successful embedding request.
fn warn_semantic_fallback(state: &EngineState, model: &str, problem: &str) {
    tracing::warn!(
        model,
        problem,
        "semantic retrieval unavailable; falling back to built-in lexical retrieval"
    );
    let message = format!(
        "The embedding model \"{}\" could not be used, so only keyword search is used: {problem}",
        model.trim()
    );
    let is_new = state
        .reported_semantic_fallback
        .lock()
        .is_ok_and(|mut reported| reported.replace(message.clone()).as_ref() != Some(&message));
    if is_new {
        state.notify(
            NotificationLevel::Warning,
            "Semantic Embeddings Unavailable",
            message,
        );
    }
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

/// Lists file names for a notification: the first three, then how many more.
pub(super) fn summarize_file_names(files: &[String]) -> String {
    const NAMED_FILES: usize = 3;
    let mut names = files[..files.len().min(NAMED_FILES)].join(", ");
    if files.len() > NAMED_FILES {
        names.push_str(&format!(" and {} more", files.len() - NAMED_FILES));
    }
    names
}

/// Tells the user which newly indexed files may contain wrong characters.
fn notify_doubtful_files(state: &Arc<EngineState>, files: &[String]) {
    if files.is_empty() {
        return;
    }
    let names = summarize_file_names(files);
    state.notify(
        NotificationLevel::Warning,
        "Check Indexed Text",
        format!(
            "Some characters may be wrong, because the text encoding was guessed or the text is damaged: {names}."
        ),
    );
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
/// Only [`enqueue_add_knowledge_folder`], sent once the user confirms, does that.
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

/// Registers a knowledge folder and queues its first index. Registration does not
/// wait for running indexes, so the folder is listed (and can be toggled, cancelled,
/// or removed) even while another folder is being indexed.
pub(super) fn enqueue_add_knowledge_folder(state: &Arc<EngineState>, path: String) {
    enqueue_add_resolved_folder(state, move || {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "knowledge folder path must not be empty",
            )));
        }
        resolve_knowledge_root(trimmed)
    });
}

/// Adds the folder that `resolve_root` finds.
///
/// Messages wait for the `KnowledgeFolders` lane, and looking up a path on a network
/// share that does not answer can take minutes. So the lookup runs outside the lane,
/// between two short steps in it.
fn enqueue_add_resolved_folder<F>(state: &Arc<EngineState>, resolve_root: F)
where
    F: FnOnce() -> StoreResult<PathBuf> + Send + 'static,
{
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::KnowledgeFolders, async move {
        let store = Arc::clone(&s.store);
        let listed = tokio::task::spawn_blocking(move || store.list_knowledge_folders()).await;
        let known_folders = match listed {
            Ok(Ok(folders)) => folders,
            Ok(Err(err)) => {
                notify_folder_error(&s, &err);
                return;
            }
            Err(err) => {
                tracing::error!(error = %err, "list_knowledge_folders panicked");
                return;
            }
        };
        tokio::spawn(async move {
            let resolved = tokio::select! {
                biased;
                () = s.shutdown.cancelled() => return,
                resolved = tokio::task::spawn_blocking(resolve_root) => resolved,
            };
            match resolved {
                Ok(Ok(root)) => {
                    let lane_state = Arc::clone(&s);
                    s.enqueue_lane(LaneKey::KnowledgeFolders, async move {
                        register_knowledge_folder(&lane_state, root, known_folders).await;
                    });
                }
                Ok(Err(err)) => notify_folder_error(&s, &err),
                Err(err) => tracing::error!(error = %err, "knowledge root lookup panicked"),
            }
        });
    });
}

fn notify_folder_error(state: &Arc<EngineState>, err: &StoreError) {
    state.notify(
        NotificationLevel::Error,
        "Knowledge Folder Error",
        format!("{err}"),
    );
}

/// Second step of adding a folder. `known_folders` is the list from the first step.
async fn register_knowledge_folder(
    state: &Arc<EngineState>,
    root: PathBuf,
    known_folders: Vec<shale_store::KnowledgeFolder>,
) {
    let store = Arc::clone(&state.store);
    let res = tokio::task::spawn_blocking(move || {
        // A folder that was removed while its path was being looked up stays removed:
        // the removal is the later request.
        let root_path = root.to_string_lossy();
        let root_path = simplify_windows_path(&root_path);
        if let Some(known) = known_folders.iter().find(|f| f.root_path == root_path)
            && let Err(StoreError::NotFound { .. }) = store.get_knowledge_folder(&known.id)
        {
            return Ok(None);
        }
        store.register_knowledge_root("", &root).map(Some)
    })
    .await;

    match res {
        Ok(Ok(Some(folder))) => {
            state.emit_knowledge_folders_updated().await;
            enqueue_knowledge_index(state, folder.id, IndexRunKind::Requested);
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => notify_folder_error(state, &err),
        Err(err) => tracing::error!(error = %err, "register_knowledge_root panicked"),
    }
}

/// Queues an index run, unless the folder already has one that waits or is in progress.
pub(super) fn enqueue_knowledge_index(
    state: &Arc<EngineState>,
    folder_id: String,
    kind: IndexRunKind,
) {
    if state.has_live_knowledge_index(&folder_id) {
        return;
    }
    let Some(job) = KnowledgeIndexJob::register(state, folder_id) else {
        return;
    };
    state.enqueue_lane(LaneKey::KnowledgeIndex, async move {
        run_knowledge_index(job, kind).await;
    });
    // Shows the folder as waiting. Another folder may be in progress for a long time.
    let list_state = Arc::clone(state);
    tokio::spawn(async move { list_state.emit_knowledge_folders_updated().await });
}

/// Indexes the folder of `job`, keeping its state in the folder list current, and
/// reports the outcome once. Says nothing if the run is stopped.
async fn run_knowledge_index(job: KnowledgeIndexJob, kind: IndexRunKind) {
    if !job.start() {
        return;
    }
    let state = Arc::clone(&job.state);
    // Written before the run, because a run that is cut off cannot write it afterwards.
    if kind == IndexRunKind::Resumed && !store_resume_tried(&state, &job.folder_id, true).await {
        // Without the mark, a folder that ends the app would do so at every launch.
        drop(job);
        state.emit_knowledge_folders_updated().await;
        return;
    }
    state.emit_knowledge_folders_updated().await;
    let job = Arc::new(job);
    let embedder = resolve_indexing_embedder(&state, &job.cancel).await;
    let store = Arc::clone(&state.store);
    let blocking_job = Arc::clone(&job);
    let runtime = RuntimeHandle::current();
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
        let last_listed: Cell<Option<Instant>> = Cell::new(None);
        let on_commit = || {
            let due = last_listed
                .get()
                .is_none_or(|at| at.elapsed() >= INDEX_FOLDER_LIST_INTERVAL);
            if due {
                last_listed.set(Some(Instant::now()));
                runtime.block_on(blocking_job.state.emit_knowledge_folders_updated());
            }
        };
        let result = store.index_knowledge_folder_with_control(
            &blocking_job.folder_id,
            embedder_ref,
            &IndexControl {
                is_cancelled: &|| blocking_job.cancel.is_cancelled(),
                on_progress: &on_progress,
                on_commit: &on_commit,
                accept_missing_files: kind == IndexRunKind::AsIs,
            },
        );
        let folder = store.get_knowledge_folder(&blocking_job.folder_id);
        (result, folder.ok().map(|folder| folder.name))
    })
    .await;

    let (result, folder_name, ended_by_itself) = match res {
        Ok((outcome, name)) => (outcome.map_err(|err| err.to_string()), name, true),
        Err(err) => {
            tracing::error!(error = %err, "knowledge folder index panicked");
            (Err("indexing stopped unexpectedly".into()), None, false)
        }
    };

    // Also after a stop: the next run skips these files as unchanged.
    if let Ok(stats) = &result {
        notify_doubtful_files(&state, &stats.doubtful_files);
        notify_unreadable_pdfs(&state, stats.pdfs_unreadable);
    }
    // A run that was stopped has no outcome to report, whatever it returned.
    if job.finish(result.as_ref().err()) {
        match result {
            Ok(stats) => state.emit(CoreEvent::KnowledgeFolderIndexed {
                folder_id: job.folder_id.clone(),
                folder_name,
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
                    store_resume_tried(&state, &job.folder_id, false).await;
                }
                state.notify(NotificationLevel::Error, "Indexing Failed", message);
            }
        }
    }
    // The list shows the folder as being indexed for as long as the job exists.
    drop(job);
    // Also after a stop or an error: the batches committed before changed the counts.
    state.emit_knowledge_folders_updated().await;
}

/// Stops the index of `folder_id` immediately, without waiting in a lane.
pub(super) fn dispatch_cancel_knowledge_index(state: &Arc<EngineState>, folder_id: &str) {
    if state.cancel_knowledge_index(folder_id) {
        // The user stopped it, so it does not start by itself at the next launch.
        let s = Arc::clone(state);
        let folder_id = folder_id.to_owned();
        state.enqueue_lane(LaneKey::KnowledgeFolders, async move {
            store_resume_tried(&s, &folder_id, true).await;
            s.emit_knowledge_folders_updated().await;
        });
        state.notify(
            NotificationLevel::Info,
            "Indexing Stopped",
            "Files indexed so far are kept. Reindex the folder to finish.",
        );
        return;
    }
    // Only a window that missed the end of the run still offers Cancel. Repeat the
    // event for it. The lock rules out a run that was queued a moment ago.
    if let Ok(registry) = state.knowledge_index_jobs.lock()
        && !registry.has_live_job(folder_id)
    {
        state.emit(CoreEvent::KnowledgeIndexEnded {
            folder_id: folder_id.to_owned(),
        });
    }
}

/// Warns when PDFs are missing from the index, wholly or partly, after a run.
fn notify_unreadable_pdfs(state: &EngineState, pdfs_unreadable: usize) {
    if pdfs_unreadable == 0 {
        return;
    }
    let subject = shale_ui::theme::count_label(pdfs_unreadable as u64, "PDF", "PDFs");
    state.notify(
        NotificationLevel::Warning,
        "Some PDF Text Not Indexed",
        format!(
            "{subject} could not be fully read: encrypted, using embedded font encodings Shale can't decode, or too large when unpacked."
        ),
    );
}

pub(super) async fn handle_remove_knowledge_folder(state: &Arc<EngineState>, folder_id: String) {
    let store = Arc::clone(&state.store);
    let fid = folder_id.clone();
    match tokio::task::spawn_blocking(move || store.remove_knowledge_folder(&fid)).await {
        // Also stops an index queued after dispatch cancelled the earlier ones, by an
        // Add of the same path that was still ahead in this lane.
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
    // Also after a failure: the folder still exists, so it must be shown again
    // before it can be searched again.
    state.emit_knowledge_folders_updated().await;
    state
        .lock_knowledge_folders_being_removed()
        .remove(&folder_id);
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

pub(super) async fn handle_set_conversation_knowledge_folder(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    folder_id: String,
    enabled: Option<bool>,
) {
    let store = Arc::clone(&state.store);
    let fid = folder_id.clone();
    let error = match tokio::task::spawn_blocking(move || {
        store.set_conversation_knowledge_folder(conversation_id, &fid, enabled)
    })
    .await
    {
        Ok(Ok(())) => None,
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if state.is_conversation_deleted(conversation_id) =>
        {
            return;
        }
        Ok(Err(err)) => Some(err.to_string()),
        Err(err) => Some(err.to_string()),
    };
    state.track_unsaved_knowledge_exclusion(conversation_id, folder_id, enabled, error.is_none());
    if let Some(error) = error {
        let consequence = if enabled == Some(false) {
            " The folder stays off in this chat until Shale closes."
        } else {
            ""
        };
        state.notify(
            NotificationLevel::Error,
            "Knowledge Folder Error",
            format!("Could not save this conversation's folder choice: {error}.{consequence}"),
        );
    }
    // Also after a failure, so the UI shows the folders that retrieval will use.
    state.emit_knowledge_overrides_updated().await;
}

pub(super) async fn handle_acknowledge_knowledge_disclosure(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.set_setting(KNOWLEDGE_DISCLOSURE_SETTING_KEY, "true")
    })
    .await
    {
        Ok(Ok(())) => {}
        // The notice then appears again, which is better than never being seen.
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to record knowledge disclosure");
        }
        Err(err) => tracing::error!(error = %err, "knowledge disclosure task panicked"),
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
            state.report_partial_knowledge_search(res.vector_coverage);
            state.release_knowledge_vectors_when_idle();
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
            state.notify(
                NotificationLevel::Error,
                "Knowledge Search Failed",
                format!("Local Knowledge could not be searched: {err}"),
            );
            // Clears the hits of the previous query, which would look like results of this one.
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
            state.report_indexed_files_error(&err);
        }
        Err(err) => tracing::error!(error = %err, "list_indexed_files task panicked"),
    }
}

impl EngineState {
    fn report_indexed_files_error(&self, err: &shale_store::StoreError) {
        tracing::warn!(error = %err, "list_indexed_files failed");
        self.notify(
            NotificationLevel::Error,
            "Indexed Files Unavailable",
            format!("The list of indexed files could not be loaded: {err}"),
        );
    }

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

    fn has_live_knowledge_index(&self, folder_id: &str) -> bool {
        self.knowledge_index_jobs
            .lock()
            .is_ok_and(|registry| registry.has_live_job(folder_id))
    }

    /// Drops everything known about the index of a removed folder.
    fn forget_knowledge_index(&self, folder_id: &str) {
        self.cancel_knowledge_index(folder_id);
        if let Ok(mut registry) = self.knowledge_index_jobs.lock() {
            registry.failures.remove(folder_id);
        }
    }

    /// Tells windows which indexes are queued or running, for one that missed the
    /// events so far. Of several runs of a folder, the first one is under way.
    pub(super) fn emit_knowledge_indexes_running(&self) {
        let Ok(registry) = self.knowledge_index_jobs.lock() else {
            return;
        };
        let mut indexes: Vec<KnowledgeIndexRun> = Vec::new();
        for job in registry.jobs.iter().filter(|j| !j.cancel.is_cancelled()) {
            if indexes.iter().all(|run| run.folder_id != job.folder_id) {
                indexes.push(KnowledgeIndexRun {
                    folder_id: job.folder_id.clone(),
                    done: job.done,
                    total: job.total,
                });
            }
        }
        self.emit(CoreEvent::KnowledgeIndexesRunning { indexes });
    }

    /// Waits until every folder change queued so far has been persisted, so a
    /// message sent right after a toggle or removal does not cite that folder.
    ///
    /// Nothing in this lane may touch a knowledge folder on disk: a drive that does
    /// not answer would hold up every message.
    async fn wait_for_knowledge_folder_changes(&self) {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        self.enqueue_lane(LaneKey::KnowledgeFolders, async move {
            let _ = done_tx.send(());
        });
        // An error means the lane was dropped at shutdown; there is nothing to wait for.
        let _ = done_rx.await;
    }

    pub(super) async fn emit_knowledge_overrides_updated(self: &Arc<Self>) {
        let _emit_order = self.knowledge_override_emit_lock.lock().await;
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.list_conversation_knowledge_overrides())
            .await
        {
            Ok(Ok(mut overrides)) => {
                for (conversation_id, folder_id) in self.lock_unsaved_knowledge_exclusions().iter()
                {
                    overrides.retain(|o| {
                        o.conversation_id != *conversation_id || o.folder_id != *folder_id
                    });
                    overrides.push(ConversationKnowledgeOverride {
                        conversation_id: *conversation_id,
                        folder_id: folder_id.clone(),
                        enabled: false,
                    });
                }
                self.emit(CoreEvent::ConversationKnowledgeOverridesUpdated { overrides });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Knowledge Base Error",
                    format!("Failed to load per-conversation knowledge folders: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading knowledge overrides");
            }
        }
    }

    /// Remembers a folder that was turned off for a conversation but could not be
    /// saved, and forgets it once a later choice for that folder is saved.
    pub(super) fn track_unsaved_knowledge_exclusion(
        &self,
        conversation_id: ConversationId,
        folder_id: String,
        enabled: Option<bool>,
        saved: bool,
    ) {
        let mut exclusions = self.lock_unsaved_knowledge_exclusions();
        if saved {
            exclusions.remove(&(conversation_id, folder_id));
        } else if enabled == Some(false) {
            exclusions.insert((conversation_id, folder_id));
        }
    }

    /// Gives a fork the unsaved exclusions of its source.
    pub(super) fn copy_unsaved_knowledge_exclusions(
        &self,
        source: ConversationId,
        target: ConversationId,
    ) {
        let mut exclusions = self.lock_unsaved_knowledge_exclusions();
        let copied: Vec<_> = exclusions
            .iter()
            .filter(|(id, _)| *id == source)
            .map(|(_, folder_id)| (target, folder_id.clone()))
            .collect();
        exclusions.extend(copied);
    }

    fn lock_unsaved_knowledge_exclusions(
        &self,
    ) -> std::sync::MutexGuard<'_, HashSet<(ConversationId, String)>> {
        // Each update is a single set operation, so a poisoned set is still valid,
        // and ignoring it could send excerpts from an excluded folder.
        self.unsaved_knowledge_exclusions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Tells the user that a search could not compare every passage, once per start
    /// for each of the two reasons.
    pub(super) fn report_partial_knowledge_search(
        &self,
        coverage: shale_store::KnowledgeVectorCoverage,
    ) {
        let notices = &self.partial_knowledge_search_notices;
        let shown = if coverage.over_limit {
            &notices.over_limit
        } else {
            &notices.memory_in_use
        };
        if coverage.is_complete() || shown.swap(true, Ordering::Relaxed) {
            return;
        }
        let (compared, total) = (coverage.compared, coverage.total);
        let message = if coverage.over_limit {
            format!(
                "The searched knowledge folders have {total} passages, more than Shale can keep in memory. Passages that share no word with the search were only looked for among {compared} of them. To search all of them, turn off folders that you do not need."
            )
        } else {
            format!(
                "Other searches were using the memory for knowledge folders. Passages that share no word with this search were only looked for among {compared} of {total}. The next search can look at all of them again."
            )
        };
        self.notify(
            NotificationLevel::Warning,
            "Not All Passages Were Compared",
            message,
        );
    }

    /// Frees the vectors that a search loaded once no search uses them any more. The task ends
    /// with the last vector, so that nothing wakes up an idle app.
    pub(super) fn release_knowledge_vectors_when_idle(self: &Arc<Self>) {
        let has_vectors = |state: &Self| state.store.knowledge_vector_memory().used_bytes > 0;
        if !has_vectors(self)
            || self
                .knowledge_vector_release_scheduled
                .swap(true, Ordering::AcqRel)
        {
            return;
        }
        let state = Arc::clone(self);
        tokio::spawn(async move {
            while has_vectors(&state) {
                tokio::select! {
                    () = state.shutdown.cancelled() => return,
                    () = tokio::time::sleep(KNOWLEDGE_VECTOR_RELEASE_INTERVAL) => {}
                }
                state
                    .store
                    .release_idle_knowledge_vectors(KNOWLEDGE_VECTOR_IDLE_TIME);
            }
            state
                .knowledge_vector_release_scheduled
                .store(false, Ordering::Release);
            // A search may have loaded some just before the line above.
            state.release_knowledge_vectors_when_idle();
        });
    }

    /// Keeps a folder out of every search until its queued removal has run.
    pub(super) fn exclude_knowledge_folder_being_removed(&self, folder_id: &str) {
        self.lock_knowledge_folders_being_removed()
            .insert(folder_id.to_owned());
    }

    fn lock_knowledge_folders_being_removed(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        // A poisoned set is still valid, as for the unsaved exclusions.
        self.knowledge_folders_being_removed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Folders the conversation retrieves from, without those it turned off but
    /// could not save and those being removed. Reads SQLite, so call it on a
    /// blocking thread.
    pub(super) fn selected_knowledge_folder_ids_blocking(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Vec<String>, shale_store::StoreError> {
        let mut ids = self
            .store
            .conversation_knowledge_folder_ids(conversation_id)?;
        let exclusions = self.lock_unsaved_knowledge_exclusions();
        if !exclusions.is_empty() {
            ids.retain(|id| !exclusions.contains(&(conversation_id, id.clone())));
        }
        drop(exclusions);
        let being_removed = self.lock_knowledge_folders_being_removed();
        ids.retain(|id| !being_removed.contains(id));
        Ok(ids)
    }

    /// Tells the user that knowledge excerpts are about to be sent to a provider
    /// outside this device, on every such turn until they have closed the notice.
    /// Does nothing for loopback base URLs, although a gateway there can still
    /// pass the excerpts on: only the address is known.
    async fn disclose_remote_knowledge_use(self: &Arc<Self>, provider: &ProviderConfig) {
        if is_loopback_base_url(provider.kind, &provider.base_url) {
            return;
        }
        let store = Arc::clone(&self.store);
        let acknowledged = tokio::task::spawn_blocking(move || {
            store.get_setting(KNOWLEDGE_DISCLOSURE_SETTING_KEY)
        })
        .await;
        match acknowledged {
            Ok(Ok(Some(_))) => return,
            Ok(Ok(None)) => {}
            // Showing the notice again is better than never showing it.
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "failed to read knowledge disclosure state");
            }
            Err(err) => tracing::error!(error = %err, "knowledge disclosure task panicked"),
        }
        self.emit(CoreEvent::KnowledgeDisclosureRequired {
            provider_name: provider.display_name.clone(),
        });
    }

    pub(super) async fn emit_knowledge_folders_updated(self: &Arc<Self>) {
        let _emit_order = self.knowledge_folders_emit.lock().await;
        let store = Arc::clone(&self.store);
        let state = Arc::clone(self);
        match tokio::task::spawn_blocking(move || {
            let folders = store.list_knowledge_folders()?;
            // Unreadable preferences mean no embedder, as in `resolve_knowledge_embedder`.
            let semantic_counts = match read_preferences(&store)
                .ok()
                .flatten()
                .map(|decoded| decoded.preferences.knowledge_embeddings)
                .filter(|embeddings| embeddings.is_configured())
            {
                Some(embeddings) => Some(store.semantic_chunk_counts(&embeddings.model)?),
                None => None,
            };
            let summaries: Vec<KnowledgeFolderSummary> = {
                let registry = state.knowledge_index_jobs.lock().ok();
                folders
                    .into_iter()
                    .map(|folder| {
                        let semantic_chunk_count = semantic_counts
                            .as_ref()
                            .map(|counts| counts.get(&folder.id).copied().unwrap_or(0));
                        let activity = registry.as_ref().and_then(|r| r.activity(&folder.id));
                        knowledge_folder_to_summary(folder, semantic_chunk_count, activity)
                    })
                    .collect()
            };
            let files = store.list_indexed_files("", 200);
            Ok::<_, shale_store::StoreError>((summaries, files))
        })
        .await
        {
            Ok(Ok((folders, files))) => {
                self.emit(CoreEvent::KnowledgeFoldersUpdated { folders });
                match files {
                    Ok(files) => self.emit(CoreEvent::IndexedFilesLoaded { files }),
                    Err(err) => self.report_indexed_files_error(&err),
                }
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

/// Passages retrieved for one turn.
#[derive(Debug, Default)]
pub(super) struct KnowledgeContext {
    pub(super) citations: Vec<KnowledgeCitation>,
    /// The passages as framed `<retrieved_document>` blocks, with the question that they
    /// were searched for, or `None` without any.
    framed: Option<(MessageId, String)>,
}

impl KnowledgeContext {
    pub(super) fn without_passages(citations: Vec<KnowledgeCitation>) -> Self {
        Self {
            citations,
            framed: None,
        }
    }

    pub(super) fn has_passages(&self) -> bool {
        self.framed.is_some()
    }

    /// Puts the passages in front of the user's question in `request`. It is found by its
    /// ID, because a continued reply adds a message of Shale's own after it.
    ///
    /// They never go into the system prompt, which the model trusts most. Only the
    /// request gets them, so the saved chat holds just what the user wrote.
    pub(super) fn add_to_request(&self, request: &mut [Message]) {
        if let Some((question, framed)) = &self.framed
            && let Some(message) = request.iter_mut().rfind(|m| m.id == *question)
        {
            message.content = format!("{framed}\n\n{}", message.content);
        }
    }
}

/// Performs optional Local Knowledge RAG retrieval for a streaming turn.
///
/// Searches only the folders selected for the conversation: its own overrides,
/// then the folder defaults. Adds the citations to `assistant_msg` in the form to save,
/// emits `KnowledgeCitationsLoaded`, and returns the passages for this turn with the
/// citations of the reply. Returns `None` if `cancel` fired while waiting for
/// folder changes or semantic query embeddings.
///
/// A continued reply already has sources, and its text uses their numbers. They stay,
/// and only passages that are not among them get new numbers.
pub(super) async fn retrieve_knowledge_context(
    state: &Arc<EngineState>,
    provider: &ProviderConfig,
    assistant_msg: &mut Message,
    history: &[Message],
    local_only: bool,
    cancel: &CancellationToken,
    suppress_events: &AtomicBool,
) -> Option<KnowledgeContext> {
    let (conversation_id, message_id) = (assistant_msg.conversation_id, assistant_msg.id);
    let mut citations = assistant_msg.citations.clone();
    let Some((question, query_text)) = history
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map(|m| (m.id, m.content.clone()))
    else {
        return Some(KnowledgeContext::without_passages(citations));
    };
    if query_text.trim().is_empty() {
        return Some(KnowledgeContext::without_passages(citations));
    }

    // The reply goes on without passages, but the user must know that it is not grounded.
    let warn_unavailable = |err: &dyn std::fmt::Display| {
        tracing::warn!(error = %err, "local knowledge retrieval failed; continuing without citations");
        if !suppress_events.load(Ordering::SeqCst)
            && !state.is_conversation_deleted(conversation_id)
        {
            state.notify(
                NotificationLevel::Warning,
                "Local Knowledge Unavailable",
                format!("This reply does not use your knowledge folders: {err}"),
            );
        }
    };

    tokio::select! {
        biased;
        () = cancel.cancelled() => return None,
        () = state.wait_for_knowledge_folder_changes() => {}
    }

    // The queries below search at most these folders. The selection is read again
    // before the search, because embedding the query can take long.
    let state_check = Arc::clone(state);
    let selected = tokio::task::spawn_blocking(move || {
        let ids = state_check.selected_knowledge_folder_ids_blocking(conversation_id)?;
        let has_chunks = state_check.store.has_enabled_knowledge_chunks(Some(&ids))?;
        Ok::<_, shale_store::StoreError>(has_chunks.then_some(ids))
    })
    .await;
    let mut folder_ids = match selected {
        Ok(Ok(Some(ids))) => ids,
        Ok(Ok(None)) => return Some(KnowledgeContext::without_passages(citations)),
        Ok(Err(err)) => {
            warn_unavailable(&err);
            return Some(KnowledgeContext::without_passages(citations));
        }
        Err(err) => {
            warn_unavailable(&err);
            return Some(KnowledgeContext::without_passages(citations));
        }
    };

    let embedder = resolve_knowledge_embedder(state, local_only).await;
    let semantic_query: Option<(String, Vec<f32>)> = if let Some(client) = embedder {
        let store_sem = Arc::clone(&state.store);
        let model_id_check = client.model_id().to_owned();
        let semantic_folder_ids = folder_ids.clone();
        let has_matching_semantic = match tokio::task::spawn_blocking(move || {
            store_sem.has_enabled_semantic_chunks(Some(&semantic_folder_ids), &model_id_check)
        })
        .await
        {
            Ok(Ok(has_matching)) => has_matching,
            Ok(Err(err)) => {
                warn_semantic_fallback(state, client.model_id(), &err.to_string());
                false
            }
            Err(err) => {
                warn_semantic_fallback(state, client.model_id(), &err.to_string());
                false
            }
        };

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
                    if let Ok(mut reported) = state.reported_semantic_fallback.lock() {
                        *reported = None;
                    }
                    Some((client.model_id().to_owned(), vecs.remove(0)))
                }
                Some(Ok(_)) => {
                    warn_semantic_fallback(
                        state,
                        client.model_id(),
                        "the endpoint returned an unexpected number of vectors",
                    );
                    None
                }
                Some(Err(err)) => {
                    warn_semantic_fallback(state, client.model_id(), &err.to_string());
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

    // A folder that was turned off or removed during the embedding counts as well.
    tokio::select! {
        biased;
        () = cancel.cancelled() => return None,
        () = state.wait_for_knowledge_folder_changes() => {}
    }

    // Web sources of earlier messages are sent again with their numbers, so this
    // message's passages continue after them.
    let earlier = citations.clone();
    let numbers_in_use = earlier
        .iter()
        .map(|citation| citation.citation_index)
        .fold(last_web_source_number(history), usize::max);
    let state_search = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        let store = &state_search.store;
        // Leave out a folder that was turned off or removed during the embedding.
        // One turned on meanwhile counts from the next message.
        let still_selected =
            state_search.selected_knowledge_folder_ids_blocking(conversation_id)?;
        folder_ids.retain(|id| still_selected.contains(id));
        let sem_ref = semantic_query
            .as_ref()
            .map(|(model, vec)| (model.as_str(), vec.as_slice()));
        let mut search_res = store.query_knowledge_with_semantic_vector(
            Some(&folder_ids),
            &query_text,
            DEFAULT_KNOWLEDGE_TOP_K,
            sem_ref,
        )?;
        state_search.report_partial_knowledge_search(search_res.vector_coverage);
        state_search.release_knowledge_vectors_when_idle();
        let mut next_number = numbers_in_use + 1;
        for passage in &mut search_res.passages {
            let known = earlier.iter().find(|citation| {
                citation.url.is_none()
                    && citation.folder_id == passage.folder_id
                    && citation.relative_path == passage.relative_path
                    && citation.start_line == passage.start_line
                    && citation.end_line == passage.end_line
                    && citation.file_hash.as_ref() == Some(&passage.content_hash)
            });
            passage.citation_index = known.map_or(next_number, |citation| citation.citation_index);
            next_number += usize::from(known.is_none());
        }
        let cited = format_cited_context(&search_res.passages, DEFAULT_KNOWLEDGE_CONTEXT_CHARS);
        let folder_names = if cited.passages.is_empty() {
            HashMap::new()
        } else {
            knowledge_folder_names(store)
        };
        // Only passages that made it into the prompt are sources of the answer.
        let new_citations: Vec<KnowledgeCitation> = cited
            .passages
            .into_iter()
            .filter(|p| p.citation_index > numbers_in_use)
            .map(|p| cited_passage_to_citation(p, &folder_names))
            .collect();
        let saved: Vec<KnowledgeCitation> = new_citations
            .iter()
            .map(|citation| citation_to_save(store, citation))
            .collect();
        Ok::<_, shale_store::StoreError>((cited.text, new_citations, saved))
    })
    .await
    {
        Ok(Ok((context, new_citations, saved))) if !context.is_empty() => {
            if !cancel.is_cancelled() {
                state.disclose_remote_knowledge_use(provider).await;
            }
            citations.extend(new_citations);
            let framed = OutsideText {
                origin: TextOrigin::Knowledge,
                name: "",
                text: &context,
            }
            .framed();
            assistant_msg.citations.extend(saved);
            if !suppress_events.load(Ordering::SeqCst)
                && !state.is_conversation_deleted(conversation_id)
            {
                state.emit(CoreEvent::KnowledgeCitationsLoaded {
                    conversation_id,
                    message_id,
                    citations: citations.clone(),
                });
            }
            return Some(KnowledgeContext {
                citations,
                framed: Some((question, framed)),
            });
        }
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            warn_unavailable(&err);
        }
        Err(err) => {
            warn_unavailable(&err);
        }
    }

    Some(KnowledgeContext::without_passages(citations))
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
    fn saved_folder_names_hold_no_parent_directory_and_not_the_user_name() {
        let home = tempfile::tempdir().unwrap();
        let docs = home.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        let store =
            shale_store::Store::open_in_memory(Arc::new(shale_store::MemorySecretStore::new()))
                .unwrap();
        let docs = store.add_knowledge_folder("", &docs).unwrap();
        let root = store.add_knowledge_folder("sam", home.path()).unwrap();
        for (stored, home) in [
            (r"C:\Users\sam", r"\\?\C:\Users\sam"),
            (r"\\?\C:\Users\sam", r"C:\Users\sam"),
        ] {
            let mut folder = root.clone();
            folder.root_path = stored.into();
            assert_eq!(saved_folder_name(folder, Some(Path::new(home))), "~");
        }
        assert_eq!(saved_folder_name(docs, Some(home.path())), "docs");
        assert_eq!(saved_folder_name(root, Some(home.path())), "~");
    }

    #[test]
    fn folders_with_the_same_custom_name_keep_it() {
        assert_eq!(
            folder_labels(&[("Manuals", "/data/printer"), ("Manuals", "/data/router")]),
            ["Manuals (printer)", "Manuals (router)"]
        );
    }
}

#[cfg(test)]
mod folder_change_tests {
    use std::future::Future;
    use std::path::Path;
    use std::sync::mpsc as std_mpsc;

    use tokio::sync::oneshot;

    use super::super::tests::test_engine_state;
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(20);

    async fn in_time<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(TIMEOUT, future)
            .await
            .expect("timed out")
    }

    async fn next_event<T>(
        rx: &mut crate::event_channel::CoreEventReceiver,
        mut pick: impl FnMut(CoreEvent) -> Option<T>,
    ) -> T {
        in_time(async {
            loop {
                if let Some(found) = pick(rx.recv().await.expect("event channel open")) {
                    return found;
                }
            }
        })
        .await
    }

    /// Registers and indexes a folder with one file about zirconium.
    fn index_docs(state: &Arc<EngineState>, dir: &Path) -> shale_store::KnowledgeFolder {
        std::fs::write(dir.join("reactor.md"), "Zirconium reactor manual.\n").expect("write doc");
        let folder = state
            .store
            .add_knowledge_folder("docs", dir)
            .expect("add folder");
        state
            .store
            .index_knowledge_folder(&folder.id)
            .expect("index folder");
        folder
    }

    /// Runs the retrieval step for `reply` and returns the framed passages.
    async fn retrieve_for(state: &Arc<EngineState>, reply: &mut Message) -> Option<String> {
        let question = Message::user(reply.conversation_id, None, "zirconium reactor manual");
        let context = retrieve_knowledge_context(
            state,
            &ProviderConfig::for_kind(ProviderKind::Ollama),
            reply,
            &[question],
            false,
            &CancellationToken::new(),
            &AtomicBool::new(false),
        )
        .await
        .expect("the message was not cancelled");
        let numbers = |list: &[KnowledgeCitation]| -> Vec<usize> {
            list.iter()
                .map(|citation| citation.citation_index)
                .collect()
        };
        assert_eq!(numbers(&context.citations), numbers(&reply.citations));
        context.framed.map(|(_, passages)| passages)
    }

    fn new_reply() -> Message {
        Message::assistant(
            ConversationId::new(),
            None,
            ProviderKind::Ollama,
            "test-model",
            "",
            shale_core::MessageStatus::Streaming,
        )
    }

    /// Runs the retrieval step of sending a message and returns the framed passages.
    async fn retrieve(state: &Arc<EngineState>) -> Option<String> {
        retrieve_for(state, &mut new_reply()).await
    }

    /// The first part of a continued reply already refers to its sources by number.
    #[tokio::test]
    async fn a_continued_reply_keeps_its_sources_and_their_numbers() {
        let (state, _rx) = test_engine_state();
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = index_docs(&state, dir.path());
        let mut reply = new_reply();
        in_time(retrieve_for(&state, &mut reply))
            .await
            .expect("a citation");
        reply.citations.push(KnowledgeCitation {
            citation_index: 4,
            url: Some("https://example.com/".into()),
            ..KnowledgeCitation::default()
        });
        std::fs::write(
            dir.path().join("new.md"),
            "Zirconium reactor manual, part two.\n",
        )
        .expect("write doc");
        state
            .store
            .index_knowledge_folder(&folder.id)
            .expect("index folder");

        let prompt = in_time(retrieve_for(&state, &mut reply))
            .await
            .expect("citations");
        let sources: Vec<(usize, &str)> = reply
            .citations
            .iter()
            .map(|c| (c.citation_index, c.relative_path.as_str()))
            .collect();
        assert_eq!(sources, [(1, "reactor.md"), (4, ""), (5, "new.md")]);
        assert!(prompt.contains("[1] reactor.md") && prompt.contains("[5] new.md"));
    }

    #[tokio::test]
    async fn a_message_sent_right_after_a_toggle_waits_for_it() {
        let (state, _rx) = test_engine_state();
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = index_docs(&state, dir.path());
        let cited = in_time(retrieve(&state)).await.expect("a citation");
        assert!(cited.contains("Zirconium"));

        // Hold the lane, so the toggle is still queued when the message is sent.
        let (release, held) = oneshot::channel::<()>();
        state.enqueue_lane(LaneKey::KnowledgeFolders, async move {
            let _ = held.await;
        });
        super::super::dispatch::dispatch_command(
            &state,
            WindowCommand {
                window_id: None,
                command: AppCommand::ToggleKnowledgeFolder {
                    folder_id: folder.id,
                    enabled: false,
                },
            },
        );
        let sender = Arc::clone(&state);
        let message = tokio::spawn(async move { retrieve(&sender).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!message.is_finished(), "the message did not wait");

        release.send(()).expect("lane is waiting");
        assert_eq!(in_time(message).await.expect("message task"), None);
    }

    #[tokio::test]
    async fn a_path_that_does_not_answer_delays_neither_messages_nor_toggles() {
        let (state, mut rx) = test_engine_state();
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = index_docs(&state, dir.path());
        let slow_dir = tempfile::tempdir().expect("tempdir");
        let slow_root = resolve_knowledge_root(slow_dir.path()).expect("root");

        let (started, lookup_started) = oneshot::channel::<()>();
        let (answer, unanswered) = std_mpsc::channel::<()>();
        let resolved = slow_root.clone();
        enqueue_add_resolved_folder(&state, move || {
            let _ = started.send(());
            let _ = unanswered.recv();
            Ok(resolved)
        });
        in_time(lookup_started).await.expect("lookup started");

        assert!(in_time(retrieve(&state)).await.is_some());
        super::super::dispatch::dispatch_command(
            &state,
            WindowCommand {
                window_id: None,
                command: AppCommand::ToggleKnowledgeFolder {
                    folder_id: folder.id,
                    enabled: false,
                },
            },
        );
        assert_eq!(in_time(retrieve(&state)).await, None);

        // Once the drive answers, the folder is added and indexed as usual.
        answer.send(()).expect("lookup is waiting");
        let added = next_event(&mut rx, |event| match event {
            CoreEvent::KnowledgeFolderIndexed { folder_id, .. } => Some(folder_id),
            _ => None,
        })
        .await;
        let added = state.store.get_knowledge_folder(&added).expect("folder");
        // Stored without the Windows `\\?\` prefix.
        assert_eq!(
            added.root_path,
            simplify_windows_path(&slow_root.to_string_lossy())
        );
    }

    #[tokio::test]
    async fn a_folder_removed_while_its_path_is_looked_up_again_stays_removed() {
        let (state, _rx) = test_engine_state();
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = index_docs(&state, dir.path());
        let root = resolve_knowledge_root(dir.path()).expect("root");

        let (started, lookup_started) = oneshot::channel::<()>();
        let (answer, unanswered) = std_mpsc::channel::<()>();
        let (registering, lookup_done) = oneshot::channel::<()>();
        enqueue_add_resolved_folder(&state, move || {
            let _ = started.send(());
            let _ = unanswered.recv();
            let _ = registering.send(());
            Ok(root)
        });
        in_time(lookup_started).await.expect("lookup started");
        super::super::dispatch::dispatch_command(
            &state,
            WindowCommand {
                window_id: None,
                command: AppCommand::RemoveKnowledgeFolder {
                    folder_id: folder.id,
                },
            },
        );
        in_time(state.wait_for_knowledge_folder_changes()).await;
        answer.send(()).expect("lookup is waiting");
        in_time(lookup_done).await.expect("lookup answered");
        // Give the registration step time to be queued, then let it finish.
        tokio::time::sleep(Duration::from_millis(100)).await;
        in_time(state.wait_for_knowledge_folder_changes()).await;
        assert!(
            state
                .store
                .list_knowledge_folders()
                .expect("list folders")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_resync_reports_running_indexes_and_a_late_cancel_ends_the_row() {
        let (state, mut rx) = test_engine_state();
        let job = KnowledgeIndexJob::register(&state, "docs".into()).expect("register");
        let queued = KnowledgeIndexJob::register(&state, "docs".into()).expect("register");
        job.emit_progress(12, 300);
        let running = |event| match event {
            CoreEvent::KnowledgeIndexesRunning { indexes } => Some(indexes),
            _ => None,
        };

        super::super::dispatch::dispatch_command(
            &state,
            WindowCommand {
                window_id: None,
                command: AppCommand::SyncWindowState,
            },
        );
        assert_eq!(
            next_event(&mut rx, running).await,
            [KnowledgeIndexRun {
                folder_id: "docs".into(),
                done: 12,
                total: 300,
            }]
        );

        drop((job, queued));
        super::super::dispatch::dispatch_command(
            &state,
            WindowCommand {
                window_id: None,
                command: AppCommand::SyncWindowState,
            },
        );
        assert!(next_event(&mut rx, running).await.is_empty());

        // A window that still shows the finished run offers Cancel.
        super::super::dispatch::dispatch_command(
            &state,
            WindowCommand {
                window_id: None,
                command: AppCommand::CancelKnowledgeIndex {
                    folder_id: "docs".into(),
                },
            },
        );
        next_event(&mut rx, |event| match event {
            CoreEvent::KnowledgeIndexEnded { folder_id } if folder_id == "docs" => Some(()),
            CoreEvent::Notification { title, .. } => panic!("unexpected notification: {title}"),
            _ => None,
        })
        .await;
    }

    #[tokio::test]
    async fn stale_citation_check_cannot_overwrite_newer_result() {
        use shale_core::KnowledgeFileStatus;

        let (state, mut rx) = test_engine_state();
        let dir = tempfile::tempdir().expect("tempdir");
        let _folder = index_docs(&state, dir.path());
        let mut reply = new_reply();
        in_time(retrieve_for(&state, &mut reply))
            .await
            .expect("a citation");
        let conv_a = ConversationId::new();
        let conv_b = ConversationId::new();
        let cited = vec![(reply.id, reply.citations.clone())];

        // Pause check #1 right after it computes `Unchanged`.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let slow_check = spawn_citation_check_inner(
            &state,
            conv_a,
            cited.clone(),
            Some(Box::new(move || {
                entered_tx.send(()).expect("signal entered");
                release_rx.recv().expect("wait for release");
            })),
        )
        .expect("spawn slow check");
        tokio::task::spawn_blocking(move || entered_rx.recv().expect("wait for check #1"))
            .await
            .expect("join entered wait");

        // Edit the cited file and run a newer check on conv_a plus an independent check on conv_b.
        std::fs::write(
            dir.path().join("reactor.md"),
            "Zirconium reactor manual, modified.\n",
        )
        .expect("modify doc");
        spawn_citation_check_inner(&state, conv_a, cited.clone(), None)
            .expect("spawn fresh check")
            .await
            .expect("join fresh check");
        let status_a = next_event(&mut rx, |event| match event {
            CoreEvent::KnowledgeCitationsLoaded {
                conversation_id,
                message_id,
                citations,
            } if conversation_id == conv_a && message_id == reply.id => {
                Some(citations[0].file_status)
            }
            _ => None,
        })
        .await;
        assert_eq!(status_a, KnowledgeFileStatus::Changed);

        spawn_citation_check_inner(&state, conv_b, cited.clone(), None)
            .expect("spawn conv_b check")
            .await
            .expect("join conv_b check");
        let status_b = next_event(&mut rx, |event| match event {
            CoreEvent::KnowledgeCitationsLoaded {
                conversation_id,
                message_id,
                citations,
            } if conversation_id == conv_b && message_id == reply.id => {
                Some(citations[0].file_status)
            }
            _ => None,
        })
        .await;
        assert_eq!(status_b, KnowledgeFileStatus::Changed);

        // Release check #1; its stale `Unchanged` result must be discarded.
        release_tx.send(()).expect("release check #1");
        slow_check.await.expect("join check #1");
        while let Ok(event) = rx.try_recv() {
            assert!(
                !matches!(
                    event,
                    CoreEvent::KnowledgeCitationsLoaded {
                        conversation_id,
                        ..
                    } if conversation_id == conv_a
                ),
                "stale check emitted an event for conv_a: {event:?}"
            );
        }

        // An empty citation check must also supersede an earlier in-flight check.
        let (entered2_tx, entered2_rx) = std::sync::mpsc::channel();
        let (release2_tx, release2_rx) = std::sync::mpsc::channel();
        let superseded = spawn_citation_check_inner(
            &state,
            conv_a,
            cited,
            Some(Box::new(move || {
                entered2_tx.send(()).expect("signal entered 2");
                release2_rx.recv().expect("wait for release 2");
            })),
        )
        .expect("spawn superseded check");
        tokio::task::spawn_blocking(move || entered2_rx.recv().expect("wait for check #3"))
            .await
            .expect("join entered2 wait");
        assert!(spawn_citation_check_inner(&state, conv_a, Vec::new(), None).is_none());
        release2_tx.send(()).expect("release check #3");
        superseded.await.expect("join check #3");
        while let Ok(event) = rx.try_recv() {
            assert!(
                !matches!(
                    event,
                    CoreEvent::KnowledgeCitationsLoaded {
                        conversation_id,
                        ..
                    } if conversation_id == conv_a
                ),
                "superseded check emitted after empty check: {event:?}"
            );
        }
    }
}
