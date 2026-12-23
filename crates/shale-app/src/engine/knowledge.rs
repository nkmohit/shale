use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::{
    AppPreferences, ConversationId, CoreEvent, KnowledgeCitation, KnowledgeFolderProposal,
    KnowledgeFolderSummary, Message, MessageId, ModelParams, NotificationLevel, Role,
};
use shale_providers::OpenAiEmbeddingClient;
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

/// Resolves an optional [`OpenAiEmbeddingClient`] from persisted user
/// preferences (`ui.preferences.v1`). Returns `None` when semantic embeddings
/// are disabled, unconfigured, or invalid, triggering automatic lexical fallback.
pub(super) async fn resolve_knowledge_embedder(
    state: &Arc<EngineState>,
) -> Option<Arc<OpenAiEmbeddingClient>> {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let http_pool = Arc::clone(&state.http_client_pool);

    let resolved = tokio::task::spawn_blocking(move || {
        let Ok(Some(mut prefs)) = store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
        else {
            return None;
        };
        prefs.sanitize();
        if !prefs.knowledge_embeddings.is_configured() {
            return None;
        }

        let endpoint_norm = normalize_embedding_base_url(&prefs.knowledge_embeddings.endpoint_url);
        let api_key = store.list_provider_configs().ok().and_then(|configs| {
            configs.into_iter().find_map(|cfg| {
                let raw_base = if cfg.base_url.trim().is_empty() {
                    cfg.kind.default_base_url()
                } else {
                    cfg.base_url.as_str()
                };
                let cfg_base = normalize_embedding_base_url(raw_base);
                if cfg_base.is_empty() || !cfg_base.eq_ignore_ascii_case(&endpoint_norm) {
                    return None;
                }
                secrets.get(&cfg.keychain_account).ok().flatten()
            })
        });

        Some((
            prefs.knowledge_embeddings.endpoint_url,
            prefs.knowledge_embeddings.model,
            api_key,
        ))
    })
    .await;

    let (endpoint_url, model, api_key) = match resolved {
        Ok(Some(tuple)) => tuple,
        Ok(None) => return None,
        Err(err) => {
            tracing::error!(error = %err, "resolve_knowledge_embedder task panicked");
            return None;
        }
    };

    match OpenAiEmbeddingClient::new_with_pool(&endpoint_url, &model, api_key, &http_pool) {
        Ok(client) => Some(Arc::new(client)),
        Err(err) => {
            tracing::warn!(
                error = %err,
                model = %model,
                "invalid semantic embedding configuration; falling back to built-in lexical retrieval"
            );
            None
        }
    }
}

/// What to do with a folder that was dropped or pasted into the chat.
enum DroppedFolder {
    /// Home folder, drive root or similar: never offered for indexing.
    TooBroad,
    AlreadyRegistered(String),
    Eligible(shale_store::KnowledgeFolderPreview),
}

/// Inspects a dropped or pasted folder and asks the UI to confirm it.
///
/// This must stay free of side effects on the store and the embedding endpoint:
/// dropping a folder is not consent to search it in every chat or to upload it.
/// Only [`handle_add_knowledge_folder`], sent once the user confirms, does that.
pub(super) async fn propose_knowledge_folder(state: &Arc<EngineState>, path: String) {
    let store = Arc::clone(&state.store);
    let label = std::path::Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let inspected = tokio::task::spawn_blocking(move || {
        let canonical = std::fs::canonicalize(&path)?;
        // Checked before counting, so that a whole disk is never walked.
        if shale_store::is_broad_root(&canonical, dirs::home_dir().as_deref()) {
            return Ok(DroppedFolder::TooBroad);
        }
        let canonical_str = canonical.to_string_lossy();
        if let Some(existing) = store
            .list_knowledge_folders()?
            .into_iter()
            .find(|folder| folder.root_path == canonical_str)
        {
            return Ok(DroppedFolder::AlreadyRegistered(existing.name));
        }
        shale_store::preview_knowledge_folder(&canonical).map(DroppedFolder::Eligible)
    })
    .await;

    match inspected {
        Ok(Ok(DroppedFolder::TooBroad)) => state.notify(
            NotificationLevel::Warning,
            "Folder Not Added",
            format!(
                "`{label}` is a home folder, a drive, or contains your home folder. \
                 Drop a more specific folder instead."
            ),
        ),
        Ok(Ok(DroppedFolder::AlreadyRegistered(name))) => state.notify(
            NotificationLevel::Info,
            "Already a Knowledge Source",
            format!("Use Reindex in Settings > Data to pick up changes in `{name}`."),
        ),
        Ok(Ok(DroppedFolder::Eligible(preview))) if preview.file_count == 0 => state.notify(
            NotificationLevel::Warning,
            "Folder Not Added",
            format!("`{label}` contains no files that Shale can index."),
        ),
        Ok(Ok(DroppedFolder::Eligible(preview))) => {
            state.emit(CoreEvent::KnowledgeFolderProposed {
                proposal: KnowledgeFolderProposal {
                    path: preview.root_path,
                    name: preview.name,
                    file_count: preview.file_count,
                    file_limit_reached: preview.file_limit_reached,
                },
            });
        }
        Ok(Err(err)) => state.notify(
            NotificationLevel::Error,
            "Knowledge Folder Error",
            format!("Could not read `{label}`: {err}"),
        ),
        Err(err) => tracing::error!(error = %err, "propose_knowledge_folder panicked"),
    }
}

pub(super) async fn handle_add_knowledge_folder(state: &Arc<EngineState>, path: String) {
    let embedder = resolve_knowledge_embedder(state)
        .await
        .map(|client| TokioEmbeddingAdapter {
            client,
            handle: RuntimeHandle::current(),
        });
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
    let embedder = resolve_knowledge_embedder(state)
        .await
        .map(|client| TokioEmbeddingAdapter {
            client,
            handle: RuntimeHandle::current(),
        });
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
