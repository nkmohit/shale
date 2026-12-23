use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use shale_core::{
    AutoTitleMode, ConversationId, ConversationTree, CoreEvent, FALLBACK_CONVERSATION_TITLE,
    Message, MessageId, ModelParams, NotificationLevel, ProviderId, ProviderKind, Role,
    truncate_conversation_title,
};
use shale_providers::{ChatRequest, PromptReuse};
use shale_store::repo::TitleOrigin;

use super::*;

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

/// Resolves a fast/cheap utility model ID when `AutoTitleMode::FastModel` is active.
pub(super) fn resolve_fast_utility_model(
    provider: ProviderKind,
    fallback_model_id: &str,
) -> String {
    match provider {
        ProviderKind::Anthropic => "claude-haiku-4-5-20251001".to_owned(),
        ProviderKind::OpenAi => "gpt-4.1-mini".to_owned(),
        ProviderKind::Google => "gemini-2.5-flash".to_owned(),
        ProviderKind::OpenRouter
        | ProviderKind::Ollama
        | ProviderKind::LmStudio
        | ProviderKind::OpenAiCompatible => fallback_model_id.to_owned(),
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

/// Runs a lightweight non-streaming text collection against a resolved provider client
/// (used for background auto-titling and branch compaction).
pub(super) async fn collect_provider_completion(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: &str,
    prompt: String,
    params: ModelParams,
    timeout: Duration,
) -> Option<String> {
    let (_cfg, client) = state
        .resolve_provider_client(provider_id, provider)
        .await
        .ok()?;
    let cancel = state.shutdown.child_token();
    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, prompt);
    let chat_req = ChatRequest::new(model_id.to_owned(), vec![user_msg], params)
        .with_prompt_reuse(PromptReuse::OneOff);

    let fut = async {
        let mut part_stream = client.stream_chat(chat_req, cancel.clone()).await.ok()?;
        let mut collected = String::new();
        while let Some(item) = part_stream.next().await {
            if cancel.is_cancelled() {
                return None;
            }
            if let Ok(shale_providers::StreamPart::Text(delta)) = item {
                collected.push_str(&delta);
            }
        }
        Some(collected)
    };

    tokio::time::timeout(timeout, fut).await.ok().flatten()
}

/// Spawns a fire-and-forget background task to refine a new conversation's title
/// after its first completed assistant turn. Never blocks streaming and never
/// overwrites titles manually set via [`AppCommand::RenameConversation`].
pub(super) fn maybe_spawn_background_auto_title(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    first_user: &Message,
    first_assistant: &Message,
) {
    let mode = state.current_preferences().auto_title_mode;
    if mode == AutoTitleMode::Off || state.is_manually_renamed(conversation_id) {
        return;
    }

    let first_user_content = first_user.content.clone();
    let first_assistant_content = first_assistant.content.clone();
    let assistant_message_id = first_assistant.id;

    // Prompts that are already trivially concise (<= 3 words and <= 32 chars) do not
    // need an extra background LLM round-trip on top of the cleaned heuristic title.
    let trimmed_prompt = first_user_content.trim();
    if trimmed_prompt.split_whitespace().count() <= 3 && trimmed_prompt.chars().count() <= 32 {
        return;
    }

    // Only refine conversations whose current title is still default or matches the
    // immediate heuristic title; never overwrite pre-named or forked conversations.
    if let Some(tree) = state.cached_tree_clone(conversation_id) {
        let current = tree.conversation().title.trim();
        let heuristic = derive_conversation_title(&first_user_content);
        let core_auto_title = shale_core::generate_auto_title(&first_user_content);
        let is_auto_eligible = current.is_empty()
            || current.eq_ignore_ascii_case("new chat")
            || current.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE)
            || heuristic.as_deref() == Some(current)
            || current == core_auto_title;
        if !is_auto_eligible {
            return;
        }
    }

    let target_model = match mode {
        AutoTitleMode::Off => return,
        AutoTitleMode::ActiveModel => model_id,
        AutoTitleMode::FastModel => resolve_fast_utility_model(provider, &model_id),
    };

    tokio::spawn(async move {
        // Brief non-blocking settle delay so the UI finishes rendering StreamFinished
        // and any immediate rename/delete/shutdown cancels before issuing an HTTP call.
        tokio::select! {
            _ = state.shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(120)) => {}
        }
        if state.shutdown.is_cancelled()
            || state.is_conversation_deleted(conversation_id)
            || state.is_manually_renamed(conversation_id)
        {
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
            temperature: Some(0.2),
            max_tokens: Some(24),
            ..ModelParams::default()
        };

        let Some(raw) = collect_provider_completion(
            &state,
            provider_id,
            provider,
            &target_model,
            prompt,
            params,
            Duration::from_secs(12),
        )
        .await
        else {
            return;
        };

        let Some(refined_title) = sanitize_llm_title(&raw) else {
            return;
        };

        if state.shutdown.is_cancelled()
            || state.is_conversation_deleted(conversation_id)
            || state.is_manually_renamed(conversation_id)
        {
            return;
        }

        // Store it on the conversation's command lane: a rename or a message deletion that ran
        // while the model was answering is then either fully done or has not started.
        let lane_state = Arc::clone(&state);
        state.enqueue_conversation_task(conversation_id, async move {
            persist_refined_title(
                &lane_state,
                conversation_id,
                refined_title,
                assistant_message_id,
            )
            .await;
        });
    });
}

