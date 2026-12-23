use std::sync::Arc;
use std::time::Duration;

use shale_core::{
    AutoTitleMode, ConversationId, CoreEvent, FALLBACK_CONVERSATION_TITLE, Message, ModelParams,
    NotificationLevel, ProviderId, ProviderKind, ReasoningEffort, Role, TokenUsage, UsageRecord,
    UsageSource, truncate_conversation_title,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::scheduler::BackgroundTaskKey;
use super::utility_completion::{UtilityCompletion, run_utility_completion};
use super::*;

/// Longest time the provider gets to answer before the heuristic title is used.
const TITLE_PROVIDER_TIMEOUT: Duration = Duration::from_secs(12);

pub(super) fn derive_conversation_title(content: &str) -> Option<String> {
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
    Some(truncate_conversation_title(trimmed))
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
    /// Collected text, or a user-facing reason why the model produced no usable text.
    pub(super) text: Result<String, String>,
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
/// same holds if the model refuses or a safety filter stops the reply, even after some text:
/// callers use the text as data, and neither a refusal nor the fragment before one is a title or
/// a summary.
pub(super) async fn collect_provider_completion(
    state: &Arc<EngineState>,
    req: CompletionRequest,
    cancel: &CancellationToken,
) -> ProviderCompletion {
    let CompletionRequest {
        source,
        provider_id,
        provider,
        model_id,
        prompt,
        params,
        timeout,
    } = req;

    // Both live outside the future so a timeout or a stop does not lose usage already reported.
    let mut resolved_provider_id: Option<ProviderId> = None;
    let mut reported: Vec<TokenUsage> = Vec::new();
    let fut = async {
        let (cfg, client) = tokio::time::timeout(
            timeout,
            state.resolve_provider_client(provider_id, provider),
        )
        .await
        .map_err(|_| "the API key could not be read in time".to_owned())??;
        resolved_provider_id = Some(cfg.id);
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
        };
        tokio::time::timeout(
            timeout,
            run_utility_completion(client.as_ref(), request, cancel, &mut reported),
        )
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "the model did not answer within {} seconds",
                timeout.as_secs()
            ))
        })
    };

    let text = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("the request was cancelled".to_owned()),
        result = fut => result,
    };
    let usage = resolved_provider_id.map_or_else(Vec::new, |provider_id| {
        reported
            .into_iter()
            .map(|usage| UsageRecord {
                source,
                provider_kind: provider,
                occurred_at: chrono::Utc::now(),
                usage,
                cost_usd: state.discovered_cost(provider_id, provider, &model_id, &usage),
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
pub(super) fn maybe_spawn_background_auto_title(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    first_user_content: String,
    first_assistant_content: String,
) -> Option<tokio::task::JoinHandle<()>> {
    let mode = state.current_preferences().auto_title_mode;
    if mode == AutoTitleMode::Off || state.is_manually_renamed(conversation_id) {
        return None;
    }

    // Prompts that are already trivially concise (<= 3 words and <= 32 chars) do not
    // need an extra background LLM round-trip on top of the cleaned heuristic title.
    let trimmed_prompt = first_user_content.trim();
    if trimmed_prompt.split_whitespace().count() <= 3 && trimmed_prompt.chars().count() <= 32 {
        return None;
    }

    let target_model = mode.title_model_id(provider, &model_id).to_owned();

    let deletion_count = state.deletion_count(conversation_id);
    Some(tokio::spawn(async move {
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
        let params = title_request_params(mode, provider);

        let completion = collect_provider_completion(
            &state,
            CompletionRequest {
                source: UsageSource::Title,
                provider_id,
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

        let store = Arc::clone(&state.store);
        let title_for_db = refined_title.clone();
        match tokio::task::spawn_blocking(move || {
            // The user may have renamed the conversation while the model was answering.
            let current = store.get_conversation(conversation_id)?;
            if !is_auto_title_eligible(&current.title, &first_user_content) {
                return Ok(None);
            }
            store.rename_conversation(conversation_id, &title_for_db)?;
            store.get_conversation(conversation_id).map(Some)
        })
        .await
        {
            Ok(Ok(None)) => {}
            Ok(Ok(Some(conversation))) => {
                if !state.is_manually_renamed(conversation_id)
                    && !state.is_conversation_deleted(conversation_id)
                    && state.deletion_count(conversation_id) == deletion_count
                {
                    state.update_cached_conversation(&conversation);
                    state.emit(CoreEvent::ConversationUpdated { conversation });
                    state
                        .emit_conversation_summary_updated(conversation_id)
                        .await;
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "background auto-title persistence skipped");
            }
            Err(err) => {
                tracing::debug!(error = %err, "background auto-title blocking task failed");
            }
        }
    }))
}

/// Text of the first turn, which the title is generated from.
struct TitleSource {
    first_user: String,
    first_assistant: Option<String>,
}

/// Starts a title regeneration. Only reading the first turn and saving the title use the
/// conversation lane; the provider call in between runs as a tracked background task.
pub(super) fn dispatch_regenerate_title(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
) {
    let s = Arc::clone(state);
    if !state.try_spawn_background_task(
        BackgroundTaskKey::RegenerateTitle(conversation_id),
        move |cancel| {
            let source = s.run_conversation_step(
                conversation_id,
                load_title_source(Arc::clone(&s), conversation_id),
            );
            run_title_regeneration(
                s,
                conversation_id,
                provider_id,
                provider,
                model_id,
                source,
                cancel.token().clone(),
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
    let store = Arc::clone(&state.store);

    let extracted = match tokio::task::spawn_blocking(move || {
        let tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        let path: Vec<&Message> = tree
            .conversation()
            .active_leaf
            .map(|leaf| tree.active_path(leaf))
            .unwrap_or_default();
        let first_user = path
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.clone())
            .or_else(|| {
                tree.all_messages()
                    .find(|m| m.role == Role::User)
                    .map(|m| m.content.clone())
            });
        let first_assistant = path
            .iter()
            .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
            .map(|m| m.content.clone());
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

async fn run_title_regeneration(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    source: oneshot::Receiver<Option<TitleSource>>,
    cancel: CancellationToken,
) {
    let Ok(Some(source)) = source.await else {
        return;
    };

    let mode = state.current_preferences().auto_title_mode;
    let target_model = mode.title_model_id(provider, &model_id);

    let user_snippet: String = source.first_user.chars().take(600).collect();
    let assistant_snippet: String = source
        .first_assistant
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(400)
        .collect();
    let prompt = format!(
        "Generate a concise 3 to 6 word title for this conversation. \
         Return ONLY the plain title with no quotes, markdown, or trailing punctuation.\n\n\
         User: {user_snippet}\n\nAssistant: {assistant_snippet}"
    );
    let params = title_request_params(mode, provider);

    let completion = collect_provider_completion(
        &state,
        CompletionRequest {
            source: UsageSource::Title,
            provider_id,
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
    let new_title = completion
        .text
        .ok()
        .and_then(|raw| sanitize_llm_title(&raw))
        .or_else(|| derive_conversation_title(&source.first_user))
        .unwrap_or_else(|| FALLBACK_CONVERSATION_TITLE.to_owned());

    // Waiting for the step keeps the task registered, and so cancellable, until the title is saved.
    let _ = state
        .run_conversation_step(
            conversation_id,
            persist_regenerated_title(Arc::clone(&state), conversation_id, new_title, cancel),
        )
        .await;
}

/// Saves a regenerated title. Runs on the conversation lane.
async fn persist_regenerated_title(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    new_title: String,
    cancel: CancellationToken,
) {
    // Stop, Delete or a manual rename may have arrived while this step was queued.
    if cancel.is_cancelled() {
        return;
    }
    let store = Arc::clone(&state.store);
    let title_for_db = new_title.clone();
    match tokio::task::spawn_blocking(move || {
        store.rename_conversation(conversation_id, &title_for_db)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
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
