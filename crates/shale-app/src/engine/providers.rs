use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use shale_core::{
    ConversationId, CoreEvent, EndpointClass, ModelBinding, NotificationLevel, ProviderChoiceError,
    ProviderConfig, ProviderId, ProviderKind, SecretKey, resolve_provider_card,
};
use shale_providers::{
    ProxySettings, build_provider_with_pool, canonical_origin, find_provider_preset,
    find_provider_preset_by_url, honors_proxy_settings, is_endpoint_keychain_account,
    is_same_origin, read_api_key_with, sha256,
};
use shale_store::Store;
use tokio::sync::watch;

use super::scheduler::BackgroundTaskKey;
use super::secret_upgrade::SessionOnly;
use super::*;

/// Cache lookup key for a resolved provider client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ProviderCacheKey {
    ById(ProviderId),
    DefaultKind(ProviderKind),
}

impl ProviderCacheKey {
    /// The card, or `None` for the built-in defaults of a kind.
    fn provider_id(self) -> Option<ProviderId> {
        match self {
            Self::ById(id) => Some(id),
            Self::DefaultKind(_) => None,
        }
    }
}

pub(super) struct CachedProviderEntry {
    config: ProviderConfig,
    api_key: Option<SecretKey>,
    key_fingerprint: Option<[u8; 32]>,
    /// Proxy settings `client` was built with, or `None` when it never uses a
    /// proxy. The settings of the OS can change while the app runs.
    proxy_fingerprint: Option<[u8; 32]>,
    client: Arc<dyn shale_providers::LlmProvider>,
}

/// In-memory cache of provider configurations and built [`LlmProvider`] clients,
/// invalidated on provider settings or credential mutations.
#[derive(Default)]
pub(super) struct ProviderClientCache {
    pub(super) generation: u64,
    pub(super) configs: Option<Vec<ProviderConfig>>,
    entries: HashMap<ProviderCacheKey, CachedProviderEntry>,
    in_flight: HashMap<ProviderCacheKey, Arc<watch::Sender<bool>>>,
}

impl ProviderClientCache {
    pub(super) fn client_count(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }
}

/// RAII cleanup guard that releases an in-flight provider resolution slot and
/// wakes any concurrent callers waiting on the same cache key.
pub(super) struct InFlightGuard {
    state: Arc<EngineState>,
    key: ProviderCacheKey,
    tx: Arc<watch::Sender<bool>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut cache = self
            .state
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache
            .in_flight
            .get(&self.key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.tx))
        {
            cache.in_flight.remove(&self.key);
        }
        drop(cache);
        let _ = self.tx.send(true);
    }
}

/// Keychain accounts whose newly typed key is still being saved.
///
/// **Save** on a provider card sends the typed key and the settings as two
/// commands that run at the same time. While the first one is asking the user to
/// create a keyring, the second one must not ask again for the same key.
#[derive(Default)]
pub(super) struct KeySaves(Mutex<Vec<String>>);

impl KeySaves {
    /// Marks `account` until the returned guard is dropped.
    pub(super) fn begin(self: &Arc<Self>, account: &str) -> KeySaveGuard {
        self.accounts().push(account.to_owned());
        KeySaveGuard {
            saves: Arc::clone(self),
            account: account.to_owned(),
        }
    }

    pub(super) fn contains(&self, account: &str) -> bool {
        self.accounts().iter().any(|saving| saving == account)
    }

