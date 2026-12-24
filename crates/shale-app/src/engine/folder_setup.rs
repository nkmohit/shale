//! Folder instructions and default presets: saving them, and applying a chat's copy.

use std::sync::Arc;

use shale_core::{
    Conversation, ConversationId, CoreEvent, FolderContext, FolderId, InstructionLayers,
    ModelParams, NotificationLevel, PresetId, resolve_instructions,
};

use super::EngineState;

pub(super) async fn handle_save_folder_setup(
    state: &Arc<EngineState>,
    folder_id: FolderId,
    instructions: Option<String>,
    default_preset_id: Option<PresetId>,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.set_folder_setup(folder_id, instructions.as_deref(), default_preset_id)
    })
    .await
    {
        Ok(Ok(())) => {
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Save Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "save_folder_setup panicked"),
    }
}

pub(super) async fn handle_set_conversation_preset(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    preset_id: Option<PresetId>,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.set_conversation_preset(conversation_id, preset_id)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Preset Not Saved",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "set_conversation_preset panicked"),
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
    let Some(folder) = &conversation.folder_context else {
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
            // A preset that was deleted meanwhile is skipped.
            tokio::task::spawn_blocking(move || store.get_preset(preset_id).ok())
                .await
                .ok()
                .flatten()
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

/// Tells the user how a move changes what the chat is told, or `None` if it does not.
pub(super) fn folder_move_notice(before: &Conversation, after: &Conversation) -> Option<String> {
    let unchanged = match (&before.folder_context, &after.folder_context) {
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
    Some(match (&before.folder_context, &after.folder_context) {
        (_, Some(new)) => format!("\"{title}\" uses {} from its next reply on.", describe(new)),
        (Some(old), None) => format!(
            "\"{title}\" no longer uses {} from its next reply on.",
            describe(old)
        ),
        (None, None) => return None,
    })
}
