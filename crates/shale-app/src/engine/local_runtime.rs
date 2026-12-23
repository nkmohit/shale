//! Context size and memory of models on Ollama and LM Studio.
//!
//! The model lists that the engine keeps and sends to the UI hold the context window a
//! request really runs with. The context gauge, the tool output budget and `num_ctx`
//! therefore always use the same number.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use shale_core::{
    ConversationId, CoreEvent, KeepLoaded, ModelInfo, NotificationLevel, OllamaSettings,
    ProviderConfig, ProviderId, ProviderKind, ServedContext, TokenUsage, is_ollama_cloud_model,
};
use shale_providers::{
    ChatRequest, LlmProvider, ProviderError, build_provider_with_pool, estimate_prompt_tokens,
};

use super::EngineState;

/// Lost input below this many tokens is within the error of the estimate.
const MIN_LOST_PROMPT_TOKENS: u64 = 512;

#[derive(Default)]
pub(super) struct LocalContexts {
    served: HashMap<(ProviderId, String), ServedContext>,
    /// The card whose models are in the shared list of each kind.
    shared_list_card: HashMap<ProviderKind, ProviderId>,
    /// Chats already warned about lost input, by model and window.
    warned: HashSet<(ConversationId, String, Option<u32>)>,
}

/// How to run the model for one reply. Keep it until the reply is over, because dropping
/// the last clone unloads the model if the user asked for that.
#[derive(Clone, Default)]
pub(super) struct LocalRuntime {
    pub(super) num_ctx: Option<u32>,
    pub(super) keep_loaded: KeepLoaded,
    _unload: Option<Arc<UnloadAfterReply>>,
}

/// Unloads a model when the last clone is dropped, for [`KeepLoaded::UnloadAfterReply`].
///
/// The reply and the background title each hold one, so the title does not have to load
/// the model again. Dropping it also covers replies that fail or are stopped.
struct UnloadAfterReply {
    state: Arc<EngineState>,
    client: Arc<dyn LlmProvider>,
    model_id: String,
}

impl Drop for UnloadAfterReply {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let state = Arc::clone(&self.state);
        let client = Arc::clone(&self.client);
        let model_id = std::mem::take(&mut self.model_id);
        runtime.spawn(async move {
            tokio::select! {
                _ = state.shutdown.cancelled() => {}
                result = client.unload_models(Some(&model_id)) => match result {
                    Ok(_) => {}
                    // The server is gone, and so is the model. The reply reported it.
                    Err(ProviderError::Network(err)) => {
                        tracing::debug!(error = %err, "no server to unload the model from");
                    }
                    Err(err) => state.notify(
                        NotificationLevel::Warning,
                        "Model Still Loaded",
                        format!("Could not unload {model_id}: {err}"),
                    ),
                }
            }
        });
    }
}

pub(super) const fn has_served_context(kind: ProviderKind) -> bool {
    matches!(kind, ProviderKind::Ollama | ProviderKind::LmStudio)
}

pub(super) async fn handle_unload_local_models(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: Option<String>,
) {
    let result = match state.resolve_provider_client(provider_id, provider).await {
        Ok((_, client)) => client
            .unload_models(model_id.as_deref())
            .await
            .map_err(|err| err.to_string()),
        Err(err) => Err(err),
    };
    match result {
        Ok(names) if names.is_empty() => state.notify(
            NotificationLevel::Info,
            "Nothing to Unload",
            match model_id {
                Some(model) => format!("{model} is not in memory."),
                None => format!("{} has no model in memory.", provider.display_name()),
            },
        ),
        Ok(names) => state.notify(
            NotificationLevel::Success,
            "Model Unloaded",
            format!(
                "{} frees the memory of {} once running replies are done.",
                provider.display_name(),
                names.join(", ")
            ),
        ),
        Err(err) => state.notify(NotificationLevel::Warning, "Unload Failed", err),
    }
}

impl EngineState {
    fn ollama_settings(&self, provider_id: ProviderId) -> OllamaSettings {
        self.preferences
            .lock()
            .ok()
            .and_then(|prefs| prefs.ollama.get(&provider_id).copied())
            .unwrap_or_default()
    }

