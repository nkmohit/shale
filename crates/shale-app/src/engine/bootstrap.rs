use std::sync::Arc;
use std::time::Duration;

use shale_core::{
    AppCommand, AppPreferences, CoreEvent, DiscoveredRuntimeSummary, ModelInfo, NotificationLevel,
    PresetId, ProviderId, ProviderKind, SearchIndexStatus,
};
use shale_providers::detect_local_servers;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::conversations::handle_select_conversation;
use super::dispatch::dispatch_command;
use super::mcp::reconcile_saved_always_allow;
use super::*;

pub(super) async fn run_engine_loop(
    state: Arc<EngineState>,
    mut cmd_rx: mpsc::UnboundedReceiver<AppCommand>,
    startup_max_seq: Option<i64>,
) {
    if state.shutdown.is_cancelled() {
        shutdown_engine(&state).await;
        return;
    }

    let bootstrap_tasks = spawn_bootstrap(&state, startup_max_seq);

    loop {
        tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => break,
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                dispatch_command(&state, cmd);
            }
        }
    }

    state.shutdown.cancel();
    for task in bootstrap_tasks {
        task.abort();
    }
    shutdown_engine(&state).await;
}

pub(super) async fn shutdown_engine(state: &Arc<EngineState>) {
    // Cancel all in-flight streams, arenas, tracked background tasks, and MCP child processes cleanly.
    if let Ok(mut reg) = state.streams.lock() {
        for (_, active) in reg.active.drain() {
            active.cancel.cancel();
            let _ = active.done_tx.send(true);
        }
        reg.last_terminal.clear();
    }
    if let Ok(mut arenas) = state.active_arenas.lock() {
        for (_, run) in arenas.drain() {
            run.cancel.cancel();
        }
        state.sync_active_arena_count(0);
    }
    state.cancel_and_drain_background_tasks().await;
    state.mcp.cancel_all_pending("application shutting down");
    state.mcp.shutdown().await;
}

pub(super) async fn wait_for_bootstrap_signal(
    ready_rx: &mut watch::Receiver<bool>,
    shutdown: &CancellationToken,
) -> bool {
    if *ready_rx.borrow() {
        return !shutdown.is_cancelled();
    }
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return false,
            res = ready_rx.changed() => {
                if res.is_err() || *ready_rx.borrow() {
                    return !shutdown.is_cancelled();
                }
            }
        }
    }
}

