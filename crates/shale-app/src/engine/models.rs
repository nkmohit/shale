use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use shale_core::vision::{ModelVisionSupport, SavedModelVision, vision_support_by_name};
use shale_core::{
    CoreEvent, DiscoveredRuntimeSummary, ModelInfo, ModelPricing, NotificationLevel,
    ProviderConfig, ProviderId, ProviderKind, ReplyPricing, StoredData, ToolRefusal,
    builtin_model_catalog, scheduled_model_pricing_at,
};
use shale_providers::{
    ProviderError, discover_local_runtimes, discover_local_runtimes_at, read_api_key_with,
};

use super::local_runtime::has_served_context;
use super::providers::resolve_env_api_key_with;
use super::scheduler::BackgroundTaskCancel;
use super::*;

pub(super) fn initial_model_catalog_map() -> HashMap<ProviderKind, Vec<ModelInfo>> {
    let mut map: HashMap<ProviderKind, Vec<ModelInfo>> = HashMap::new();
    for mut model in builtin_model_catalog() {
        if has_served_context(model.provider_kind) {
            // The built-in entry names the largest context, which no server uses unasked.
            model.context_window = shale_core::DEFAULT_LOCAL_CONTEXT_TOKENS;
        }
        map.entry(model.provider_kind).or_default().push(model);
    }
    map
}

pub(super) fn model_vision_setting_key(provider_id: ProviderId) -> String {
    format!("{MODEL_VISION_SETTING_PREFIX}{provider_id}")
}

/// Loads what `provider` reported in an earlier session. Empty if nothing usable is stored: the
/// models are then unknown, and unknown models still receive images.
fn load_saved_vision(store: &Store, provider: &ProviderConfig) -> ModelVisionSupport {
    match store.get_setting_json::<SavedModelVision>(&model_vision_setting_key(provider.id)) {
        Ok(Some(saved)) if saved.kind == provider.kind && saved.base_url == provider.base_url => {
            saved.models
        }
        Ok(_) => ModelVisionSupport::new(),
        Err(err) => {
            tracing::warn!(error = %err, "failed to load saved image support of models");
            ModelVisionSupport::new()
        }
    }
}

pub(super) async fn handle_refresh_models(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }

    let resolved = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        res = state.resolve_provider_client(provider_id, provider, false) => res,
    };

    match resolved {
        Ok((cfg, client)) => {
            let listed = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                res = async {
                    let mut models = client.list_models().await?;
                    state
                        .load_local_contexts(&cfg, client.as_ref(), &mut models)
                        .await;
                    Ok::<_, ProviderError>(models)
                } => res,
            };
            if cancel.is_cancelled() {
                return;
            }
            match listed {
                Ok(models) => {
                    state.save_vision(&cfg, &models).await;
                    if cancel.is_cancelled() {
                        return;
                    }
                    state.store_refreshed_models(cfg.id, &models);
                    // The fresh listing decides again, because a model may have been replaced.
                    state.forget_tool_refusals(&[cfg.id]);
                    if (provider_id.is_none() || cfg.kind != ProviderKind::OpenAiCompatible)
                        && let Ok(mut cat) = state.model_catalog.lock()
                    {
                        cat.insert(cfg.kind, models.clone());
                        state.set_shared_list_card(cfg.kind, Some(cfg.id));
                    }
                    if cfg.kind.is_local() {
                        state.update_last_runtime_scan(&cfg, &models);
                    }
                    state.emit(CoreEvent::ModelsUpdated {
                        provider_id: Some(cfg.id),
                        provider: cfg.kind,
                        models,
                    });
                }
                Err(err) => {
                    state.notify(
                        NotificationLevel::Warning,
                        format!("{} Model Refresh Failed", cfg.display_name),
                        err.to_string(),
                    );
                }
            }
        }
        Err(err) => {
            if !cancel.is_cancelled() {
                state.notify(
                    NotificationLevel::Warning,
                    format!("{} Configuration Error", provider.display_name()),
                    err,
                );
            }
        }
    }
}

