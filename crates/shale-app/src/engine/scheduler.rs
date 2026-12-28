use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use shale_core::{
    ConversationId, CoreEvent, CostPeriod, HtmlExportOptions, NoticeScope, ProviderId,
    ProviderKind, SearchIndexStatus, WindowId,
};
use tokio::sync::{Notify, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::notices::with_notice_scope;
use super::*;

/// Serialization key for non-blocking off-loop command lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum LaneKey {
    Conversation(ConversationId),
    Folders,
    Providers,
    /// Listing and deleting the models of one local runtime, so that an older list can
    /// never arrive after a newer one.
    LocalModels(ProviderId),
    Secrets,
    Presets,
    Preferences,
    /// Knowledge folder index runs, which can take minutes.
    KnowledgeIndex,
    /// Quick knowledge folder changes (register, toggle, remove) that must not
    /// wait behind an index run.
    KnowledgeFolders,
    Mcp,
    Themes,
    Arena,
    Ratings,
    Sync,
    GlobalHotkey,
    Drafts,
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

    /// Number of lanes with a live worker (an idle lane removes its entry).
    pub(super) fn lane_count(&self) -> usize {
        self.queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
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

    /// Enqueues `fut` on `primary_key` while placing synchronized barrier tasks on
    /// every unique key in `barrier_keys` (excluding `primary_key`) under the same
    /// queue mutex acquisition.
    ///
    /// Updating all affected queues atomically establishes a single FIFO order across
    /// `primary_key` and every barrier lane: prior tasks on each barrier lane complete
    /// before `fut` begins, subsequent tasks wait until `fut` completes or is dropped,
    /// and concurrent calls with overlapping barrier sets in any order cannot deadlock.
    pub(super) fn enqueue_with_barriers<F>(
        self: &Arc<Self>,
        primary_key: LaneKey,
        barrier_keys: impl IntoIterator<Item = LaneKey>,
        shutdown: &CancellationToken,
        fut: F,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut unique_barriers = Vec::new();
        let mut seen = HashSet::new();
        seen.insert(primary_key);
        for key in barrier_keys {
            if seen.insert(key) {
                unique_barriers.push(key);
            }
        }
        if unique_barriers.is_empty() {
            self.enqueue(primary_key, shutdown, fut);
            return;
        }

        let (release_tx, release_rx) = watch::channel(false);
        let mut ready_rxs = Vec::with_capacity(unique_barriers.len());
        let mut barrier_tasks = Vec::with_capacity(unique_barriers.len());

        for key in unique_barriers {
            let (ready_tx, ready_rx) = oneshot::channel();
            ready_rxs.push(ready_rx);
            let mut release_rx = release_rx.clone();
            let barrier_task: BoxedTask = Box::pin(async move {
                let _ = ready_tx.send(());
                let _ = release_rx.wait_for(|&released| released).await;
            });
            barrier_tasks.push((key, barrier_task));
        }
        drop(release_rx);

        let primary_task: BoxedTask = Box::pin(async move {
            let release_tx = release_tx;
            for ready_rx in ready_rxs {
                if ready_rx.await.is_err() {
                    // A barrier task was dropped without running (e.g., after a lane
                    // worker panic during shutdown). Abort instead of running
                    // uncoordinated, and let `release_tx` drop to unblock all others.
                    return;
                }
            }
            fut.await;
            let _ = release_tx.send(true);
        });

        let mut to_spawn = Vec::new();
        {
            let Ok(mut queues) = self.queues.lock() else {
                tracing::error!("command lane mutex poisoned");
                return;
            };
            push_lane_task(&mut queues, primary_key, primary_task, &mut to_spawn);
            for (key, task) in barrier_tasks {
                push_lane_task(&mut queues, key, task, &mut to_spawn);
            }
        }

        for key in to_spawn {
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
                    // Conversation lanes run to their end within the shutdown time
                    // limit, because a waiting task can hold a message the user sent.
                    if shutdown.is_cancelled() && !matches!(key, LaneKey::Conversation(_)) {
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

fn push_lane_task(
    queues: &mut HashMap<LaneKey, VecDeque<BoxedTask>>,
    key: LaneKey,
    task: BoxedTask,
    to_spawn: &mut Vec<LaneKey>,
) {
    if let Some(queue) = queues.get_mut(&key) {
        queue.push_back(task);
    } else {
        let mut queue = VecDeque::new();
        queue.push_back(task);
        queues.insert(key, queue);
        to_spawn.push(key);
    }
}

/// Maximum number of window search slots retained before pruning idle windows.
const MAX_TRACKED_SEARCH_WINDOWS: usize = 256;
/// Maximum number of pending grouped-chat expansion requests retained in memory.
const MAX_PENDING_SEARCH_GROUPS: usize = 32;

pub(super) struct SearchRequest {
    pub(super) window_id: WindowId,
    pub(super) request_seq: u64,
    pub(super) engine_seq: u64,
    pub(super) query: String,
    limit: usize,
    options: shale_core::SearchOptions,
}

pub(super) struct SearchGroupRequest {
    pub(super) window_id: WindowId,
    pub(super) request_seq: u64,
    pub(super) group_seq: u64,
    pub(super) query: String,
    limit: usize,
    options: shale_core::SearchOptions,
}

enum SearchJob {
    Main(SearchRequest),
    Group(SearchGroupRequest),
}

#[derive(Default)]
struct WindowSearchSlot {
    latest_client_seq: u64,
    latest_engine_seq: u64,
    latest_group_seq: u64,
    pending: Option<SearchRequest>,
}

#[derive(Default)]
struct SearchQueueState {
    slots: HashMap<WindowId, WindowSearchSlot>,
    /// Round-robin FIFO queue of windows with a pending search request.
    ready_windows: VecDeque<WindowId>,
    /// Pending "N more in this chat" expansion queries, run after main searches.
    pending_groups: VecDeque<SearchGroupRequest>,
    in_flight_window: Option<WindowId>,
    /// Last known search index status, `None` until something has checked it. Kept
    /// under this lock so that status changes and results are sent in order.
    index_status: Option<SearchIndexStatus>,
}

/// Per-window latest-wins coordinator for `AppCommand::SearchConversations`.
///
/// Each window maintains its own independent pending slot and monotonic sequence
/// so overlapping searches across different windows never cancel or replace one
/// another, while rapid keystrokes within the same window still coalesce.
pub(super) struct SearchCoordinator {
    state: Mutex<SearchQueueState>,
    notify: Notify,
}

impl SearchCoordinator {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(SearchQueueState::default()),
            notify: Notify::new(),
        }
    }
}

struct InFlightSearchGuard<'a> {
    state: &'a EngineState,
    window_id: WindowId,
}

impl Drop for InFlightSearchGuard<'_> {
    fn drop(&mut self) {
        self.state.finish_in_flight_search(self.window_id);
    }
}

/// Deduplication key for tracked background engine tasks that must be
/// single-flight per kind/target and cleanly cancelled on shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum BackgroundTaskKey {
    ImportChatGpt,
    ImportAuto,
    ExportConversation(ConversationId),
    BulkExportConversations,
    CountHtmlExportRedactions(ConversationId, HtmlExportOptions),
    /// Export, preview and import of the library, which exclude each other.
    LibraryTransfer,
    ExportArtifact(u64),
    PreviewArtifact(u64),
    SaveImage(shale_core::AttachmentId),
    /// Keyed by run as well: a stopped run may still be winding down when the next one starts.
    CompactBranch {
        conversation_id: ConversationId,
        run_id: u64,
    },
    RegenerateTitle(ConversationId),
    BackupDatabase,
    DatabaseRestore,
    CompactDatabase,
    AttachmentBlobMaintenance,
    ExportUsageCsv(CostPeriod),
    RefreshModels {
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    },
    /// One model download per local runtime.
    PullLocalModel(ProviderId),
    /// Single-flight SHA-256 verified update installer download.
    DownloadVerifiedUpdate,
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
    /// Requested while another period is computed, oldest first and without repeats.
    pub(super) pending_cost_periods: Vec<CostPeriod>,
}

