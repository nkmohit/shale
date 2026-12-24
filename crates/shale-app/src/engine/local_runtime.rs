//! Context size and memory of models on Ollama and LM Studio.
//!
//! The model lists that the engine keeps and sends to the UI hold the best known context
//! window. The gauge and the tool output budget use it. A size is sent to Ollama only when
//! the user chose one, and it is then the same number.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use shale_core::{
    ConversationId, CoreEvent, KeepLoaded, LoadedModel, ModelHost, ModelInfo, NotificationLevel,
    OllamaSettings, ProviderConfig, ProviderId, ProviderKind, ServedContext, TokenUsage,
    ollama_model_key, same_ollama_model, server_address,
};
use shale_providers::{
    ChatRequest, LlmProvider, ProviderError, build_provider_with_pool, estimate_prompt_tokens,
};

use super::EngineState;

/// Lost input below this many tokens is within the error of the estimate.
const MIN_LOST_PROMPT_TOKENS: u64 = 512;
/// Longest wait for a question about loaded models that a reply depends on.
const LOADED_MODELS_TIMEOUT: Duration = Duration::from_secs(2);
/// Ollama still lists a model for a moment after it was told to unload it. Within this
/// time a listed model is the one that Shale loaded, not a copy of another program.
const UNLOAD_SETTLE_TIME: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct LocalContexts {
    served: HashMap<(ProviderId, String), ServedContext>,
    /// The server that the sizes in `served` came from, for each card.
    servers: HashMap<ProviderId, String>,
    /// The card whose models are in the shared list of each kind.
    shared_list_card: HashMap<ProviderKind, ProviderId>,
    /// Models that Shale loaded and will unload, by server and name.
    own_models: HashMap<(String, String), OwnModel>,
    /// Messages that were already shown.
    shown: HashSet<Notice>,
}

/// A message that is shown once for each of its values.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Notice {
    LostPrompt(ConversationId, String, Option<u32>),
    LeftLoaded(ProviderId, String),
    LoadedModelsUnknown(ProviderId),
    SettingsIgnored(ProviderId),
    PartlyOnCpu(ProviderId, String, u32),
}

