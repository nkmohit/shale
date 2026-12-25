use std::sync::Arc;
use std::time::Duration;

use shale_core::{
    AutoTitleMode, ConversationId, ConversationTree, CoreEvent, FALLBACK_CONVERSATION_TITLE,
    Message, MessageId, ModelParams, NoticeScope, NotificationLevel, ProviderConfig, ProviderId,
    ProviderKind, ReasoningEffort, Role, TokenUsage, UsageRecord, UsageSource,
    truncate_conversation_title,
};
use shale_providers::LlmProvider;
use shale_store::repo::TitleOrigin;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::local_runtime::LocalRuntime;
use super::notices::with_notice_scope;
use super::scheduler::BackgroundTaskKey;
use super::utility_completion::{CompletionError, UtilityCompletion, run_utility_completion};
use super::*;

/// Longest time the provider gets to answer before the heuristic title is used.
const TITLE_PROVIDER_TIMEOUT: Duration = Duration::from_secs(12);

/// Title of a conversation that has nothing to be named after yet.
const UNTITLED_CONVERSATION: &str = "New Chat";

/// Suffix that forking appends to the title of the source conversation.
pub(super) const FORK_TITLE_SUFFIX: &str = " (Fork)";

fn is_placeholder_title(title: &str) -> bool {
    title.is_empty()
        || title.eq_ignore_ascii_case(UNTITLED_CONVERSATION)
        || title.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE)
}

/// Returns the messages whose deletion must also replace the title of `tree`.
///
/// Without a recorded origin, a title counts as automatic only if it is exactly what a
/// message in the conversation would have produced. Anything else may have been typed by the
/// user and is left alone.
pub(super) fn automatic_title_sources(
    tree: &ConversationTree,
    origin: TitleOrigin,
) -> Vec<MessageId> {
    match origin {
        TitleOrigin::User => Vec::new(),
        TitleOrigin::Message(id) => vec![id],
        TitleOrigin::Unknown => {
            let title = tree
                .conversation()
                .title
                .trim()
                .trim_end_matches(FORK_TITLE_SUFFIX)
                .trim_end();
            if is_placeholder_title(title) {
                return Vec::new();
            }
            tree.all_messages()
                .filter(|m| {
                    is_import_title_of(title, &m.content)
                        || (m.role == Role::User && is_prompt_title_of(title, &m.content))
                })
                .map(|m| m.id)
                .collect()
        }
    }
}

/// Whether an importer would have given a chat without a title of its own the title `title`
/// because of the message `content`. Importers use the first prompt, or the first message of
/// any role if there is no prompt, joined to one line with its punctuation.
fn is_import_title_of(title: &str, content: &str) -> bool {
    let line = content.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_conversation_title(&line) == title
        || shorten_title_like_older_versions(&line, "…") == title
}

/// Whether Shale would have named a new chat `title` after the prompt `content`.
fn is_prompt_title_of(title: &str, content: &str) -> bool {
    clean_title_line(content).is_some_and(|line| {
        truncate_conversation_title(&line) == title
            || shorten_title_like_older_versions(&line, "...") == title
    }) || shale_core::generate_auto_title(content) == title
        // Quick Ask, and the composer in older versions, cut the raw prompt.
        || content.chars().take(48).collect::<String>().trim() == title
}

/// Names a conversation after what is left in it: the first usable prompt on the active
/// branch, else the oldest one on any branch, else the untitled placeholder. The prompt used
/// is returned with the title.
pub(super) fn title_from_remaining_messages(
    tree: &ConversationTree,
    mode: AutoTitleMode,
) -> (String, Option<MessageId>) {
    if mode != AutoTitleMode::Off {
        let active = tree
            .conversation()
            .active_leaf
            .map(|leaf| tree.active_path(leaf))
            .unwrap_or_default();
        let mut others: Vec<&Message> = tree.all_messages().collect();
        others.sort_by_key(|m| m.created_at);
        let derived = active
            .into_iter()
            .chain(others)
            .filter(|m| m.role == Role::User)
            .find_map(|m| Some((derive_conversation_title(&m.content)?, Some(m.id))));
        if let Some(derived) = derived {
            return derived;
        }
    }
    (UNTITLED_CONVERSATION.to_owned(), None)
}

