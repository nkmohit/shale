use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use shale_core::vision::{ModelVisionSupport, SavedModelVision, vision_support_by_name};
use shale_core::{
    CoreEvent, DiscoveredRuntimeSummary, ModelInfo, ModelPricing, NotificationLevel,
    ProviderConfig, ProviderId, ProviderKind, builtin_model_catalog, scheduled_model_pricing_at,
};
use shale_providers::{discover_local_runtimes, discover_local_runtimes_at};

use super::providers::resolve_env_api_key;
use super::scheduler::BackgroundTaskCancel;
use super::*;

pub(super) fn initial_model_catalog_map() -> HashMap<ProviderKind, Vec<ModelInfo>> {
    let mut map: HashMap<ProviderKind, Vec<ModelInfo>> = HashMap::new();
    for model in builtin_model_catalog() {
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
        res = state.resolve_provider_client(provider_id, provider) => res,
    };

    match resolved {
        Ok((cfg, client)) => {
            let listed = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                res = client.list_models() => res,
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
                    if let Ok(mut by_id) = state.model_catalog_by_provider.lock() {
                        by_id.insert(cfg.id, models.clone());
                    }
                    if (provider_id.is_none() || cfg.kind != ProviderKind::OpenAiCompatible)
                        && let Ok(mut cat) = state.model_catalog.lock()
                    {
                        cat.insert(cfg.kind, models.clone());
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
                    state.emit(CoreEvent::LocalRuntimesDiscovered {
                        runtimes: Vec::new(),
                    });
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
    state.emit(CoreEvent::LocalRuntimesDiscovered {
        runtimes: summaries,
    });
    state.notify(
        NotificationLevel::Info,
        "Local Runtime Scan Complete",
        if count == 0 {
            "No local inference runtimes detected on localhost.".to_owned()
        } else {
            format!(
                "Detected {count} local inference runtime{}.",
                if count == 1 { "" } else { "s" }
            )
        },
    );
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
    /// Rates for a request starting now, from the cached model listings.
    pub(super) fn cached_pricing(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<ModelPricing> {
        let listed = self.listed_pricing(provider_id, provider, model_id)?;
        Some(listed_rates_at(listed, provider, model_id, Utc::now()))
    }

    fn listed_pricing(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<ModelPricing> {
        if let Some(pid) = provider_id
            && let Some(pricing) = self.model_catalog_by_provider.lock().ok().and_then(|map| {
                map.get(&pid)?
                    .iter()
                    .find(|m| m.id == model_id)
                    .and_then(|m| m.pricing)
            })
        {
            return Some(pricing);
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

    pub(super) fn cached_context_window(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<u32> {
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
        let gen_before = self
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation;
        let store = Arc::clone(&self.store);
        let secrets = Arc::clone(&self.secrets);
        match tokio::task::spawn_blocking(move || {
            let providers = store.list_provider_configs()?;
            let mut configured_keys = Vec::new();
            let mut configured_provider_ids = Vec::new();
            let mut vision = HashMap::new();
            let mut session_only_provider_ids = Vec::new();
            for cfg in &providers {
                let saved = load_saved_vision(&store, cfg);
                if !saved.is_empty() {
                    vision.insert(cfg.id, saved);
                }
                let has_keychain = secrets.has(&cfg.keychain_account).unwrap_or(false);
                if secrets.is_session_only(&cfg.keychain_account) {
                    session_only_provider_ids.push(cfg.id);
                }
                let has_env = resolve_env_api_key(cfg).is_some();
                if has_keychain || has_env {
                    configured_provider_ids.push(cfg.id);
                    if !configured_keys.contains(&cfg.kind) {
                        configured_keys.push(cfg.kind);
                    }
                }
            }
            Ok::<_, shale_store::StoreError>((
                providers,
                configured_keys,
                configured_provider_ids,
                session_only_provider_ids,
                vision,
            ))
        })
        .await
        {
            Ok(Ok((
                providers,
                configured_keys,
                configured_provider_ids,
                session_only_provider_ids,
                vision,
            ))) => {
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
                }
                // First, so that a provider is never selectable without its known answers.
                self.emit(CoreEvent::ModelVisionSupportLoaded { support: vision });
                self.emit(CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys,
                    configured_provider_ids,
                    session_only_provider_ids,
                });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Provider Configuration Error",
                    format!("Failed to load providers: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading providers");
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
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone, Utc};
    use shale_core::{ModelPricing, ProviderKind};

    use super::listed_rates_at;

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
}
