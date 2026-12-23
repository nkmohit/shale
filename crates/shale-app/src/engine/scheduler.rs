use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use shale_core::{
    ConversationId, CoreEvent, CostPeriod, NotificationLevel, ProviderId, ProviderKind,
};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

use super::*;

/// Serialization key for non-blocking off-loop command lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum LaneKey {
    Conversation(ConversationId),
    Folders,
    Providers,
    Secrets,
    Presets,
    Preferences,
    Knowledge,
    Mcp,
    Themes,
    Arena,
}

pub(super) type BoxedTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Lightweight keyed FIFO task executor keeping `run_engine_loop` strictly non-blocking
/// while preserving per-conversation and per-subsystem command ordering.
pub(super) struct KeyedLaneMap {
    queues: Mutex<HashMap<LaneKey, VecDeque<BoxedTask>>>,
}

impl KeyedLaneMap {
    pub(super) fn new() -> Self {
        Self {
            queues: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn enqueue<F>(self: &Arc<Self>, key: LaneKey, shutdown: &CancellationToken, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let task: BoxedTask = Box::pin(fut);
        let should_spawn = {
            let Ok(mut queues) = self.queues.lock() else {
                tracing::error!("command lane mutex poisoned");
                return;
            };
            if let Some(queue) = queues.get_mut(&key) {
                queue.push_back(task);
                false
            } else {
                let mut queue = VecDeque::new();
                queue.push_back(task);
                queues.insert(key, queue);
                true
            }
        };

        if should_spawn {
            Self::spawn_worker(Arc::clone(self), key, shutdown.clone());
        }
    }

    fn spawn_worker(lanes: Arc<Self>, key: LaneKey, shutdown: CancellationToken) {
        tokio::spawn(async move {
            struct WorkerGuard {
                lanes: Arc<KeyedLaneMap>,
                key: LaneKey,
                shutdown: CancellationToken,
                completed: bool,
            }

            impl Drop for WorkerGuard {
                fn drop(&mut self) {
                    if self.completed {
                        return;
                    }
                    let has_more = {
                        let Ok(mut queues) = self.lanes.queues.lock() else {
                            return;
                        };
                        if self.shutdown.is_cancelled() {
                            queues.remove(&self.key);
                            false
                        } else if queues.get(&self.key).is_some_and(|q| !q.is_empty()) {
                            true
                        } else {
                            queues.remove(&self.key);
                            false
                        }
                    };
                    if has_more && tokio::runtime::Handle::try_current().is_ok() {
                        KeyedLaneMap::spawn_worker(
                            Arc::clone(&self.lanes),
                            self.key,
                            self.shutdown.clone(),
                        );
                    }
                }
            }

            let mut guard = WorkerGuard {
                lanes: Arc::clone(&lanes),
                key,
                shutdown: shutdown.clone(),
                completed: false,
            };

            loop {
                let next_task = {
                    let Ok(mut queues) = lanes.queues.lock() else {
                        break;
                    };
                    if shutdown.is_cancelled() {
                        queues.remove(&key);
                        break;
                    }
                    match queues.get_mut(&key).and_then(VecDeque::pop_front) {
                        Some(task) => Some(task),
                        None => {
                            queues.remove(&key);
                            None
                        }
                    }
                };
                let Some(task) = next_task else {
                    break;
                };
                task.await;
            }

            guard.completed = true;
        });
    }
}

pub(super) struct SearchRequest {
    seq: u64,
    query: String,
    limit: usize,
}

/// Single-flight latest-wins coordinator for `AppCommand::SearchConversations`.
pub(super) struct SearchCoordinator {
    latest_seq: AtomicU64,
    pending: Mutex<Option<SearchRequest>>,
    notify: Notify,
}

impl SearchCoordinator {
    pub(super) fn new() -> Self {
        Self {
            latest_seq: AtomicU64::new(0),
            pending: Mutex::new(None),
            notify: Notify::new(),
        }
    }
}

/// Deduplication key for tracked background engine tasks that must be
/// single-flight per kind/target and cleanly cancelled on shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum BackgroundTaskKey {
    ImportChatGpt,
    ImportAuto,
    ExportConversation(ConversationId),
    ExportArtifact(u64),
    /// Keyed by run as well: a stopped run may still be winding down when the next one starts.
    CompactBranch {
        conversation_id: ConversationId,
        run_id: u64,
    },
    RegenerateTitle(ConversationId),
    RefreshModels {
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    },
    CostSummary,
}

/// Combined async + blocking cancellation handle for tracked background tasks.
#[derive(Clone)]
pub(super) struct BackgroundTaskCancel {
    token: CancellationToken,
    flag: Arc<AtomicBool>,
}

impl BackgroundTaskCancel {
    pub(super) fn new(parent: &CancellationToken) -> Self {
        Self {
            token: parent.child_token(),
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.token.cancel();
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire) || self.token.is_cancelled()
    }