pub(super) async fn handle_discover_local_runtimes(state: &Arc<EngineState>) {
    let discovered = match &state.config.local_discovery_targets {
        Some(targets) => {
            match discover_local_runtimes_at(targets, DEFAULT_LOCAL_DISCOVERY_TIMEOUT).await {
                Ok(list) => list,
                Err(err) => {
                    state.notify(
                        NotificationLevel::Warning,
                        "Local Runtime Discovery Failed",
                        err.to_string(),
                    );
                    state.publish_runtime_scan(Vec::new());
                    return;
                }
            }
        }
        None => discover_local_runtimes(DEFAULT_LOCAL_DISCOVERY_TIMEOUT).await,
    };

    let summaries: Vec<DiscoveredRuntimeSummary> = discovered
        .into_iter()
        .map(|rt| DiscoveredRuntimeSummary {
            preset_id: rt.preset_id,
            display_name: rt.display_name,
            kind: rt.kind,
            base_url: rt.base_url,
            online: rt.online,
            models: rt.models,
            detected_server: rt.detected_server,
        })
        .collect();

    for rt in &summaries {
        if rt.online && !rt.models.is_empty() {
            if let Ok(mut cat) = state.model_catalog.lock() {
                cat.insert(rt.kind, rt.models.clone());
            }
            state.emit(CoreEvent::ModelsUpdated {
                provider_id: None,
                provider: rt.kind,
                models: rt.models.clone(),
            });
        }
    }

    let count = summaries.len();
    state.publish_runtime_scan(summaries.clone());
    state.notify(
        NotificationLevel::Info,
        "Local Runtime Scan Complete",
        if count == 0 {
            "No local inference runtimes detected on localhost.".to_owned()
        } else {
            format!(
                "Detected {}.",
                shale_ui::theme::count_label(
                    count as u64,
                    "local inference runtime",
                    "local inference runtimes",
                )
            )
        },
    );
    for rt in summaries.into_iter().filter(|rt| rt.online) {
        if !rt.models.is_empty() {
            update_providers_of_runtime(state, &rt).await;
        }
        state
            .size_scanned_models(rt.kind, &rt.base_url, rt.models)
            .await;
    }
}

/// Applies a fresh listing of a local server to the configured providers that use this server.
/// Without this, their older listing and remembered tool refusals would win over it.
async fn update_providers_of_runtime(state: &Arc<EngineState>, runtime: &DiscoveredRuntimeSummary) {
    let store = Arc::clone(&state.store);
    let configs = match tokio::task::spawn_blocking(move || store.list_provider_configs()).await {
        Ok(Ok(configs)) => configs,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "could not match local runtimes to providers");
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "list providers task panicked");
            return;
        }
    };
    let server = local_server_key(&runtime.base_url);
    let same_server: Vec<_> = configs
        .into_iter()
        .filter(|cfg| local_server_key(&cfg.base_url) == server)
        .collect();
    let ids: Vec<ProviderId> = same_server.iter().map(|cfg| cfg.id).collect();
    state.forget_tool_refusals(&ids);
    if has_served_context(runtime.kind) {
        // `size_scanned_models` gives each of these cards its own list.
        return;
    }
    for cfg in same_server.iter().filter(|cfg| cfg.kind == runtime.kind) {
        let had_listing = state
            .model_catalog_by_provider
            .lock()
            .ok()
            .and_then(|mut by_id| {
                by_id
                    .get_mut(&cfg.id)
                    .map(|models| models.clone_from(&runtime.models))
            })
            .is_some();
        if had_listing {
            state.emit(CoreEvent::ModelsUpdated {
                provider_id: Some(cfg.id),
                provider: cfg.kind,
                models: runtime.models.clone(),
            });
        }
    }
}

/// Identifies a local server, whichever way its base URL is written.
fn local_server_key(base_url: &str) -> String {
    base_url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches("/v1")
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .replace("//localhost", "//127.0.0.1")
}

/// Brings rates from a cached listing up to date for a request made at `at`.
///
/// Listings keep the rates of the moment they were loaded, so an announced price change
/// that has since taken effect replaces them. OpenRouter is exempt because its listing
/// carries live prices of its own, and local models are always free.
fn listed_rates_at(
    listed: ModelPricing,
    provider: ProviderKind,
    model_id: &str,
    at: DateTime<Utc>,
) -> ModelPricing {
    if provider.is_local() || provider == ProviderKind::OpenRouter {
        return listed;
    }
    scheduled_model_pricing_at(model_id, at).unwrap_or(listed)
}

