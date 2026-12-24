use std::sync::Arc;
use std::time::Duration;

use shale_core::{
    AppCommand, AppPreferences, CoreEvent, DiscoveredRuntimeSummary, ModelInfo, NotificationLevel,
    ProviderId, ProviderKind, SearchIndexStatus, StoredData,
};
use shale_providers::detect_local_servers;
use shale_store::repo::McpCredentialMigration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::conversations::handle_select_conversation;
use super::dispatch::dispatch_command;
use super::drafts::{SendOutcome, end_send, flush_drafts_for_shutdown};
use super::knowledge::resume_interrupted_indexing;
use super::mcp::{emit_paused_mcp_servers, reconcile_saved_always_allow};
use super::*;

pub(super) async fn run_engine_loop(
    state: Arc<EngineState>,
    mut cmd_rx: mpsc::Receiver<WindowCommand>,
    refused_tx: watch::Sender<RefusedCommands>,
    startup_max_seq: Option<i64>,
) {
    if state.shutdown.is_cancelled() {
        take_in_last_commands(&state, &mut cmd_rx, &refused_tx);
        flush_drafts_for_shutdown(&state).await;
        shutdown_engine(&state).await;
        return;
    }

    let bootstrap_tasks = spawn_bootstrap(&state, startup_max_seq);
    let mut announced_refusals = 0;

    loop {
        tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => break,
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                dispatch_command(&state, cmd);
                // Only now can the windows send what they need to recover.
                if cmd_rx.is_empty() {
                    announce_refused_commands(&state, &refused_tx, &mut announced_refusals);
                }
            }
        }
    }

    state.shutdown.cancel();
    take_in_last_commands(&state, &mut cmd_rx, &refused_tx);
    for task in bootstrap_tasks {
        task.abort();
    }
    // First, because the rest can use up the time the application grants for quitting.
    flush_drafts_for_shutdown(&state).await;
    shutdown_engine(&state).await;
}

/// Saves what the user sent or typed right before quitting. Drops all other commands.
fn take_in_last_commands(
    state: &Arc<EngineState>,
    cmd_rx: &mut mpsc::Receiver<WindowCommand>,
    refused_tx: &watch::Sender<RefusedCommands>,
) {
    cmd_rx.close();
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd.command {
            AppCommand::StartConversation { .. }
            | AppCommand::SendMessage { .. }
            | AppCommand::EditAndBranch { .. }
            | AppCommand::PromoteQuickAsk { .. } => dispatch_command(state, cmd),
            command @ (AppCommand::SaveComposerDraft { .. }
            | AppCommand::AddDraftAttachment { .. }) => state.queue_draft_command(command),
            _ => {}
        }
    }
    // No window is left that could take these back.
    let mut texts = Vec::new();
    refused_tx.send_if_modified(|refused| {
        texts = std::mem::take(&mut refused.texts);
        false
    });
    for command in texts {
        dispatch_command(state, command);
    }
}

/// Tells the windows about commands that were refused since the last call, if any.
fn announce_refused_commands(
    state: &Arc<EngineState>,
    refused_tx: &watch::Sender<RefusedCommands>,
    announced: &mut u64,
) {
    let mut creations = Vec::new();
    let mut texts = Vec::new();
    let has_new = refused_tx.send_if_modified(|refused| {
        creations = std::mem::take(&mut refused.creations);
        texts = std::mem::take(&mut refused.texts);
        let has_new = refused.total != *announced;
        *announced = refused.total;
        has_new
    });
    for request_id in creations {
        // The window that waits for the conversation gives a first message back to the user.
        state.emit(CoreEvent::ConversationCreateFailed {
            request_id: Some(request_id),
            error: "Shale was too busy to create the conversation.".into(),
        });
    }
    for command in texts {
        give_back_refused_text(state, command);
    }
    if has_new {
        state.notify(
            NotificationLevel::Error,
            "Action Not Carried Out",
            "Shale was too busy to accept your last action. Please check the result and try again.",
        );
    }
}