/// Shortens a derived title the way versions without a recorded title origin stored it: 60
/// characters followed by `ellipsis`, which was `...` for prompts and `…` for imports.
fn shorten_title_like_older_versions(line: &str, ellipsis: &str) -> String {
    let mut chars = line.chars();
    let head: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        format!("{}{ellipsis}", head.trim_end())
    } else {
        head
    }
}

pub(super) fn derive_conversation_title(content: &str) -> Option<String> {
    clean_title_line(content).map(|line| truncate_conversation_title(&line))
}

/// Returns the first line of prose in `content` without Markdown decoration, at full length.
fn clean_title_line(content: &str) -> Option<String> {
    let mut in_fence = false;
    let mut first_line = None;
    for raw in content.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        first_line = Some(trimmed);
        break;
    }
    let first_line = first_line?;
    let mut cleaned = first_line
        .trim_start_matches('#')
        .trim_start_matches('>')
        .trim_start()
        .trim_start_matches("- ")
        .trim_start_matches("* ")
        .trim_start_matches("+ ")
        .trim()
        .replace('`', "");
    cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = cleaned
        .trim_matches(['"', '\'', '*', '_'])
        .trim_end_matches(['.', '?', '!', ':', ';'])
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Output cap for a title request. The title itself needs only a few tokens.
const TITLE_MAX_TOKENS: u32 = 24;

/// Output cap for a title request to a fast utility model. These models reason by
/// default and their reasoning counts against the cap, so [`TITLE_MAX_TOKENS`] could
/// be used up before any title text. Unused headroom is not billed.
const FAST_MODEL_TITLE_MAX_TOKENS: u32 = 1_024;

/// Request parameters for a title request to the model picked for `mode`.
pub(super) fn title_request_params(mode: AutoTitleMode, provider: ProviderKind) -> ModelParams {
    let (max_tokens, reasoning_effort) = match (mode, provider) {
        (AutoTitleMode::FastModel, ProviderKind::Anthropic | ProviderKind::OpenAi) => {
            (FAST_MODEL_TITLE_MAX_TOKENS, Some(ReasoningEffort::Low))
        }
        // Gemini Flash-Lite defaults to `minimal` thinking, which is below `Low`.
        (AutoTitleMode::FastModel, ProviderKind::Google) => (FAST_MODEL_TITLE_MAX_TOKENS, None),
        // Every other case titles with the user's active model.
        _ => (TITLE_MAX_TOKENS, None),
    };
    ModelParams {
        temperature: Some(0.2),
        max_tokens: Some(max_tokens),
        reasoning_effort,
        ..ModelParams::default()
    }
}

/// Sanitizes an LLM-returned conversation title: takes the first non-empty line,
/// strips surrounding quotes/markdown formatting, and caps the length like every other
/// derived title.
pub(super) fn sanitize_llm_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let stripped = line
        .trim_start_matches('#')
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '*' | '_' | ':'))
        .trim();
    if stripped.is_empty() {
        return None;
    }
    Some(truncate_conversation_title(stripped))
}

pub(super) struct CompletionRequest {
    /// Feature that the usage is recorded for.
    pub(super) source: UsageSource,
    pub(super) provider_id: Option<ProviderId>,
    /// The card and its client, if both are known already. Otherwise they are looked up.
    pub(super) client: Option<(ProviderConfig, Arc<dyn LlmProvider>)>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) prompt: String,
    pub(super) params: ModelParams,
    /// Limit for the request, and separately for the provider lookup before it, which may wait
    /// for the OS keychain.
    pub(super) timeout: Duration,
}