    pub(super) fn token(&self) -> &CancellationToken {
        &self.token
    }

    pub(super) fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }

    pub(super) async fn cancelled(&self) {
        self.token.cancelled().await;
        self.flag.store(true, Ordering::SeqCst);
    }
}

pub(super) struct TrackedBackgroundTask {
    pub(super) generation: u64,
    pub(super) cancel: BackgroundTaskCancel,
    pub(super) handle: Option<tokio::task::JoinHandle<()>>,
}

pub(super) struct BackgroundTaskRegistry {
    pub(super) next_generation: u64,
    pub(super) shutting_down: bool,
    pub(super) tasks: HashMap<BackgroundTaskKey, TrackedBackgroundTask>,
    pub(super) inflight_cost_period: Option<CostPeriod>,
    pub(super) pending_cost_period: Option<CostPeriod>,
}

impl BackgroundTaskRegistry {
    pub(super) fn new() -> Self {
        Self {
            next_generation: 0,
            shutting_down: false,
            tasks: HashMap::new(),
            inflight_cost_period: None,
            pending_cost_period: None,
        }
    }
}

/// RAII cleanup guard ensuring a tracked background task removes its registry
/// slot on normal completion, cancellation, or panic.
pub(super) struct BackgroundTaskGuard {
    pub(super) state: Arc<EngineState>,
    pub(super) key: BackgroundTaskKey,
    pub(super) generation: u64,
}

impl Drop for BackgroundTaskGuard {
    fn drop(&mut self) {
        self.state.finish_background_task(self.key, self.generation);
    }
}

pub(super) async fn run_search_worker(state: Arc<EngineState>) {
    loop {
        tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => break,
            _ = state.search.notify.notified() => {}
        }

        loop {
            if state.shutdown.is_cancelled() {
                return;
            }
            let next_req = state
                .search
                .pending
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            let Some(req) = next_req else {
                break;
            };
            if req.seq != state.search.latest_seq.load(Ordering::SeqCst) {
                continue;
            }

            let store = Arc::clone(&state.store);
            let q = req.query.clone();
            let limit = req.limit;
            let res = tokio::task::spawn_blocking(move || store.search_messages(&q, limit)).await;

            if state.shutdown.is_cancelled() {
                return;
            }
            if req.seq != state.search.latest_seq.load(Ordering::SeqCst) {
                continue;
            }

            match res {
                Ok(Ok((hits, elapsed_ms))) => {
                    state.emit_search_result_if_latest(req.seq, req.query, hits, elapsed_ms);
                }
                Ok(Err(err)) => {
                    state.notify_search_error_if_latest(
                        req.seq,
                        format!("FTS5 query failed: {err}"),
                    );
                }
                Err(err) => {
                    tracing::error!(error = %err, "search task panicked");
                }
            }
        }
    }
}

impl EngineState {
    /// Spawns a tracked single-flight background task for `key`.
    ///
    /// Returns `false` without spawning if a task with the same `key` is
    /// already in flight or if the engine is shutting down.
    pub(super) fn try_spawn_background_task<F, Fut>(
        self: &Arc<Self>,
        key: BackgroundTaskKey,
        make_fut: F,
    ) -> bool
    where
        F: FnOnce(BackgroundTaskCancel) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let Ok(mut reg) = self.background_tasks.lock() else {
            tracing::error!("background task registry mutex poisoned");
            return false;
        };
        if reg.shutting_down || self.shutdown.is_cancelled() {
            return false;
        }
        if reg.tasks.contains_key(&key) {
            return false;
        }

