//! Lists, downloads and deletes models on the user's own Ollama or LM Studio server.
//!
//! Every action starts with a command from the user. Nothing here runs at startup, and a
//! download that was stopped or cut off by quitting is not picked up again by itself.

use std::collections::HashMap;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use shale_core::{
    CoreEvent, LocalModelPullOutcome, LocalModelPullProgress, NotificationLevel, ProviderConfig,
    ProviderId,
};
use shale_providers::{LocalModelClient, is_same_server};
use tokio::sync::watch;

use super::EngineState;
use super::models::handle_refresh_models;
use super::providers::resolve_env_api_key;
use super::scheduler::{BackgroundTaskCancel, BackgroundTaskKey, LaneKey};

/// Shortest gap between two progress events. Each one wakes every window.
const PROGRESS_EVENT_INTERVAL: Duration = Duration::from_millis(250);

/// Model and newest progress of each running download.
pub(super) type LocalModelPulls = HashMap<ProviderId, (String, LocalModelPullProgress)>;

impl EngineState {
    // The events below are sent under this lock, so that a repeated progress can never overtake
    // the end of its download and bring it back.
    fn local_model_pulls(&self) -> MutexGuard<'_, LocalModelPulls> {
        self.local_model_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn publish_pull_progress(
        &self,
        provider_id: ProviderId,
        model: &str,
        progress: LocalModelPullProgress,
    ) {
        let mut pulls = self.local_model_pulls();
        pulls.insert(provider_id, (model.to_owned(), progress));
        self.emit(CoreEvent::LocalModelPullProgressed {
            provider_id,
            model: model.to_owned(),
            progress,
        });
    }

    fn publish_pull_end(
        &self,
        provider_id: ProviderId,
        model: &str,
        outcome: LocalModelPullOutcome,
    ) {
        let mut pulls = self.local_model_pulls();
        pulls.remove(&provider_id);
        self.emit(CoreEvent::LocalModelPullEnded {
            provider_id,
            model: model.to_owned(),
            outcome,
        });
    }

    /// Repeats the state of all running downloads for a new window. One that stands still
    /// sends nothing by itself.
    pub(super) fn resend_local_model_pulls(&self) {
        for (provider_id, (model, progress)) in self.local_model_pulls().iter() {
            self.emit(CoreEvent::LocalModelPullProgressed {
                provider_id: *provider_id,
                model: model.clone(),
                progress: *progress,
            });
        }
    }
}

/// Builds a client for the server the user set up as `provider_id`.
///
/// `shown_url` is the address that the user saw when they chose an action. The card may have
/// got another one since then, in another window or while the command waited. The client keeps
/// the address that is compared here, so a later change cannot redirect its requests.
async fn local_model_client(
    state: &Arc<EngineState>,
    provider_id: ProviderId,
    shown_url: Option<&str>,
) -> Result<(ProviderConfig, LocalModelClient), String> {
    let shown_url = shown_url.map(str::to_owned);
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let pool = Arc::clone(&state.http_client_pool);
    tokio::task::spawn_blocking(move || {
        let config = store
            .list_provider_configs()
            .map_err(|err| format!("Failed to load the provider: {err}"))?
            .into_iter()
            .find(|config| config.id == provider_id)
            .ok_or_else(|| "This provider is no longer set up.".to_owned())?;
        if shown_url.is_some_and(|shown| !is_same_server(&shown, config.effective_base_url())) {
            return Err(
                "The address of this provider has changed, so nothing was done. Check the address and try again."
                    .to_owned(),
            );
        }
        let key = secrets
            .get(&config.keychain_account)
            .ok()
            .flatten()
            .filter(|key| !key.is_empty())
            .or_else(|| resolve_env_api_key(&config));
        let client = LocalModelClient::new(&config, key, &pool).map_err(|err| err.to_string())?;
        Ok((config, client))
    })
    .await
    .map_err(|err| format!("Failed to load the provider: {err}"))?
}

pub(super) fn dispatch_list_local_models(state: &Arc<EngineState>, provider_id: ProviderId) {
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::LocalModels(provider_id), async move {
        tokio::select! {
            biased;
            () = s.shutdown.cancelled() => {}
            () = list_local_models(&s, provider_id) => {}
        }
    });
}

async fn list_local_models(state: &Arc<EngineState>, provider_id: ProviderId) {
    let listed = match local_model_client(state, provider_id, None).await {
        Ok((_, client)) => client.list().await.map_err(|err| err.to_string()),
        Err(err) => Err(err),
    };
    state.emit(match listed {
        Ok(models) => CoreEvent::LocalModelsListed {
            provider_id,
            models,
        },
        Err(error) => CoreEvent::LocalModelsListFailed { provider_id, error },
    });
}

