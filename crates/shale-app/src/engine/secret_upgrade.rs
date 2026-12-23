//! Reaction to an OS keychain probe that answers after its timeout.
//!
//! Until then the session runs on volatile storage, so provider and MCP state
//! was built without the credentials saved in the keychain and must be reloaded.

use std::sync::Arc;

use shale_core::NotificationLevel;
use shale_core::mcp::McpServerStatus;
use shale_store::secrets::{DeferredSecretStore, LateProbeReport};

use super::scheduler::LaneKey;
use super::{EngineHandle, EngineState};
use crate::cli::secret_store_status_event;

/// Ends the message about a saved secret that [`SecretStore::is_session_only`]
/// reports as held in memory.
///
/// [`SecretStore::is_session_only`]: shale_core::SecretStore::is_session_only
pub(super) const SESSION_ONLY_NOTICE: &str = "No default keyring was created, so the new secret is kept in memory for this session only and will be lost on restart. Save again to create a keyring.";

impl EngineHandle {
    /// Makes the engine react when the keychain probe behind `secrets` answers
    /// after its timeout: every window learns the new backend status, and
    /// provider and MCP credentials are reloaded from the keychain.
    ///
    /// `secrets` must be the store that this engine was spawned with.
    pub fn follow_secret_store(&self, secrets: &DeferredSecretStore) {
        let state = self.state.clone();
        let runtime = self.runtime_handle.clone();
        secrets.on_late_probe(move |report| {
            // The probe can outlive the engine; there is nothing to update then.
            if let Some(state) = state.upgrade() {
                runtime.spawn(async move { apply_late_probe(&state, &report) });
            }
        });
    }
}

fn apply_late_probe(state: &Arc<EngineState>, report: &LateProbeReport) {
    state.emit(secret_store_status_event(&report.status));
    if let Some(warning) = report.status.warning_message() {
        // The timeout warning promised a switch to the keychain, which will not
        // happen now.
        state.notify(
            NotificationLevel::Warning,
            "OS Keychain Unavailable",
            warning,
        );
        return;
    }
    let (level, message) = upgrade_message(report);
    state.notify(level, "OS Keychain Connected", message);

    // Clients built during the wait may lack a key or hold a stale one.
    state.invalidate_provider_cache();
    let provider_state = Arc::clone(state);
    state.enqueue_lane(LaneKey::Providers, async move {
        provider_state.emit_providers_updated().await;
    });

    if !state.config.quick_ask_mode {
        let mcp_state = Arc::clone(state);
        state.enqueue_lane(LaneKey::Mcp, async move {
            reload_mcp_credentials(&mcp_state).await;
        });
    }
}

fn upgrade_message(report: &LateProbeReport) -> (NotificationLevel, String) {
    let mut message = "The OS keychain is now available and your saved keys are loaded.".to_owned();
    if report.saved_keys > 0 {
        message.push_str(&format!(
            " Credentials entered while waiting and now saved: {}.",
            report.saved_keys
        ));
    }
    if report.unsaved_accounts.is_empty() {
        return (NotificationLevel::Info, message);
    }
    message.push_str(&format!(
        " Changes to these credentials could not be written and will be lost on restart: {}. Save or remove them again.",
        report.unsaved_accounts.join(", ")
    ));
    (NotificationLevel::Warning, message)
}

/// Re-registers and reconnects MCP servers whose credentials changed with the
/// backend, leaving every other server's connection and approvals untouched.
async fn reload_mcp_credentials(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    let servers = match tokio::task::spawn_blocking(move || store.list_mcp_servers()).await {
        Ok(Ok(servers)) => servers,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Warning,
                "MCP Reload Failed",
                format!("Could not load MCP credentials from the OS keychain: {err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking task panicked while reloading MCP servers");
            return;
        }
    };

    for config in servers {
        if state.mcp.has_exact_config(&config) {
            continue;
        }
        let id = config.id.clone();
        let enabled = config.enabled;
        state.mcp.upsert_server(config).await;
        if enabled {
            let connect_state = Arc::clone(state);
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    () = connect_state.shutdown.cancelled() => {}
                    () = reconnect_mcp_server(&connect_state, &id) => {}
                }
            });
        }
    }
    state.emit_mcp_snapshot();
}

async fn reconnect_mcp_server(state: &Arc<EngineState>, server_id: &str) {
    // An attempt that started with the old credentials blocks a new one and is
    // discarded when it ends, so let it finish first.
    let mut changes = state.mcp.subscribe_changes();
    while state.mcp.status(server_id) == Some(McpServerStatus::Connecting) {
        if changes.changed().await.is_err() {
            return;
        }
    }
    match state.mcp.connect(server_id).await {
        // `upsert_server` revoked the grants; restore the persisted ones.
        Ok(()) => state.sync_saved_always_allow_to_mcp(),
        Err(err) => state.notify(
            NotificationLevel::Warning,
            "MCP Connection Failed",
            format!("Server `{server_id}` failed to connect: {err}"),
        ),
    }
    state.emit_mcp_snapshot();
}
