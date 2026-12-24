//! Limits the MCP tools of one request to the servers its assistant preset is bound to.

use std::sync::Arc;

use shale_core::{AssistantPreset, McpToolSpec, PresetId};
use shale_store::{Store, StoreError, StoreResult};
use tokio::sync::oneshot;

use super::scheduler::LaneKey;
use super::*;

/// Preset lookup started when a request was dispatched. See [`EngineState::request_tool_scope`].
pub(super) struct PendingToolScope(oneshot::Receiver<ToolScope>);

impl PendingToolScope {
    /// Waits for the lookup. A lookup that never finished allows no tools.
    pub(super) async fn resolve(self) -> ToolScope {
        self.0.await.unwrap_or(ToolScope::Unreadable)
    }
}

/// The preset that decides which MCP servers a request may use.
#[derive(Debug, Clone)]
pub(super) enum ToolScope {
    /// No preset was active, so nothing restricts the request.
    NoPreset,
    /// The preset as it was when the request was sent.
    Preset(Box<AssistantPreset>),
    /// The active preset could not be read. No server is allowed, because the preset may
    /// have excluded any of them.
    Unreadable,
}

impl ToolScope {
    fn load(store: &Store, preset_id: Option<PresetId>) -> StoreResult<Self> {
        let Some(preset_id) = preset_id else {
            return Ok(Self::NoPreset);
        };
        match store.get_preset(preset_id) {
            Ok(preset) => Ok(Self::Preset(Box::new(preset))),
            Err(StoreError::NotFound { .. }) => Ok(Self::NoPreset),
            Err(err) => Err(err),
        }
    }

    /// Returns every version of the preset that must allow a server, or `None` when nothing
    /// may be allowed.
    ///
    /// The stored preset counts as well as the one the request started with, so unbinding a
    /// server also stops a turn that is already running. Binding one does not widen it.
    async fn versions(&self, state: &EngineState) -> Option<Vec<AssistantPreset>> {
        let preset = match self {
            Self::NoPreset => return Some(Vec::new()),
            Self::Unreadable => return None,
            Self::Preset(preset) => preset.as_ref().clone(),
        };
        let store = Arc::clone(&state.store);
        let preset_id = preset.id;
        match tokio::task::spawn_blocking(move || store.get_preset(preset_id)).await {
            Ok(Ok(stored)) => Some(vec![preset, stored]),
            Ok(Err(StoreError::NotFound { .. })) => Some(vec![preset]),
            Ok(Err(err)) => {
                tracing::error!(error = %err, "could not re-read the preset of a running turn");
                None
            }
            Err(err) => {
                tracing::error!(error = %err, "preset lookup panicked");
                None
            }
        }
    }

    /// Keeps only the tools this request may offer to the model.
    pub(super) async fn filter(
        &self,
        state: &EngineState,
        mut tools: Vec<McpToolSpec>,
    ) -> Vec<McpToolSpec> {
        let Some(versions) = self.versions(state).await else {
            return Vec::new();
        };
        tools.retain(|tool| {
            versions
                .iter()
                .all(|preset| preset.allows_mcp_server(&tool.server_id))
        });
        tools
    }

    /// Checks one call right before it is sent, returning the reason when it must not run.
    pub(super) async fn check_call(
        &self,
        state: &EngineState,
        server_id: &str,
    ) -> Result<(), String> {
        let Some(versions) = self.versions(state).await else {
            return Err("the active preset could not be read".to_owned());
        };
        match versions
            .iter()
            .find(|preset| !preset.allows_mcp_server(server_id))
        {
            Some(preset) => Err(format!(
                "MCP server `{server_id}` is not bound to the preset \"{}\"",
                preset.name
            )),
            None => Ok(()),
        }
    }
}

impl EngineState {
    /// Looks up the preset that applies to a request being dispatched now, which is the one
    /// active in the window that sent it.
    ///
    /// Call this while dispatching the command. The lookup runs on the preset lane, so it sees
    /// every preset change sent before the request and none sent after it.
    pub(super) fn request_tool_scope(
        self: &Arc<Self>,
        preset_id: Option<PresetId>,
    ) -> PendingToolScope {
        let (scope_tx, scope_rx) = oneshot::channel();
        let state = Arc::clone(self);
        self.enqueue_lane(LaneKey::Presets, async move {
            let store = Arc::clone(&state.store);
            let scope =
                match tokio::task::spawn_blocking(move || ToolScope::load(&store, preset_id)).await
                {
                    Ok(Ok(scope)) => scope,
                    Ok(Err(err)) => {
                        state.report_persistence_error(
                            "Could not read the active preset, so no MCP tools were offered",
                            err,
                        );
                        ToolScope::Unreadable
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "active preset lookup panicked");
                        ToolScope::Unreadable
                    }
                };
            let _ = scope_tx.send(scope);
        });
        PendingToolScope(scope_rx)
    }
}