/// Launches all startup bootstrap work off the command loop so `run_engine_loop`
/// can begin consuming UI commands immediately.
///
/// Keychain-dependent provider checks, MCP server loading/connections, initial
/// conversation tree loading, and cost analytics run in tracked background tasks
/// or keyed FIFO lanes, emitting `CoreEvent::ConversationsLoaded` first and
/// streaming subsequent state updates as each step finishes.
pub(super) fn spawn_bootstrap(
    state: &Arc<EngineState>,
    startup_max_seq: Option<i64>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut tasks = Vec::new();
    let (convs_ready_tx, convs_ready_rx) = watch::channel(false);
    let (initial_models_ready_tx, initial_models_ready_rx) = watch::channel(false);
    let initial_selection_seq = state.current_selection_seq();

    // 1. Recover interrupted rows from any prior crash (bounded to `startup_max_seq` so
    // early live turns inserted after startup are never clobbered), emit ConversationsLoaded
    // first, publish the built-in model catalog, and (outside quick-ask mode) load the first
    // persisted conversation tree if the user has not already selected another thread.
    {
        let conv_state = Arc::clone(state);
        tasks.push(tokio::spawn(async move {
            if let Some(max_seq) = startup_max_seq
                && max_seq > 0
            {
                let store = Arc::clone(&conv_state.store);
                match tokio::task::spawn_blocking(move || {
                    store.recover_interrupted_messages_up_to(max_seq)
                })
                .await
                {
                    Ok(Ok(repaired)) if repaired > 0 => {
                        tracing::info!(repaired, "marked interrupted messages as cancelled");
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(
                            error = %err,
                            "failed to recover interrupted messages during bootstrap"
                        );
                    }
                    Err(err) => {
                        tracing::error!(
                            error = %err,
                            "blocking task panicked while recovering interrupted messages"
                        );
                    }
                }
            }

            if conv_state.shutdown.is_cancelled() {
                let _ = convs_ready_tx.send(true);
                let _ = initial_models_ready_tx.send(true);
                return;
            }

            let first_conv_id = conv_state.emit_conversations_loaded().await;
            let _ = convs_ready_tx.send(true);
            if conv_state.shutdown.is_cancelled() {
                let _ = initial_models_ready_tx.send(true);
                return;
            }

            let initial_models: Vec<(ProviderKind, Vec<ModelInfo>)> = conv_state
                .model_catalog
                .lock()
                .map(|m| m.iter().map(|(&k, v)| (k, v.clone())).collect())
                .unwrap_or_default();
            for (provider, models) in initial_models {
                conv_state.emit(CoreEvent::ModelsUpdated {
                    provider_id: None,
                    provider,
                    models,
                });
            }
            let _ = initial_models_ready_tx.send(true);

            if conv_state.config.quick_ask_mode {
                return;
            }

            if let Some(first_conv_id) = first_conv_id
                && conv_state.current_selection_seq() == initial_selection_seq
            {
                let tree_state = Arc::clone(&conv_state);
                conv_state.enqueue_conversation_task(first_conv_id, async move {
                    if tree_state.shutdown.is_cancelled()
                        || tree_state.current_selection_seq() != initial_selection_seq
                    {
                        return;
                    }
                    handle_select_conversation(&tree_state, first_conv_id, initial_selection_seq)
                        .await;
                });
            }
        }));
    }

    // 2. Load and emit persisted user preferences (`ui.preferences.v1`) on the Preferences lane.
    {
        let pref_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Preferences, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &pref_state.shutdown).await {
                return;
            }
            let store = Arc::clone(&pref_state.store);
            match tokio::task::spawn_blocking(move || {
                store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
            })
            .await
            {
                Ok(Ok(opt_prefs)) => {
                    let mut prefs = opt_prefs.unwrap_or_default();
                    prefs.sanitize();
                    if let Ok(mut saved) = pref_state.saved_always_allow.lock() {
                        *saved = SavedAlwaysAllow::from_preferences(&prefs);
                    }
                    pref_state.set_cached_preferences(&prefs);
                    pref_state.emit(CoreEvent::PreferencesLoaded { preferences: prefs });
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        "failed to load AppPreferences during bootstrap; using defaults"
                    );
                    pref_state.emit(CoreEvent::PreferencesLoaded {
                        preferences: AppPreferences::default(),
                    });
                }
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        "blocking task panicked while loading AppPreferences"
                    );
                }
            }
        });
    }

    // 3. Emit presets, providers (keychain-backed), knowledge folders, and imported themes
    // on their respective FIFO lanes so slow keychain probes never stall the command loop.
    {
        let preset_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Presets, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &preset_state.shutdown).await {
                return;
            }
            preset_state.emit_presets_updated().await;
            preset_state.emit_prompt_templates_updated().await;
        });
    }

    {
        let provider_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Providers, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &provider_state.shutdown).await {
                return;
            }
            provider_state.emit_providers_updated().await;
            provider_state.emit_web_search_keys().await;
        });
    }

    {
        let knowledge_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Knowledge, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &knowledge_state.shutdown).await {
                return;
            }
            knowledge_state.emit_knowledge_folders_updated().await;
        });
    }

    {
        let theme_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Themes, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &theme_state.shutdown).await {
                return;
            }
            let store = Arc::clone(&theme_state.store);
            match tokio::task::spawn_blocking(move || {
                store.get_setting_json::<Vec<shale_core::ShaleThemeTokens>>(
                    IMPORTED_THEMES_SETTING_KEY,
                )
            })
            .await
            {
                Ok(Ok(Some(themes))) if !themes.is_empty() => {
                    theme_state.emit(CoreEvent::ThemesImported { themes });
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        "failed to load persisted Zed themes during bootstrap"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        "blocking task panicked while loading persisted Zed themes"
                    );
                }
            }
        });
    }

    // 4. Spawn live MCP status/tool watcher, then (outside quick-ask mode) load, register,
    // and connect persisted MCP servers on the MCP lane without blocking the command loop.
    {
        const MCP_SNAPSHOT_MIN_INTERVAL: Duration = Duration::from_millis(100);
        let watch_state = Arc::clone(state);
        let mut mcp_rx = watch_state.mcp.subscribe_changes();
        tasks.push(tokio::spawn(async move {
            let mut last_emitted: Option<std::time::Instant> = None;
            loop {
                tokio::select! {
                    _ = watch_state.shutdown.cancelled() => break,
                    res = mcp_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        if let Some(prev) = last_emitted {
                            let elapsed = prev.elapsed();
                            if elapsed < MCP_SNAPSHOT_MIN_INTERVAL {
                                let remaining = MCP_SNAPSHOT_MIN_INTERVAL.saturating_sub(elapsed);
                                tokio::select! {
                                    _ = watch_state.shutdown.cancelled() => break,
                                    () = tokio::time::sleep(remaining) => {}
                                }
                                // Mark any additional changes that arrived during the
                                // rate-limit window as seen before emitting one snapshot.
                                let _ = mcp_rx.borrow_and_update();
                            }
                        }
                        if watch_state.has_drifted_saved_always_allow() {
                            reconcile_saved_always_allow(&watch_state).await;
                        }
                        watch_state.emit_mcp_snapshot();
                        last_emitted = Some(std::time::Instant::now());
                    }
                }
            }
        }));
    }

    // Forward MCP requests for user input as they appear and disappear.
    {
        let input_state = Arc::clone(state);
        let mut requests = input_state.mcp.elicitations().subscribe();
        let mut refused_forms = input_state.mcp.elicitations().refused_forms();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = input_state.shutdown.cancelled() => break,
                    res = requests.changed() => {
                        if res.is_err() {
                            break;
                        }
                        let requests = requests.borrow_and_update().clone();
                        input_state.emit(CoreEvent::McpElicitationsUpdated { requests });
                    }
                    refused = refused_forms.recv() => match refused {
                        Ok(form) => input_state.notify(
                            NotificationLevel::Warning,
                            "Form Refused",
                            format!(
                                "{} asked for a password, key, code or card details through a \
                                 form. Shale did not show the form, because such details must \
                                 not pass through it. The tool may fail without them.",
                                form.server_name
                            ),
                        ),
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => break,
                    }
                }
            }
        }));
    }

    if !state.config.quick_ask_mode {
        let mcp_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Mcp, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &mcp_state.shutdown).await {
                return;
            }
            let store = Arc::clone(&mcp_state.store);
            match tokio::task::spawn_blocking(move || store.list_mcp_servers()).await {
                Ok(Ok(servers)) => {
                    if mcp_state.shutdown.is_cancelled() {
                        return;
                    }
                    for cfg in servers {
                        if mcp_state.shutdown.is_cancelled() {
                            return;
                        }
                        mcp_state.mcp.upsert_server(cfg).await;
                    }
                    if mcp_state.shutdown.is_cancelled() {
                        return;
                    }
                    mcp_state.emit_mcp_snapshot();

                    let connect_state = Arc::clone(&mcp_state);
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            _ = connect_state.shutdown.cancelled() => {}
                            errors = connect_state.mcp.connect_all_enabled() => {
                                if connect_state.shutdown.is_cancelled() {
                                    return;
                                }
                                for (server_id, err) in errors {
                                    tracing::warn!(
                                        server_id = %server_id,
                                        error = %err,
                                        "MCP server failed to connect"
                                    );
                                }
                                reconcile_saved_always_allow(&connect_state).await;
                                connect_state.emit_mcp_snapshot();
                            }
                        }
                    });
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        "failed to load MCP server configs during bootstrap"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        "blocking task panicked while loading MCP servers"
                    );
                }
            }
        });
    }

    // 5. Emit persisted cost analytics in a tracked background task.
    {
        let cost_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        tasks.push(tokio::spawn(async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &cost_state.shutdown).await {
                return;
            }
            cost_state.emit_cost_summary().await;
        }));
    }

    // 6. Convert search index rows written before schema version 9. Quick Ask windows are
    // short-lived and leave this to the next regular launch.
    if !state.config.quick_ask_mode {
        let reindex_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx;
        tasks.push(tokio::spawn(async move {
            if wait_for_bootstrap_signal(&mut ready_rx, &reindex_state.shutdown).await {
                reindex_unspaced_text(&reindex_state).await;
            }
        }));
    }

    // 7. Detached concurrent local server discovery (Ollama :11434, LM Studio :1234).
    // Probes run immediately in parallel, while catalog updates and event emission wait until
    // both `ConversationsLoaded` and built-in `ModelsUpdated` have been emitted so discovery
    // never precedes `ConversationsLoaded` or gets clobbered by the built-in model snapshot.
    // Note: UpdateChecker is strictly manual/opt-in and is NEVER invoked during bootstrap.
    if state.config.auto_detect_local {
        let detect_state = Arc::clone(state);
        let mut models_ready_rx = initial_models_ready_rx;
        tasks.push(tokio::spawn(async move {
            let report = tokio::select! {
                biased;
                _ = detect_state.shutdown.cancelled() => return,
                report = detect_local_servers() => report,
            };
            if !wait_for_bootstrap_signal(&mut models_ready_rx, &detect_state.shutdown).await {
                return;
            }
            let mut online_runtimes = Vec::new();
            for probe in report.online_servers() {
                tracing::info!(
                    provider = %probe.kind,
                    base_url = %probe.base_url,
                    model_count = probe.models.len(),
                    "detected local inference server"
                );
                if let Ok(mut cat) = detect_state.model_catalog.lock() {
                    cat.insert(probe.kind, probe.models.clone());
                }
                detect_state.emit(CoreEvent::ModelsUpdated {
                    provider_id: None,
                    provider: probe.kind,
                    models: probe.models.clone(),
                });
                let (preset_id, display_name) = match probe.kind {
                    ProviderKind::Ollama => ("ollama", "Ollama"),
                    ProviderKind::LmStudio => ("lm-studio", "LM Studio"),
                    other => ("local", other.display_name()),
                };
                online_runtimes.push(DiscoveredRuntimeSummary {
                    preset_id: preset_id.to_owned(),
                    display_name: display_name.to_owned(),
                    kind: probe.kind,
                    base_url: probe.base_url.clone(),
                    online: probe.online,
                    models: probe.models.clone(),
                    detected_server: Some(display_name.to_owned()),
                });
            }
            detect_state.emit(CoreEvent::LocalRuntimesDiscovered {
                runtimes: online_runtimes,
            });
        }));
    }

    tasks
}