impl BackgroundTaskRegistry {
    pub(super) fn new() -> Self {
        Self {
            next_generation: 0,
            shutting_down: false,
            tasks: HashMap::new(),
            inflight_cost_period: None,
            pending_cost_periods: Vec::new(),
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

/// One-shot handle allowing a tracked background task to release its registry slot
/// right before emitting its final completion event, so callers reacting immediately
/// to that event do not race the task guard drop.
pub(super) struct BackgroundTaskRelease {
    state: Arc<EngineState>,
    key: BackgroundTaskKey,
    generation: u64,
    released: Arc<AtomicBool>,
}

impl BackgroundTaskRelease {
    pub(super) fn release(self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.state.finish_background_task(self.key, self.generation);
        }
    }
}

struct ReleasableBackgroundTaskGuard {
    state: Arc<EngineState>,
    key: BackgroundTaskKey,
    generation: u64,
    released: Arc<AtomicBool>,
}

impl Drop for ReleasableBackgroundTaskGuard {
    fn drop(&mut self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.state.finish_background_task(self.key, self.generation);
        }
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
            let Some(job) = state.take_next_search_job() else {
                break;
            };
            match job {
                SearchJob::Main(req) => {
                    let _in_flight_guard = InFlightSearchGuard {
                        state: &state,
                        window_id: req.window_id,
                    };
                    if !state.is_latest_search(req.window_id, req.engine_seq) {
                        continue;
                    }

                    let store = Arc::clone(&state.store);
                    let q = req.query.clone();
                    let limit = req.limit;
                    let options = req.options.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let reindex_progress = store.search_reindex_progress()?;
                        let page = store.search_messages_page(&q, limit, options)?;
                        Ok::<_, shale_store::StoreError>((reindex_progress, page))
                    })
                    .await;

                    if state.shutdown.is_cancelled() {
                        return;
                    }
                    if !state.is_latest_search(req.window_id, req.engine_seq) {
                        continue;
                    }

                    match res {
                        Ok(Ok((Some(percent), page))) => {
                            state.emit_incomplete_search_result(req, percent, page);
                        }
                        Ok(Ok((None, page))) => {
                            state.search_index_found_complete();
                            state.emit_search_result_if_latest(
                                req.window_id,
                                req.request_seq,
                                req.engine_seq,
                                req.query,
                                req.options.offset,
                                page,
                            );
                        }
                        Ok(Err(err)) => {
                            state.emit_search_error_if_latest(
                                req.window_id,
                                req.request_seq,
                                req.engine_seq,
                                format!("FTS5 query failed: {err}"),
                            );
                        }
                        Err(err) => {
                            tracing::error!(error = %err, "search task panicked");
                        }
                    }
                }
                SearchJob::Group(req) => {
                    let _in_flight_guard = InFlightSearchGuard {
                        state: &state,
                        window_id: req.window_id,
                    };
                    if !state.is_current_search_group(req.window_id, req.group_seq) {
                        continue;
                    }
                    let Some(conversation_id) = req.options.conversation_id else {
                        continue;
                    };
                    let store = Arc::clone(&state.store);
                    let q = req.query.clone();
                    let limit = req.limit;
                    let options = req.options.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let page = store.search_messages_page(&q, limit, options)?;
                        Ok::<_, shale_store::StoreError>(page)
                    })
                    .await;

