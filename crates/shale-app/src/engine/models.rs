use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use shale_core::{
    CoreEvent, DiscoveredRuntimeSummary, ModelInfo, ModelPricing, NotificationLevel, ProviderId,
    ProviderKind, builtin_model_catalog, scheduled_model_pricing_at,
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
                    if let Ok(mut by_id) = state.model_catalog_by_provider.lock() {
                        by_id.insert(cfg.id, models.clone());
                    }
                    // The fresh listing decides again, because a model may have been replaced.
                    if let Ok(mut tool_less) = state.tool_less_models.lock() {
                        tool_less.retain(|(provider_id, _)| *provider_id != cfg.id);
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
    /// Looks up a model by its exact id. The listing of the exact provider wins over the
    /// listing shared by all providers of the same kind.
    pub(super) fn cached_model_info(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<ModelInfo> {
        let find = |models: &Vec<ModelInfo>| -> Option<ModelInfo> {
            models.iter().find(|m| m.id == model_id).cloned()
        };
        provider_id
            .and_then(|pid| {
                self.model_catalog_by_provider
                    .lock()
                    .ok()
                    .and_then(|map| find(map.get(&pid)?))
            })
            .or_else(|| {
                self.model_catalog
                    .lock()
                    .ok()
                    .and_then(|map| find(map.get(&provider)?))
            })
    }

    /// Whether a model is known not to accept tools. Unknown models are assumed to accept them.
    pub(super) fn model_lacks_tools(
        &self,
        provider_id: ProviderId,
        provider: ProviderKind,
        model_id: &str,
    ) -> bool {
        let refused_before = self.tool_less_models.lock().is_ok_and(|models| {
            models
                .iter()
                .any(|(pid, id)| *pid == provider_id && id == model_id)
        });
        refused_before
            || self
                .cached_model_info(Some(provider_id), provider, model_id)
                .is_some_and(|model| !model.supports_tools)
    }

    /// Remembers that a server refused tools for a model, so that later turns do not offer them,
    /// and updates the listings the UI shows.
    pub(super) fn mark_model_tool_less(
        &self,
        provider_id: ProviderId,
        provider: ProviderKind,
        model_id: &str,
    ) {
        if let Ok(mut models) = self.tool_less_models.lock() {
            models.insert((provider_id, model_id.to_owned()));
        }
        let clear_flag = |models: &mut Vec<ModelInfo>| -> Option<Vec<ModelInfo>> {
            let model = models.iter_mut().find(|m| m.id == model_id)?;
            model.supports_tools = false;
            Some(models.clone())
        };
        let own_listing = self
            .model_catalog_by_provider
            .lock()
            .ok()
            .and_then(|mut map| clear_flag(map.get_mut(&provider_id)?));
        // Custom endpoints of the same kind are different servers, so their shared listing
        // must not change because one of them refused tools.
        let kind_listing = if provider == ProviderKind::OpenAiCompatible {
            None
        } else {
            self.model_catalog
                .lock()
                .ok()
                .and_then(|mut map| clear_flag(map.get_mut(&provider)?))
        };
        let update = own_listing
            .map(|models| (Some(provider_id), models))
            .or_else(|| kind_listing.map(|models| (None, models)));
        if let Some((provider_id, models)) = update {
            self.emit(CoreEvent::ModelsUpdated {
                provider_id,
                provider,
                models,
            });
        }
    }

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
            for cfg in &providers {
                let has_keychain = secrets.has(&cfg.keychain_account).unwrap_or(false);
                let has_env = resolve_env_api_key(cfg).is_some();
                if has_keychain || has_env {
                    configured_provider_ids.push(cfg.id);
                    if !configured_keys.contains(&cfg.kind) {
                        configured_keys.push(cfg.kind);
                    }
                }
            }
            Ok::<_, shale_store::StoreError>((providers, configured_keys, configured_provider_ids))
        })
        .await
        {
            Ok(Ok((providers, configured_keys, configured_provider_ids))) => {
                {
                    let mut cache = self
                        .provider_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if cache.generation == gen_before && cache.configs.is_none() {
                        cache.configs = Some(providers.clone());
                    }
                }
                self.emit(CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys,
                    configured_provider_ids,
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