/// Outcome of [`collect_provider_completion`].
pub(super) struct ProviderCompletion {
    /// Collected text, or a typed failure explaining why the model produced no usable text.
    pub(super) text: Result<String, CompletionError>,
    /// Usage to record, one entry per billed request. Present even without text if the
    /// provider reported it.
    pub(super) usage: Vec<UsageRecord>,
}

/// Runs a lightweight non-streaming text collection against a resolved provider client
/// (used for background auto-titling and branch compaction). Callers must pass
/// the returned usage to [`EngineState::record_ledger_usage`].
///
/// A model that is known to reason gets twice `timeout`, because it may think even when asked
/// not to.
///
/// Returns no text as soon as `cancel` fires, on timeout, and if the provider is unavailable. The
/// same holds on mid-stream errors, replies cut off by `Length` or `ContextWindow`, and if the
/// model refuses or a safety filter stops the reply, even after some text: callers use the text as
/// data, and neither a refusal nor a partial fragment is a title or a summary.
pub(super) async fn collect_provider_completion(
    state: &Arc<EngineState>,
    req: CompletionRequest,
    cancel: &CancellationToken,
) -> ProviderCompletion {
    let CompletionRequest {
        source,
        provider_id,
        client,
        provider,
        model_id,
        prompt,
        params,
        timeout,
    } = req;

    let local_only = params.local_only;
    // Both live outside the future so a timeout or a stop does not lose usage already reported.
    let mut resolved_card: Option<ProviderConfig> = None;
    let mut reported: Vec<TokenUsage> = Vec::new();
    let fut = async {
        let (cfg, client) = match client {
            Some(known) => known,
            None => tokio::time::timeout(
                timeout,
                state.resolve_provider_client(provider_id, provider, local_only),
            )
            .await
            .map_err(|_| CompletionError::other("the API key could not be read in time"))?
            .map_err(CompletionError::other)?,
        };
        // An image model would answer a title or summary prompt with a billed image.
        if state.is_image_output_model(Some(cfg.id), provider, &model_id) {
            return Err(CompletionError::other(
                "the selected model only makes images",
            ));
        }
        resolved_card = Some(cfg.clone());
        // The same context size as the chat, or the server would load the model again.
        let local_runtime = state.local_runtime(&cfg, &client, &model_id).await;
        let is_reasoning_model = state
            .cached_model_info(cfg.id, provider, &model_id)
            .is_some_and(|model| model.supports_reasoning);
        let timeout = if is_reasoning_model {
            timeout * 2
        } else {
            timeout
        };
        let request = UtilityCompletion {
            model_id: model_id.clone(),
            prompt,
            params,
            is_reasoning_model,
            local_runtime: (local_runtime.num_ctx, local_runtime.keep_loaded),
        };
        tokio::time::timeout(
            timeout,
            run_utility_completion(state, &cfg, client.as_ref(), request, cancel, &mut reported),
        )
        .await
        .unwrap_or_else(|_| {
            Err(CompletionError::other(format!(
                "the model did not answer within {} seconds",
                timeout.as_secs()
            )))
        })
    };

    let text = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CompletionError::other("the request was cancelled")),
        result = fut => result,
    };
    let usage = resolved_card.map_or_else(Vec::new, |cfg| {
        reported
            .into_iter()
            .map(|usage| UsageRecord {
                source,
                provider_kind: provider,
                occurred_at: chrono::Utc::now(),
                usage,
                generated_images: 0,
                cost_usd: state.discovered_cost(&cfg, provider, &model_id, &usage),
                pricing: state.reply_pricing(&cfg, &model_id),
                model_id: model_id.clone(),
            })
            .collect()
    });
    ProviderCompletion { text, usage }
}