struct OwnModel {
    unload: Weak<UnloadAfterReply>,
    /// When the server was last asked to unload it.
    unloaded_at: Option<Instant>,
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
/// the model again. Replies that run at the same time share one. Dropping it also covers
/// replies that fail or are stopped.
struct UnloadAfterReply {
    state: Arc<EngineState>,
    client: Arc<dyn LlmProvider>,
    model_id: String,
    /// Its entry in [`LocalContexts::own_models`].
    key: (String, String),
}

impl Drop for UnloadAfterReply {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let state = Arc::clone(&self.state);
        let client = Arc::clone(&self.client);
        let model_id = std::mem::take(&mut self.model_id);
        let key = std::mem::take(&mut self.key);
        runtime.spawn(async move {
            tokio::select! {
                _ = state.shutdown.cancelled() => return,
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
            if let Ok(mut contexts) = state.local_contexts.lock()
                && let Some(own) = contexts.own_models.get_mut(&key)
                // A new reply may have claimed the model in the meantime.
                && own.unload.strong_count() == 0
            {
                own.unloaded_at = Some(Instant::now());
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
    let result = match state
        .resolve_provider_client(provider_id, provider, false)
        .await
    {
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

    fn served_context(&self, provider_id: ProviderId, model_id: &str) -> ServedContext {
        self.local_contexts
            .lock()
            .ok()
            .and_then(|contexts| {
                contexts
                    .served
                    .get(&(provider_id, model_id.to_owned()))
                    .copied()
            })
            .unwrap_or_default()
    }

    pub(super) fn local_window(
        &self,
        provider_id: ProviderId,
        kind: ProviderKind,
        model_id: &str,
    ) -> u32 {
        let base_url = self
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .configs
            .as_ref()
            .and_then(|configs| configs.iter().find(|config| config.id == provider_id))
            .map(|config| config.base_url.clone())
            .unwrap_or_default();
        self.served_context(provider_id, model_id).window(
            ModelHost::of(kind, &base_url, model_id),
            self.ollama_settings(provider_id),
        )
    }

    /// Puts the best known window into a list from a local server.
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

    /// Asks a local server for the context sizes of `models` and applies them for `card`.
    pub(super) async fn load_local_contexts(
        &self,
        card: &ProviderConfig,
        client: &dyn LlmProvider,
        models: &mut [ModelInfo],
    ) {
        if !has_served_context(card.kind) {
            return;
        }
        let ids: Vec<String> = models.iter().map(|model| model.id.clone()).collect();
        let found = client.model_contexts(&ids).await;
        self.store_local_contexts(card, &found);
        self.size_local_models(card.id, card.kind, models);
    }

    fn store_local_contexts(&self, card: &ProviderConfig, found: &HashMap<String, ServedContext>) {
        self.forget_sizes_of_other_server(card);
        if let Ok(mut contexts) = self.local_contexts.lock() {
            contexts
                .servers
                .insert(card.id, server_address(&card.base_url));
            for (model_id, served) in found {
                contexts.served.insert((card.id, model_id.clone()), *served);
            }
        }
    }

    /// Drops the sizes of a card that now points to another server, where a model with the
    /// same name can have a different size.
    pub(super) fn forget_sizes_of_other_server(&self, card: &ProviderConfig) {
        if let Ok(mut contexts) = self.local_contexts.lock()
            && contexts
                .servers
                .get(&card.id)
                .is_some_and(|server| *server != server_address(&card.base_url))
        {
            contexts.servers.remove(&card.id);
            contexts.served.retain(|(id, _), _| *id != card.id);
        }
    }

    /// Records which card the shared model list of `kind` belongs to.
    pub(super) fn set_shared_list_card(&self, kind: ProviderKind, card: Option<ProviderId>) {
        if let Ok(mut contexts) = self.local_contexts.lock() {
            match card {
                Some(id) if has_served_context(kind) => contexts.shared_list_card.insert(kind, id),
                _ => contexts.shared_list_card.remove(&kind),
            };
        }
    }

    /// Completes a list found by scanning this computer and returns it. The scan has a
    /// very short time limit, so its models are shown first and their sizes follow.
    ///
    /// The sizes belong to the server that was scanned, so only cards with the same
    /// address get them, together with the list.
    pub(super) async fn size_scanned_models(
        self: &Arc<Self>,
        kind: ProviderKind,
        base_url: &str,
        mut models: Vec<ModelInfo>,
    ) -> Vec<ModelInfo> {
        if !has_served_context(kind) || models.is_empty() {
            return models;
        }
        self.set_shared_list_card(kind, None);
        let store = Arc::clone(&self.store);
        let Ok(Ok(configs)) =
            tokio::task::spawn_blocking(move || store.list_provider_configs()).await
        else {
            return models;
        };
        let address = server_address(base_url);
        let cards: Vec<_> = configs
            .into_iter()
            .filter(|card| card.kind == kind && server_address(&card.base_url) == address)
            .collect();
        if cards.is_empty() {
            return models;
        }
        // Ask the server that was found without a key, because the scan needed none.
        let scanned = ProviderConfig {
            base_url: base_url.to_owned(),
            ..ProviderConfig::for_kind(kind)
        };
        let Ok(client) = build_provider_with_pool(&scanned, None, &self.http_client_pool) else {
            return models;
        };
        let ids: Vec<String> = models.iter().map(|model| model.id.clone()).collect();
        let found = tokio::select! {
            _ = self.shutdown.cancelled() => return models,
            found = client.model_contexts(&ids) => found,
        };
        // Enabled cards last, because the UI shows the list that it receives last.
        let (enabled, disabled): (Vec<_>, Vec<_>) =
            cards.into_iter().partition(|card| card.enabled);
        for card in disabled.iter().chain(&enabled) {
            self.store_local_contexts(card, &found);
            self.size_local_models(card.id, kind, &mut models);
            self.publish_card_models(card, models.clone());
        }
        models
    }

    /// Stores the list of one local card, also as the shared one, and shows it.
    pub(super) fn publish_card_models(&self, card: &ProviderConfig, models: Vec<ModelInfo>) {
        // The card may have been deleted while its server was being asked.
        self.store_refreshed_models(card.id, &models);
        if let Ok(mut catalog) = self.model_catalog.lock() {
            catalog.insert(card.kind, models.clone());
        }
        self.set_shared_list_card(card.kind, Some(card.id));
        self.emit(CoreEvent::ModelsUpdated {
            provider_id: Some(card.id),
            provider: card.kind,
            models,
        });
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
        if let Ok(mut catalog) = self.model_catalog.lock()
            && let Some(models) = catalog.get_mut(&kind)
        {
            let resized = shared_card.and_then(|card| resize(card, models));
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
    pub(super) async fn local_runtime(
        self: &Arc<Self>,
        config: &ProviderConfig,
        client: &Arc<dyn LlmProvider>,
        model_id: &str,
    ) -> LocalRuntime {
        let host = ModelHost::of(config.kind, &config.base_url, model_id);
        if host != ModelHost::Ollama {
            return LocalRuntime::default();
        }
        let settings = self.ollama_settings(config.id);
        let unload = if settings.keep_loaded == KeepLoaded::UnloadAfterReply {
            self.unload_after_reply(config, client, model_id).await
        } else {
            None
        };
        LocalRuntime {
            num_ctx: self
                .served_context(config.id, model_id)
                .requested(host, settings),
            keep_loaded: settings.keep_loaded,
            _unload: unload,
        }
    }

    /// Arranges the unload of a model that this reply loads.
    ///
    /// Ollama shares one copy between all programs, so a model that is already in memory
    /// and that Shale did not load stays there.
    async fn unload_after_reply(
        self: &Arc<Self>,
        config: &ProviderConfig,
        client: &Arc<dyn LlmProvider>,
        model_id: &str,
    ) -> Option<Arc<UnloadAfterReply>> {
        let key = (server_address(&config.base_url), ollama_model_key(model_id));
        let loaded_by_shale = || {
            self.local_contexts.lock().is_ok_and(|contexts| {
                contexts.own_models.get(&key).is_some_and(|own| {
                    own.unloaded_at
                        .is_none_or(|at| at.elapsed() < UNLOAD_SETTLE_TIME)
                })
            })
        };
        if !loaded_by_shale() {
            match loaded_models(client.as_ref()).await {
                // Another reply of Shale may have loaded it since the check above.
                Ok(models) if find_loaded(&models, model_id).is_some() && !loaded_by_shale() => {
                    self.notify_once(
                        Notice::LeftLoaded(config.id, key.1),
                        "Model Left Loaded",
                        format!(
                            "{model_id} was in memory before this reply, perhaps for another program, so Shale does not unload it. To free it anyway, use Unload Model in the command palette."
                        ),
                    );
                    return None;
                }
                Ok(_) => {}
                // The chat request fails as well and reports it.
                Err(ProviderError::Network(_)) => return None,
                Err(err) => {
                    self.notify_once(
                        Notice::LoadedModelsUnknown(config.id),
                        "Model Not Unloaded",
                        format!(
                            "{} does not tell which models are in memory, so Shale cannot know which ones it may unload: {err}",
                            config.display_name
                        ),
                    );
                    return None;
                }
            }
        }
        let mut contexts = self.local_contexts.lock().ok()?;
        if let Some(shared) = contexts
            .own_models
            .get(&key)
            .and_then(|own| own.unload.upgrade())
        {
            return Some(shared);
        }
        let unload = Arc::new(UnloadAfterReply {
            state: Arc::clone(self),
            client: Arc::clone(client),
            model_id: model_id.to_owned(),
            key: key.clone(),
        });
        contexts.own_models.insert(
            key,
            OwnModel {
                unload: Arc::downgrade(&unload),
                unloaded_at: None,
            },
        );
        Some(unload)
    }

    /// Learns from the server how it ran a chat: the size it chose, or whether the chosen
    /// one fits into the GPU. Runs in the background and keeps the model loaded until it
    /// has the answer.
    pub(super) fn learn_from_reply(
        self: &Arc<Self>,
        config: &ProviderConfig,
        client: &Arc<dyn LlmProvider>,
        model_id: &str,
        runtime: &LocalRuntime,
    ) {
        if ModelHost::of(config.kind, &config.base_url, model_id) != ModelHost::Ollama {
            return;
        }
        let state = Arc::clone(self);
        let config = config.clone();
        let client = Arc::clone(client);
        let model_id = model_id.to_owned();
        let runtime = runtime.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = state.shutdown.cancelled() => {}
                () = state.apply_reply_facts(&config, client.as_ref(), &model_id, &runtime) => {}
            }
        });
    }

    async fn apply_reply_facts(
        &self,
        config: &ProviderConfig,
        client: &dyn LlmProvider,
        model_id: &str,
        runtime: &LocalRuntime,
    ) {
        if client.ignores_local_settings() {
            if runtime.num_ctx.is_some() || runtime.keep_loaded != KeepLoaded::ServerDefault {
                self.notify_once(
                    Notice::SettingsIgnored(config.id),
                    "Ollama Settings Have No Effect",
                    format!(
                        "{} only offers the OpenAI-compatible API, which takes neither a context size nor a time to keep models loaded. The size shown in Shale may be wrong. Set both on the server.",
                        config.display_name
                    ),
                );
            }
            return;
        }
        // Only information is lost if this fails. The chat itself worked.
        let Ok(models) = loaded_models(client).await else {
            return;
        };
        let Some(loaded) = find_loaded(&models, model_id) else {
            return;
        };
        if let Some(size) = runtime.num_ctx {
            if loaded.is_partly_on_cpu() {
                self.notify_once(
                    Notice::PartlyOnCpu(config.id, model_id.to_owned(), size),
                    "Model Runs Partly on the CPU",
                    format!(
                        "{model_id} with a context of {size} tokens does not fit into the GPU's memory and is slower. A smaller Context size on the Ollama card needs less memory."
                    ),
                );
            }
            return;
        }
        let Some(size) = loaded.context_length else {
            return;
        };
        let has_list = self
            .model_catalog_by_provider
            .lock()
            .is_ok_and(|lists| lists.contains_key(&config.id));
        // Without a list of its own, the card would go on showing the size of a model with
        // the same name from another list.
        let new_list = if has_list {
            None
        } else {
            client.list_models().await.ok()
        };
        let mut contexts = HashMap::new();
        if let Some(models) = &new_list {
            let ids: Vec<String> = models.iter().map(|model| model.id.clone()).collect();
            contexts = client.model_contexts(&ids).await;
        }
        contexts
            .entry(model_id.to_owned())
            .or_insert_with(|| self.served_context(config.id, model_id))
            .server_size = Some(size);
        self.store_local_contexts(config, &contexts);
        if let Some(mut models) = new_list {
            self.size_local_models(config.id, config.kind, &mut models);
            self.publish_card_models(config, models);
        }
        self.resize_ollama_catalogs();
    }

    fn notify_once(&self, notice: Notice, title: &str, message: String) {
        let first_time = self
            .local_contexts
            .lock()
            .is_ok_and(|mut contexts| contexts.shown.insert(notice));
        if first_time {
            self.notify(NotificationLevel::Warning, title, message);
        }
    }

    /// Whether a local server read much less of the prompt than the `sent` tokens from
    /// [`local_prompt_tokens`]. LM Studio, `/v1` proxies and Ollama before 0.12.6 can drop
    /// the start of a prompt without an error, and this is the only sign of it.
    pub(super) async fn prompt_was_lost(
        &self,
        config: &ProviderConfig,
        client: &dyn LlmProvider,
        model_id: &str,
        sent: Option<u64>,
        usage: Option<TokenUsage>,
    ) -> bool {
        // Some versions leave the count out when the whole prompt was cached.
        let (Some(sent), Some(read)) = (sent, usage.map(|u| u.input_tokens).filter(|&n| n > 0))
        else {
            return false;
        };
        let window = self.cached_context_window(Some(config.id), config.kind, model_id);
        // A server that refuses long prompts read all of it, and the estimate is wrong.
        // Chinese text, for example, needs far fewer tokens than estimated.
        prompt_was_cut(sent, read, window) && !client.refuses_long_prompts().await
    }

    /// Warns once per chat, model and window when [`Self::prompt_was_lost`].
    pub(super) async fn warn_about_lost_prompt(
        &self,
        conversation_id: ConversationId,
        config: &ProviderConfig,
        client: &dyn LlmProvider,
        model_id: &str,
        sent: Option<u64>,
        usage: Option<TokenUsage>,
    ) {
        if !self
            .prompt_was_lost(config, client, model_id, sent, usage)
            .await
        {
            return;
        }
        let window = self.cached_context_window(Some(config.id), config.kind, model_id);
        let advice = if config.kind != ProviderKind::Ollama {
            "Load the model with a larger context in LM Studio and press Models on its card, or start a new chat."
        } else if client.ignores_local_settings() {
            "Set a larger OLLAMA_CONTEXT_LENGTH on the server, or start a new chat."
        } else {
            "Raise Context size on the Ollama card in Settings → Providers (it uses more memory), or start a new chat."
        };
        self.notify_once(
            Notice::LostPrompt(conversation_id, model_id.to_owned(), window),
            "Context Truncated by the Server",
            format!(
                "{model_id} read about {} of {} tokens, so the start of the text is probably missing. {advice}",
                usage.map_or(0, |usage| usage.input_tokens),
                sent.unwrap_or(0)
            ),
        );
    }
}

/// Estimated tokens of a request to a server that may cut it, for
/// [`EngineState::prompt_was_lost`]. `None` for hosted providers.
pub(super) fn local_prompt_tokens(kind: ProviderKind, request: &ChatRequest) -> Option<u64> {
    has_served_context(kind).then(|| estimate_prompt_tokens(request))
}

/// How many tokens too many [`local_prompt_tokens`] may count for `text`. It counts one for
/// each character of three bytes, such as a Chinese one, but many models need only about half
/// as many.
pub(super) fn possible_overestimate(text: &str) -> u64 {
    text.chars().filter(|c| c.len_utf8() == 3).count() as u64 / 2
}

/// Models in memory, without waiting long for a server that does not answer.
async fn loaded_models(client: &dyn LlmProvider) -> Result<Vec<LoadedModel>, ProviderError> {
    tokio::time::timeout(LOADED_MODELS_TIMEOUT, client.loaded_models())
        .await
        .unwrap_or_else(|_| Err(ProviderError::Network("no answer in time".into())))
}

fn find_loaded<'a>(models: &'a [LoadedModel], model_id: &str) -> Option<&'a LoadedModel> {
    models
        .iter()
        .find(|model| same_ollama_model(&model.name, model_id))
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