impl EngineState {
    /// Looks up a model by its exact id. The listing of the exact provider wins over the
    /// listing shared by all providers of the same kind.
    ///
    /// Custom endpoints of the same kind are different servers, so their shared listing says
    /// nothing about a model of this provider.
    pub(super) fn cached_model_info(
        &self,
        provider_id: ProviderId,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<ModelInfo> {
        let find = |models: &Vec<ModelInfo>| -> Option<ModelInfo> {
            models.iter().find(|m| m.id == model_id).cloned()
        };
        let own = self
            .model_catalog_by_provider
            .lock()
            .ok()
            .and_then(|map| find(map.get(&provider_id)?));
        if own.is_some() || provider == ProviderKind::OpenAiCompatible {
            return own;
        }
        self.model_catalog
            .lock()
            .ok()
            .and_then(|map| find(map.get(&provider)?))
    }

    /// Whether a model is known not to accept tools. Unknown models are assumed to accept them.
    /// The composer chip (`unsent_mcp_tools_notice`) must decide the same way.
    pub(super) fn model_lacks_tools(
        &self,
        provider_id: ProviderId,
        provider: ProviderKind,
        model_id: &str,
    ) -> bool {
        let refused_before = self.tool_refusals.lock().is_ok_and(|refusals| {
            refusals
                .iter()
                .any(|refusal| refusal.provider_id == provider_id && refusal.model_id == model_id)
        });
        refused_before
            || self
                .cached_model_info(provider_id, provider, model_id)
                .is_some_and(|model| !model.supports_tools)
    }

    /// Remembers that a server refused tools for a model, so that later turns do not offer them,
    /// and tells the UI, which may have no listing with this model.
    pub(super) fn remember_tool_refusal(&self, refusal: ToolRefusal) {
        if let Ok(mut refusals) = self.tool_refusals.lock() {
            refusals.insert(refusal);
        }
        self.emit_tool_refusals();
    }

    /// Offers tools again to the models of `provider_ids`, because their server was asked again
    /// or replaced.
    pub(super) fn forget_tool_refusals(&self, provider_ids: &[ProviderId]) {
        let changed = self.tool_refusals.lock().is_ok_and(|mut refusals| {
            let before = refusals.len();
            refusals.retain(|refusal| !provider_ids.contains(&refusal.provider_id));
            refusals.len() != before
        });
        if changed {
            self.emit_tool_refusals();
        }
    }

    pub(super) fn emit_tool_refusals(&self) {
        let refusals = self
            .tool_refusals
            .lock()
            .map(|refusals| refusals.iter().cloned().collect())
            .unwrap_or_default();
        self.emit(CoreEvent::ToolRefusalsUpdated { refusals });
    }

    /// Drops what the previous server of a provider said about tool support. The new server has
    /// not been asked yet, so tools are offered until it answers otherwise.
    pub(super) fn reset_tool_support(&self, provider_id: ProviderId, provider: ProviderKind) {
        self.forget_tool_refusals(&[provider_id]);
        let assume_tools = |models: &mut Vec<ModelInfo>| -> Option<Vec<ModelInfo>> {
            let mut changed = false;
            for model in models.iter_mut().filter(|model| !model.supports_tools) {
                model.supports_tools = true;
                changed = true;
            }
            changed.then(|| models.clone())
        };
        let own_listing = self
            .model_catalog_by_provider
            .lock()
            .ok()
            .and_then(|mut map| assume_tools(map.get_mut(&provider_id)?));
        let kind_listing = if provider == ProviderKind::OpenAiCompatible {
            None
        } else {
            self.model_catalog
                .lock()
                .ok()
                .and_then(|mut map| assume_tools(map.get_mut(&provider)?))
        };
        // The listing of the provider comes last, because the UI keeps the latest per kind.
        for (provider_id, models) in [(None, kind_listing), (Some(provider_id), own_listing)] {
            if let Some(models) = models {
                self.emit(CoreEvent::ModelsUpdated {
                    provider_id,
                    provider,
                    models,
                });
            }
        }
    }

    /// Reports a finished scan for local servers and keeps it for windows that open later.
    pub(super) fn publish_runtime_scan(&self, runtimes: Vec<DiscoveredRuntimeSummary>) {
        // Emitting under the lock keeps a resend from overtaking a newer result.
        let mut last = self
            .last_runtime_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *last = Some(runtimes.clone());
        self.emit(CoreEvent::LocalRuntimesDiscovered { runtimes });
    }

    /// Puts the current models of `card` into the kept scan. Otherwise a window that opens later
    /// would show models that were deleted since the scan.
    pub(super) fn update_last_runtime_scan(&self, card: &ProviderConfig, models: &[ModelInfo]) {
        let address = shale_core::server_address(card.effective_base_url());
        let mut last = self
            .last_runtime_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for runtime in last.iter_mut().flatten() {
            let scanned = match runtime.base_url.trim() {
                "" => runtime.kind.default_base_url(),
                url => url,
            };
            if runtime.kind == card.kind && shale_core::server_address(scanned) == address {
                runtime.models = models.to_vec();
            }
        }
    }

    /// Repeats the last scan result for a new window. Without the addresses, it could not tell
    /// the models of a local server from those of a hosted card of the same kind.
    pub(super) fn resend_runtime_scan(&self) {
        let last = self
            .last_runtime_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(runtimes) = last.clone() {
            self.emit(CoreEvent::LocalRuntimesDiscovered { runtimes });
        }
    }

    /// Price of a reply of `model_id` on the card `config`, if the server or OpenRouter's live
    /// listing decides it. Stored with the reply, see [`shale_core::Message::pricing`].
    pub(super) fn reply_pricing(
        &self,
        config: &ProviderConfig,
        model_id: &str,
    ) -> Option<ReplyPricing> {
        let by_server = {
            let prices = self.preferences.lock().ok();
            config.reply_pricing(
                model_id,
                prices
                    .as_ref()
                    .map_or(&[], |p| p.provider_prices.as_slice()),
            )
        };
        by_server.or_else(|| self.live_openrouter_pricing(config, model_id))
    }

    /// Price that OpenRouter lists for `model_id`, which can differ from the built-in table.
    ///
    /// Returns `None` if the listing of this card has not been loaded since the app started, so
    /// that the table applies. The built-in catalog is no substitute: its rates come from that
    /// table. Once the listing is loaded, a model without a price in it has an unknown cost.
    fn live_openrouter_pricing(
        &self,
        config: &ProviderConfig,
        model_id: &str,
    ) -> Option<ReplyPricing> {
        if config.kind != ProviderKind::OpenRouter {
            return None;
        }
        if model_id.trim().to_ascii_lowercase().ends_with(":free") {
            return Some(ReplyPricing::Rates(ModelPricing::free()));
        }
        let listings = self.model_catalog_by_provider.lock().ok()?;
        let listing = listings.get(&config.id).filter(|list| !list.is_empty())?;
        let listed = listing.iter().find(|model| model.id == model_id);
        // Pictures have a price of their own, see `estimate_cost_with_images_at`.
        if listed.is_some_and(|model| model.supports_image_output) {
            return None;
        }
        Some(
            listed
                .and_then(|model| model.pricing)
                .map_or(ReplyPricing::Unknown, ReplyPricing::Rates),
        )
    }

    /// Rates for a request to `config` starting now: those of the server, or else those in
    /// the cached model listings.
    pub(super) fn cached_pricing(
        &self,
        config: &ProviderConfig,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<ModelPricing> {
        match self.reply_pricing(config, model_id) {
            Some(ReplyPricing::Rates(rates)) => return Some(rates),
            Some(ReplyPricing::Unknown) => return None,
            None => {}
        }
        let listed = self.listed_pricing(config.id, provider, model_id)?;
        Some(listed_rates_at(listed, provider, model_id, Utc::now()))
    }

    fn listed_pricing(
        &self,
        provider_id: ProviderId,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<ModelPricing> {
        // Custom servers share nothing but the protocol. The listing may be left from a local
        // server that the card pointed to before, so its $0 says nothing about this one.
        let is_custom = provider == ProviderKind::OpenAiCompatible;
        if let Some(pricing) = self.model_catalog_by_provider.lock().ok().and_then(|map| {
            map.get(&provider_id)?
                .iter()
                .find(|m| m.id == model_id)
                .and_then(|m| m.pricing)
                .filter(|pricing| !is_custom || *pricing != ModelPricing::free())
        }) {
            return Some(pricing);
        }
        // The listing per kind mixes such servers.
        if is_custom {
            return None;
        }
        self.model_catalog.lock().ok().and_then(|map| {
            map.get(&provider)?
                .iter()
                .find(|m| m.id == model_id)
                .and_then(|m| m.pricing)
        })
    }

    pub(super) fn cached_max_output_tokens(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<u32> {
        let find_limit = |models: &[ModelInfo]| -> Option<u32> {
            models
                .iter()
                .find(|m| m.id == model_id)
                .map(|m| m.max_output_tokens)
                .filter(|&n| n > 0)
                .or_else(|| {
                    let bare = model_id.rsplit_once('/').map_or(model_id, |(_, tail)| tail);
                    models
                        .iter()
                        .find(|m| m.id == bare)
                        .map(|m| m.max_output_tokens)
                        .filter(|&n| n > 0)
                })
        };
        if let Some(pid) = provider_id
            && let Some(limit) = self
                .model_catalog_by_provider
                .lock()
                .ok()
                .and_then(|map| find_limit(map.get(&pid)?))
        {
            return Some(limit);
        }
        self.model_catalog
            .lock()
            .ok()
            .and_then(|map| find_limit(map.get(&provider)?))
    }

    /// Returns `true` when `model_id` generates images, according to the model
    /// catalog or, when it is not listed, its id.
    pub(super) fn is_image_output_model(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> bool {
        let find = |models: &[ModelInfo]| -> Option<bool> {
            models
                .iter()
                .find(|m| m.id == model_id)
                .map(|m| m.supports_image_output)
        };
        provider_id
            .and_then(|pid| {
                let map = self.model_catalog_by_provider.lock().ok()?;
                find(map.get(&pid)?)
            })
            .or_else(|| {
                let map = self.model_catalog.lock().ok()?;
                find(map.get(&provider)?)
            })
            .unwrap_or_else(|| shale_core::is_image_generation_model(model_id))
    }

    pub(super) fn cached_context_window(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<u32> {
        if provider == ProviderKind::Ollama
            && let Some(pid) = provider_id
        {
            return Some(self.local_window(pid, provider, model_id));
        }
        let find_window = |models: &[ModelInfo]| -> Option<u32> {
            models
                .iter()
                .find(|m| m.id == model_id)
                .map(|m| m.context_window)
                .filter(|&n| n > 0)
                .or_else(|| {
                    let bare = model_id.rsplit_once('/').map_or(model_id, |(_, tail)| tail);
                    models
                        .iter()
                        .find(|m| m.id == bare)
                        .map(|m| m.context_window)
                        .filter(|&n| n > 0)
                })
        };
        if let Some(pid) = provider_id
            && let Some(window) = self
                .model_catalog_by_provider
                .lock()
                .ok()
                .and_then(|map| find_window(map.get(&pid)?))
        {
            return Some(window);
        }
        self.model_catalog
            .lock()
            .ok()
            .and_then(|map| find_window(map.get(&provider)?))
    }

    /// Keeps the model list that a refresh loaded, unless its provider was deleted
    /// while the request was running.
    ///
    /// The cached provider list is empty after every provider or key change until it
    /// is read again. That says nothing about this provider, so its list is kept, and
    /// [`Self::prune_deleted_provider_models`] removes it if the provider is gone.
    pub(super) fn store_refreshed_models(&self, provider_id: ProviderId, models: &[ModelInfo]) {
        // Held until after the insert, so that a prune cannot run between the two.
        let cache = self
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let may_exist = cache
            .configs
            .as_ref()
            .is_none_or(|configs| configs.iter().any(|c| c.id == provider_id));
        if may_exist && let Ok(mut by_id) = self.model_catalog_by_provider.lock() {
            by_id.insert(provider_id, models.to_vec());
        }
    }

    /// Removes the model lists of providers that no longer exist. Does nothing while
    /// the provider list is being read again.
    fn prune_deleted_provider_models(&self, cache: &ProviderClientCache) {
        if let Some(configs) = cache.configs.as_ref()
            && let Ok(mut by_id) = self.model_catalog_by_provider.lock()
        {
            by_id.retain(|id, _| configs.iter().any(|c| c.id == *id));
        }
    }

    /// Whether the catalog says `model_id` accepts tools, or `None` when the
    /// model is not listed.
    pub(super) fn cached_supports_tools(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<bool> {
        let find_flag = |models: &[ModelInfo]| -> Option<bool> {
            let bare = model_id.rsplit_once('/').map_or(model_id, |(_, tail)| tail);
            models
                .iter()
                .find(|m| m.id == model_id)
                .or_else(|| models.iter().find(|m| m.id == bare))
                .map(|m| m.supports_tools)
        };
        if let Some(pid) = provider_id
            && let Some(flag) = self
                .model_catalog_by_provider
                .lock()
                .ok()
                .and_then(|map| find_flag(map.get(&pid)?))
        {
            return Some(flag);
        }
        self.model_catalog
            .lock()
            .ok()
            .and_then(|map| find_flag(map.get(&provider)?))
    }

    /// Returns whether a model of `provider` accepts images, or `None` when unknown.
    ///
    /// Only this provider's own answers count: the list loaded in this session, then what it
    /// reported in an earlier one. The model name decides last. Lists shared by provider kind are
    /// skipped, because another provider can serve a different model under the same id.
    pub(super) async fn vision_support(
        &self,
        provider: &ProviderConfig,
        model_id: &str,
    ) -> Option<bool> {
        let listed = self.model_catalog_by_provider.lock().ok().and_then(|map| {
            map.get(&provider.id)?
                .iter()
                .find(|m| m.id == model_id)
                .and_then(|m| m.supports_vision)
        });
        if listed.is_some() {
            return listed;
        }
        let store = Arc::clone(&self.store);
        let config = provider.clone();
        let saved = tokio::task::spawn_blocking(move || load_saved_vision(&store, &config))
            .await
            .unwrap_or_else(|err| {
                tracing::error!(error = %err, "blocking task panicked while loading image support");
                ModelVisionSupport::new()
            });
        saved
            .get(model_id)
            .copied()
            .or_else(|| vision_support_by_name(provider.kind, model_id))
    }

    /// Saves which models in a freshly loaded list accept images, for use after a restart.
    async fn save_vision(&self, provider: &ProviderConfig, models: &[ModelInfo]) {
        let saved = SavedModelVision {
            kind: provider.kind,
            base_url: provider.base_url.clone(),
            // Answers equal to the name rules are left out, so that a later correction of those
            // rules is not hidden by an old guess.
            models: models
                .iter()
                .filter(|m| m.supports_vision != vision_support_by_name(provider.kind, &m.id))
                .filter_map(|m| Some((m.id.clone(), m.supports_vision?)))
                .collect(),
        };
        let store = Arc::clone(&self.store);
        let key = model_vision_setting_key(provider.id);
        match tokio::task::spawn_blocking(move || store.set_setting_json(&key, &saved)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => self.notify(
                NotificationLevel::Warning,
                "Model List Not Saved",
                format!(
                    "Which {} models accept images will be forgotten on restart: {err}",
                    provider.display_name
                ),
            ),
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while saving image support");
            }
        }
    }

    pub(super) async fn emit_providers_updated(self: &Arc<Self>) {
        self.emit_providers_updated_with_env_lookup(|name| std::env::var(name).ok())
            .await;
    }

    pub(super) async fn emit_providers_updated_with_env_lookup<F>(self: &Arc<Self>, env_lookup: F)
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        let gen_before = self
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation;
        let secret_snapshot = self.provider_secret_hydration_snapshot();
        let remembered_accounts = secret_snapshot.remembered_accounts.clone();
        let store = Arc::clone(&self.store);
        let secrets = Arc::clone(&self.secrets);
        match tokio::task::spawn_blocking(move || {
            let providers = store.list_provider_configs()?;
            let mut configured_keys = Vec::new();
            let mut configured_provider_ids = Vec::new();
            let mut vision = HashMap::new();
            let mut session_only_provider_ids = Vec::new();
            let mut unreadable_provider_ids = Vec::new();
            let mut hydrated_keychain_secrets = Vec::new();
            let mut keep_keychain_accounts = HashSet::new();
            let mut visited_keychain_accounts = HashSet::new();
            let mut env_secrets = HashMap::new();
            for cfg in &providers {
                let saved = load_saved_vision(&store, cfg);
                if !saved.is_empty() {
                    vision.insert(cfg.id, saved);
                }
                // Asked first: if the keychain answers in between, the key counts as unreadable
                // until the engine reports the providers again, and never as missing.
                let may_miss_key = secrets.may_miss_saved_secret(&cfg.keychain_account);
                let stored_key = secrets.has(&cfg.keychain_account);
                if let Err(err) = &stored_key {
                    tracing::warn!(provider_id = %cfg.id, error = %err, "could not read a saved API key");
                }
                let is_unreadable = may_miss_key || stored_key.is_err();
                let has_keychain = stored_key.unwrap_or(false);
                if has_keychain || is_unreadable {
                    keep_keychain_accounts.insert(cfg.keychain_account.clone());
                }
                if has_keychain
                    && !remembered_accounts.contains(&cfg.keychain_account)
                    && visited_keychain_accounts.insert(cfg.keychain_account.clone())
                {
                    match secrets.get(&cfg.keychain_account) {
                        Ok(Some(key)) if !key.is_empty() => {
                            hydrated_keychain_secrets.push((cfg.keychain_account.clone(), key));
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(
                                provider_id = %cfg.id,
                                error = %err,
                                "could not hydrate saved API key for request snapshot scrubbing"
                            );
                        }
                    }
                }
                if secrets.is_session_only(&cfg.keychain_account) {
                    session_only_provider_ids.push(cfg.id);
                }
                let env_key = resolve_env_api_key_with(cfg, &env_lookup);
                let has_env = env_key.is_some();
                if let Some(key) = env_key {
                    env_secrets.insert(cfg.keychain_account.clone(), key);
                }
                if has_keychain || has_env {
                    configured_provider_ids.push(cfg.id);
                    if !configured_keys.contains(&cfg.kind) {
                        configured_keys.push(cfg.kind);
                    }
                } else if is_unreadable && cfg.kind.requires_api_key() {
                    unreadable_provider_ids.push(cfg.id);
                }
            }
            // Also capture built-in provider env vars for kinds without a persisted card
            // (fallback `DefaultKind` providers) purely in-process with zero keychain reads.
            for &kind in ProviderKind::ALL {
                let acct = kind.default_keychain_account();
                if !env_secrets.contains_key(acct)
                    && let Some(env_var) = kind.env_var_name()
                    && let Some(key) = read_api_key_with(env_var, &env_lookup)
                {
                    env_secrets.insert(acct.to_owned(), key);
                }
            }
            Ok::<_, shale_store::StoreError>((
                providers,
                configured_keys,
                configured_provider_ids,
                session_only_provider_ids,
                unreadable_provider_ids,
                vision,
                hydrated_keychain_secrets,
                keep_keychain_accounts,
                env_secrets,
            ))
        })
        .await
        {
            Ok(Ok((
                providers,
                configured_keys,
                configured_provider_ids,
                session_only_provider_ids,
                unreadable_provider_ids,
                vision,
                hydrated_keychain_secrets,
                keep_keychain_accounts,
                env_secrets,
            ))) => {
                self.reconcile_provider_snapshot_secrets(
                    &secret_snapshot,
                    hydrated_keychain_secrets,
                    &keep_keychain_accounts,
                    env_secrets,
                );
                self.session_only_keys_shown
                    .store(!session_only_provider_ids.is_empty(), Ordering::SeqCst);
                {
                    let mut cache = self
                        .provider_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if cache.generation == gen_before && cache.configs.is_none() {
                        cache.configs = Some(providers.clone());
                    }
                    self.prune_deleted_provider_models(&cache);
                }
                // First, so that a provider is never selectable without its known answers.
                self.emit(CoreEvent::ModelVisionSupportLoaded { support: vision });
                self.emit(CoreEvent::ProviderKeysUnreadable {
                    provider_ids: unreadable_provider_ids,
                });
                self.emit(CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys,
                    configured_provider_ids,
                    session_only_provider_ids,
                });
            }
            Ok(Err(err)) => {
                self.report_unreadable(StoredData::Providers, err.to_string());
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading providers");
                self.report_unreadable(StoredData::Providers, INTERNAL_ERROR.into());
            }
        }
    }

    /// Updates the storage labels of provider keys after a change to other secrets,
    /// which can also save keys that were held in memory for this session only.
    pub(super) fn refresh_session_only_keys(self: &Arc<Self>) {
        let providers = self.session_only_keys_shown.load(Ordering::SeqCst);
        let web_search = self
            .session_only_web_search_keys_shown
            .load(Ordering::SeqCst);
        if !providers && !web_search {
            return;
        }
        let state = Arc::clone(self);
        self.enqueue_lane(LaneKey::Providers, async move {
            if providers {
                state.emit_providers_updated().await;
            }
            if web_search {
                state.emit_web_search_keys().await;
            }
        });
    }

    /// Tells the user and every window that `data` could not be read. A window that still waits
    /// for it then says so, instead of asking the user to try again in a moment.
    pub(super) fn report_unreadable(&self, data: StoredData, reason: String) {
        self.notify(
            NotificationLevel::Error,
            "Could Not Read Your Data",
            format!(
                "Shale could not read your {}: {}. Quit Shale and open it again.",
                data.label(),
                reason.trim_end_matches('.')
            ),
        );
        self.emit(CoreEvent::StoredDataUnreadable { data, reason });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{Duration, TimeZone, Utc};
    use shale_core::{ModelPricing, ProviderConfig, ProviderId, ProviderKind};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::super::providers::{handle_delete_provider_config, handle_save_provider_config};
    use super::super::scheduler::BackgroundTaskKey;
    use super::super::tests::test_engine_state;
    use super::{EngineState, handle_refresh_models, listed_rates_at};

    #[test]
    fn listing_loaded_before_a_price_change_does_not_keep_the_old_rates() {
        let listed = ModelPricing::with_cached(0.75, 3.75, 0.075);
        let regular = ModelPricing::with_cached(1.50, 7.50, 0.15);
        let change = Utc
            .with_ymd_and_hms(2027, 1, 1, 0, 0, 0)
            .single()
            .expect("valid UTC date");
        let rates = |provider, at| listed_rates_at(listed, provider, "gemini-3.8-flash", at);

        assert_eq!(
            rates(ProviderKind::Google, change - Duration::seconds(1)),
            listed
        );
        assert_eq!(rates(ProviderKind::Google, change), regular);
        // OpenRouter publishes its own prices.
        assert_eq!(rates(ProviderKind::OpenRouter, change), listed);
    }

    /// Refreshes the models of a saved custom endpoint, and runs `change` after the
    /// endpoint got the request but before it answers.
    async fn refresh_during<F>(
        change: impl FnOnce(Arc<EngineState>, ProviderId) -> F,
    ) -> RefreshedProvider
    where
        F: Future<Output = ()>,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let (state, _events) = test_engine_state();
        let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        config.base_url = format!("http://{}/v1", listener.local_addr().expect("local addr"));
        state
            .store
            .upsert_provider_config(&config)
            .expect("save provider");

        // Registered as the command does it, because a change can cancel it.
        let (done, finished) = tokio::sync::oneshot::channel();
        let key = BackgroundTaskKey::RefreshModels {
            provider_id: Some(config.id),
            provider: config.kind,
        };
        let task_state = Arc::clone(&state);
        let (id, kind) = (config.id, config.kind);
        assert!(
            state.try_spawn_background_task(key, move |cancel| async move {
                handle_refresh_models(&task_state, Some(id), kind, cancel).await;
                let _ = done.send(());
            })
        );
        let endpoint = async {
            let (mut socket, _) = listener.accept().await.expect("model list request");
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let read = socket.read_buf(&mut request).await.expect("read request");
                assert_ne!(read, 0, "request ended early");
            }
            change(Arc::clone(&state), config.id).await;
            let body = r#"{"data":[{"id":"custom-model"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            // Fails if the change cancelled the request.
            let _ = socket.write_all(response.as_bytes()).await;
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            // The sender is dropped if the change cancelled the refresh.
            let (_, ()) = tokio::join!(finished, endpoint);
        })
        .await
        .expect("refresh finished");
        RefreshedProvider {
            state,
            id: config.id,
        }
    }

    struct RefreshedProvider {
        state: Arc<EngineState>,
        id: ProviderId,
    }

    impl RefreshedProvider {
        fn has_models(&self) -> bool {
            self.state
                .model_catalog_by_provider
                .lock()
                .expect("lock model lists")
                .get(&self.id)
                .is_some_and(|models| models.iter().any(|m| m.id == "custom-model"))
        }
    }

    #[tokio::test]
    async fn refresh_keeps_its_models_while_the_provider_list_is_read_again() {
        // Saving any provider or key empties the cached provider list.
        let provider = refresh_during(|state, _| async move {
            state.invalidate_provider_cache();
        })
        .await;
        assert!(provider.has_models());

        provider.state.emit_providers_updated().await;
        assert!(provider.has_models(), "the provider still exists");
    }

    #[tokio::test]
    async fn refresh_does_not_bring_back_the_models_of_a_deleted_provider() {
        let provider = refresh_during(|state, id| async move {
            handle_delete_provider_config(&state, id).await;
        })
        .await;
        assert!(!provider.has_models());

        // The answer can also arrive before the provider list is read again.
        let provider = refresh_during(|state, id| async move {
            state
                .store
                .delete_provider_config(id)
                .expect("delete provider");
            state.invalidate_provider_cache();
        })
        .await;
        provider.state.emit_providers_updated().await;
        assert!(!provider.has_models());
    }

    #[tokio::test]
    async fn refresh_does_not_store_the_models_of_an_address_that_was_replaced() {
        let provider = refresh_during(|state, id| async move {
            let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
            config.id = id;
            config.base_url = "http://127.0.0.1:9/v1".into();
            handle_save_provider_config(&state, config, false).await;
        })
        .await;
        assert!(!provider.has_models());
    }

    #[tokio::test]
    async fn a_scan_does_not_bring_back_the_models_of_a_deleted_card() {
        let (state, _events) = test_engine_state();
        let card = ProviderConfig::for_kind(ProviderKind::Ollama);
        state
            .store
            .upsert_provider_config(&card)
            .expect("save provider");
        let has_list = |state: &EngineState| {
            let lists = state.model_catalog_by_provider.lock();
            lists.expect("lock model lists").contains_key(&card.id)
        };
        state.emit_providers_updated().await;
        state.publish_card_models(&card, Vec::new());
        assert!(has_list(&state));

        handle_delete_provider_config(&state, card.id).await;
        state.publish_card_models(&card, Vec::new());
        assert!(!has_list(&state));
    }
}