        let generation = reg.next_generation;
        reg.next_generation = reg.next_generation.wrapping_add(1);
        let cancel = BackgroundTaskCancel::new(&self.shutdown);
        let fut = make_fut(cancel.clone());
        let guard_state = Arc::clone(self);

        let handle = tokio::spawn(async move {
            let _guard = BackgroundTaskGuard {
                state: guard_state,
                key,
                generation,
            };
            fut.await;
        });

        reg.tasks.insert(
            key,
            TrackedBackgroundTask {
                generation,
                cancel,
                handle: Some(handle),
            },
        );
        self.active_background_task_count
            .store(reg.tasks.len(), Ordering::SeqCst);
        true
    }

    /// Cancels the task running under `key` and frees the key right away, so that a new task can
    /// start before the old one has wound down. Returns `false` if there was none.
    pub(super) fn cancel_background_task(&self, key: BackgroundTaskKey) -> bool {
        let Ok(mut reg) = self.background_tasks.lock() else {
            return false;
        };
        let Some(entry) = reg.tasks.remove(&key) else {
            return false;
        };
        entry.cancel.cancel();
        self.active_background_task_count
            .store(reg.tasks.len(), Ordering::SeqCst);
        true
    }

    /// Queues `fut` on the conversation lane right away and returns a receiver for its output,
    /// so that a longer task can use the lane for a short step. The receiver fails if the step
    /// never finished, which happens on shutdown or a panic.
    pub(super) fn run_conversation_step<T, F>(
        &self,
        conversation_id: ConversationId,
        fut: F,
    ) -> oneshot::Receiver<T>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let (output_tx, output_rx) = oneshot::channel();
        self.enqueue_conversation_task(conversation_id, async move {
            let _ = output_tx.send(fut.await);
        });
        output_rx
    }

    pub(super) fn finish_background_task(&self, key: BackgroundTaskKey, generation: u64) {
        if let Ok(mut reg) = self.background_tasks.lock() {
            if reg
                .tasks
                .get(&key)
                .is_some_and(|entry| entry.generation == generation)
            {
                reg.tasks.remove(&key);
                if key == BackgroundTaskKey::CostSummary {
                    reg.inflight_cost_period = None;
                }
            }
            self.active_background_task_count
                .store(reg.tasks.len(), Ordering::SeqCst);
        }
    }

    pub(super) async fn cancel_and_drain_background_tasks(&self) {
        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let Ok(mut reg) = self.background_tasks.lock() else {
                return;
            };
            reg.shutting_down = true;
            reg.inflight_cost_period = None;
            reg.pending_cost_period = None;
            let drained: Vec<_> = reg
                .tasks
                .drain()
                .filter_map(|(_, mut entry)| {
                    entry.cancel.cancel();
                    entry.handle.take()
                })
                .collect();
            self.active_background_task_count.store(0, Ordering::SeqCst);
            drained
        };

        for handle in handles {
            if let Err(err) = handle.await {
                tracing::warn!(error = %err, "background task exited with join error during shutdown");
            }
        }
    }

    pub(super) fn enqueue_search(&self, query: String, limit: usize) {
        if let Ok(mut pending) = self.search.pending.lock() {
            let seq = self.search.latest_seq.fetch_add(1, Ordering::SeqCst) + 1;
            *pending = Some(SearchRequest { seq, query, limit });
        }
        self.search.notify.notify_one();
    }

    pub(super) fn emit_search_result_if_latest(
        &self,
        seq: u64,
        query: String,
        hits: Vec<shale_core::SearchHit>,
        elapsed_ms: u64,
    ) {
        let Ok(_guard) = self.search.pending.lock() else {
            return;
        };
        if seq != self.search.latest_seq.load(Ordering::SeqCst) {
            return;
        }
        self.emit(CoreEvent::SearchResults {
            query,
            hits,
            elapsed_ms,
        });
    }

    pub(super) fn notify_search_error_if_latest(&self, seq: u64, message: String) {
        let Ok(_guard) = self.search.pending.lock() else {
            return;
        };
        if seq != self.search.latest_seq.load(Ordering::SeqCst) {
            return;
        }
        self.notify(NotificationLevel::Error, "Search Failed", message);
    }
}