    fn accounts(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Ends one save marked by [`KeySaves::begin`].
pub(super) struct KeySaveGuard {
    saves: Arc<KeySaves>,
    account: String,
}

impl Drop for KeySaveGuard {
    fn drop(&mut self) {
        let mut accounts = self.saves.accounts();
        if let Some(index) = accounts.iter().position(|saving| *saving == self.account) {
            accounts.swap_remove(index);
        }
    }
}

/// Picks the card for a request with [`resolve_provider_card`], and the cache slot of its client.
///
/// Without any card of the kind, a request that names no other card uses the built-in defaults.
/// OpenAI-compatible endpoints have no default address, so they always need a card.
pub(super) fn select_provider_config(
    configs: &[ProviderConfig],
    provider_id: Option<ProviderId>,
    provider_kind: ProviderKind,
) -> Result<(ProviderCacheKey, ProviderConfig), ProviderChoiceError> {
    match resolve_provider_card(configs, provider_id, provider_kind) {
        Ok(cfg) => Ok((ProviderCacheKey::ById(cfg.id), cfg.clone())),
        Err(err @ ProviderChoiceError::NoCard(_))
            if provider_kind != ProviderKind::OpenAiCompatible =>
        {
            let fallback = ProviderConfig::default_configs()
                .into_iter()
                .find(|c| c.kind == provider_kind)
                .unwrap_or_else(|| ProviderConfig::for_kind(provider_kind));
            // A chat that ran on the defaults names them by their fixed ID in its title request.
            if provider_id.is_some_and(|id| id != fallback.id) {
                return Err(err);
            }
            Ok((ProviderCacheKey::DefaultKind(provider_kind), fallback))
        }
        Err(err) => Err(err),
    }
}

/// Refuses a hosted card for a request that must stay local, see
/// [`shale_core::ModelParams::local_only`].
fn require_allowed_endpoint(
    chosen: (ProviderCacheKey, ProviderConfig),
    local_only: bool,
) -> Result<(ProviderCacheKey, ProviderConfig), ProviderChoiceError> {
    if local_only && chosen.1.endpoint_class() == EndpointClass::Hosted {
        return Err(ProviderChoiceError::NotLocal(chosen.1.kind));
    }
    Ok(chosen)
}

/// Fills in what the engine knows about a model choice before it is stored with a chat: the card
/// and the class of its address.
///
/// Never stores a guess. A given ID stays as it is, also if its card is gone, so that no other
/// card takes over. A missing ID becomes the only card that can be meant, or
/// [`ProviderId::UNRESOLVED`], which makes Shale ask. It stays missing only if there is no card
/// of a built-in kind, because requests then use the default address.
pub(super) fn complete_binding(
    store: &Store,
    mut binding: ModelBinding,
) -> Result<ModelBinding, shale_store::StoreError> {
    if binding.provider_id.is_some() && binding.endpoint.is_some() {
        return Ok(binding);
    }
    let cards = store.list_provider_configs()?;
    if binding.provider_id.is_none() {
        binding.provider_id = match select_provider_config(&cards, None, binding.provider) {
            Ok((ProviderCacheKey::ById(id), _)) => Some(id),
            Ok((ProviderCacheKey::DefaultKind(_), _)) => None,
            Err(_) => Some(ProviderId::UNRESOLVED),
        };
    }
    if binding.endpoint.is_none() {
        binding.endpoint = binding.current_endpoint(&cards);
    }
    Ok(binding)
}

pub(super) fn resolve_preset_for_config(
    cfg: &ProviderConfig,
) -> Option<shale_providers::ProviderPreset> {
    if let Some(slug) = cfg.keychain_account.strip_prefix("provider:")
        && let Some(preset) = find_provider_preset(slug)
    {
        return Some(preset);
    }
    find_provider_preset_by_url(&cfg.base_url).or_else(|| find_provider_preset(&cfg.display_name))
}

pub(super) fn resolve_env_api_key(cfg: &ProviderConfig) -> Option<SecretKey> {
    resolve_env_api_key_with(cfg, |name| std::env::var(name).ok())
}

/// Variant of [`resolve_env_api_key`] with a caller-supplied lookup, so that tests do not
/// change the process environment.
pub(super) fn resolve_env_api_key_with(
    cfg: &ProviderConfig,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<SecretKey> {
    // An imported entry with its own base URL is not the provider the variable is meant for.
    if is_endpoint_keychain_account(&cfg.keychain_account) {
        return None;
    }
    let raw_url = cfg.base_url.as_str();
    let is_blank = raw_url.trim_matches(' ').is_empty();
    if let Some(env_var) = cfg.kind.env_var_name() {
        let default_url = cfg.kind.default_base_url();
        if !is_blank && !is_same_origin(raw_url, default_url) {
            return None;
        }
        return read_api_key_with(env_var, &lookup);
    }
    let preset = resolve_preset_for_config(cfg)?;
    let effective_url = if is_blank {
        cfg.kind.default_base_url()
    } else {
        raw_url
    };
    // Never forward a preset's environment key across provider kinds, to a
    // template preset (whose URL contains placeholder hosts or tenant paths),
    // or to a different origin (e.g. when a preset card was edited or matched
    // only via `keychain_account` or `display_name`).
    if preset.kind != cfg.kind
        || preset.url_is_template
        || !is_same_origin(effective_url, &preset.base_url)
    {
        return None;
    }
    preset.read_env_api_key_with(&lookup)
}

enum OriginChangeWarning {
    /// A stored key was confirmed in the secret store.
    StoredKey(String),
    /// Keychain presence could not be verified (`has` failed or `may_miss_saved_secret` is true).
    UnverifiedKey(String),
}

/// `new_key_is_being_saved` tells that a `SaveApiKey` command for this provider is
/// still running. It stores the key and reports the outcome itself.
pub(super) async fn handle_save_provider_config(
    state: &Arc<EngineState>,
    mut config: ProviderConfig,
    new_key_is_being_saved: bool,
) {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let name = config.display_name.clone();
    match tokio::task::spawn_blocking(move || {
        let existing = store.list_provider_configs()?;
        // Only coalesce onto a seeded singleton default row when the caller passed
        // a freshly generated ProviderId with the built-in default display name and
        // default keychain account; distinct presets/custom instances preserve their ID.
        if !existing.iter().any(|c| c.id == config.id)
            && config.display_name == config.kind.display_name()
            && config.keychain_account == config.kind.default_keychain_account()
            && let Some(matched) = existing.iter().find(|c| {
                c.kind == config.kind
                    && c.display_name == config.kind.display_name()
                    && c.keychain_account == config.kind.default_keychain_account()
            })
        {
            config.id = matched.id;
        }
        let previous = existing.iter().find(|c| c.id == config.id);
        let old_kind = previous
            .filter(|c| c.base_url != config.base_url || c.kind != config.kind)
            .map(|c| c.kind);
        let origin_changed = previous.and_then(|c| {
            let new_origin = canonical_origin(config.effective_base_url())?;
            (canonical_origin(c.effective_base_url()).as_deref() != Some(new_origin.as_str()))
                .then_some(new_origin)
        });
        store.upsert_provider_config(&config)?;
        let changed_server = old_kind.map(|old_kind| (config.id, config.kind, old_kind));
        if new_key_is_being_saved {
            return Ok((config, Ok(None), changed_server, None));
        }
        // The form keeps an existing key without showing it. If the keychain
        // rejected that key earlier, it must be written now or reported.
        let kept_key = secrets
            .persist_session_change(&config.keychain_account)
            .map(|()| {
                SessionOnly::check(secrets.as_ref(), || {
                    secrets.is_session_only(&config.keychain_account)
                })
                .map(SessionOnly::notice)
            });
        let origin_change_warning = match origin_changed {
            Some(new_origin) => {
                // Check before `has` so a keychain that becomes ready in between
                // never makes an existing key look absent.
                let may_miss_key = secrets.may_miss_saved_secret(&config.keychain_account);
                match secrets.has(&config.keychain_account) {
                    Ok(true) => Some(OriginChangeWarning::StoredKey(new_origin)),
                    Ok(false) if may_miss_key => {
                        Some(OriginChangeWarning::UnverifiedKey(new_origin))
                    }
                    Ok(false) => None,
                    Err(err) => {
                        tracing::warn!(
                            provider_id = %config.id,
                            error = %err,
                            "could not check for a saved API key after base URL change"
                        );
                        Some(OriginChangeWarning::UnverifiedKey(new_origin))
                    }
                }
            }
            None => None,
        };
        Ok::<_, shale_store::StoreError>((config, kept_key, changed_server, origin_change_warning))
    })
    .await
    {
        Ok(Ok((saved, kept_key, changed_server, origin_change_warning))) => {
            state.invalidate_provider_cache();
            state.mark_provider_secret_dirty_if_unremembered(&saved.keychain_account);
            state.forget_sizes_of_other_server(&saved);
            if let Some((provider_id, kind, old_kind)) = changed_server {
                state.reset_tool_support(provider_id, kind);
                // A refresh that is still running would store the list of the old address, and
                // a new one would be dropped as its duplicate.
                state.cancel_background_task(BackgroundTaskKey::RefreshModels {
                    provider_id: Some(provider_id),
                    provider: old_kind,
                });
                // The list belongs to the old address, and replies would store its prices.
                if let Ok(mut by_id) = state.model_catalog_by_provider.lock() {
                    by_id.remove(&provider_id);
                }
            }
            state.emit_providers_updated().await;
            state.resize_ollama_catalogs();
            state.refresh_session_only_keys();
            let (mut level, title, mut message) = match kept_key {
                Ok(None) => (
                    NotificationLevel::Success,
                    "Provider Saved",
                    format!("Updated {name} settings."),
                ),
                Ok(Some(notice)) => (
                    NotificationLevel::Warning,
                    "Provider Saved (Session Only)",
                    format!("Updated {name} settings. {notice}"),
                ),
                Err(err) => (
                    NotificationLevel::Error,
                    "Keychain Error",
                    format!(
                        "Updated {name} settings, but the last change to its API key could not be saved and will be lost on restart: {err}"
                    ),
                ),
            };
            if let Some(warning) = origin_change_warning {
                if level == NotificationLevel::Success {
                    level = NotificationLevel::Warning;
                }
                let detail = match warning {
                    OriginChangeWarning::StoredKey(new_origin) => format!(
                        "The base URL changed to {new_origin}, so the stored API key will now be sent to this host. Remove or replace the key if that was not intended."
                    ),
                    OriginChangeWarning::UnverifiedKey(new_origin) => format!(
                        "The base URL changed to {new_origin}, and the secret store could not be checked for an existing API key. If a key is stored for this provider, it will be sent to this host once the keychain is available. Remove or replace the key if that was not intended."
                    ),
                };
                message = format!("{message} {detail}");
            }
            state.notify(level, title, message);
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Provider Save Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "save provider task panicked"),
    }
}

pub(super) async fn handle_save_api_key(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    account: String,
    api_key: SecretKey,
    saving: KeySaveGuard,
) {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    match tokio::task::spawn_blocking(move || {
        let (resolved_account, label) =
            resolve_api_key_target(&store, provider_id, provider, account);
        let stored = secrets.set(&resolved_account, &api_key);
        drop(saving);
        stored?;
        // Decided once, here: the backend can change before a window shows the notice.
        let session_only = SessionOnly::check(secrets.as_ref(), || {
            secrets.is_session_only(&resolved_account)
        });
        Ok::<_, shale_core::CoreError>((label, session_only, resolved_account, api_key))
    })
    .await
    {
        Ok(Ok((label, session_only, resolved_account, api_key))) => {
            state.remember_provider_secret(resolved_account, api_key);
            state.invalidate_provider_cache();
            state.emit_providers_updated().await;
            // A keyring created for this key also saves search keys declined earlier.
            state.refresh_session_only_keys();
            if let Some(cause) = session_only {
                let hint = match cause {
                    SessionOnly::KeychainUnavailable => {
                        " Set the provider environment variable (e.g. OPENAI_API_KEY, ANTHROPIC_API_KEY) for persistent storage."
                    }
                    SessionOnly::KeyringDeclined => "",
                };
                state.notify(
                    NotificationLevel::Warning,
                    "API Key Saved (Session Only)",
                    format!("Credential for {label}: {}{hint}", cause.notice()),
                );
            } else {
                state.notify(
                    NotificationLevel::Success,
                    "API Key Saved",
                    format!("Stored credential for {label} in secret store."),
                );
            }
        }
        Ok(Err(err)) => {
            // Settings already shows the provider as configured.
            state.emit_providers_updated().await;
            state.notify(
                NotificationLevel::Error,
                "Keychain Error",
                format!(
                    "Could not store credential for {}: {err}. Enter the key again to retry.",
                    provider.display_name()
                ),
            );
        }
        Err(err) => tracing::error!(error = %err, "save api key task panicked"),
    }
}

pub(super) async fn handle_delete_api_key(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    account: String,
) {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    match tokio::task::spawn_blocking(move || {
        let (resolved_account, label) =
            resolve_api_key_target(&store, provider_id, provider, account);
        secrets.delete(&resolved_account)?;
        Ok::<_, shale_core::CoreError>((label, resolved_account))
    })
    .await
    {
        Ok(Ok((label, resolved_account))) => {
            state.forget_provider_secret(&resolved_account);
            state.invalidate_provider_cache();
            state.emit_providers_updated().await;
            state.refresh_session_only_keys();
            state.notify(
                NotificationLevel::Info,
                "API Key Removed",
                format!("Removed credential for {label} from secret store."),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Keychain Error",
                format!("Could not remove credential, so it is still stored: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete api key task panicked"),
    }
}

pub(super) fn resolve_api_key_target(
    store: &Store,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    account: String,
) -> (String, String) {
    if let Some(pid) = provider_id
        && let Ok(configs) = store.list_provider_configs()
        && let Some(cfg) = configs.into_iter().find(|c| c.id == pid)
    {
        let acct = if account.trim().is_empty() {
            cfg.keychain_account
        } else {
            account
        };
        return (acct, cfg.display_name);
    }
    let acct = if account.trim().is_empty() {
        provider.default_keychain_account().to_owned()
    } else {
        account
    };
    (acct, provider.display_name().to_owned())
}

pub(super) async fn handle_delete_provider_config(
    state: &Arc<EngineState>,
    provider_id: ProviderId,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let deleted = store.delete_provider_config(provider_id)?;
        store.delete_setting(&super::models::model_vision_setting_key(provider_id))?;
        Ok::<_, shale_store::StoreError>(deleted)
    })
    .await
    {
        Ok(Ok(_)) => {
            if let Ok(mut by_id) = state.model_catalog_by_provider.lock() {
                by_id.remove(&provider_id);
            }
            state.forget_tool_refusals(&[provider_id]);
            state.invalidate_provider_cache();
            state.emit_providers_updated().await;
        }
        Ok(Err(err)) => {
            // Settings has already taken the provider off its list.
            state.emit_providers_updated().await;
            state.notify(
                NotificationLevel::Error,
                "Provider Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete provider config panicked"),
    }
}

pub(super) async fn handle_install_provider_preset(state: &Arc<EngineState>, preset_id: String) {
    let Some(preset) = find_provider_preset(&preset_id) else {
        state.notify(
            NotificationLevel::Warning,
            "Unknown Provider Preset",
            format!("No built-in provider preset found for `{preset_id}`."),
        );
        return;
    };

    let mut cfg = preset.to_provider_config();
    let preset_models = preset.default_models.clone();
    let display_name = preset.display_name.clone();
    let store = Arc::clone(&state.store);

    match tokio::task::spawn_blocking(move || {
        let existing = store.list_provider_configs()?;
        if let Some(matched) = existing
            .iter()
            .find(|c| c.kind == cfg.kind && c.keychain_account == cfg.keychain_account)
        {
            cfg.id = matched.id;
        }
        store.upsert_provider_config(&cfg)?;
        Ok::<_, shale_store::StoreError>(cfg)
    })
    .await
    {
        Ok(Ok(saved_cfg)) => {
            // Before the list is stored: a provider list read before this change does
            // not have the new provider, and would remove its models again.
            state.invalidate_provider_cache();
            state.mark_provider_secret_dirty_if_unremembered(&saved_cfg.keychain_account);
            state.forget_tool_refusals(&[saved_cfg.id]);
            if !preset_models.is_empty() {
                if let Ok(mut by_id) = state.model_catalog_by_provider.lock() {
                    by_id.insert(saved_cfg.id, preset_models.clone());
                }
                state.emit(CoreEvent::ModelsUpdated {
                    provider_id: Some(saved_cfg.id),
                    provider: saved_cfg.kind,
                    models: preset_models,
                });
            }
            state.emit_providers_updated().await;
            state.notify(
                NotificationLevel::Success,
                "Provider Preset Installed",
                format!("Installed {display_name} ({}).", saved_cfg.base_url),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Provider Preset Install Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "install_provider_preset panicked"),
    }
}

/// The part of the cache key that depends on the proxy: `None` for a provider
/// that is always dialed directly.
fn proxy_fingerprint(cfg: &ProviderConfig, proxy: Option<&ProxySettings>) -> Option<[u8; 32]> {
    proxy
        .filter(|_| honors_proxy_settings(cfg))
        .map(ProxySettings::fingerprint)
}

impl EngineState {
    /// Invalidates cached provider configurations and built LLM clients.
    ///
    /// Called on any provider configuration or API key mutation so subsequent
    /// turns, Arena columns, Quick Ask requests, and model refreshes observe the
    /// updated settings and credentials immediately.
    pub(super) fn invalidate_provider_cache(&self) {
        let waiters: Vec<Arc<watch::Sender<bool>>> = {
            let mut cache = self
                .provider_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.generation = cache.generation.wrapping_add(1);
            cache.configs = None;
            cache.entries.clear();
            cache.in_flight.drain().map(|(_, tx)| tx).collect()
        };
        for tx in waiters {
            let _ = tx.send(true);
        }
    }

    /// Reads the provider cards into the cache, unless they changed since `generation`.
    async fn load_provider_configs(&self, generation: u64) -> Result<(), String> {
        let store = Arc::clone(&self.store);
        let configs = tokio::task::spawn_blocking(move || store.list_provider_configs())
            .await
            .map_err(|e| format!("failed to load provider config: {e}"))?
            .map_err(|e| format!("failed to load provider config: {e}"))?;
        let mut cache = self
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.generation == generation && cache.configs.is_none() {
            cache.configs = Some(configs);
        }
        Ok(())
    }

    /// Decides which card a request goes to, before anything is stored or sent.
    ///
    /// Returns the exact card ID, or `None` if no card of the kind exists and the built-in
    /// defaults apply. The error text asks the user to choose.
    pub(super) async fn choose_provider(
        &self,
        provider_id: Option<ProviderId>,
        provider_kind: ProviderKind,
        local_only: bool,
    ) -> Result<Option<ProviderId>, String> {
        let (key, _) = self
            .choose_card(provider_id, provider_kind, local_only)
            .await?;
        Ok(key.provider_id())
    }

    /// [`Self::choose_provider`] for a request with the content of a chat.
    ///
    /// Also refuses to send a chat that ran locally to a hosted card, unless the user picked a
    /// hosted model for it. The window records such a pick on the chat before it sends anything,
    /// and the commands of one chat run in order, so the stored model is up to date here.
    ///
    /// Also returns where the card points now, for the record on the chat.
    pub(super) async fn choose_chat_provider(
        &self,
        conversation_id: ConversationId,
        provider_id: Option<ProviderId>,
        provider_kind: ProviderKind,
        local_only: bool,
    ) -> Result<(Option<ProviderId>, EndpointClass), String> {
        let (id, endpoint, leaves_device) = self
            .choose_provider_and_ask(conversation_id, provider_id, provider_kind, local_only)
            .await?;
        if leaves_device {
            return Err(ProviderChoiceError::WouldLeaveDevice(provider_kind).to_string());
        }
        Ok((id, endpoint))
    }

    /// [`Self::choose_chat_provider`] for a caller that asks the user itself. The last value says
    /// whether the chat ran locally and may go to this hosted card only after a question.
    pub(super) async fn choose_provider_and_ask(
        &self,
        conversation_id: ConversationId,
        provider_id: Option<ProviderId>,
        provider_kind: ProviderKind,
        local_only: bool,
    ) -> Result<(Option<ProviderId>, EndpointClass, bool), String> {
        let (key, card) = self
            .choose_card(provider_id, provider_kind, local_only)
            .await?;
        let endpoint = card.endpoint_class();
        let leaves_device = endpoint == EndpointClass::Hosted
            && self
                .bound_model(conversation_id)
                .await?
                .is_some_and(|bound| !bound.may_continue_on(&card));
        Ok((key.provider_id(), endpoint, leaves_device))
    }

    /// Returns the model that a stored chat continues with, if any is known.
    async fn bound_model(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<ModelBinding>, String> {
        if let Some(bound) = self.cached_bound_model(conversation_id) {
            return Ok(bound);
        }
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            match store.load_tree(conversation_id) {
                Ok(tree) => Ok(tree.bound_model()),
                // The request itself reports a missing chat.
                Err(shale_store::StoreError::NotFound { .. }) => Ok(None),
                Err(err) => Err(err),
            }
        })
        .await
        .map_err(|e| format!("failed to load the model of this chat: {e}"))?
        .map_err(|e| format!("failed to load the model of this chat: {e}"))
    }

    async fn choose_card(
        &self,
        provider_id: Option<ProviderId>,
        provider_kind: ProviderKind,
        local_only: bool,
    ) -> Result<(ProviderCacheKey, ProviderConfig), String> {
        loop {
            let generation = {
                let cache = self
                    .provider_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(configs) = cache.configs.as_ref() {
                    return select_provider_config(configs, provider_id, provider_kind)
                        .and_then(|chosen| require_allowed_endpoint(chosen, local_only))
                        .map_err(|err| err.to_string());
                }
                cache.generation
            };
            self.load_provider_configs(generation).await?;
        }
    }

    /// Returns the configured provider card with `provider_id`, loading cards if not cached yet.
    pub(super) async fn lookup_provider_card(
        &self,
        provider_id: ProviderId,
    ) -> Result<Option<ProviderConfig>, String> {
        loop {
            let generation = {
                let cache = self
                    .provider_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(configs) = cache.configs.as_ref() {
                    return Ok(configs.iter().find(|c| c.id == provider_id).cloned());
                }
                cache.generation
            };
            self.load_provider_configs(generation).await?;
        }
    }

    /// Asks the user to choose a provider for a request that was not sent.
    pub(super) fn ask_for_provider(&self, reason: String) {
        self.notify(NotificationLevel::Warning, "Choose a Provider", reason);
    }

    /// Loads or reuses the card that [`select_provider_config`] picks and its
    /// [`LlmProvider`] client.
    ///
    /// `local_only` is checked again here, against the address that the client really uses: the
    /// card may have been edited since [`Self::choose_provider`].
    pub(super) async fn resolve_provider_client(
        self: &Arc<Self>,
        provider_id: Option<ProviderId>,
        provider_kind: ProviderKind,
        local_only: bool,
    ) -> Result<(ProviderConfig, Arc<dyn shale_providers::LlmProvider>), String> {
        enum LookupStep {
            Hit(ProviderConfig, Arc<dyn shale_providers::LlmProvider>),
            LoadConfigs(u64),
            ReadProxySettings,
            WaitInFlight(watch::Receiver<bool>),
            Build {
                generation: u64,
                cache_key: ProviderCacheKey,
                cfg: ProviderConfig,
                guard: InFlightGuard,
            },
        }

        // Settings read for this call. They stay unset for providers that are
        // always dialed directly.
        let mut proxy: Option<ProxySettings> = None;
        let (generation, cache_key, cfg, _guard) = loop {
            let step = {
                let mut cache = self
                    .provider_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let generation = cache.generation;
                if let Some(configs) = cache.configs.as_ref() {
                    let (cache_key, cfg) =
                        select_provider_config(configs, provider_id, provider_kind)
                            .and_then(|chosen| require_allowed_endpoint(chosen, local_only))
                            .map_err(|e| e.to_string())?;
                    if proxy.is_none() && honors_proxy_settings(&cfg) {
                        LookupStep::ReadProxySettings
                    } else if let Some(entry) = cache.entries.get(&cache_key)
                        && entry.config == cfg
                        && entry.proxy_fingerprint == proxy_fingerprint(&cfg, proxy.as_ref())
                    {
                        tracing::trace!(
                            provider_id = %cfg.id,
                            key_fp = ?entry.key_fingerprint.map(|fp| [fp[0], fp[1], fp[2], fp[3]]),
                            "reusing cached provider client"
                        );
                        LookupStep::Hit(entry.config.clone(), Arc::clone(&entry.client))
                    } else if let Some(tx) = cache.in_flight.get(&cache_key) {
                        LookupStep::WaitInFlight(tx.subscribe())
                    } else {
                        let (tx, _rx) = watch::channel(false);
                        let tx = Arc::new(tx);
                        cache.in_flight.insert(cache_key, Arc::clone(&tx));
                        LookupStep::Build {
                            generation,
                            cache_key,
                            cfg,
                            guard: InFlightGuard {
                                state: Arc::clone(self),
                                key: cache_key,
                                tx,
                            },
                        }
                    }
                } else {
                    LookupStep::LoadConfigs(generation)
                }
            };

            match step {
                LookupStep::Hit(cfg, client) => return Ok((cfg, client)),
                LookupStep::WaitInFlight(mut rx) => {
                    let _ = rx.wait_for(|done| *done).await;
                    // Compare the client built meanwhile with fresh settings.
                    proxy = None;
                }
                LookupStep::ReadProxySettings => {
                    // Asks the OS, so neither under the cache lock nor on this
                    // async worker.
                    let read = tokio::task::spawn_blocking(ProxySettings::read).await;
                    proxy = Some(read.map_err(|e| format!("failed to read proxy settings: {e}"))?);
                }
                LookupStep::LoadConfigs(generation) => {
                    self.load_provider_configs(generation).await?;
                }
                LookupStep::Build {
                    generation,
                    cache_key,
                    cfg,
                    guard,
                } => break (generation, cache_key, cfg, guard),
            }
        };

        let secrets = Arc::clone(&self.secrets);
        let proxy_fingerprint = proxy_fingerprint(&cfg, proxy.as_ref());
        let http_pool = Arc::clone(&self.http_client_pool);
        let (clear_gen, acct_rev) = self.provider_account_revision(&cfg.keychain_account);
        let cfg_for_build = cfg.clone();
        let (api_key, key_from_env, key_fingerprint, client) =
            tokio::task::spawn_blocking(move || {
                let mut key_from_env = false;
                let mut key = secrets
                    .get(&cfg_for_build.keychain_account)
                    .ok()
                    .flatten()
                    .filter(|k| !k.is_empty());

                if key.is_none() {
                    key = resolve_env_api_key(&cfg_for_build);
                    key_from_env = key.is_some();
                }
                let key_fingerprint = key.as_ref().map(|k| sha256(k.expose().as_bytes()));
                let cached_key = key.clone();
                // The client must have the settings it is cached under.
                let pinned_pool = proxy.map(|proxy| http_pool.with_proxy_settings(proxy));
                let pool = pinned_pool.as_ref().unwrap_or(&http_pool);
                let client = build_provider_with_pool(&cfg_for_build, key, pool)
                    .map_err(|e| e.to_string())?;
                Ok::<_, String>((cached_key, key_from_env, key_fingerprint, client))
            })
            .await
            .map_err(|e| format!("failed to load provider config: {e}"))??;

        // Always record the resolved secret for snapshot scrubbing even when `provider_cache`
        // was invalidated concurrently so clearing `provider_cache.entries` never drops it.
        if let Some(ref key) = api_key {
            if key_from_env {
                self.remember_provider_env_secret(cfg.keychain_account.clone(), key.clone());
            } else {
                self.remember_provider_secret_if_revision(
                    cfg.keychain_account.clone(),
                    key.clone(),
                    clear_gen,
                    acct_rev,
                );
            }
        }

        {
            let mut cache = self
                .provider_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.generation == generation {
                cache.entries.insert(
                    cache_key,
                    CachedProviderEntry {
                        config: cfg.clone(),
                        api_key,
                        key_fingerprint,
                        proxy_fingerprint,
                        client: Arc::clone(&client),
                    },
                );
            }
        }
        Ok((cfg, client))
    }

    pub(super) fn cached_provider_secrets(&self) -> Vec<SecretKey> {
        let cache = self
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache
            .entries
            .values()
            .filter_map(|entry| entry.api_key.clone())
            .collect()
    }
}
