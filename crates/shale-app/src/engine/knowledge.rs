use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::{
    AppPreferences, ConversationId, CoreEvent, KnowledgeCitation, KnowledgeEmbeddingConfig,
    KnowledgeFolderSummary, Message, MessageId, ModelParams, NotificationLevel, Role,
};
use shale_providers::{OpenAiEmbeddingClient, ProviderError, resolve_embeddings_url};
use shale_store::{KnowledgeEmbedder, format_cited_context};
use tokio::runtime::Handle as RuntimeHandle;
use tokio_util::sync::CancellationToken;

use super::*;

pub(super) fn knowledge_folder_to_summary(
    f: shale_store::KnowledgeFolder,
) -> KnowledgeFolderSummary {
    KnowledgeFolderSummary {
        id: f.id,
        name: f.name,
        root_path: f.root_path,
        enabled: f.enabled,
        doc_count: f.doc_count,
        chunk_count: f.chunk_count,
        last_indexed_at: f.last_indexed_at,
    }
}

pub(super) fn cited_passage_to_citation(p: shale_store::CitedPassage) -> KnowledgeCitation {
    KnowledgeCitation {
        citation_index: p.citation_index,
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
}

impl KnowledgeEmbedder for TokioEmbeddingAdapter {
    fn model_id(&self) -> &str {
        self.client.model_id()
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        let owned: Vec<String> = texts.iter().map(|s| (*s).to_owned()).collect();
        let client = Arc::clone(&self.client);
        self.handle.block_on(async move {
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            client.embed(&refs).await.map_err(|e| e.to_string())
        })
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
                elapsed_ms: stats.elapsed_ms,
            });
            state.emit_knowledge_folders_updated().await;
            state.notify(
                NotificationLevel::Success,
                "Knowledge Folder Indexed",
                format!(
                    "Indexed {} ({} files, {} chunks in {} ms).",
                    folder.name, stats.files_indexed, stats.chunks_written, stats.elapsed_ms
                ),
            );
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
    match tokio::task::spawn_blocking(move || store.remove_knowledge_folder(&folder_id)).await {
        Ok(Ok(_)) => {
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
        let folder_names: HashMap<String, String> = store
            .list_knowledge_folders()
            .unwrap_or_default()
            .into_iter()
            .map(|f| (f.id, f.name))
            .collect();
        Ok::<_, shale_store::StoreError>((res, folder_names))
    })
    .await
    {
        Ok(Ok((res, folder_names))) => {
            let hits = res
                .passages
                .into_iter()
                .map(|p| {
                    let folder_name = folder_names
                        .get(&p.folder_id)
                        .cloned()
                        .unwrap_or_else(|| "Knowledge".into());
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
    pub(super) async fn emit_knowledge_folders_updated(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || {
            let folders = store.list_knowledge_folders()?;
            let files = store.list_indexed_files("", 200).unwrap_or_default();
            Ok::<_, shale_store::StoreError>((folders, files))
        })
        .await
        {
            Ok(Ok((folders, files))) => {
                let summaries = folders
                    .into_iter()
                    .map(knowledge_folder_to_summary)
                    .collect();
                self.emit(CoreEvent::KnowledgeFoldersUpdated { folders: summaries });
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
        store.query_knowledge_with_semantic_vector(
            None,
            &query_text,
            DEFAULT_KNOWLEDGE_TOP_K,
            sem_ref,
        )
    })
    .await
    {
        Ok(Ok(search_res)) if !search_res.passages.is_empty() => {
            let cited_block =
                format_cited_context(&search_res.passages, DEFAULT_KNOWLEDGE_CONTEXT_CHARS);
            if !cited_block.is_empty() {
                match &mut params.system_prompt {
                    Some(existing) if !existing.trim().is_empty() => {
                        existing.push_str("\n\n");
                        existing.push_str(&cited_block);
                    }
                    _ => {
                        params.system_prompt = Some(cited_block);
                    }
                }
            }
            if !suppress_events.load(Ordering::SeqCst)
                && !state.is_conversation_deleted(conversation_id)
            {
                let citations: Vec<KnowledgeCitation> = search_res
                    .passages
                    .into_iter()
                    .map(cited_passage_to_citation)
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