/// Answers a refused command like one that could not be saved, so that the user gets the text
/// back.
fn give_back_refused_text(state: &Arc<EngineState>, refused: WindowCommand) {
    match refused.command {
        AppCommand::SendMessage {
            conversation_id,
            content,
            attachments,
            ..
        } => {
            let send_id = state.begin_send(Some(conversation_id), &content, &attachments);
            let s = Arc::clone(state);
            tokio::spawn(async move {
                end_send(&s, send_id, conversation_id, SendOutcome::Rejected).await;
            });
        }
        AppCommand::EditAndBranch {
            conversation_id,
            target_message_id,
            new_content,
            attachments,
            ..
        } => state.emit(CoreEvent::EditRejected {
            conversation_id,
            target_message_id,
            content: new_content,
            attachments,
        }),
        AppCommand::PromoteQuickAsk {
            conversation_id: Some(conversation_id),
            ..
        } => report_failed_promotion(
            state,
            refused.window_id,
            conversation_id,
            "Shale was too busy.".into(),
        ),
        _ => {}
    }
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
    // Last chance for finished replies that could not be saved before, so it comes before the
    // slower teardown steps below.
    state.save_unsaved_replies(true).await;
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
    let (themes_ready_tx, themes_ready_rx) = watch::channel(false);
    let (loaded_themes_tx, loaded_themes_rx) = oneshot::channel();
    // The initial tree is for the primary window, so only that window's own
    // selection may pre-empt it.
    let initial_selection = state.current_selection(None);

    // 1. Recover interrupted rows from any prior crash (bounded to `startup_max_seq` so
    // early live turns inserted after startup are never clobbered), emit ConversationsLoaded
    // first, publish the built-in model catalog, and (outside quick-ask mode) load the tree
    // chosen by `EngineConfig::initial_conversation` if the user has not already selected
    // another thread.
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

            let conversation_ids = conv_state.emit_conversations_loaded().await;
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

            let initial_conv_id = match conv_state.config.initial_conversation {
                InitialConversation::First => conversation_ids.first().copied(),
                // A chat deleted since then leaves the window on an empty new chat.
                InitialConversation::Saved(id) => conversation_ids.contains(&id).then_some(id),
                InitialConversation::NewChat => None,
            };
            if let Some(initial_conv_id) = initial_conv_id
                && conv_state.is_current_selection(initial_selection)
            {
                let tree_state = Arc::clone(&conv_state);
                conv_state.enqueue_conversation_task(initial_conv_id, async move {
                    if tree_state.shutdown.is_cancelled()
                        || !tree_state.is_current_selection(initial_selection)
                    {
                        return;
                    }
                    if let Some(mark) = tree_state.config.chat_restore_mark.clone() {
                        // The mark must be stored before a window can draw the chat.
                        let superseded_state = Arc::clone(&tree_state);
                        let marking = tokio::task::spawn_blocking(move || {
                            mark.set();
                            if !superseded_state.is_current_selection(initial_selection) {
                                mark.clear();
                            }
                        });
                        if let Err(err) = marking.await {
                            tracing::error!(error = %err, "marking the startup chat panicked");
                        }
                    }
                    handle_select_conversation(&tree_state, initial_conv_id, initial_selection)
                        .await;
                });
            }
        }));
    }

    // 2. Load and emit persisted user preferences (`ui.preferences.v1`) on the Preferences lane.
    // They wait for the imported themes (step 3), because they may name one as active.
    {
        let pref_state = Arc::clone(state);
        let mut ready_rx = themes_ready_rx;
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
                    pref_state.resize_ollama_catalogs();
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
                    pref_state.report_unreadable(StoredData::Preferences, INTERNAL_ERROR.into());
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
        state.enqueue_lane(LaneKey::KnowledgeFolders, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &knowledge_state.shutdown).await {
                return;
            }
            knowledge_state.emit_knowledge_overrides_updated().await;
            knowledge_state.emit_knowledge_folders_updated().await;
            resume_interrupted_indexing(&knowledge_state).await;
        });
    }

    {
        let theme_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Themes, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &theme_state.shutdown).await {
                return;
            }
            let themes = super::themes::load_imported_themes(&theme_state).await;
            let _ = themes_ready_tx.send(true);
            let _ = loaded_themes_tx.send(themes);
        });
    }

    {
        // Queued behind the preferences load from step 2, so the cached preferences are final.
        let check_state = Arc::clone(state);
        state.enqueue_lane(LaneKey::Preferences, async move {
            if let Ok(themes) = loaded_themes_rx.await {
                let preferences = check_state.current_preferences();
                super::themes::warn_if_active_theme_missing(&check_state, &preferences, &themes);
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
                    emit_paused_mcp_servers(&mcp_state).await;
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
        }));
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

    // 6. Start what only workspace windows need. Quick Ask windows are short-lived and
    // leave this to the first workspace window.
    if !state.config.quick_ask_mode {
        tasks.extend(start_workspace_tasks(state, convs_ready_rx));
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
            detect_state.publish_runtime_scan(online_runtimes.clone());
            for runtime in online_runtimes {
                detect_state
                    .size_scanned_models(runtime.kind, &runtime.base_url, runtime.models)
                    .await;
            }
        }));
    }

    tasks
}

/// Starts the work that an engine in Quick Ask mode leaves out, once `ready_rx` reports
/// `true`: the persisted MCP servers, and converting search index rows written before
/// schema version 9. Only the first call has an effect.
fn start_workspace_tasks(
    state: &Arc<EngineState>,
    ready_rx: watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    if state.workspace_tasks_started.swap(true, Ordering::SeqCst) {
        return None;
    }
    start_persisted_mcp_servers(state, ready_rx.clone());

    let reindex_state = Arc::clone(state);
    let mut ready_rx = ready_rx;
    Some(tokio::spawn(async move {
        if wait_for_bootstrap_signal(&mut ready_rx, &reindex_state.shutdown).await {
            reindex_unspaced_text(&reindex_state).await;
        }
    }))
}

