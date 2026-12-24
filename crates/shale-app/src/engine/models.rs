use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use shale_core::{
    CoreEvent, DiscoveredRuntimeSummary, ModelInfo, ModelPricing, NotificationLevel,
    ProviderConfig, ProviderId, ProviderKind, ReplyPricing, builtin_model_catalog,
    scheduled_model_pricing_at,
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
    state.publish_runtime_scan(summaries);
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
