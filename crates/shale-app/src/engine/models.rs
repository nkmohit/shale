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
                    state.store_refreshed_models(cfg.id, &models);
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

    /// Keeps the model list that a refresh loaded, unless its provider was deleted
    /// while the request was running.
    ///
    /// The cached provider list is empty after every provider or key change until it
    /// is read again. That says nothing about this provider, so its list is kept, and
    /// [`Self::prune_deleted_provider_models`] removes it if the provider is gone.
    fn store_refreshed_models(&self, provider_id: ProviderId, models: &[ModelInfo]) {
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
                    self.prune_deleted_provider_models(&cache);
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
    use std::sync::Arc;

    use chrono::{Duration, TimeZone, Utc};
    use shale_core::{ModelPricing, ProviderConfig, ProviderId, ProviderKind};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::super::providers::handle_delete_provider_config;
    use super::super::tests::test_engine_state;
    use super::{BackgroundTaskCancel, EngineState, handle_refresh_models, listed_rates_at};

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

        let cancel = BackgroundTaskCancel::new(&state.shutdown);
        let refresh = handle_refresh_models(&state, Some(config.id), config.kind, cancel);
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
            socket
                .write_all(response.as_bytes())
                .await
                .expect("send model list");
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(refresh, endpoint)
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
}
