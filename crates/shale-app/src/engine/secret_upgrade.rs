//! Reaction to an OS keychain probe that answers after its timeout.
//!
//! Until then the session runs on volatile storage, so provider and MCP state
//! was built without the credentials saved in the keychain and must be reloaded.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use shale_core::mcp::McpServerStatus;
use shale_core::{NotificationLevel, SecretStore, late_keychain_note};
use shale_store::secrets::{DeferredSecretStore, LateProbeReport};

use super::mcp::reconcile_saved_always_allow;
use super::scheduler::LaneKey;
use super::sync::dispatch_sync_now;
use super::{EngineHandle, EngineState};
use crate::cli::secret_store_status_event;

/// Why a saved secret is held in memory only, as [`SecretStore::is_session_only`]
/// reports it.
#[derive(Clone, Copy)]
pub(super) enum SessionOnly {
    /// The OS keychain is not in use. It may still answer late.
    KeychainUnavailable,
    /// The keychain is in use, but the user declined to create a keyring.
    KeyringDeclined,
}

impl SessionOnly {
    /// Returns the cause if `is_session_only` finds a secret held in memory only.
    ///
    /// The cause is read first, because the store can move to the keychain between the
    /// two calls. The secret is then saved, and there is nothing to report.
    pub(super) fn check(
        secrets: &dyn SecretStore,
        is_session_only: impl FnOnce() -> bool,
    ) -> Option<Self> {
        let cause = Self::cause(secrets);
        is_session_only().then_some(cause)
    }

    fn cause(secrets: &dyn SecretStore) -> Self {
        // A transaction is offered only while the keychain is not in use.
        if secrets.begin_transaction().is_some() {
            Self::KeychainUnavailable
        } else {
            Self::KeyringDeclined
        }
    }

    /// Ends the message about the saved secret.
    pub(super) fn notice(self) -> &'static str {
        match self {
            Self::KeychainUnavailable => concat!(
                "OS keychain is unavailable: secrets entered this session are held in volatile memory only and will be lost on restart. ",
                late_keychain_note!()
            ),
            Self::KeyringDeclined => {
                "The new secret is kept in memory for this session only and lost on restart, because no default keyring was created. Save again to create one."
            }
        }
    }
}

impl EngineHandle {
    /// Makes the engine react when the keychain probe behind `secrets` answers
    /// after its timeout: every window learns the new backend status, and
    /// provider, web search and MCP credentials are reloaded from the keychain.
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
    if let Some(message) = unremoved_message(report) {
        // An error stays on screen longer than a warning, and this one has steps to follow.
        state.notify(NotificationLevel::Error, "Keychain Removal Failed", message);
    }

    // Clients built during the wait may lack a key or hold a stale one.
    state.clear_remembered_provider_secrets();
    state.invalidate_mcp_snapshot_secrets();
    state.invalidate_provider_cache();
    let provider_state = Arc::clone(state);
    state.enqueue_lane(LaneKey::Providers, async move {
        provider_state.emit_providers_updated().await;
        provider_state.emit_web_search_keys().await;
    });

    if !state.config.quick_ask_mode || state.workspace_tasks_started.load(Ordering::SeqCst) {
        let mcp_state = Arc::clone(state);
        state.enqueue_lane(LaneKey::Mcp, async move {
            reload_mcp_credentials(&mcp_state).await;
        });
        // A run that started before this could not find its key.
        dispatch_sync_now(state, false);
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
        " These credentials could not be saved and will be lost on restart: {}. Save them again.",
        report.unsaved_accounts.join(", ")
    ));
    (NotificationLevel::Warning, message)
}

/// The provider or MCP server may be gone, so there may be no form left in which
/// to remove the secret again.
fn unremoved_message(report: &LateProbeReport) -> Option<String> {
    if report.unremoved_accounts.is_empty() {
        return None;
    }
    Some(format!(
        "These removed credentials could not be deleted and are still in the OS keychain: {}. {KEYCHAIN_DELETE_HINT}",
        report.unremoved_accounts.join(", ")
    ))
}

/// How to delete an entry by hand. Every entry has the service name
/// [`shale_store::secrets::KEYCHAIN_SERVICE`].
const KEYCHAIN_DELETE_HINT: &str = if cfg!(target_os = "macos") {
    "To delete them, open Keychain Access, search for \"shale\", and delete the entries with these account names."
} else if cfg!(target_os = "windows") {
    "To delete them, open Credential Manager, choose Windows Credentials, and remove the entries with these names followed by \".shale\". A long secret has more entries, whose names continue with \"#shale-split-\" after the account name: remove those too."
} else {
    "To delete them, open your keyring app (such as Passwords and Keys or KWalletManager), search for \"shale\", and delete the entries with these user names."
};

/// Re-registers and reconnects MCP servers whose credentials or OAuth sign-in
/// changed with the backend, leaving every other server's connection and approvals untouched.
async fn reload_mcp_credentials(state: &Arc<EngineState>) {
    state.invalidate_mcp_snapshot_secrets();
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
        let id = config.id.clone();
        let enabled = config.enabled;
        // An OAuth sign-in is not part of the configuration, so it can be new
        // even if that is unchanged.
        if state.mcp.has_exact_config(&config) {
            if !state.mcp.reload_sign_in(&id).await {
                continue;
            }
        } else {
            state.mcp.upsert_server(config).await;
        }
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
        // `upsert_server` revoked the grants. Restore the saved ones that still
        // hold. This task runs on no lane, so it can wait for the preferences lane.
        Ok(()) => reconcile_saved_always_allow(state).await,
        Err(err) => state.notify(
            NotificationLevel::Warning,
            "MCP Connection Failed",
            format!("Server `{server_id}` failed to connect: {err}"),
        ),
    }
    state.emit_mcp_snapshot();
}

#[cfg(test)]
mod tests {
    use shale_store::secrets::SecretBackendStatus;

    use super::*;

    #[test]
    fn rejected_removals_are_reported_as_still_in_the_keychain() {
        let mut report = LateProbeReport {
            status: SecretBackendStatus::Keychain,
            saved_keys: 0,
            unsaved_accounts: Vec::new(),
            unremoved_accounts: vec!["mcp:docs:header:Authorization".to_owned()],
        };
        let message = unremoved_message(&report).expect("a rejected removal is reported");
        assert!(
            message.contains("still in the OS keychain: mcp:docs:header:Authorization."),
            "{message}"
        );
        assert!(message.contains(KEYCHAIN_DELETE_HINT), "{message}");
        assert!(!message.contains("lost on restart"), "{message}");

        assert_eq!(upgrade_message(&report).0, NotificationLevel::Info);

        report.unsaved_accounts = vec!["provider:openai".to_owned()];
        let (level, message) = upgrade_message(&report);
        assert_eq!(level, NotificationLevel::Warning);
        assert!(
            message.contains("lost on restart: provider:openai. Save them again."),
            "{message}"
        );
    }
}