                    if state.shutdown.is_cancelled() {
                        return;
                    }
                    match res {
                        Ok(Ok(page)) => {
                            state.emit_search_group_result_if_current(
                                req.window_id,
                                req.request_seq,
                                req.group_seq,
                                conversation_id,
                                req.options.offset,
                                page,
                            );
                        }
                        Ok(Err(err)) => {
                            state.emit_search_group_error_if_current(
                                req.window_id,
                                req.request_seq,
                                req.group_seq,
                                format!("FTS5 query failed: {err}"),
                            );
                        }
                        Err(err) => {
                            tracing::error!(error = %err, "search group task panicked");
                        }
                    }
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
        self.try_spawn_background_task_with_release(key, |cancel, _release| make_fut(cancel))
    }

    /// Like [`Self::try_spawn_background_task`], but hands the task a one-shot
    /// [`BackgroundTaskRelease`] handle so it can free its registry slot immediately
    /// before emitting a completion event.
    pub(super) fn try_spawn_background_task_with_release<F, Fut>(
        self: &Arc<Self>,
        key: BackgroundTaskKey,
        make_fut: F,
    ) -> bool
    where
        F: FnOnce(BackgroundTaskCancel, BackgroundTaskRelease) -> Fut,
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
        let released = Arc::new(AtomicBool::new(false));
        let release = BackgroundTaskRelease {
            state: Arc::clone(self),
            key,
            generation,
            released: Arc::clone(&released),
        };
        let fut = make_fut(cancel.clone(), release);
        let guard_state = Arc::clone(self);

        let handle = tokio::spawn(async move {
            let _guard = ReleasableBackgroundTaskGuard {
                state: guard_state,
                key,
                generation,
                released,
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

    /// Asks a running task to stop, and keeps its key taken until it has ended. The task itself
    /// decides when that is possible.
    pub(super) fn stop_background_task(&self, key: BackgroundTaskKey) {
        if let Ok(reg) = self.background_tasks.lock()
            && let Some(task) = reg.tasks.get(&key)
        {
            task.cancel.cancel();
        }
    }

    pub(super) fn is_background_task_running(&self, key: BackgroundTaskKey) -> bool {
        self.background_tasks
            .lock()
            .is_ok_and(|reg| reg.tasks.contains_key(&key))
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
        self.enqueue_conversation_task(
            conversation_id,
            with_notice_scope(NoticeScope::Conversation(conversation_id), async move {
                let _ = output_tx.send(fut.await);
            }),
        );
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
            reg.pending_cost_periods.clear();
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

    pub(super) fn enqueue_search(
        &self,
        window_id: WindowId,
        request_seq: u64,
        query: String,
        limit: usize,
        options: shale_core::SearchOptions,
    ) {
        let mut should_notify = false;
        if let Ok(mut queue) = self.search.state.lock() {
            if queue.slots.len() >= MAX_TRACKED_SEARCH_WINDOWS
                && !queue.slots.contains_key(&window_id)
            {
                prune_idle_search_slots(&mut queue);
            }
            let slot = queue.slots.entry(window_id).or_default();
            if slot.latest_client_seq > 0 && request_seq < slot.latest_client_seq {
                return;
            }
            slot.latest_client_seq = slot.latest_client_seq.max(request_seq);
            slot.latest_engine_seq = slot.latest_engine_seq.saturating_add(1);
            let engine_seq = slot.latest_engine_seq;
            let was_empty = slot.pending.is_none();
            slot.pending = Some(SearchRequest {
                window_id,
                request_seq,
                engine_seq,
                query,
                limit,
                options,
            });
            if was_empty {
                queue.ready_windows.push_back(window_id);
            }
            should_notify = true;
        }
        if should_notify {
            self.search.notify.notify_one();
        }
    }

    pub(super) fn enqueue_search_group(
        &self,
        window_id: WindowId,
        request_seq: u64,
        group_seq: u64,
        query: String,
        limit: usize,
        options: shale_core::SearchOptions,
    ) {
        let mut should_notify = false;
        if let Ok(mut queue) = self.search.state.lock() {
            if queue.slots.len() >= MAX_TRACKED_SEARCH_WINDOWS
                && !queue.slots.contains_key(&window_id)
            {
                prune_idle_search_slots(&mut queue);
            }
            let slot = queue.slots.entry(window_id).or_default();
            if slot.latest_group_seq > 0 && group_seq < slot.latest_group_seq {
                return;
            }
            slot.latest_group_seq = slot.latest_group_seq.max(group_seq);
            queue
                .pending_groups
                .retain(|req| req.window_id != window_id || req.group_seq >= group_seq);
            if queue.pending_groups.len() >= MAX_PENDING_SEARCH_GROUPS
                && let Some(evicted) = queue.pending_groups.pop_front()
                && queue
                    .slots
                    .get(&evicted.window_id)
                    .is_some_and(|s| s.latest_group_seq == evicted.group_seq)
            {
                self.emit(CoreEvent::SearchFailed {
                    window_id: evicted.window_id,
                    request_seq: evicted.request_seq,
                    group_seq: Some(evicted.group_seq),
                    message: "Too many queued chat expansions; please try again.".to_owned(),
                });
            }
            queue.pending_groups.push_back(SearchGroupRequest {
                window_id,
                request_seq,
                group_seq,
                query,
                limit,
                options,
            });
            should_notify = true;
        }
        if should_notify {
            self.search.notify.notify_one();
        }
    }

    /// Drops the search state of a closed window. Its queued search never runs,
    /// and the result of one already running is discarded because the window no
    /// longer has a latest request.
    pub(super) fn forget_window_searches(&self, window_id: WindowId) {
        if let Ok(mut queue) = self.search.state.lock() {
            queue.slots.remove(&window_id);
            queue.ready_windows.retain(|queued| *queued != window_id);
            queue
                .pending_groups
                .retain(|req| req.window_id != window_id);
        }
    }

    #[cfg(test)]
    pub(super) fn take_next_search(&self) -> Option<SearchRequest> {
        let Ok(mut queue) = self.search.state.lock() else {
            return None;
        };
        while let Some(window_id) = queue.ready_windows.pop_front() {
            if let Some(slot) = queue.slots.get_mut(&window_id)
                && let Some(req) = slot.pending.take()
            {
                queue.in_flight_window = Some(window_id);
                return Some(req);
            }
        }
        queue.in_flight_window = None;
        None
    }

    fn take_next_search_job(&self) -> Option<SearchJob> {
        let Ok(mut queue) = self.search.state.lock() else {
            return None;
        };
        while let Some(window_id) = queue.ready_windows.pop_front() {
            if let Some(slot) = queue.slots.get_mut(&window_id)
                && let Some(req) = slot.pending.take()
            {
                queue.in_flight_window = Some(window_id);
                return Some(SearchJob::Main(req));
            }
        }
        queue.in_flight_window = None;
        while let Some(group_req) = queue.pending_groups.pop_front() {
            if queue
                .slots
                .get(&group_req.window_id)
                .is_some_and(|slot| slot.latest_group_seq == group_req.group_seq)
            {
                queue.in_flight_window = Some(group_req.window_id);
                return Some(SearchJob::Group(group_req));
            }
        }
        None
    }

    pub(super) fn finish_in_flight_search(&self, window_id: WindowId) {
        if let Ok(mut queue) = self.search.state.lock()
            && queue.in_flight_window == Some(window_id)
        {
            queue.in_flight_window = None;
        }
    }

    pub(super) fn is_latest_search(&self, window_id: WindowId, engine_seq: u64) -> bool {
        self.search
            .state
            .lock()
            .ok()
            .and_then(|queue| {
                queue
                    .slots
                    .get(&window_id)
                    .map(|slot| slot.latest_engine_seq == engine_seq)
            })
            .unwrap_or(false)
    }

    pub(super) fn is_current_search_group(&self, window_id: WindowId, group_seq: u64) -> bool {
        self.search
            .state
            .lock()
            .ok()
            .and_then(|queue| {
                queue
                    .slots
                    .get(&window_id)
                    .map(|slot| slot.latest_group_seq == group_seq)
            })
            .unwrap_or(false)
    }

    pub(super) fn emit_search_result_if_latest(
        &self,
        window_id: WindowId,
        request_seq: u64,
        engine_seq: u64,
        query: String,
        offset: usize,
        page: shale_core::SearchPage,
    ) {
        let Ok(queue) = self.search.state.lock() else {
            return;
        };
        let is_latest = queue
            .slots
            .get(&window_id)
            .is_some_and(|slot| slot.latest_engine_seq == engine_seq);
        if !is_latest {
            return;
        }
        self.emit(CoreEvent::SearchResults {
            window_id,
            request_seq,
            query,
            hits: page.hits,
            elapsed_ms: page.elapsed_ms,
            offset,
            has_more: page.has_more,
            query_truncated: page.query_truncated,
        });
    }

    pub(super) fn emit_search_group_result_if_current(
        &self,
        window_id: WindowId,
        request_seq: u64,
        group_seq: u64,
        conversation_id: shale_core::ConversationId,
        offset: usize,
        page: shale_core::SearchPage,
    ) {
        let Ok(queue) = self.search.state.lock() else {
            return;
        };
        let is_current = queue
            .slots
            .get(&window_id)
            .is_some_and(|slot| slot.latest_group_seq == group_seq);
        if !is_current {
            return;
        }
        self.emit(CoreEvent::SearchConversationHits {
            window_id,
            request_seq,
            group_seq,
            conversation_id,
            hits: page.hits,
            offset,
            has_more: page.has_more,
        });
    }

    pub(super) fn emit_search_group_error_if_current(
        &self,
        window_id: WindowId,
        request_seq: u64,
        group_seq: u64,
        message: String,
    ) {
        let Ok(queue) = self.search.state.lock() else {
            return;
        };
        let is_current = queue
            .slots
            .get(&window_id)
            .is_some_and(|slot| slot.latest_group_seq == group_seq);
        if !is_current {
            return;
        }
        self.emit(CoreEvent::SearchFailed {
            window_id,
            request_seq,
            group_seq: Some(group_seq),
            message,
        });
    }

    /// Emits a result that can miss messages, after a status that says so.
    ///
    /// If the index update has finished since the search ran, the search is queued again
    /// instead: windows repeat incomplete searches when they see
    /// [`SearchIndexStatus::Ready`], so nobody would replace a result sent after it.
    pub(super) fn emit_incomplete_search_result(
        &self,
        req: SearchRequest,
        percent: u8,
        page: shale_core::SearchPage,
    ) {
        let Ok(mut guard) = self.search.state.lock() else {
            return;
        };
        // Reborrowed so that its fields can be used independently.
        let queue = &mut *guard;
        let window_id = req.window_id;
        let Some(slot) = queue
            .slots
            .get_mut(&window_id)
            .filter(|slot| slot.latest_engine_seq == req.engine_seq)
        else {
            return;
        };
        if queue.index_status == Some(SearchIndexStatus::Ready) {
            // The search worker looks for queued searches after this one.
            slot.pending = Some(req);
            queue.ready_windows.push_back(window_id);
            return;
        }
        let status = *queue
            .index_status
            .get_or_insert(if self.config.quick_ask_mode {
                // Quick Ask processes leave the update to the next regular launch.
                SearchIndexStatus::Paused
            } else {
                SearchIndexStatus::Updating { percent }
            });
        // Repeated on purpose: a window that has just opened may not know it yet.
        self.emit(CoreEvent::SearchIndexStatusChanged { status });
        self.emit(CoreEvent::SearchResults {
            window_id,
            request_seq: req.request_seq,
            query: req.query,
            hits: page.hits,
            elapsed_ms: page.elapsed_ms,
            offset: req.options.offset,
            has_more: page.has_more,
            query_truncated: page.query_truncated,
        });
    }

    /// Records the search index status and tells every window if it changed.
    pub(super) fn set_search_index_status(&self, status: SearchIndexStatus) {
        let Ok(mut queue) = self.search.state.lock() else {
            return;
        };
        let previous = queue.index_status.replace(status);
        // Windows assume `Ready`, so the usual launch has nothing to announce.
        if previous.unwrap_or_default() != status {
            self.emit(CoreEvent::SearchIndexStatusChanged { status });
        }
    }

    /// Leaves [`SearchIndexStatus::Paused`] once a search finds that another Shale
    /// process has completed the update.
    fn search_index_found_complete(&self) {
        let paused = self
            .search
            .state
            .lock()
            .is_ok_and(|queue| queue.index_status == Some(SearchIndexStatus::Paused));
        if paused {
            self.set_search_index_status(SearchIndexStatus::Ready);
        }
    }

    /// Repeats the search index status for a window that may have missed it.
    pub(super) fn resend_search_index_status(&self) {
        if let Ok(queue) = self.search.state.lock()
            && let Some(status) = queue.index_status
        {
            self.emit(CoreEvent::SearchIndexStatusChanged { status });
        }
    }

    pub(super) fn emit_search_error_if_latest(
        &self,
        window_id: WindowId,
        request_seq: u64,
        engine_seq: u64,
        message: String,
    ) {
        let Ok(queue) = self.search.state.lock() else {
            return;
        };
        let is_latest = queue
            .slots
            .get(&window_id)
            .is_some_and(|slot| slot.latest_engine_seq == engine_seq);
        if !is_latest {
            return;
        }
        self.emit(CoreEvent::SearchFailed {
            window_id,
            request_seq,
            group_seq: None,
            message,
        });
    }
}

fn prune_idle_search_slots(queue: &mut SearchQueueState) {
    let in_flight = queue.in_flight_window;
    let group_windows: std::collections::HashSet<WindowId> = queue
        .pending_groups
        .iter()
        .map(|req| req.window_id)
        .collect();
    queue.slots.retain(|wid, slot| {
        slot.pending.is_some() || in_flight == Some(*wid) || group_windows.contains(wid)
    });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    async fn wait_until_reclaimed(lanes: &KeyedLaneMap) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !lanes.queues.lock().expect("lock lanes").is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("an idle lane must be removed");
    }

    #[tokio::test]
    async fn idle_conversation_lanes_are_removed_after_running_in_order() {
        let lanes = Arc::new(KeyedLaneMap::new());
        let shutdown = CancellationToken::new();
        let conversations: Vec<_> = (0..20).map(|_| ConversationId::new()).collect();
        let finished = Arc::new(Mutex::new(Vec::new()));
        for step in 0..5 {
            for &id in &conversations {
                let finished = Arc::clone(&finished);
                lanes.enqueue(LaneKey::Conversation(id), &shutdown, async move {
                    tokio::task::yield_now().await;
                    finished.lock().expect("lock finished").push((id, step));
                });
            }
        }
        assert_eq!(
            lanes.queues.lock().expect("lock lanes").len(),
            conversations.len()
        );

        wait_until_reclaimed(&lanes).await;
        let finished = finished.lock().expect("lock finished");
        for id in conversations {
            let steps: Vec<_> = finished
                .iter()
                .filter(|(lane, _)| *lane == id)
                .map(|&(_, step)| step)
                .collect();
            assert_eq!(steps, [0, 1, 2, 3, 4]);
        }
    }

    #[tokio::test]
    async fn a_lane_whose_task_panics_runs_the_rest_and_is_removed() {
        let lanes = Arc::new(KeyedLaneMap::new());
        let shutdown = CancellationToken::new();
        let key = LaneKey::Conversation(ConversationId::new());
        let (next_ran, next) = tokio::sync::oneshot::channel();
        lanes.enqueue(key, &shutdown, async { panic!("intentional test panic") });
        lanes.enqueue(key, &shutdown, async move {
            let _ = next_ran.send(());
        });

        next.await.expect("the task after the panic must run");
        wait_until_reclaimed(&lanes).await;
    }

    #[tokio::test]
    async fn enqueue_with_barriers_serializes_before_and_after_tasks_on_all_lanes() {
        let lanes = Arc::new(KeyedLaneMap::new());
        let shutdown = CancellationToken::new();
        let c1 = ConversationId::new();
        let c2 = ConversationId::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (gate_tx, gate_rx) = oneshot::channel::<()>();

        {
            let log = Arc::clone(&log);
            lanes.enqueue(LaneKey::Conversation(c1), &shutdown, async move {
                let _ = gate_rx.await;
                log.lock().expect("lock log").push("before-c1");
            });
        }
        {
            let log = Arc::clone(&log);
            lanes.enqueue(LaneKey::Conversation(c2), &shutdown, async move {
                log.lock().expect("lock log").push("before-c2");
            });
        }
        {
            let log = Arc::clone(&log);
            lanes.enqueue_with_barriers(
                LaneKey::Folders,
                [
                    LaneKey::Folders,
                    LaneKey::Conversation(c2),
                    LaneKey::Conversation(c1),
                    LaneKey::Conversation(c2),
                ],
                &shutdown,
                async move {
                    log.lock().expect("lock log").push("bulk");
                },
            );
        }
        {
            let log = Arc::clone(&log);
            lanes.enqueue(LaneKey::Conversation(c1), &shutdown, async move {
                log.lock().expect("lock log").push("after-c1");
            });
        }
        {
            let log = Arc::clone(&log);
            lanes.enqueue(LaneKey::Conversation(c2), &shutdown, async move {
                log.lock().expect("lock log").push("after-c2");
            });
        }

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !log.lock().expect("lock log").contains(&"bulk"),
            "bulk must wait for prior task on c1"
        );
        assert!(
            !log.lock().expect("lock log").contains(&"after-c2"),
            "later task on c2 must not overtake bulk"
        );

        let _ = gate_tx.send(());
        wait_until_reclaimed(&lanes).await;

        let log = log.lock().expect("lock log");
        let bulk_idx = log.iter().position(|&e| e == "bulk").expect("bulk ran");
        let before_c1 = log
            .iter()
            .position(|&e| e == "before-c1")
            .expect("before-c1 ran");
        let before_c2 = log
            .iter()
            .position(|&e| e == "before-c2")
            .expect("before-c2 ran");
        let after_c1 = log
            .iter()
            .position(|&e| e == "after-c1")
            .expect("after-c1 ran");
        let after_c2 = log
            .iter()
            .position(|&e| e == "after-c2")
            .expect("after-c2 ran");
        assert!(before_c1 < bulk_idx && before_c2 < bulk_idx);
        assert!(bulk_idx < after_c1 && bulk_idx < after_c2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_overlapping_barriers_complete_without_deadlock() {
        let lanes = Arc::new(KeyedLaneMap::new());
        let shutdown = CancellationToken::new();
        let ids: Vec<_> = (0..4).map(|_| ConversationId::new()).collect();
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let mut handles = Vec::new();
        for round in 0..16 {
            let lanes = Arc::clone(&lanes);
            let shutdown = shutdown.clone();
            let completed = Arc::clone(&completed);
            let mut batch = ids.clone();
            if round % 2 == 1 {
                batch.reverse();
            }
            handles.push(tokio::spawn(async move {
                lanes.enqueue_with_barriers(
                    LaneKey::Folders,
                    batch.into_iter().map(LaneKey::Conversation),
                    &shutdown,
                    async move {
                        tokio::task::yield_now().await;
                        completed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    },
                );
            }));
        }

        for handle in handles {
            handle.await.expect("spawned enqueue task");
        }
        wait_until_reclaimed(&lanes).await;
        assert_eq!(completed.load(std::sync::atomic::Ordering::SeqCst), 16);
    }

    #[tokio::test]
    async fn shutdown_unblocks_barriers_when_primary_lane_is_dropped() {
        let lanes = Arc::new(KeyedLaneMap::new());
        let shutdown = CancellationToken::new();
        let c1 = ConversationId::new();
        let (gate_tx, gate_rx) = oneshot::channel::<()>();
        let (after_tx, after_rx) = oneshot::channel::<()>();

        lanes.enqueue(LaneKey::Folders, &shutdown, async move {
            let _ = gate_rx.await;
        });
        lanes.enqueue_with_barriers(
            LaneKey::Folders,
            [LaneKey::Conversation(c1)],
            &shutdown,
            async {},
        );
        lanes.enqueue(LaneKey::Conversation(c1), &shutdown, async move {
            let _ = after_tx.send(());
        });

        // Give workers a moment to pick up the Folders gate and the conversation barrier.
        tokio::task::yield_now().await;
        shutdown.cancel();
        let _ = gate_tx.send(());

        tokio::time::timeout(Duration::from_secs(5), after_rx)
            .await
            .expect("conversation lane must not hang after shutdown drops Folders queue")
            .expect("after task ran");
        wait_until_reclaimed(&lanes).await;
    }

    #[tokio::test]
    async fn panicking_primary_task_unblocks_barriers() {
        let lanes = Arc::new(KeyedLaneMap::new());
        let shutdown = CancellationToken::new();
        let c1 = ConversationId::new();
        let (after_tx, after_rx) = oneshot::channel::<()>();

        lanes.enqueue_with_barriers(
            LaneKey::Folders,
            [LaneKey::Conversation(c1)],
            &shutdown,
            async { panic!("intentional bulk task panic") },
        );
        lanes.enqueue(LaneKey::Conversation(c1), &shutdown, async move {
            let _ = after_tx.send(());
        });

        tokio::time::timeout(Duration::from_secs(5), after_rx)
            .await
            .expect("barrier must unblock if primary task panics")
            .expect("after task ran");
        wait_until_reclaimed(&lanes).await;
    }
}