/// Stores a title refined by a model, unless the user has typed a title (also before the last
/// restart) or deleted the conversation or the answer the title was made from.
pub(super) async fn persist_refined_title(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    title: String,
    source_message_id: MessageId,
) {
    if state.is_manually_renamed(conversation_id) || state.is_conversation_deleted(conversation_id)
    {
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        if store.conversation_title_origin(conversation_id)? == TitleOrigin::User
            || !store.set_automatic_title(conversation_id, &title, source_message_id)?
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
            tracing::debug!("background auto-title dropped: typed title or deleted source message");
        }
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "background auto-title persistence skipped");
        }
        Err(err) => {
            tracing::debug!(error = %err, "background auto-title blocking task failed");
        }
    }
}

pub(super) async fn handle_regenerate_title(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
) {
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
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "regenerate title load panicked");
            return;
        }
    };

    let Some((first_user_id, first_user)) = extracted.0 else {
        state.notify(
            NotificationLevel::Info,
            "Nothing to Title",
            "Send a message first before regenerating the conversation title.",
        );
        return;
    };

    let mode = state.current_preferences().auto_title_mode;
    let target_model = match mode {
        AutoTitleMode::FastModel => resolve_fast_utility_model(provider, &model_id),
        AutoTitleMode::Off | AutoTitleMode::ActiveModel => model_id,
    };

    let user_snippet: String = first_user.chars().take(600).collect();
    let assistant_snippet: String = extracted
        .1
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
        temperature: Some(0.2),
        max_tokens: Some(24),
        ..ModelParams::default()
    };

    let refined_title = collect_provider_completion(
        state,
        provider_id,
        provider,
        &target_model,
        prompt,
        params,
        Duration::from_secs(12),
    )
    .await
    .and_then(|raw| sanitize_llm_title(&raw));
    let (new_title, source_message_id) = match refined_title {
        Some(title) => (title, extracted.1.map_or(first_user_id, |(id, _)| id)),
        None => (
            derive_conversation_title(&first_user)
                .unwrap_or_else(|| FALLBACK_CONVERSATION_TITLE.to_owned()),
            first_user_id,
        ),
    };

    let store = Arc::clone(&state.store);
    let title_for_db = new_title.clone();
    match tokio::task::spawn_blocking(move || {
        // Deletions wait on the same lane, so the source message is still there.
        store.set_automatic_title(conversation_id, &title_for_db, source_message_id)?;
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