/// Runs [`shale_store::Store::reindex_unspaced_text_batch`] until nothing is left, and
/// keeps the search index status that every window's Global Search shows up to date.
async fn reindex_unspaced_text(state: &Arc<EngineState>) {
    /// Gap between batches in which other writers can take the write lock.
    const PAUSE_BETWEEN_BATCHES: Duration = Duration::from_millis(20);

    // Say so before the first batch: it can take a while to reach a message that changes.
    let store = Arc::clone(&state.store);
    if let Ok(Ok(Some(percent))) =
        tokio::task::spawn_blocking(move || store.search_reindex_progress()).await
    {
        state.set_search_index_status(SearchIndexStatus::Updating { percent });
    }

    let mut updated = 0;
    while !state.shutdown.is_cancelled() {
        let store = Arc::clone(&state.store);
        let result = tokio::task::spawn_blocking(move || {
            let batch = store.reindex_unspaced_text_batch()?;
            Ok::<_, shale_store::StoreError>((batch, store.search_reindex_progress()?))
        })
        .await;
        let error = match result {
            Ok(Ok((batch, _))) if batch.finished => {
                state.set_search_index_status(SearchIndexStatus::Ready);
                if updated > 0 {
                    tracing::info!(updated, "search index update finished");
                    state.notify(
                        NotificationLevel::Success,
                        "Search Index Updated",
                        "Search now covers all your messages again.",
                    );
                }
                return;
            }
            Ok(Ok((batch, progress))) => {
                if let Some(percent) = progress {
                    state.set_search_index_status(SearchIndexStatus::Updating { percent });
                }
                if updated == 0 && batch.updated > 0 {
                    tracing::info!("updating the search index for unspaced scripts");
                    state.notify(
                        NotificationLevel::Info,
                        "Updating Search Index",
                        "Until this one-time update finishes, searches for Chinese, \
                         Japanese, Korean, Thai and similar text may miss older messages.",
                    );
                }
                updated += batch.updated;
                tokio::time::sleep(PAUSE_BETWEEN_BATCHES).await;
                continue;
            }
            Ok(Err(err)) => err.to_string(),
            Err(err) => err.to_string(),
        };
        // Progress is saved per batch, so the next launch carries on from here.
        tracing::warn!(error, "search index update stopped");
        state.set_search_index_status(SearchIndexStatus::Paused);
        state.notify(
            NotificationLevel::Warning,
            "Search Index Update Paused",
            "Searches for Chinese, Japanese, Korean, Thai and similar text may miss older \
             messages. Shale will continue the update the next time it starts.",
        );
        return;
    }
}

