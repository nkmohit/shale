//! Folder instructions and default presets: saving them, and applying a chat's copy.

use std::sync::Arc;

use shale_core::{
    AppPreferences, Conversation, ConversationId, CoreEvent, FolderContext, FolderId,
    FolderSaveOutcome, FolderSettings, ImportedSetupOffer, InstructionLayers, ModelParams,
    NotificationLevel, PresetId, resolve_instructions,
};
use shale_store::{Store, StoreError, StoreResult};

use super::EngineState;

pub(super) async fn handle_save_folder_setup(
    state: &Arc<EngineState>,
    folder_id: FolderId,
    loaded: FolderSettings,
    settings: FolderSettings,
) -> FolderSaveOutcome {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.set_folder_setup(folder_id, &loaded, &settings))
        .await
    {
        Ok(Ok(None)) => {
            state.emit_conversations_loaded().await;
            FolderSaveOutcome::Saved
        }
        Ok(Ok(Some(current))) => FolderSaveOutcome::ChangedMeanwhile { current },
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Save Failed",
                format!("{err}"),
            );
            FolderSaveOutcome::Failed
        }
        Err(err) => {
            tracing::error!(error = %err, "save_folder_setup panicked");
            state.notify(
                NotificationLevel::Error,
                "Folder Save Failed",
                "An internal error occurred. The log has the details.",
            );
            FolderSaveOutcome::Failed
        }
    }
}

pub(super) async fn handle_set_conversation_preset(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    preset_id: Option<PresetId>,
) {
    change_conversation(state, conversation_id, "Preset Not Saved", move |store| {
        store.set_conversation_preset(conversation_id, preset_id)
    })
    .await;
}

pub(super) async fn handle_accept_imported_folder_setup(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    shown: ImportedSetupOffer,
) {
    let accepted = change_conversation(
        state,
        conversation_id,
        "Instructions Not Saved",
        move |store| store.accept_imported_folder_setup(conversation_id, shown),
    )
    .await;
    if accepted == Some(false) {
        // The chat was sent again. The line also names the preset, so windows need the
        // current presets to show what is on offer now.
        state.emit_presets_updated().await;
        state.notify(
            NotificationLevel::Warning,
            "Imported Settings Not Used Yet",
            "The preset or the instructions of this chat changed after they were shown. The \
             line above the message box shows the current ones. Choose \"Use them\" again to \
             use those.",
        );
    }
}

/// Runs `change` on the store and sends the chat to every window. Returns what `change`
/// returned, or `None` if it failed.
async fn change_conversation<T: Send + 'static>(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    error_title: &'static str,
    change: impl FnOnce(&Store) -> StoreResult<T> + Send + 'static,
) -> Option<T> {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let changed = change(&store)?;
        Ok::<_, StoreError>((changed, store.get_conversation(conversation_id)?))
    })
    .await
    {
        Ok(Ok((changed, conversation))) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            Some(changed)
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, error_title, format!("{err}"));
            None
        }
        Err(err) => {
            tracing::error!(error = %err, "changing a conversation panicked");
            None
        }
    }
}

/// Adds what `conversation` has from its folder to the parameters of a turn.
///
/// Turn handlers call this once, before they announce the turn, so moving the chat later does
/// not affect a running reply. The text is only added to this request: it is not stored
/// with the messages, and titles, summaries and other providers never see it.
pub(super) async fn with_folder_setup(
    state: &Arc<EngineState>,
    conversation: &Conversation,
    mut params: ModelParams,
) -> ModelParams {
    let Some(folder) = conversation.active_folder_context() else {
        return params;
    };
    let has_prompt = {
        let prompt = params.system_prompt.as_deref();
        prompt.is_some_and(|prompt| !prompt.trim().is_empty())
    };
    let folder_preset = match conversation.folder_preset_id() {
        // The chat's own prompt wins, so the preset is only read when there is none.
        Some(preset_id) if !has_prompt => {
            let store = Arc::clone(&state.store);
            match tokio::task::spawn_blocking(move || store.get_preset(preset_id)).await {
                Ok(Ok(preset)) => Some(preset),
                // Deleted after this turn was sent. Windows send nothing once they know.
                Ok(Err(StoreError::NotFound { .. })) => None,
                Ok(Err(err)) => {
                    state.notify(
                        NotificationLevel::Error,
                        "Folder Preset Not Used",
                        format!("This reply does not use the prompt of the folder's preset: {err}"),
                    );
                    None
                }
                Err(err) => {
                    tracing::error!(error = %err, "loading a folder preset panicked");
                    None
                }
            }
        }
        _ => None,
    };
    params.system_prompt = resolve_instructions(InstructionLayers {
        chat_prompt: params.system_prompt.as_deref(),
        folder: Some(folder),
        folder_preset: folder_preset.as_ref(),
        preset: None,
    })
    .system_prompt();
    params
}

/// The model a moved chat uses next, or `None` if its preset was deleted.
pub(super) fn model_after_move(
    store: &Store,
    after: &Conversation,
    workspace: &AppPreferences,
) -> StoreResult<Option<String>> {
    let preset = match after.preset_over_workspace().map(|id| store.get_preset(id)) {
        Some(Err(StoreError::NotFound { .. })) => return Ok(None),
        preset => preset.transpose()?,
    };
    let provider = preset.as_ref().and_then(|preset| preset.default_provider);
    let model = preset.and_then(|preset| preset.default_model);
    Ok(Some(format!(
        "{} ({})",
        model.unwrap_or_else(|| workspace.active_model_id.clone()),
        provider.unwrap_or(workspace.active_provider).display_name()
    )))
}

/// Tells the user how a move changes what the chat is told and which model it uses, or
/// `None` if it changes neither. `model` comes from [`model_after_move`].
pub(super) fn folder_move_notice(
    before: &Conversation,
    after: &Conversation,
    model: StoreResult<Option<String>>,
) -> Option<String> {
    let (old, new) = (
        before.active_folder_context(),
        after.active_folder_context(),
    );
    let unchanged = match (old, new) {
        (None, None) => true,
        (Some(old), Some(new)) => old.same_setup(new),
        _ => false,
    };
    if unchanged && before.preset_id == after.preset_id {
        return None;
    }
    let title = &after.title;
    let describe = |context: &FolderContext| {
        let parts = match (&context.instructions, context.preset_id) {
            (Some(_), Some(_)) => "instructions and preset",
            (Some(_), None) => "instructions",
            _ => "preset",
        };
        format!("the {parts} of folder \"{}\"", context.folder_name)
    };
    let mut notice = match (old, new) {
        (_, Some(new)) => format!("\"{title}\" uses {} from its next reply on.", describe(new)),
        (Some(old), None) => format!(
            "\"{title}\" no longer uses {} from its next reply on.",
            describe(old)
        ),
        (None, None) => return None,
    };
    // The next reply can go to another provider, together with the whole history.
    if before.preset_over_workspace() != after.preset_over_workspace() {
        notice.push_str(&match (model, after.preset_over_workspace()) {
            (Ok(Some(model)), Some(_)) => format!(" It then uses {model}."),
            (Ok(Some(model)), None) => {
                format!(" It then uses the model of your other chats, {model}.")
            }
            (Ok(None), _) => {
                " That preset was removed, so nothing is sent until you choose one.".to_owned()
            }
            (Err(err), _) => format!(" Its preset could not be read: {err}."),
        });
    }
    Some(notice)
}