/// Loads, registers, and connects the persisted MCP servers on the MCP lane once
/// `ready_rx` reports `true`.
fn start_persisted_mcp_servers(state: &Arc<EngineState>, mut ready_rx: watch::Receiver<bool>) {
    let mcp_state = Arc::clone(state);
    state.enqueue_lane(LaneKey::Mcp, async move {
        if !wait_for_bootstrap_signal(&mut ready_rx, &mcp_state.shutdown).await {
            return;
        }
        let store = Arc::clone(&mcp_state.store);
        let load = move || {
            // A failed migration leaves the servers usable as they were.
            let migration = store.migrate_inline_mcp_credentials().unwrap_or_else(|err| {
                tracing::warn!(error = %err, "MCP credential migration failed");
                McpCredentialMigration::default()
            });
            store.list_mcp_servers().map(|servers| (servers, migration))
        };
        match tokio::task::spawn_blocking(load).await {
            Ok(Ok((servers, migration))) => {
                if !migration.migrated.is_empty() {
                    tracing::info!(
                        servers = migration.migrated.len(),
                        "moved MCP credentials from the database to the OS keychain"
                    );
                }
                if !migration.deferred.is_empty() {
                    mcp_state.notify(
                        NotificationLevel::Warning,
                        "MCP Credentials Not Protected",
                        format!(
                            "The OS keychain is unavailable, so credentials in the arguments or URL of these MCP servers are still stored unencrypted in the local database: {}. Shale will try again on the next start.",
                            migration.deferred.join(", ")
                        ),
                    );
                }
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
    // On the Preferences lane, so that a change made in the new window meanwhile cannot be
    // followed by an event that still shows the older settings.
    let preference_state = Arc::clone(state);
    state.enqueue_lane(LaneKey::Preferences, async move {
        // Themes go first: the preferences may name an imported theme as active.
        let store = Arc::clone(&preference_state.store);
        match tokio::task::spawn_blocking(move || super::themes::read_imported_themes(&store)).await
        {
            Ok(Ok(themes)) if !themes.is_empty() => {
                preference_state.emit(CoreEvent::ThemesImported { themes });
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "failed to load imported themes for a new window");
            }
            Err(err) => tracing::error!(error = %err, "loading imported themes panicked"),
        }
        send_preferences_to_new_window(&preference_state).await;
    });

    // On the Presets lane, so that no older list follows a newer one. After a failed read
    // nothing is sent: an empty list would end the preset of every open window, and with it
    // its limit on MCP servers.
    let preset_state = Arc::clone(state);
    state.enqueue_lane(LaneKey::Presets, async move {
        if !preset_state.shutdown.is_cancelled() {
            preset_state.emit_presets_updated().await;
        }
    });

    // A workspace window can join an engine that was started for Quick Ask, when a plain
    // `shale` launch is forwarded here. The task checks for shutdown by itself.
    let (_, already_ready) = watch::channel(true);
    let _detached = start_workspace_tasks(state, already_ready);

    let s = Arc::clone(state);
    tokio::spawn(async move {
        if s.shutdown.is_cancelled() {
            return;
        }
        s.resend_search_index_status();
        s.resend_pending_message_deletions();
        s.resend_local_model_pulls();
        let store = Arc::clone(&s.store);
        let snapshot = tokio::task::spawn_blocking(move || {
            let restore_prepared = store.path().is_some_and(shale_store::is_restore_prepared);
            let conversations = store.list_conversations().unwrap_or_default();
            let folders = store.list_folders().unwrap_or_default();
            let preferences = store
                .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
                .ok()
                .flatten()
                .unwrap_or_default();
            let themes = super::themes::read_imported_themes(&store).unwrap_or_else(|err| {
                tracing::warn!(error = %err, "failed to load imported themes for a new window");
                Vec::new()
            });
            (
                conversations,
                folders,
                preferences,
                themes,
                restore_prepared,
            )
        })
        .await;
        if let Ok((conversations, folders, mut preferences, themes, restore_prepared)) = snapshot {
            if s.shutdown.is_cancelled() {
                return;
            }
            // Lets a window that was opened later cancel the restore too.
            if restore_prepared {
                s.emit(CoreEvent::DatabaseRestoreChanged { prepared: true });
            }
            s.emit(CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            });
            // Themes go first: the preferences may name an imported theme as active.
            if !themes.is_empty() {
                s.emit(CoreEvent::ThemesImported { themes });
            }
            s.emit(CoreEvent::PreferencesLoaded { preferences });
            // An unreadable list must not count as loaded, so this reports it instead.
            s.emit_presets_updated().await;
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

        s.emit_tool_refusals();
        s.resend_runtime_scan();

        // Emit providers, knowledge folders, MCP servers, and cost summary.
        s.emit_providers_updated().await;
        s.emit_web_search_keys().await;
        if s.shutdown.is_cancelled() {
            return;
        }
        s.emit_knowledge_overrides_updated().await;
        s.emit_knowledge_folders_updated().await;
        s.emit_knowledge_indexes_running();
        if s.shutdown.is_cancelled() {
            return;
        }
        let lane_state = Arc::clone(&s);
        s.enqueue_lane(LaneKey::Mcp, async move {
            emit_paused_mcp_servers(&lane_state).await;
        });
        s.emit_mcp_snapshot();
        s.emit_elicitations();
        s.emit_cost_summary().await;
    });
}