pub(super) fn dispatch_sync_window_state(state: &Arc<EngineState>) {
    let s = Arc::clone(state);
    tokio::spawn(async move {
        if s.shutdown.is_cancelled() {
            return;
        }
        s.resend_search_index_status();
        let store = Arc::clone(&s.store);
        let snapshot = tokio::task::spawn_blocking(move || {
            let conversations = store.list_conversations().unwrap_or_default();
            let folders = store.list_folders().unwrap_or_default();
            let preferences = store
                .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
                .ok()
                .flatten()
                .unwrap_or_default();
            let presets = store.list_presets().unwrap_or_default();
            let active_preset_id = store
                .get_setting(ACTIVE_PRESET_SETTING_KEY)
                .ok()
                .flatten()
                .and_then(|raw| raw.parse::<PresetId>().ok());
            let themes = store
                .get_setting_json::<Vec<shale_core::ShaleThemeTokens>>(IMPORTED_THEMES_SETTING_KEY)
                .ok()
                .flatten()
                .unwrap_or_default();
            (
                conversations,
                folders,
                preferences,
                presets,
                active_preset_id,
                themes,
            )
        })
        .await;
        if let Ok((conversations, folders, mut preferences, presets, active_preset_id, themes)) =
            snapshot
        {
            if s.shutdown.is_cancelled() {
                return;
            }
            // The disk may still list a grant whose removal could not be saved, and
            // every window would then show that tool as allowed.
            preferences.always_allow_tools = s.saved_always_allow().into_keys();
            preferences.sanitize();
            s.emit(CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            });
            s.emit(CoreEvent::PreferencesLoaded { preferences });
            s.emit(CoreEvent::PresetsUpdated {
                presets,
                active_preset_id,
            });
            if !themes.is_empty() {
                s.emit(CoreEvent::ThemesImported { themes });
            }
        }
        if s.shutdown.is_cancelled() {
            return;
        }

        // Emit current model catalogs (built-in / provider-kind and custom per-provider).
        let kind_models: Vec<(ProviderKind, Vec<ModelInfo>)> = s
            .model_catalog
            .lock()
            .map(|m| m.iter().map(|(&k, v)| (k, v.clone())).collect())
            .unwrap_or_default();
        for (provider, models) in kind_models {
            s.emit(CoreEvent::ModelsUpdated {
                provider_id: None,
                provider,
                models,
            });
        }
        let provider_models: Vec<(ProviderId, Vec<ModelInfo>)> = s
            .model_catalog_by_provider
            .lock()
            .map(|m| m.iter().map(|(&id, v)| (id, v.clone())).collect())
            .unwrap_or_default();
        for (provider_id, models) in provider_models {
            let provider = models
                .first()
                .map_or(ProviderKind::OpenAiCompatible, |m| m.provider_kind);
            s.emit(CoreEvent::ModelsUpdated {
                provider_id: Some(provider_id),
                provider,
                models,
            });
        }

        // Emit providers, knowledge folders, MCP servers, and cost summary.
        s.emit_providers_updated().await;
        s.emit_web_search_keys().await;
        if s.shutdown.is_cancelled() {
            return;
        }
        s.emit_knowledge_folders_updated().await;
        if s.shutdown.is_cancelled() {
            return;
        }
        s.emit_mcp_snapshot();
        s.emit_elicitations();
        s.emit_cost_summary().await;
    });
}