/// Whether `title` is still a default or a title derived from the first user message, so
/// the background refinement may replace it. Anything else was chosen by the user.
fn is_auto_title_eligible(title: &str, first_user_content: &str) -> bool {
    let title = title.trim();
    title.is_empty()
        || title.eq_ignore_ascii_case("new chat")
        || title.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE)
        || derive_conversation_title(first_user_content).as_deref() == Some(title)
        || title == shale_core::generate_auto_title(first_user_content)
}

/// Spawns a fire-and-forget background task to refine a new conversation's title
/// after its first completed assistant turn. Never blocks streaming and never
/// overwrites titles manually set via [`AppCommand::RenameConversation`]. Returns the
/// task so that tests can wait for it, or `None` when no refinement is needed.
///
/// `client` is the one that answered. Looking up the card again could reach another address,
/// because the user may have edited it while the answer was still streaming.
#[allow(clippy::too_many_arguments)]
pub(super) fn maybe_spawn_background_auto_title(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    (card, client): (ProviderConfig, Arc<dyn LlmProvider>),
    provider: ProviderKind,
    model_id: String,
    (first_user, first_assistant): (&Message, &Message),
    local_runtime: LocalRuntime,
    local_only: bool,
) -> Option<tokio::task::JoinHandle<()>> {
    let mode = state.current_preferences().auto_title_mode;
    if mode == AutoTitleMode::Off || state.is_manually_renamed(conversation_id) {
        return None;
    }

    let first_user_content = first_user.content.clone();
    let first_assistant_content = first_assistant.content.clone();
    let assistant_message_id = first_assistant.id;

    // Prompts that are already trivially concise (<= 3 words and <= 32 chars) do not
    // need an extra background LLM round-trip on top of the cleaned heuristic title.
    let trimmed_prompt = first_user_content.trim();
    if trimmed_prompt.split_whitespace().count() <= 3 && trimmed_prompt.chars().count() <= 32 {
        return None;
    }

    let target_model = mode.title_model_id(provider, &model_id).to_owned();

    let deletion_count = state.deletion_count(conversation_id);
    Some(tokio::spawn(async move {
        // Keeps the model loaded for the title if it is to be unloaded after the reply.
        let _local_runtime = local_runtime;
        // Brief non-blocking settle delay so the UI finishes rendering StreamFinished
        // and any immediate rename/delete/shutdown cancels before issuing an HTTP call.
        tokio::select! {
            _ = state.shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(120)) => {}
        }
        if state.shutdown.is_cancelled()
            || state.is_conversation_deleted(conversation_id)
            || state.deletion_count(conversation_id) != deletion_count
            || state.is_manually_renamed(conversation_id)
        {
            return;
        }

        // Only refine conversations whose current title is still default or matches the
        // immediate heuristic title; never overwrite pre-named or forked conversations.
        // The title comes from SQLite because the tree may not be cached, and the
        // manual-rename set does not survive a restart.
        let store = Arc::clone(&state.store);
        let current_title = match tokio::task::spawn_blocking(move || {
            store.get_conversation(conversation_id).map(|c| c.title)
        })
        .await
        {
            Ok(Ok(title)) => title,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "background auto-title skipped: title unavailable");
                return;
            }
            Err(err) => {
                tracing::debug!(error = %err, "background auto-title blocking task failed");
                return;
            }
        };
        if !is_auto_title_eligible(&current_title, &first_user_content) {
            return;
        }

        let user_snippet: String = first_user_content.chars().take(600).collect();
        let assistant_snippet: String = first_assistant_content.chars().take(400).collect();
        let prompt = format!(
            "Generate a concise 3 to 6 word title for this conversation. \
             Return ONLY the plain title with no quotes, markdown, or trailing punctuation.\n\n\
             User: {user_snippet}\n\nAssistant: {assistant_snippet}"
        );
        let params = ModelParams {
            local_only,
            ..title_request_params(mode, provider)
        };

        let completion = collect_provider_completion(
            &state,
            CompletionRequest {
                source: UsageSource::Title,
                provider_id: Some(card.id),
                client: Some((card, client)),
                provider,
                model_id: target_model,
                prompt,
                params,
                timeout: TITLE_PROVIDER_TIMEOUT,
            },
            &state.shutdown,
        )
        .await;
        for usage in completion.usage {
            state.record_ledger_usage(usage).await;
        }
        let Ok(raw) = completion
            .text
            .inspect_err(|reason| tracing::debug!(%reason, "background auto-title skipped"))
        else {
            return;
        };

        let Some(refined_title) = sanitize_llm_title(&raw) else {
            return;
        };

        if state.shutdown.is_cancelled()
            || state.is_conversation_deleted(conversation_id)
            || state.deletion_count(conversation_id) != deletion_count
            || state.is_manually_renamed(conversation_id)
        {
            return;
        }

        // Store it on the conversation's command lane: a rename or a message deletion that ran
        // while the model was answering is then either fully done or has not started.
        let _ = state
            .run_conversation_step(conversation_id, {
                let state = Arc::clone(&state);
                async move {
                    persist_refined_title(
                        &state,
                        conversation_id,
                        current_title,
                        refined_title,
                        assistant_message_id,
                        deletion_count,
                    )
                    .await;
                }
            })
            .await;
    }))
}