    pub(super) fn local_window(
        &self,
        provider_id: ProviderId,
        kind: ProviderKind,
        model_id: &str,
    ) -> u32 {
        let served = self
            .local_contexts
            .lock()
            .ok()
            .and_then(|contexts| {
                contexts
                    .served
                    .get(&(provider_id, model_id.to_owned()))
                    .copied()
            })
            .unwrap_or_default();
        served.window(kind, model_id, self.ollama_settings(provider_id))
    }

    /// Puts the window that requests will run with into a list from a local server.
    fn size_local_models(
        &self,
        provider_id: ProviderId,
        kind: ProviderKind,
        models: &mut [ModelInfo],
    ) {
        if has_served_context(kind) {
            for model in models {
                model.context_window = self.local_window(provider_id, kind, &model.id);
            }
        }
    }

    /// Asks a local server for the context sizes of `models` and applies them.
    pub(super) async fn load_local_contexts(
        &self,
        provider_id: ProviderId,
        kind: ProviderKind,
        client: &dyn LlmProvider,
        models: &mut [ModelInfo],
    ) {
        if !has_served_context(kind) {
            return;
        }
        let ids: Vec<String> = models.iter().map(|model| model.id.clone()).collect();
        let found = client.model_contexts(&ids).await;
        if let Ok(mut contexts) = self.local_contexts.lock() {
            for (model_id, served) in found {
                contexts.served.insert((provider_id, model_id), served);
            }
        }
        self.size_local_models(provider_id, kind, models);
    }

    /// Records which card the shared model list of `kind` belongs to.
    pub(super) fn set_shared_list_card(&self, kind: ProviderKind, provider_id: ProviderId) {
        if has_served_context(kind)
            && let Ok(mut contexts) = self.local_contexts.lock()
        {
            contexts.shared_list_card.insert(kind, provider_id);
        }
    }

    /// Completes a list found by scanning this computer. The scan has a very short time
    /// limit, so its models are shown first and their context sizes follow.
    pub(super) async fn size_scanned_models(
        self: &Arc<Self>,
        kind: ProviderKind,
        base_url: &str,
        mut models: Vec<ModelInfo>,
    ) {
        if !has_served_context(kind) || models.is_empty() {
            return;
        }
        let Ok((card, _)) = self.resolve_provider_client(None, kind).await else {
            return;
        };
        // The card may point elsewhere, so ask the server that was found, without a key.
        let scanned = ProviderConfig {
            base_url: base_url.to_owned(),
            ..ProviderConfig::for_kind(kind)
        };
        let Ok(client) = build_provider_with_pool(&scanned, None, &self.http_client_pool) else {
            return;
        };
        tokio::select! {
            _ = self.shutdown.cancelled() => return,
            () = self.load_local_contexts(card.id, kind, client.as_ref(), &mut models) => {}
        }
        self.set_shared_list_card(kind, card.id);
        if let Ok(mut catalog) = self.model_catalog.lock() {
            catalog.insert(kind, models.clone());
        }
        self.emit(CoreEvent::ModelsUpdated {
            provider_id: None,
            provider: kind,
            models,
        });
        // The card may also have a list of its own, loaded before this scan.
        self.resize_ollama_catalogs();
    }

    /// Applies changed settings or server sizes to the Ollama lists already loaded.
    pub(super) fn resize_ollama_catalogs(&self) {
        let kind = ProviderKind::Ollama;
        let resize = |provider_id: ProviderId, models: &mut Vec<ModelInfo>| {
            let before: Vec<u32> = models.iter().map(|m| m.context_window).collect();
            self.size_local_models(provider_id, kind, models);
            let changed = models
                .iter()
                .map(|m| m.context_window)
                .ne(before.iter().copied());
            changed.then(|| models.clone())
        };
        let mut updates = Vec::new();
        if let Ok(mut by_card) = self.model_catalog_by_provider.lock() {
            for (id, models) in by_card.iter_mut() {
                if models.first().is_some_and(|m| m.provider_kind == kind)
                    && let Some(models) = resize(*id, models)
                {
                    updates.push((Some(*id), models));
                }
            }
        }
        let shared_card = self
            .local_contexts
            .lock()
            .ok()
            .and_then(|contexts| contexts.shared_list_card.get(&kind).copied());
        if let Some(card) = shared_card
            && let Ok(mut catalog) = self.model_catalog.lock()
            && let Some(models) = catalog.get_mut(&kind)
        {
            let resized = resize(card, models);
            // Last, because the UI shows the list that it receives last for a kind.
            if resized.is_some() || !updates.is_empty() {
                updates.push((None, models.clone()));
            }
        }
        for (provider_id, models) in updates {
            self.emit(CoreEvent::ModelsUpdated {
                provider_id,
                provider: kind,
                models,
            });
        }
    }