/// Updates the model picker and the list in Settings after the installed models changed.
fn refresh_after_change(state: &Arc<EngineState>, config: &ProviderConfig) {
    let (provider_id, kind) = (config.id, config.kind);
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::LocalModels(provider_id), async move {
        let cancel = BackgroundTaskCancel::new(&s.shutdown);
        handle_refresh_models(&s, Some(provider_id), kind, cancel).await;
    });
    dispatch_list_local_models(state, provider_id);
}

pub(super) fn dispatch_delete_local_model(
    state: &Arc<EngineState>,
    provider_id: ProviderId,
    base_url: String,
    model: String,
) {
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::LocalModels(provider_id), async move {
        tokio::select! {
            biased;
            () = s.shutdown.cancelled() => {}
            () = delete_local_model(&s, provider_id, &base_url, &model) => {}
        }
    });
}

async fn delete_local_model(
    state: &Arc<EngineState>,
    provider_id: ProviderId,
    base_url: &str,
    model: &str,
) {
    let deleted = match local_model_client(state, provider_id, Some(base_url)).await {
        Ok((config, client)) => {
            let deleted = client.delete(model).await.map_err(|err| err.to_string());
            // Also after a failure: the model may already have been deleted elsewhere.
            refresh_after_change(state, &config);
            deleted
        }
        Err(err) => Err(err),
    };
    match deleted {
        Ok(()) => state.notify(
            NotificationLevel::Success,
            "Model Deleted",
            format!("Deleted {model}."),
        ),
        Err(err) => state.notify(
            NotificationLevel::Error,
            "Model Not Deleted",
            format!("{model}: {err}"),
        ),
    }
}

/// Stops the provider's download, if there is one.
pub(super) fn stop_local_model_pull(state: &Arc<EngineState>, provider_id: ProviderId) {
    state.cancel_background_task(BackgroundTaskKey::PullLocalModel(provider_id));
}

pub(super) fn dispatch_pull_local_model(
    state: &Arc<EngineState>,
    provider_id: ProviderId,
    base_url: String,
    model: String,
) {
    let s = Arc::clone(state);
    let key = BackgroundTaskKey::PullLocalModel(provider_id);
    if !state.try_spawn_background_task(key, move |cancel| async move {
        pull_local_model(&s, provider_id, &base_url, model.trim(), cancel).await;
    }) {
        state.notify(
            NotificationLevel::Info,
            "Download In Progress",
            "Another model is being downloaded to this server. Wait for it or stop it first.",
        );
    }
}

async fn pull_local_model(
    state: &Arc<EngineState>,
    provider_id: ProviderId,
    base_url: &str,
    model: &str,
    cancel: BackgroundTaskCancel,
) {
    let (progress_tx, progress_rx) = watch::channel(LocalModelPullProgress::default());
    let mut installed_on = None;
    let pulled = async {
        let (config, client) = local_model_client(state, provider_id, Some(base_url)).await?;
        client
            .pull(model, &progress_tx)
            .await
            .map_err(|err| err.to_string())?;
        installed_on = Some(config);
        Ok::<_, String>(())
    };
    // Dropping `pulled` closes the connection, which is how an Ollama download is stopped.
    let outcome = tokio::select! {
        biased;
        () = cancel.cancelled() => LocalModelPullOutcome::Stopped,
        result = pulled => match result {
            Ok(()) => LocalModelPullOutcome::Completed,
            Err(error) => LocalModelPullOutcome::Failed { error },
        },
        () = forward_progress(state, provider_id, model, progress_rx) => {
            LocalModelPullOutcome::Stopped
        }
    };

    match &outcome {
        LocalModelPullOutcome::Completed => state.notify(
            NotificationLevel::Success,
            "Model Installed",
            format!("{model} is ready to use."),
        ),
        LocalModelPullOutcome::Failed { error } => state.notify(
            NotificationLevel::Error,
            "Model Download Failed",
            format!("{model}: {error}"),
        ),
        LocalModelPullOutcome::Stopped => {}
    }
    state.publish_pull_end(provider_id, model, outcome);
    if let Some(config) = installed_on {
        refresh_after_change(state, &config);
    }
}

/// Sends the newest progress to the UI, at most once per [`PROGRESS_EVENT_INTERVAL`] and
/// only when it changed. Ollama reports about 16 times per second.
async fn forward_progress(
    state: &Arc<EngineState>,
    provider_id: ProviderId,
    model: &str,
    mut progress: watch::Receiver<LocalModelPullProgress>,
) {
    loop {
        let newest = *progress.borrow_and_update();
        state.publish_pull_progress(provider_id, model, newest);
        tokio::time::sleep(PROGRESS_EVENT_INTERVAL).await;
        if progress.changed().await.is_err() {
            // The sender lives as long as the download, whose end is handled by the caller.
            std::future::pending::<()>().await;
        }
    }
}