/// Stores a title refined by a model if the title is still `replaced_title`, unless the user has
/// typed a title (also before the last restart) or deleted the conversation or the answer the
/// title was made from.
pub(super) async fn persist_refined_title(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    replaced_title: String,
    title: String,
    source_message_id: MessageId,
    deletion_count: u64,
) {
    // An import can bring a deleted conversation back under the same id. The count notices it.
    if state.is_manually_renamed(conversation_id)
        || state.is_conversation_deleted(conversation_id)
        || state.deletion_count(conversation_id) != deletion_count
    {
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        if store.conversation_title_origin(conversation_id)? == TitleOrigin::User
            || !store.replace_automatic_title(
                conversation_id,
                &replaced_title,
                &title,
                source_message_id,
            )?
        {
            return Ok(None);
        }
        store.get_conversation(conversation_id).map(Some)
    })
    .await
    {
        Ok(Ok(Some(conversation))) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Ok(None)) => {
            tracing::debug!(
                "background auto-title dropped: changed title or deleted source message"
            );
        }
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "background auto-title persistence skipped");
        }
        Err(err) => {
            tracing::debug!(error = %err, "background auto-title blocking task failed");
        }
    }
}

/// First turn, which the title is generated from.
struct TitleSource {
    first_user: (MessageId, String),
    first_assistant: Option<(MessageId, String)>,
}

/// Starts a title regeneration. Only reading the first turn and saving the title use the
/// conversation lane; the provider call in between runs as a tracked background task.
pub(super) fn dispatch_regenerate_title(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    local_only: bool,
) {
    let s = Arc::clone(state);
    if !state.try_spawn_background_task(
        BackgroundTaskKey::RegenerateTitle(conversation_id),
        move |cancel| {
            let source = s.run_conversation_step(
                conversation_id,
                load_title_source(Arc::clone(&s), conversation_id),
            );
            with_notice_scope(
                NoticeScope::Conversation(conversation_id),
                run_title_regeneration(
                    s,
                    conversation_id,
                    provider_id,
                    provider,
                    model_id,
                    local_only,
                    source,
                    cancel.token().clone(),
                ),
            )
        },
    ) {
        tracing::debug!(
            %conversation_id,
            "deduplicated in-flight RegenerateTitle request"
        );
    }
}