    /// Context size and residency for one reply of `model_id`, decided once so that every
    /// request of a tool loop uses the same size and the model is not reloaded.
    pub(super) fn local_runtime(
        self: &Arc<Self>,
        config: &ProviderConfig,
        client: &Arc<dyn LlmProvider>,
        model_id: &str,
    ) -> LocalRuntime {
        if config.kind != ProviderKind::Ollama {
            return LocalRuntime::default();
        }
        let keep_loaded = self.ollama_settings(config.id).keep_loaded;
        let unload =
            keep_loaded == KeepLoaded::UnloadAfterReply && !is_ollama_cloud_model(model_id);
        LocalRuntime {
            num_ctx: Some(self.local_window(config.id, config.kind, model_id)),
            keep_loaded,
            _unload: unload.then(|| {
                Arc::new(UnloadAfterReply {
                    state: Arc::clone(self),
                    client: Arc::clone(client),
                    model_id: model_id.to_owned(),
                })
            }),
        }
    }

    /// Warns once per chat, model and window when a local server read much less of the
    /// prompt than Shale sent. Such servers drop the oldest messages without an error.
    pub(super) fn warn_about_lost_prompt(
        &self,
        conversation_id: ConversationId,
        config: &ProviderConfig,
        request: &ChatRequest,
        usage: Option<TokenUsage>,
    ) {
        if !has_served_context(config.kind) {
            return;
        }
        // Some versions leave the count out when the whole prompt was cached.
        let Some(read) = usage.map(|u| u.input_tokens).filter(|&n| n > 0) else {
            return;
        };
        let sent = estimate_prompt_tokens(request);
        let window = self.cached_context_window(Some(config.id), config.kind, &request.model);
        if !prompt_was_cut(sent, read, window) {
            return;
        }
        let first_time = self.local_contexts.lock().is_ok_and(|mut contexts| {
            contexts
                .warned
                .insert((conversation_id, request.model.clone(), window))
        });
        if first_time {
            let advice = if config.kind == ProviderKind::Ollama {
                "Raise Context size on the Ollama card in Settings → Providers (it uses more memory), or compact the branch."
            } else {
                "Load the model with a larger context in LM Studio and press Models on its card, or compact the branch."
            };
            self.notify(
                NotificationLevel::Warning,
                "Context Truncated by the Server",
                format!(
                    "{} read about {read} of {sent} tokens, so the start of this chat is probably missing. {advice}",
                    request.model
                ),
            );
        }
    }
}

/// Whether the server read clearly less than was sent. `sent` is an estimate that can be
/// some 20% off, more for unusual text, so a small gap only counts when the prompt was too
/// large for the window as well.
fn prompt_was_cut(sent: u64, read: u64, window: Option<u32>) -> bool {
    if sent.saturating_sub(read) < MIN_LOST_PROMPT_TOKENS {
        return false;
    }
    let too_large = window.is_some_and(|window| sent > u64::from(window));
    let expected_percent = if too_large { 80 } else { 60 };
    read.saturating_mul(100) < sent.saturating_mul(expected_percent)
}

#[cfg(test)]
mod tests {
    use super::prompt_was_cut;

    #[test]
    fn only_a_clear_gap_counts_as_a_cut_prompt() {
        // 6,000 tokens sent to a server that runs with 4,096.
        assert!(prompt_was_cut(6_000, 4_096, Some(4_096)));
        // Whole old messages dropped, although the window should have been enough.
        assert!(prompt_was_cut(6_000, 2_000, Some(8_192)));
        // An estimate that is simply too high.
        assert!(!prompt_was_cut(6_000, 4_800, Some(8_192)));
        assert!(!prompt_was_cut(9_000, 7_600, Some(8_192)));
        assert!(!prompt_was_cut(400, 20, Some(8_192)));
        // Tool definitions and images make the real count larger.
        assert!(!prompt_was_cut(1_000, 5_000, Some(8_192)));
    }
}
