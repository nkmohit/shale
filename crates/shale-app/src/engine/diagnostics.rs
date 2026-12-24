use std::sync::{Mutex, MutexGuard, PoisonError};

use super::*;

/// Point-in-time entry counts of the engine's long-lived in-memory registries.
///
/// Leak checks (`shale-bench soak --engine`) read this instead of inferring leaks
/// from process RSS, which is too noisy to reveal a registry that grows by a few
/// hundred bytes per turn. Counters only: no conversation content is exposed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineRegistrySnapshot {
    /// Conversations with a registered in-flight assistant stream.
    pub active_streams: usize,
    /// Finished stream messages retained for load overlays (cap [`MAX_TERMINAL_SNAPSHOTS`]).
    pub terminal_snapshots: usize,
    /// Command lanes that still have a live worker.
    pub command_lanes: usize,
    /// Conversation trees held by the LRU cache (cap [`MAX_CACHED_TREES`]).
    pub cached_trees: usize,
    /// Conversations with a tree cache version: one per conversation written to since the
    /// cache was last cleared. Deleting a conversation keeps its entry.
    pub tree_versions: usize,
    /// Conversations whose viewed nested branches are remembered after their tree left the
    /// cache. Deleting a conversation drops its entry.
    pub branch_choices: usize,
    /// Resolved provider clients held by the provider client cache.
    pub provider_clients: usize,
    /// Provider client resolutions currently in flight.
    pub provider_resolutions: usize,
    /// Pooled HTTP client pairs shared by provider clients.
    pub http_clients: usize,
    /// Arena runs with at least one unfinished column.
    pub active_arenas: usize,
    /// Branch compactions that are running.
    pub active_compactions: usize,
    /// Tracked import, export, model refresh, and cost summary tasks.
    pub background_tasks: usize,
    /// Cost summaries cached per period.
    pub cost_summaries: usize,
    /// Tasks alive on the Tokio runtime hosting the engine. Counts engine work only
    /// when the engine owns its runtime ([`ShaleEngine::spawn_dedicated`]).
    pub alive_tasks: usize,
}

impl EngineRegistrySnapshot {
    /// Returns `true` when no registry that tracks in-flight work holds an entry.
    #[must_use]
    pub const fn is_quiescent(&self) -> bool {
        self.active_streams == 0
            && self.command_lanes == 0
            && self.provider_resolutions == 0
            && self.active_arenas == 0
            && self.active_compactions == 0
            && self.background_tasks == 0
    }
}

/// Counting entries is safe after a panic elsewhere poisoned the lock, and reporting
/// `0` instead would hide a leak.
fn lock_for_count<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl EngineState {
    /// Counts registry entries. Each lock is released before the next is taken, so this
    /// cannot violate the engine's lock order; counts may be skewed while work is running.
    pub(super) fn registry_snapshot(&self, alive_tasks: usize) -> EngineRegistrySnapshot {
        let (active_streams, terminal_snapshots) = {
            let streams = lock_for_count(&self.streams);
            (streams.active.len(), streams.last_terminal.len())
        };
        let (provider_clients, provider_resolutions) = {
            let providers = lock_for_count(&self.provider_cache);
            (providers.client_count(), providers.in_flight_count())
        };
        let (cached_trees, tree_versions, branch_choices) = {
            let trees = lock_for_count(&self.tree_cache);
            (
                trees.tree_count(),
                trees.version_count(),
                trees.branch_choice_count(),
            )
        };
        EngineRegistrySnapshot {
            active_streams,
            terminal_snapshots,
            command_lanes: self.lanes.lane_count(),
            cached_trees,
            tree_versions,
            branch_choices,
            provider_clients,
            provider_resolutions,
            http_clients: self.http_client_pool.len(),
            active_arenas: lock_for_count(&self.active_arenas).len(),
            active_compactions: self.active_compaction_count(),
            background_tasks: lock_for_count(&self.background_tasks).tasks.len(),
            cost_summaries: lock_for_count(&self.cost_cache)
                .as_ref()
                .map_or(0, |cache| cache.summaries.len()),
            alive_tasks,
        }
    }
}

impl EngineHandle {
    /// Counts entries in the engine's in-memory registries for leak diagnostics.
    ///
    /// Returns `None` once the engine has shut down and released its state.
    #[must_use]
    pub fn registry_snapshot(&self) -> Option<EngineRegistrySnapshot> {
        let state = self.state.upgrade()?;
        Some(state.registry_snapshot(self.runtime_handle.metrics().num_alive_tasks()))
    }
}