/// Reads the first turn of the active branch. Runs on the conversation lane.
async fn load_title_source(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
) -> Option<TitleSource> {
    state.flush_dirty_active_streams().await;
    let cached = state.cached_tree_clone(conversation_id);
    let load_state = Arc::clone(&state);

    let extracted = match tokio::task::spawn_blocking(move || {
        let tree = match cached {
            Some(tree) => tree,
            None => load_state.load_tree_blocking(conversation_id)?,
        };
        let path: Vec<&Message> = tree
            .conversation()
            .active_leaf
            .map(|leaf| tree.active_path(leaf))
            .unwrap_or_default();
        let first_user = path
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| (m.id, m.content.clone()))
            .or_else(|| {
                tree.all_messages()
                    .find(|m| m.role == Role::User)
                    .map(|m| (m.id, m.content.clone()))
            });
        // Only an answer below the prompt: the title then has one deepest source message.
        let first_assistant = path
            .iter()
            .skip_while(|m| m.role != Role::User)
            .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
            .map(|m| (m.id, m.content.clone()));
        Ok::<_, shale_store::StoreError>((first_user, first_assistant))
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Regenerate Title Failed",
                format!("{err}"),
            );
            return None;
        }
        Err(err) => {
            tracing::error!(error = %err, "regenerate title load panicked");
            return None;
        }
    };

    let (Some(first_user), first_assistant) = extracted else {
        state.notify(
            NotificationLevel::Info,
            "Nothing to Title",
            "Send a message first before regenerating the conversation title.",
        );
        return None;
    };
    Some(TitleSource {
        first_user,
        first_assistant,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_title_regeneration(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    local_only: bool,
    source: oneshot::Receiver<Option<TitleSource>>,
    cancel: CancellationToken,
) {
    let Ok(Some(source)) = source.await else {
        return;
    };
    let provider_id = match state
        .choose_chat_provider(conversation_id, provider_id, provider, local_only)
        .await
    {
        Ok((id, _)) => id,
        Err(reason) => {
            state.ask_for_provider(format!("{model_id}: {reason}"));
            return;
        }
    };

    let mode = state.current_preferences().auto_title_mode;
    let target_model = mode.title_model_id(provider, &model_id);

    let user_snippet: String = source.first_user.1.chars().take(600).collect();
    let assistant_snippet: String = source
        .first_assistant
        .as_ref()
        .map_or("", |(_, content)| content.as_str())
        .chars()
        .take(400)
        .collect();
    let prompt = format!(
        "Generate a concise 3 to 6 word title for this conversation. \
         Return ONLY the plain title with no quotes, markdown, or trailing punctuation.\n\n\
         User: {user_snippet}\n\nAssistant: {assistant_snippet}"
    );
    let params = ModelParams {
        local_only,
        ..title_request_params(mode, provider)
    };

    let completion = collect_provider_completion(
        &state,
        CompletionRequest {
            source: UsageSource::Title,
            provider_id,
            client: None,
            provider,
            model_id: target_model.to_owned(),
            prompt,
            params,
            timeout: TITLE_PROVIDER_TIMEOUT,
        },
        &cancel,
    )
    .await;
    for usage in completion.usage {
        state.record_ledger_usage(usage).await;
    }
    if cancel.is_cancelled() {
        return;
    }
    let (first_user_id, first_user) = source.first_user;
    let refined_title = completion
        .text
        .ok()
        .and_then(|raw| sanitize_llm_title(&raw));
    let (new_title, source_message_id) = match refined_title {
        Some(title) => (
            title,
            source.first_assistant.map_or(first_user_id, |(id, _)| id),
        ),
        None => (
            derive_conversation_title(&first_user)
                .unwrap_or_else(|| FALLBACK_CONVERSATION_TITLE.to_owned()),
            first_user_id,
        ),
    };

    // Waiting for the step keeps the task registered, and so cancellable, until the title is saved.
    let _ = state
        .run_conversation_step(
            conversation_id,
            persist_regenerated_title(
                Arc::clone(&state),
                conversation_id,
                new_title,
                source_message_id,
                cancel,
            ),
        )
        .await;
}

/// Saves a regenerated title. Runs on the conversation lane.
async fn persist_regenerated_title(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    new_title: String,
    source_message_id: MessageId,
    cancel: CancellationToken,
) {
    // Stop, Delete or a manual rename may have arrived while this step was queued.
    if cancel.is_cancelled() {
        return;
    }
    let store = Arc::clone(&state.store);
    let title_for_db = new_title.clone();
    match tokio::task::spawn_blocking(move || {
        if !store.set_automatic_title(conversation_id, &title_for_db, source_message_id)? {
            return Ok(None);
        }
        store.get_conversation(conversation_id).map(Some)
    })
    .await
    {
        Ok(Ok(None)) => state.notify(
            NotificationLevel::Info,
            "Title Not Changed",
            "The message that the new title was made from has been deleted.",
        ),
        Ok(Ok(Some(conversation))) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
            state.notify(
                NotificationLevel::Success,
                "Title Updated",
                format!("Renamed conversation to \"{new_title}\"."),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Regenerate Title Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "regenerate title persist panicked"),
    }
}

#[cfg(test)]
mod title_tests {
    use super::*;

    #[test]
    fn long_titles_stored_by_older_versions_are_traced_to_their_prompt() {
        let prompt =
            "Please rotate the staging key sk-zebra1234567890 before the release on Friday";
        let older = "Please rotate the staging key sk-zebra1234567890 before the...";
        let sources = |title: &str| {
            let mut tree = ConversationTree::new(shale_core::Conversation::new(title));
            let message = Message::user(tree.conversation().id, None, prompt);
            let id = tree.insert_message(message).expect("insert prompt");
            let sources = automatic_title_sources(&tree, TitleOrigin::Unknown);
            assert!(sources.is_empty() || sources == [id]);
            !sources.is_empty()
        };
        assert!(sources(older));
        assert!(sources(&derive_conversation_title(prompt).expect("title")));
        assert!(sources(&shale_core::generate_auto_title(prompt)));
        // Quick Ask cuts the raw prompt after 48 characters.
        assert!(sources("Please rotate the staging key sk-zebra1234567890"));
        // Similar wording is not enough: the user may have typed it.
        assert!(!sources("Please rotate the staging key"));
    }

    #[test]
    fn titles_that_importers_made_are_traced_to_their_message() {
        let long = "- Rotate sk-zebra1234567890\nbefore the release on Friday, \
                    then tell the whole team about it.";
        let older = "- Rotate sk-zebra1234567890 before the release on Friday, th…";
        let newer = "- Rotate sk-zebra1234567890 before the release on F…";
        for (role, content, title) in [
            (Role::User, "Is sk-zebra1234567890 still valid?", None),
            (Role::User, long, Some(newer)),
            (Role::User, long, Some(older)),
            // A chat without any prompt is named after its first message.
            (
                Role::Assistant,
                "Your key is\nsk-zebra1234567890.",
                Some("Your key is sk-zebra1234567890."),
            ),
        ] {
            let title = title.unwrap_or(content);
            for title in [title.to_owned(), format!("{title}{FORK_TITLE_SUFFIX}")] {
                let mut tree = ConversationTree::new(shale_core::Conversation::new(&title));
                let mut message = Message::user(tree.conversation().id, None, content);
                message.role = role;
                let id = tree.insert_message(message).expect("insert message");
                assert_eq!(
                    automatic_title_sources(&tree, TitleOrigin::Unknown),
                    [id],
                    "{title}"
                );
            }
        }
    }

    #[test]
    fn derived_and_llm_titles_keep_whole_graphemes_and_share_one_shape() {
        for cluster in ["👨\u{200d}👩\u{200d}👧\u{200d}👦", "🇯🇵", "e\u{301}"] {
            let long = cluster.repeat(80);
            let expected = Some(format!("{}…", cluster.repeat(51)));
            assert_eq!(derive_conversation_title(&long), expected);
            assert_eq!(sanitize_llm_title(&long), expected);
        }
        assert_eq!(
            sanitize_llm_title("\"Short title\"").as_deref(),
            Some("Short title")
        );
    }
}
