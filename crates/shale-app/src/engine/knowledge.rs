use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::{
    AppPreferences, ConversationId, ConversationKnowledgeOverride, CoreEvent, KnowledgeCitation,
    KnowledgeEmbeddingConfig, KnowledgeFolderSummary, Message, ModelParams, NotificationLevel,
    ProviderConfig, Role,
};
use shale_providers::{
    OpenAiEmbeddingClient, ProviderError, is_loopback_base_url, resolve_embeddings_url,
};
use shale_store::{EmbedError, KnowledgeEmbedder, format_cited_context};
use tokio::runtime::Handle as RuntimeHandle;
use tokio_util::sync::CancellationToken;

use super::web_tools::last_web_source_number;
use super::*;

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
        url: None,
    }
}

pub(super) struct TokioEmbeddingAdapter {
    client: Arc<OpenAiEmbeddingClient>,
    handle: RuntimeHandle,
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
            client.embed(&refs).await.map_err(|e| embed_error(&e))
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
async fn resolve_indexing_embedder(state: &Arc<EngineState>) -> Option<TokioEmbeddingAdapter> {
    match configured_knowledge_embedder(state).await {
        Ok(client) => client.map(|client| TokioEmbeddingAdapter {
            client,
            handle: RuntimeHandle::current(),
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

pub(super) async fn handle_add_knowledge_folder(state: &Arc<EngineState>, path: String) {
    let embedder = resolve_indexing_embedder(state).await;
    let store = Arc::clone(&state.store);
    let res = tokio::task::spawn_blocking(move || {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(shale_store::StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "knowledge folder path must not be empty",
            )));
        }
        let canonical = std::fs::canonicalize(trimmed)?;
        let canonical_str = canonical.to_string_lossy().into_owned();
        let folder = match store
            .list_knowledge_folders()?
            .into_iter()
            .find(|f| f.root_path == canonical_str)
        {
            Some(existing) => existing,
            None => store.add_knowledge_folder("", &canonical)?,
        };
        let embedder_ref: Option<&dyn KnowledgeEmbedder> =
            embedder.as_ref().map(|e| e as &dyn KnowledgeEmbedder);
        let stats = store.index_knowledge_folder_with_embedder(&folder.id, embedder_ref)?;
        Ok::<_, shale_store::StoreError>((folder, stats))
    })
    .await;

    match res {
        Ok(Ok((folder, stats))) => {
            state.emit(CoreEvent::KnowledgeFolderIndexed {
                folder_id: folder.id,
                files_indexed: stats.files_indexed,
                chunks_indexed: stats.chunks_written,
                semantic_chunks_embedded: stats.semantic_chunks_embedded,
                semantic_chunks_failed: stats.semantic_chunks_failed,
                elapsed_ms: stats.elapsed_ms,
            });
            state.emit_knowledge_folders_updated().await;
            let mut body = format!(
                "Indexed {} ({} files, {} chunks in {} ms).",
                folder.name, stats.files_indexed, stats.chunks_written, stats.elapsed_ms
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
        Ok(Ok(_)) => {}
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

pub(super) async fn handle_reindex_knowledge_folder(state: &Arc<EngineState>, folder_id: String) {
    let embedder = resolve_indexing_embedder(state).await;
    let store = Arc::clone(&state.store);
    let fid = folder_id.clone();
    match tokio::task::spawn_blocking(move || {
        let embedder_ref: Option<&dyn KnowledgeEmbedder> =
            embedder.as_ref().map(|e| e as &dyn KnowledgeEmbedder);
        store.index_knowledge_folder_with_embedder(&fid, embedder_ref)
    })
    .await
    {
        Ok(Ok(stats)) => {
            state.emit(CoreEvent::KnowledgeFolderIndexed {
                folder_id,
                files_indexed: stats.files_indexed,
                chunks_indexed: stats.chunks_written,
                semantic_chunks_embedded: stats.semantic_chunks_embedded,
                semantic_chunks_failed: stats.semantic_chunks_failed,
                elapsed_ms: stats.elapsed_ms,
            });
            state.emit_knowledge_folders_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Reindex Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "reindex_knowledge_folder panicked"),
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
/// Searches only the folders selected for the conversation: its own overrides,
/// then the folder defaults. Injects prompt-injection-hardened
/// `<retrieved_document>` citations into `params.system_prompt`, emits
/// `KnowledgeCitationsLoaded`, and returns those citations. Returns `None` if
/// `cancel` fired while waiting for semantic query embeddings.
pub(super) async fn inject_knowledge_context(
    state: &Arc<EngineState>,
    provider: &ProviderConfig,
    assistant_msg: &Message,
    history: &[Message],
    params: &mut ModelParams,
    cancel: &CancellationToken,
    suppress_events: &AtomicBool,
) -> Option<Vec<KnowledgeCitation>> {
    let (conversation_id, message_id) = (assistant_msg.conversation_id, assistant_msg.id);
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
        Ok(Ok(None)) => return Some(Vec::new()),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "could not resolve knowledge folders; continuing without citations");
            return Some(Vec::new());
        }
        Err(err) => {
            tracing::error!(error = %err, "knowledge folder resolution task panicked");
            return Some(Vec::new());
        }
    };

    let semantic_query: Option<(String, Vec<f32>)> = if let Some(client) =
        resolve_knowledge_embedder(state).await
    {
        let store_sem = Arc::clone(&state.store);
        let model_id_check = client.model_id().to_owned();
        let semantic_folder_ids = folder_ids.clone();
        let has_matching_semantic = tokio::task::spawn_blocking(move || {
            store_sem.has_enabled_semantic_chunks(Some(&semantic_folder_ids), &model_id_check)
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
        for passage in &mut search_res.passages {
            passage.citation_index += numbers_in_use;
        }
        let cited = format_cited_context(&search_res.passages, DEFAULT_KNOWLEDGE_CONTEXT_CHARS);
        let folder_names = if cited.passages.is_empty() {
            HashMap::new()
        } else {
            knowledge_folder_names(store)
        };
        Ok::<_, shale_store::StoreError>((cited, folder_names))
    })
    .await
    {
        Ok(Ok((cited, folder_names))) if !cited.passages.is_empty() => {
            if !cancel.is_cancelled() {
                state.disclose_remote_knowledge_use(provider).await;
            }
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
