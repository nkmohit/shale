use std::sync::Arc;
use std::sync::atomic::Ordering;

use shale_core::{
    AppCommand, ArenaContext, Conversation, ConversationId, CoreEvent, MessageId, ModelBinding,
    NoticeScope, NotificationLevel, RatedReply,
};

use crate::hotkey::HotkeyCommand;

use super::arena::{
    dispatch_stop_arena, dispatch_stop_arena_column, handle_pick_arena_winner,
    handle_retry_arena_column, handle_run_arena,
};
use super::arena_history::{
    handle_delete_arena_session, handle_list_arena_sessions, handle_open_arena_session,
};
use super::attachments::{handle_attach_files, handle_fetch_url_context};
use super::bootstrap::dispatch_sync_window_state;
use super::compaction::{CompactBranchParams, dispatch_compact_branch};
use super::conversations::{
    handle_add_conversation_tag, handle_archive_conversation, handle_bulk_archive_conversations,
    handle_bulk_delete_conversations, handle_bulk_move_conversations_to_folder,
    handle_bulk_pin_conversations, handle_count_conversation_branches, handle_create_conversation,
    handle_create_folder, handle_delete_conversation, handle_delete_folder, handle_delete_message,
    handle_fork_conversation, handle_move_conversation_to_folder, handle_move_folder,
    handle_pin_conversation, handle_remove_conversation_tag, handle_rename_conversation,
    handle_rename_folder, handle_reorder_folders, handle_reveal_message, handle_select_branch_node,
    handle_select_conversation, handle_set_conversation_selection, handle_switch_branch,
};
use super::costs::handle_update_monthly_budget;
use super::database_backup::{
    handle_attachment_blob_gc, handle_backup_database, handle_cancel_database_restore,
    handle_compact_database, handle_prepare_database_restore,
};
use super::drafts::{SendOutcome, end_send};
use super::folder_setup::{handle_accept_imported_folder_setup, handle_save_folder_setup};
use super::import_export::{
    ExportDestination, dispatch_bulk_export_conversations, dispatch_check_save_destination,
    dispatch_export_artifact, dispatch_export_conversation, dispatch_export_usage_csv,
    dispatch_save_image, handle_count_html_export_redactions, handle_import_auto,
    handle_import_chatgpt, handle_import_default_external_config, handle_import_external_config,
};
use super::knowledge::{
    IndexRunKind, dispatch_cancel_knowledge_index, enqueue_add_knowledge_folder,
    enqueue_knowledge_index, handle_acknowledge_knowledge_disclosure, handle_list_indexed_files,
    handle_remove_knowledge_folder, handle_search_knowledge_preview,
    handle_set_conversation_knowledge_folder, handle_test_knowledge_embeddings,
    handle_toggle_knowledge_folder,
};
use super::knowledge_open::{handle_open_knowledge_source, handle_reveal_knowledge_source};
use super::library::{LibraryTransfer, dispatch_library_transfer};
use super::local_models::{
    dispatch_delete_local_model, dispatch_list_local_models, dispatch_pull_local_model,
    stop_local_model_pull,
};
use super::local_runtime::handle_unload_local_models;
use super::mcp::{
    dispatch_approve_tool_call, dispatch_deny_tool_call, dispatch_respond_to_elicitation,
    dispatch_revoke_server_always_allow, dispatch_set_tool_always_allow,
    dispatch_sign_in_mcp_server, handle_delete_mcp_server, handle_save_mcp_server,
    handle_set_mcp_oauth_client_id, handle_set_mcp_server_enabled, handle_set_mcp_servers_paused,
    handle_sign_out_mcp_server,
};
use super::mcp_context::{
    handle_complete_mcp_argument, handle_get_mcp_prompt, handle_read_mcp_resource,
};
use super::models::{handle_discover_local_runtimes, handle_refresh_models};
use super::notices::{asking_window, with_notice_scope};
use super::open_target::{
    handle_cancel_mcp_install, handle_claim_mcp_install, handle_confirm_mcp_install,
    handle_import_file, handle_open_url, handle_window_closed_mcp_installs,
};
use super::preferences::{handle_save_preference_changes, reject_change_based_on_defaults};
use super::providers::{
    handle_delete_api_key, handle_delete_provider_config, handle_install_provider_preset,
    handle_save_api_key, handle_save_provider_config,
};
use super::quick_ask::{
    PromoteQuickAskRequest, QuickAskStreamRequest, dispatch_cancel_quick_ask,
    dispatch_run_quick_ask, handle_promote_quick_ask,
};
use super::ratings::handle_rate_reply;
use super::request_snapshots::dispatch_load_message_request;
use super::resume::{ContinueReplyParams, handle_continue_reply};
use super::scheduler::{BackgroundTaskKey, LaneKey};
use super::settings::{
    cancel_update_download, dispatch_download_verified_update, dispatch_hotkey_command,
    handle_acknowledge_startup_notice, handle_check_for_updates, handle_delete_preset,
    handle_delete_prompt_template, handle_import_prompt_templates, handle_import_zed_theme,
    handle_record_prompt_template_use, handle_restore_builtin_prompt_templates,
    handle_reveal_verified_update, handle_save_preferences_snapshot, handle_save_preset,
    handle_save_prompt_template, handle_save_voice_settings, handle_select_preset,
    handle_set_provider_price,
};
use super::streaming::dispatch_stop_generation;
use super::sync::{dispatch_sync_now, handle_disable_sync, handle_enable_sync};
use super::titles::dispatch_regenerate_title;
use super::turns::{
    EditAndBranchParams, RegenerateParams, SendMessageParams, handle_edit_and_branch,
    handle_regenerate, handle_send_message,
};
use super::voice::{
    dispatch_cancel_dictation, dispatch_list_audio_models, dispatch_read_aloud,
    dispatch_start_dictation, dispatch_stop_dictation, dispatch_stop_read_aloud,
};
use super::web_tools::handle_set_web_search_key;
use super::{EngineState, WindowCommand};

/// Dispatches an [`AppCommand`] without ever awaiting I/O inside `run_engine_loop`.
///
/// Urgent control commands (`StopGeneration`, `StopArena`, `StopArenaColumn`, `ApproveToolCall`,
/// `DenyToolCall`, `CancelKnowledgeIndex`, `RespondToElicitation`, `SearchConversations`) complete synchronously in microseconds; all SQLite,
/// keychain, filesystem, and MCP lifecycle commands run off-loop in keyed FIFO lanes.
pub(super) fn dispatch_command(state: &Arc<EngineState>, window_cmd: WindowCommand) {
    let WindowCommand {
        window_id,
        command: cmd,
    } = window_cmd;
    let selection = if cmd.supersedes_selection() {
        state.begin_selection(window_id)
    } else {
        state.current_selection(window_id)
    };
    match cmd {
        AppCommand::SendMessage {
            conversation_id,
            parent_id,
            content,
            attachments,
            provider_id,
            provider,
            model_id,
            params,
            use_knowledge,
            preset_id,
        } => {
            let send_id = state.begin_send(Some(conversation_id), &content, &attachments);
            let tool_scope = state.request_tool_scope(preset_id);
            let s = Arc::clone(state);
            state.enqueue_reply_task(conversation_id, async move {
                handle_send_message(
                    &s,
                    SendMessageParams {
                        send_id,
                        conversation_id,
                        parent_id,
                        content,
                        attachments,
                        provider_id,
                        provider,
                        model_id,
                        params,
                        use_knowledge,
                        tool_scope,
                    },
                )
                .await;
            });
        }
        AppCommand::EditAndBranch {
            conversation_id,
            target_message_id,
            new_content,
            attachments,
            provider_id,
            provider,
            model_id,
            params,
            use_knowledge,
            preset_id,
        } => {
            let tool_scope = state.request_tool_scope(preset_id);
            let s = Arc::clone(state);
            state.enqueue_reply_task(conversation_id, async move {
                handle_edit_and_branch(
                    &s,
                    EditAndBranchParams {
                        conversation_id,
                        target_message_id,
                        new_content,
                        attachments,
                        provider_id,
                        provider,
                        model_id,
                        params,
                        use_knowledge,
                        tool_scope,
                    },
                )
                .await;
            });
        }
        AppCommand::Regenerate {
            conversation_id,
            assistant_message_id,
            provider_id,
            provider,
            model_id,
            params,
            use_knowledge,
            preset_id,
        } => {
            let tool_scope = state.request_tool_scope(preset_id);
            let s = Arc::clone(state);
            state.enqueue_reply_task(conversation_id, async move {
                handle_regenerate(
                    &s,
                    RegenerateParams {
                        conversation_id,
                        assistant_message_id,
                        provider_id,
                        provider,
                        model_id,
                        params,
                        use_knowledge,
                        tool_scope,
                    },
                )
                .await;
            });
        }
        AppCommand::ContinueReply {
            conversation_id,
            assistant_message_id,
            provider_id,
            params,
            use_knowledge,
            preset_id,
        } => {
            let tool_scope = state.request_tool_scope(preset_id);
            let s = Arc::clone(state);
            state.enqueue_reply_task(conversation_id, async move {
                handle_continue_reply(
                    &s,
                    ContinueReplyParams {
                        conversation_id,
                        assistant_message_id,
                        provider_id,
                        params,
                        use_knowledge,
                        tool_scope,
                    },
                )
                .await;
            });
        }
        AppCommand::StopGeneration {
            conversation_id,
            message_id,
        } => {
            dispatch_stop_generation(state, conversation_id, message_id);
        }
        AppCommand::StopArena { session_id } => {
            dispatch_stop_arena(state, session_id);
        }
        AppCommand::RunArena {
            window_id,
            prompt,
            targets,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(
                LaneKey::Arena,
                with_notice_scope(NoticeScope::Window(window_id), async move {
                    handle_run_arena(&s, window_id, prompt, targets, None, &[]).await;
                }),
            );
        }
        AppCommand::RunArenaFromConversation {
            window_id,
            conversation_id,
            leaf_id,
            prompt,
            targets,
            use_knowledge,
            may_leave_device,
        } => {
            let context = ArenaContext {
                conversation_id,
                leaf_id,
                user_message_id: MessageId::new(),
                use_knowledge,
            };
            let s = Arc::clone(state);
            state.enqueue_lane(
                LaneKey::Arena,
                with_notice_scope(NoticeScope::Window(window_id), async move {
                    handle_run_arena(
                        &s,
                        window_id,
                        prompt,
                        targets,
                        Some(context),
                        &may_leave_device,
                    )
                    .await;
                }),
            );
        }
        AppCommand::StopArenaColumn {
            session_id,
            column_index,
        } => {
            dispatch_stop_arena_column(state, session_id, column_index);
        }
        AppCommand::RetryArenaColumn {
            window_id,
            session_id,
            column_index,
            target,
            may_leave_device,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(
                LaneKey::Arena,
                with_notice_scope(NoticeScope::Window(window_id), async move {
                    handle_retry_arena_column(
                        &s,
                        window_id,
                        session_id,
                        column_index,
                        target,
                        may_leave_device,
                    )
                    .await;
                }),
            );
        }
        AppCommand::PickArenaWinner {
            session_id,
            column_index,
            blind,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Arena, async move {
                handle_pick_arena_winner(&s, session_id, column_index, blind).await;
            });
        }
        AppCommand::ListArenaSessions { window_id, limit } => {
            let s = Arc::clone(state);
            state.enqueue_lane(
                LaneKey::Arena,
                with_notice_scope(NoticeScope::Window(window_id), async move {
                    handle_list_arena_sessions(&s, window_id, limit).await;
                }),
            );
        }
        AppCommand::OpenArenaSession {
            window_id,
            session_id,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(
                LaneKey::Arena,
                with_notice_scope(NoticeScope::Window(window_id), async move {
                    handle_open_arena_session(&s, window_id, session_id).await;
                }),
            );
        }
        AppCommand::DeleteArenaSession { session_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Arena, async move {
                handle_delete_arena_session(&s, session_id).await;
            });
        }
        AppCommand::LoadArenaLeaderboard => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Arena, async move {
                s.emit_arena_leaderboard().await;
            });
        }
        AppCommand::RateReply { reply, rating } => {
            state.rating_queue.push(reply, rating);
            let s = Arc::clone(state);
            match reply {
                RatedReply::Message {
                    conversation_id, ..
                } => state.enqueue_lane(
                    LaneKey::Conversation(conversation_id),
                    with_notice_scope(NoticeScope::Conversation(conversation_id), async move {
                        handle_rate_reply(&s, reply).await;
                    }),
                ),
                RatedReply::ArenaColumn { .. } => state.enqueue_lane(LaneKey::Arena, async move {
                    handle_rate_reply(&s, reply).await;
                }),
            }
        }
        AppCommand::RunQuickAsk {
            window_id,
            request_id,
            prompt,
            provider_id,
            provider,
            model_id,
            params,
        } => {
            dispatch_run_quick_ask(
                state,
                QuickAskStreamRequest {
                    window_id,
                    request_id,
                    prompt,
                    provider_id,
                    provider,
                    model_id,
                    params,
                },
            );
        }
        AppCommand::CancelQuickAsk {
            window_id,
            request_id,
        } => {
            dispatch_cancel_quick_ask(state, window_id, request_id);
        }
        AppCommand::PromoteQuickAsk {
            window_id: asking_id,
            conversation_id,
            prompt,
            response,
            reasoning,
            response_status,
            unsent_draft,
            provider_id,
            provider,
            model_id,
            model_chosen,
            preset_id,
            params,
            usage,
            latency,
            pricing,
        } => {
            // Stop this window's in-flight ephemeral Quick Ask stream before promoting to a persisted thread.
            // Arena's "Continue →" reuses PromoteQuickAsk; Arena and Quick Ask modes are mutually exclusive
            // within a window, but another window may still be waiting for its own answer.
            dispatch_cancel_quick_ask(state, asking_id, None);
            let conv_id = conversation_id.unwrap_or_else(ConversationId::new);
            let tool_scope = state.request_tool_scope(preset_id);
            let s = Arc::clone(state);
            let promote = async move {
                handle_promote_quick_ask(
                    &s,
                    PromoteQuickAskRequest {
                        // `None` for the primary window, unlike the command's own field.
                        window_id: selection.window_id,
                        conversation_id: conv_id,
                        prompt,
                        response,
                        reasoning,
                        response_status,
                        unsent_draft,
                        preset_id: preset_id.id(),
                        model: ModelBinding {
                            provider_id,
                            provider,
                            model_id,
                            endpoint: None,
                            scanned_url: None,
                            chosen_by_user: model_chosen,
                        },
                        params,
                        usage,
                        latency,
                        pricing,
                        tool_scope,
                    },
                )
                .await;
            };
            state.enqueue_conversation_task(
                conv_id,
                with_notice_scope(NoticeScope::Window(asking_id), promote),
            );
        }
        AppCommand::SearchConversations {
            window_id,
            request_seq,
            query,
            limit,
            role,
            has_code,
            sort,
            group_by_conversation,
            offset,
            archived,
            tag,
            folder_id,
        } => {
            state.enqueue_search(
                window_id,
                request_seq,
                query,
                limit,
                shale_core::SearchOptions {
                    role,
                    has_code,
                    sort,
                    group_by_conversation,
                    offset,
                    conversation_id: None,
                    archived,
                    tag,
                    folder_id,
                },
            );
        }
        AppCommand::SearchConversationHits {
            window_id,
            request_seq,
            group_seq,
            query,
            conversation_id,
            limit,
            offset,
            role,
            has_code,
            sort,
            archived,
            tag,
            folder_id,
        } => {
            state.enqueue_search_group(
                window_id,
                request_seq,
                group_seq,
                query,
                limit,
                shale_core::SearchOptions {
                    role,
                    has_code,
                    sort,
                    group_by_conversation: false,
                    offset,
                    conversation_id: Some(conversation_id),
                    archived,
                    tag,
                    folder_id,
                },
            );
        }
        command @ (AppCommand::SaveComposerDraft { .. }
        | AppCommand::LoadComposerDraft { .. }
        | AppCommand::AddDraftAttachment { .. }) => {
            state.queue_draft_command(command);
            state.spawn_draft_worker();
        }
        AppCommand::SelectConversation { conversation_id } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(
                conversation_id,
                with_notice_scope(asking_window(window_id), async move {
                    handle_select_conversation(&s, conversation_id, selection).await;
                }),
            );
        }
        AppCommand::CreateConversation {
            title,
            folder_id,
            preset_id,
            request_id,
        } => {
            let mut conv = Conversation::new(
                title
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "New Chat".into()),
            );
            conv.folder_id = folder_id;
            conv.preset_id = preset_id;
            let cid = conv.id;
            let s = Arc::clone(state);
            state.enqueue_conversation_task(cid, async move {
                handle_create_conversation(&s, window_id, conv, request_id).await;
            });
        }
        AppCommand::SetConversationSelection {
            conversation_id,
            preset_id,
            model,
            params,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_set_conversation_selection(&s, conversation_id, preset_id, model, params)
                    .await;
            });
        }
        AppCommand::StartConversation {
            request_id,
            conversation_id,
            title,
            folder_id,
            selection,
            preset_id,
            content,
            attachments,
            provider_id,
            provider,
            model_id,
            params,
            use_knowledge,
            knowledge_overrides,
        } => {
            let mut conv = Conversation::new(
                title
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "New Chat".into()),
            );
            conv.id = conversation_id;
            conv.folder_id = folder_id;
            conv.preset_id = preset_id.id();
            // Set now, so that a later change of the default does not reach this chat.
            if let Some((model, params)) = selection.clone() {
                conv.model_binding = Some(model);
                conv.model_params = Some(params);
            }
            let tool_scope = state.request_tool_scope(preset_id);
            // A draft of a chat that does not exist yet would not be stored.
            let send_id = state.begin_send(None, &content, &attachments);
            let s = Arc::clone(state);
            let start = async move {
                // After a failure the window gives the text back to the user, so a second try
                // here could save a message that the user then sends again.
                if !handle_create_conversation(&s, window_id, conv, request_id).await {
                    // Not while quitting: the window is gone, so the draft keeps the message.
                    if !s.shutdown.is_cancelled() {
                        end_send(&s, send_id, conversation_id, SendOutcome::KeptByWindow).await;
                    }
                    return;
                }
                for (folder_id, enabled) in knowledge_overrides {
                    handle_set_conversation_knowledge_folder(
                        &s,
                        conversation_id,
                        folder_id,
                        Some(enabled),
                    )
                    .await;
                }
                // A picture, or a draft written for another model.
                let goes_on_with = selection.filter(|(model, _)| {
                    (model.provider_id, model.provider, &model.model_id)
                        != (provider_id, provider, &model_id)
                });
                handle_send_message(
                    &s,
                    SendMessageParams {
                        send_id,
                        conversation_id,
                        parent_id: None,
                        content,
                        attachments,
                        provider_id,
                        provider,
                        model_id,
                        params,
                        use_knowledge,
                        tool_scope,
                    },
                )
                .await;
                if let Some((model, params)) = goes_on_with {
                    let preset_id = preset_id.id();
                    handle_set_conversation_selection(
                        &s,
                        conversation_id,
                        preset_id,
                        model,
                        params,
                    )
                    .await;
                }
            };
            state.enqueue_conversation_task(
                conversation_id,
                with_notice_scope(NoticeScope::Conversation(conversation_id), start),
            );
        }
        AppCommand::RenameConversation {
            conversation_id,
            title,
        } => {
            // The user's own title is newer than a regeneration that is still running.
            state.cancel_background_task(BackgroundTaskKey::RegenerateTitle(conversation_id));
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_rename_conversation(&s, conversation_id, title).await;
            });
        }
        AppCommand::DeleteConversation { conversation_id } => {
            state.discard_compaction(conversation_id);
            state.cancel_background_task(BackgroundTaskKey::RegenerateTitle(conversation_id));
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_delete_conversation(&s, conversation_id).await;
            });
        }
        AppCommand::CountConversationBranches { conversation_id } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_count_conversation_branches(&s, conversation_id).await;
            });
        }
        AppCommand::PinConversation {
            conversation_id,
            pinned,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_pin_conversation(&s, conversation_id, pinned).await;
            });
        }
        AppCommand::ArchiveConversation {
            conversation_id,
            archived,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_archive_conversation(&s, conversation_id, archived).await;
            });
        }
        AppCommand::AddConversationTag {
            conversation_id,
            tag,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_add_conversation_tag(&s, conversation_id, tag).await;
            });
        }
        AppCommand::RemoveConversationTag {
            conversation_id,
            tag,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_remove_conversation_tag(&s, conversation_id, tag).await;
            });
        }
        AppCommand::BulkMoveConversationsToFolder {
            conversation_ids,
            folder_id,
        } => {
            let conversation_ids = sorted_unique_conversation_ids(conversation_ids);
            let s = Arc::clone(state);
            state.enqueue_folders_with_conversations(conversation_ids, move |ids| async move {
                handle_bulk_move_conversations_to_folder(&s, ids, folder_id).await;
            });
        }
        AppCommand::BulkPinConversations {
            conversation_ids,
            pinned,
        } => {
            let conversation_ids = sorted_unique_conversation_ids(conversation_ids);
            let s = Arc::clone(state);
            state.enqueue_folders_with_conversations(conversation_ids, move |ids| async move {
                handle_bulk_pin_conversations(&s, ids, pinned).await;
            });
        }
        AppCommand::BulkArchiveConversations {
            conversation_ids,
            archived,
        } => {
            let conversation_ids = sorted_unique_conversation_ids(conversation_ids);
            let s = Arc::clone(state);
            state.enqueue_folders_with_conversations(conversation_ids, move |ids| async move {
                handle_bulk_archive_conversations(&s, ids, archived).await;
            });
        }
        AppCommand::BulkDeleteConversations { conversation_ids } => {
            let conversation_ids = sorted_unique_conversation_ids(conversation_ids);
            for &id in &conversation_ids {
                state.discard_compaction(id);
                state.cancel_background_task(BackgroundTaskKey::RegenerateTitle(id));
            }
            let s = Arc::clone(state);
            state.enqueue_folders_with_conversations(conversation_ids, move |ids| async move {
                handle_bulk_delete_conversations(&s, ids).await;
            });
        }
        AppCommand::BulkExportConversations {
            conversation_ids,
            format,
        } => {
            dispatch_bulk_export_conversations(state, conversation_ids, format);
        }
        AppCommand::CreateFolder { name } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                handle_create_folder(&s, name).await;
            });
        }
        AppCommand::RenameFolder { folder_id, name } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                handle_rename_folder(&s, folder_id, name).await;
            });
        }
        AppCommand::ReorderFolders { ordered_ids } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                handle_reorder_folders(&s, ordered_ids).await;
            });
        }
        AppCommand::MoveFolder {
            folder_id,
            parent_id,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                handle_move_folder(&s, folder_id, parent_id).await;
            });
        }
        AppCommand::SaveFolderSetup {
            window_id,
            request_id,
            folder_id,
            loaded,
            settings,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                let outcome = handle_save_folder_setup(&s, folder_id, loaded, settings).await;
                s.emit(CoreEvent::FolderSaveFinished {
                    window_id,
                    request_id,
                    outcome,
                });
            });
        }
        AppCommand::AcceptImportedFolderSetup {
            conversation_id,
            shown,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_accept_imported_folder_setup(&s, conversation_id, shown).await;
            });
        }
        AppCommand::DeleteFolder { folder_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                handle_delete_folder(&s, folder_id).await;
            });
        }
        AppCommand::MoveConversationToFolder {
            conversation_id,
            folder_id,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_move_conversation_to_folder(&s, conversation_id, folder_id).await;
            });
        }
        AppCommand::SwitchBranch {
            conversation_id,
            message_id,
            delta,
        } => {
            let s = Arc::clone(state);
            state.enqueue_branch_switch_task(conversation_id, async move {
                handle_switch_branch(&s, conversation_id, message_id, delta).await;
            });
        }
        AppCommand::SelectBranchNode {
            conversation_id,
            message_id,
        } => {
            let s = Arc::clone(state);
            state.enqueue_branch_switch_task(conversation_id, async move {
                handle_select_branch_node(&s, conversation_id, message_id).await;
            });
        }
        AppCommand::RevealMessage {
            conversation_id,
            message_id,
        } => {
            let s = Arc::clone(state);
            state.enqueue_branch_switch_task(conversation_id, async move {
                handle_reveal_message(&s, conversation_id, message_id, selection).await;
            });
        }
        AppCommand::DeleteMessage {
            conversation_id,
            message_id,
        } => {
            state.announce_message_deletion(conversation_id, message_id);
            let s = Arc::clone(state);
            state.enqueue_branch_switch_task(conversation_id, async move {
                handle_delete_message(&s, conversation_id, message_id).await;
            });
        }
        AppCommand::ForkConversation {
            conversation_id,
            pivot_message_id,
            new_title,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_fork_conversation(
                    &s,
                    window_id,
                    conversation_id,
                    pivot_message_id,
                    new_title,
                )
                .await;
            });
        }
        AppCommand::ApproveToolCall {
            conversation_id,
            message_id,
            tool_call_id,
            always_allow,
            shown_definition,
        } => {
            dispatch_approve_tool_call(
                state,
                conversation_id,
                message_id,
                tool_call_id,
                always_allow,
                shown_definition,
            );
        }
        AppCommand::DenyToolCall {
            conversation_id,
            message_id,
            tool_call_id,
            reason,
        } => {
            dispatch_deny_tool_call(state, conversation_id, message_id, tool_call_id, reason);
        }
        AppCommand::RespondToElicitation {
            elicitation_id,
            response,
        } => {
            dispatch_respond_to_elicitation(state, elicitation_id, response);
        }
        AppCommand::ElicitationShown { elicitation_id } => {
            state.mcp.elicitations().mark_shown(elicitation_id);
        }
        AppCommand::SetToolAlwaysAllow {
            server_id,
            tool_name,
            allowed,
            shown_definition,
        } => {
            dispatch_set_tool_always_allow(state, server_id, tool_name, allowed, shown_definition);
        }
        AppCommand::RevokeServerAlwaysAllow { server_id } => {
            dispatch_revoke_server_always_allow(state, server_id);
        }
        AppCommand::RefreshModels {
            provider_id,
            provider,
        } => {
            let key = BackgroundTaskKey::RefreshModels {
                provider_id,
                provider,
            };
            let s = Arc::clone(state);
            if !state.try_spawn_background_task(key, move |cancel| async move {
                handle_refresh_models(&s, provider_id, provider, cancel).await;
            }) {
                tracing::debug!(
                    ?provider_id,
                    ?provider,
                    "deduplicated in-flight RefreshModels request"
                );
            }
        }
        AppCommand::UnloadLocalModels {
            provider_id,
            provider,
            model_id,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                tokio::select! {
                    _ = s.shutdown.cancelled() => {}
                    () = handle_unload_local_models(&s, provider_id, provider, model_id) => {}
                }
            });
        }
        AppCommand::ListLocalModels { provider_id } => {
            dispatch_list_local_models(state, provider_id);
        }
        AppCommand::PullLocalModel {
            provider_id,
            base_url,
            model,
        } => {
            dispatch_pull_local_model(state, provider_id, base_url, model);
        }
        AppCommand::StopLocalModelPull { provider_id } => {
            stop_local_model_pull(state, provider_id);
        }
        AppCommand::DeleteLocalModel {
            provider_id,
            base_url,
            model,
        } => {
            dispatch_delete_local_model(state, provider_id, base_url, model);
        }
        AppCommand::SaveProviderConfig { config } => {
            let s = Arc::clone(state);
            let new_key_is_being_saved = state.key_saves.contains(&config.keychain_account);
            state.enqueue_lane(LaneKey::Providers, async move {
                handle_save_provider_config(&s, config, new_key_is_being_saved).await;
            });
        }
        AppCommand::DeleteProviderConfig { provider_id } => {
            stop_local_model_pull(state, provider_id);
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Providers, async move {
                handle_delete_provider_config(&s, provider_id).await;
            });
        }
        AppCommand::InstallProviderPreset { preset_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Providers, async move {
                handle_install_provider_preset(&s, preset_id).await;
            });
        }
        AppCommand::SaveApiKey {
            provider_id,
            provider,
            account,
            api_key,
        } => {
            let s = Arc::clone(state);
            // Marked here, because commands are dispatched in the order they were sent.
            let saving = state.key_saves.begin(&account);
            state.enqueue_lane(LaneKey::Secrets, async move {
                handle_save_api_key(&s, provider_id, provider, account, api_key, saving).await;
            });
        }
        AppCommand::DeleteApiKey {
            provider_id,
            provider,
            account,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Secrets, async move {
                handle_delete_api_key(&s, provider_id, provider, account).await;
            });
        }
        AppCommand::ExportConversation {
            conversation_id,
            format,
            destination_path,
        } => dispatch_export_conversation(
            state,
            conversation_id,
            format,
            ExportDestination::Requested(destination_path),
        ),
        AppCommand::CheckSaveDestination {
            window_id,
            request_id,
            destination,
        } => dispatch_check_save_destination(state, window_id, request_id, destination),
        AppCommand::ExportConversationToConfirmedPath {
            window_id,
            conversation_id,
            format,
            destination,
            permission,
        } => dispatch_export_conversation(
            state,
            conversation_id,
            format,
            ExportDestination::Picked {
                path: destination,
                permission,
                window_id,
            },
        ),
        AppCommand::CountHtmlExportRedactions {
            conversation_id,
            options,
        } => {
            let s = Arc::clone(state);
            // A repeated request while the same count is running gets the same answer.
            state.try_spawn_background_task(
                BackgroundTaskKey::CountHtmlExportRedactions(conversation_id, options),
                move |cancel| async move {
                    handle_count_html_export_redactions(&s, conversation_id, options, cancel).await;
                },
            );
        }
        AppCommand::ExportLibrary {
            window_id,
            destination,
            permission,
        } => dispatch_library_transfer(
            state,
            window_id,
            LibraryTransfer::Export {
                destination,
                permission,
            },
        ),
        AppCommand::PreviewLibraryImport { window_id, source } => {
            dispatch_library_transfer(state, window_id, LibraryTransfer::Preview { source });
        }
        AppCommand::ImportLibrary {
            window_id,
            source,
            file,
            choices,
        } => dispatch_library_transfer(
            state,
            window_id,
            LibraryTransfer::Import {
                source,
                file,
                choices,
            },
        ),
        AppCommand::StopLibraryTransfer => {
            state.stop_background_task(BackgroundTaskKey::LibraryTransfer);
        }
        AppCommand::ExportArtifact { filename, content } => {
            dispatch_export_artifact(state, filename, content);
        }
        AppCommand::PreviewArtifact {
            revision,
            allow_scripts,
        } => {
            super::artifact_preview::dispatch_preview_artifact(state, revision, allow_scripts);
        }
        AppCommand::SaveImage { attachment } => {
            dispatch_save_image(state, attachment);
        }
        AppCommand::LoadAttachmentBlob { sha256 } => {
            let s = Arc::clone(state);
            let store = Arc::clone(&state.store);
            tokio::spawn(async move {
                let sha256_on_panic = sha256.clone();
                let loaded = tokio::task::spawn_blocking(move || {
                    let result = store.get_attachment_blob(&sha256);
                    (sha256, result)
                })
                .await;
                match loaded {
                    Ok((sha256, Ok(blob))) => {
                        s.emit(CoreEvent::AttachmentBlobLoaded {
                            sha256,
                            data_base64: blob
                                .map(|(_mime, bytes)| shale_core::encode_base64(&bytes)),
                        });
                    }
                    Ok((sha256, Err(err))) => {
                        tracing::warn!(error = %err, "failed to load attachment blob");
                        s.emit(CoreEvent::AttachmentBlobLoaded {
                            sha256,
                            data_base64: None,
                        });
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "attachment blob load task panicked");
                        s.emit(CoreEvent::AttachmentBlobLoaded {
                            sha256: sha256_on_panic,
                            data_base64: None,
                        });
                    }
                }
            });
        }
        AppCommand::BackupDatabase => {
            let s = Arc::clone(state);
            if !state
                .try_spawn_background_task(BackgroundTaskKey::BackupDatabase, move |_| async move {
                    handle_backup_database(&s).await
                })
            {
                state.notify(
                    NotificationLevel::Info,
                    "Backup In Progress",
                    "A backup is already being written.",
                );
            }
        }
        command @ (AppCommand::PrepareDatabaseRestore { .. }
        | AppCommand::CancelDatabaseRestore) => {
            let s = Arc::clone(state);
            if !state.try_spawn_background_task(
                BackgroundTaskKey::DatabaseRestore,
                move |_| async move {
                    if let AppCommand::PrepareDatabaseRestore { source_path } = command {
                        handle_prepare_database_restore(&s, source_path).await;
                    } else {
                        handle_cancel_database_restore(&s).await;
                    }
                },
            ) {
                state.notify(
                    NotificationLevel::Info,
                    "Restore In Progress",
                    "A backup is still being checked. Try again in a moment.",
                );
            }
        }
        AppCommand::CompactDatabase => {
            let s = Arc::clone(state);
            if !state.try_spawn_background_task_with_release(
                BackgroundTaskKey::CompactDatabase,
                move |cancel, release| async move {
                    handle_compact_database(&s, cancel, release).await;
                },
            ) {
                state.notify(
                    NotificationLevel::Info,
                    "Compaction In Progress",
                    "Database compaction is already running.",
                );
            }
        }
        AppCommand::CancelDatabaseCompaction => {
            state.stop_background_task(BackgroundTaskKey::CompactDatabase);
        }
        AppCommand::RunAttachmentBlobGc => {
            let s = Arc::clone(state);
            if !state.try_spawn_background_task_with_release(
                BackgroundTaskKey::AttachmentBlobMaintenance,
                move |_cancel, release| async move {
                    handle_attachment_blob_gc(&s, release).await;
                },
            ) {
                state.notify(
                    NotificationLevel::Info,
                    "Attachment Check In Progress",
                    "Attachment blob maintenance is already running.",
                );
            }
        }
        AppCommand::ExportUsageCsv { period } => dispatch_export_usage_csv(state, period),
        AppCommand::ImportChatGpt { source_path } => {
            let s = Arc::clone(state);
            if !state.try_spawn_background_task(
                BackgroundTaskKey::ImportChatGpt,
                move |cancel| async move {
                    handle_import_chatgpt(&s, source_path, cancel).await;
                },
            ) {
                state.notify(
                    NotificationLevel::Info,
                    "ChatGPT Import In Progress",
                    "A ChatGPT import is already running.",
                );
            }
        }
        AppCommand::ImportAuto {
            source_path,
            expected_file,
        } => {
            let s = Arc::clone(state);
            if !state.try_spawn_background_task(
                BackgroundTaskKey::ImportAuto,
                move |cancel| async move {
                    handle_import_auto(&s, source_path, expected_file, cancel).await;
                },
            ) {
                state.notify(
                    NotificationLevel::Info,
                    "Import In Progress",
                    "An import is already running.",
                );
            }
        }
        AppCommand::ImportExternalConfig {
            source_path,
            expected_file,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_import_external_config(&s, source_path, expected_file).await;
            });
        }
        AppCommand::ImportDefaultExternalConfig { app } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_import_default_external_config(&s, app, |name| std::env::var_os(name)).await;
            });
        }
        AppCommand::DiscoverLocalRuntimes => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_discover_local_runtimes(&s).await;
            });
        }
        AppCommand::AddKnowledgeFolder { path } => {
            enqueue_add_knowledge_folder(state, path);
        }
        AppCommand::RemoveKnowledgeFolder { folder_id } => {
            // No message sent from now on may search the folder, which is already gone
            // from the interface, although its rows are deleted a little later.
            state.exclude_knowledge_folder_being_removed(&folder_id);
            // Stop indexing a folder that is going away before queueing its removal.
            state.cancel_knowledge_index(&folder_id);
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::KnowledgeFolders, async move {
                handle_remove_knowledge_folder(&s, folder_id).await;
            });
        }
        AppCommand::ToggleKnowledgeFolder { folder_id, enabled } => {
            let index_stopped = !enabled && state.cancel_knowledge_index(&folder_id);
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::KnowledgeFolders, async move {
                handle_toggle_knowledge_folder(&s, folder_id, enabled, index_stopped).await;
            });
        }
        AppCommand::SetConversationKnowledgeFolder {
            conversation_id,
            folder_id,
            enabled,
        } => {
            // On the conversation lane so a message sent right after the change
            // retrieves with the new selection.
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_set_conversation_knowledge_folder(&s, conversation_id, folder_id, enabled)
                    .await;
            });
        }
        AppCommand::AcknowledgeKnowledgeDisclosure => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_acknowledge_knowledge_disclosure(&s).await;
            });
        }
        AppCommand::ReindexKnowledgeFolder { folder_id } => {
            enqueue_knowledge_index(state, folder_id, IndexRunKind::Requested);
        }
        AppCommand::IndexKnowledgeFolderAsIs { folder_id } => {
            enqueue_knowledge_index(state, folder_id, IndexRunKind::AsIs);
        }
        AppCommand::CancelKnowledgeIndex { folder_id } => {
            dispatch_cancel_knowledge_index(state, &folder_id);
        }
        AppCommand::OpenKnowledgeSource {
            folder_id,
            relative_path,
            line,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(with_notice_scope(asking_window(window_id), async move {
                handle_open_knowledge_source(&s, folder_id, relative_path, line).await;
            }));
        }
        AppCommand::RevealKnowledgeSource {
            folder_id,
            relative_path,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(with_notice_scope(asking_window(window_id), async move {
                handle_reveal_knowledge_source(&s, folder_id, relative_path).await;
            }));
        }
        AppCommand::TestKnowledgeEmbeddings { config } => {
            // Not in the KnowledgeIndex lane: a long reindex must not delay the result.
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_test_knowledge_embeddings(&s, config).await;
            });
        }
        AppCommand::AttachFiles { target, paths } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_attach_files(&s, target, paths).await;
            });
        }
        AppCommand::FetchUrlContext { window_id, url } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_fetch_url_context(&s, window_id, url).await;
            });
        }
        AppCommand::SearchKnowledgePreview {
            query,
            folder_ids,
            limit,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_search_knowledge_preview(&s, query, folder_ids, limit).await;
            });
        }
        AppCommand::ListIndexedFiles { query, limit } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_list_indexed_files(&s, query, limit).await;
            });
        }
        AppCommand::CheckForUpdates => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_check_for_updates(&s).await;
            });
        }
        AppCommand::DownloadVerifiedUpdate {
            version,
            asset_name,
            asset_url,
            expected_sha256,
        } => {
            dispatch_download_verified_update(
                state,
                version,
                asset_name,
                asset_url,
                expected_sha256,
            );
        }
        AppCommand::CancelUpdateDownload => {
            cancel_update_download(state);
        }
        AppCommand::RevealVerifiedUpdate { file_path } => {
            let s = Arc::clone(state);
            tokio::spawn(with_notice_scope(asking_window(window_id), async move {
                handle_reveal_verified_update(&s, file_path).await;
            }));
        }
        AppCommand::CheckDatabaseSchema => {
            if let Some((found, supported)) = state.store.schema_changed_underneath() {
                state.handle_schema_changed_underneath(found, supported);
                return;
            }
            let s = Arc::clone(state);
            tokio::spawn(async move {
                if s.shutdown.is_cancelled() {
                    return;
                }
                let store = Arc::clone(&s.store);
                match tokio::task::spawn_blocking(move || store.check_schema_version()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(shale_store::StoreError::SchemaChangedUnderneath {
                        found,
                        supported,
                    })) => {
                        s.handle_schema_changed_underneath(found, supported);
                    }
                    Ok(Err(err)) => {
                        tracing::debug!(error = %err, "failed to check database schema version");
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "database schema check task panicked");
                    }
                }
            });
        }
        AppCommand::SaveWebSearchKey { backend, api_key } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Secrets, async move {
                handle_set_web_search_key(&s, backend, Some(api_key)).await;
            });
        }
        AppCommand::DeleteWebSearchKey { backend } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Secrets, async move {
                handle_set_web_search_key(&s, backend, None).await;
            });
        }
        AppCommand::SavePreferences { preferences, base } => {
            // Applied before the save is queued so a message sent right after
            // flipping the web search toggle already sees the new value.
            if base
                .as_ref()
                .is_none_or(|base| base.web_search != preferences.web_search)
            {
                state.apply_web_search_preference(&preferences);
            }
            let s = Arc::clone(state);
            // Sampled now, not in the lane: what matters is what the UI knew when it sent this.
            let based_on_loaded = state.preferences_loaded.load(Ordering::SeqCst);
            state.enqueue_lane(LaneKey::Preferences, async move {
                match base {
                    // Holds only a change, so it is right whatever was loaded.
                    Some(base) => {
                        handle_save_preference_changes(&s, &[*base, preferences]).await;
                    }
                    None => {
                        handle_save_preferences_snapshot(&s, preferences, based_on_loaded).await
                    }
                }
            });
        }
        AppCommand::SavePreferenceChanges { states } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_save_preference_changes(&s, &states).await;
            });
        }
        AppCommand::ChangePreference { change } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                super::settings::handle_change_preference(&s, change).await;
            });
        }
        AppCommand::AcknowledgeStartupNotice { id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_acknowledge_startup_notice(&s, id).await;
            });
        }
        AppCommand::SaveVoiceSettings { voice } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_save_voice_settings(&s, voice).await;
            });
        }
        AppCommand::SelectPreset { preset_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_select_preset(&s, preset_id).await;
            });
        }
        AppCommand::SavePreset { preset } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_save_preset(&s, preset).await;
            });
        }
        AppCommand::DeletePreset { preset_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_delete_preset(&s, preset_id).await;
            });
        }
        AppCommand::SavePromptTemplate { template } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_save_prompt_template(&s, template).await;
            });
        }
        AppCommand::DeletePromptTemplate { command } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_delete_prompt_template(&s, command).await;
            });
        }
        AppCommand::RestoreBuiltinPromptTemplates => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_restore_builtin_prompt_templates(&s).await;
            });
        }
        AppCommand::RecordPromptTemplateUse { command } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_record_prompt_template_use(&s, command).await;
            });
        }
        AppCommand::ImportPromptTemplates { json, mode } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_import_prompt_templates(&s, json, mode).await;
            });
        }
        AppCommand::SaveMcpServer { config } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_save_mcp_server(&s, config).await;
            });
        }
        AppCommand::SetMcpServerEnabled { server_id, enabled } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_set_mcp_server_enabled(&s, server_id, enabled).await;
            });
        }
        AppCommand::SetMcpServersPaused { paused } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_set_mcp_servers_paused(&s, paused).await;
            });
        }
        AppCommand::DeleteMcpServer { server_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_delete_mcp_server(&s, server_id).await;
            });
        }
        AppCommand::GetMcpPrompt {
            request_id,
            server_id,
            name,
            arguments,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_get_mcp_prompt(&s, request_id, server_id, name, arguments).await;
            });
        }
        AppCommand::ReadMcpResource {
            request_id,
            server_id,
            uri,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_read_mcp_resource(&s, request_id, server_id, uri).await;
            });
        }
        AppCommand::CompleteMcpArgument {
            request_id,
            server_id,
            reference,
            argument_name,
            value,
            context,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_complete_mcp_argument(
                    &s,
                    request_id,
                    server_id,
                    reference,
                    argument_name,
                    value,
                    context,
                )
                .await;
            });
        }
        AppCommand::SignInMcpServer { server_id } => {
            dispatch_sign_in_mcp_server(state, server_id);
        }
        AppCommand::SignOutMcpServer { server_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_sign_out_mcp_server(&s, server_id).await;
            });
        }
        AppCommand::SetMcpOAuthClientId {
            server_id,
            client_id,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_set_mcp_oauth_client_id(&s, server_id, client_id).await;
            });
        }
        AppCommand::ImportZedTheme { json } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Themes, async move {
                handle_import_zed_theme(&s, json).await;
            });
        }
        AppCommand::RequestCostSummary { period } => {
            state.dispatch_cost_summary(period);
            state.dispatch_rating_summary();
        }
        AppCommand::RebindGlobalShortcut { shortcut } => {
            dispatch_hotkey_command(state, HotkeyCommand::RebindQuickAsk { shortcut });
        }
        AppCommand::RefreshGlobalHotkeyStatus => {
            dispatch_hotkey_command(state, HotkeyCommand::RefreshStatus);
        }
        AppCommand::SyncWindowState => {
            dispatch_sync_window_state(state);
        }
        AppCommand::WindowClosed {
            window_id: closed_window_id,
        } => {
            state.forget_window_searches(closed_window_id);
            state.forget_shown_conversation(selection.window_id);
            handle_window_closed_mcp_installs(state, selection.window_id, closed_window_id);
        }
        AppCommand::CompactBranch {
            conversation_id,
            pivot_message_id,
            provider_id,
            provider,
            model_id,
            params,
        } => {
            dispatch_compact_branch(
                state,
                CompactBranchParams {
                    conversation_id,
                    pivot_message_id,
                    provider_id,
                    provider,
                    model_id,
                    params,
                },
            );
        }
        AppCommand::RegenerateTitle {
            conversation_id,
            provider_id,
            provider,
            model_id,
            local_only,
        } => {
            dispatch_regenerate_title(
                state,
                conversation_id,
                provider_id,
                provider,
                model_id,
                local_only,
            );
        }
        AppCommand::SetProviderPrice {
            provider_id,
            base_url,
            rates,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_set_provider_price(&s, provider_id, base_url, rates).await;
            });
        }
        AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd,
            warning_pct,
            confirm_over_budget,
        } => {
            let s = Arc::clone(state);
            // The command carries all three budget settings as the window shows them, so
            // before the load it would save defaults for the two the user did not touch.
            let based_on_loaded = state.preferences_loaded.load(Ordering::SeqCst);
            state.enqueue_lane(LaneKey::Preferences, async move {
                if !based_on_loaded {
                    reject_change_based_on_defaults(&s).await;
                    return;
                }
                handle_update_monthly_budget(
                    &s,
                    monthly_budget_usd,
                    warning_pct,
                    confirm_over_budget,
                )
                .await;
            });
        }
        AppCommand::StartDictation {
            session_id,
            local_network_only,
        } => {
            dispatch_start_dictation(state, session_id, local_network_only);
        }
        AppCommand::StopDictation {
            session_id,
            local_network_only,
        } => {
            dispatch_stop_dictation(state, session_id, local_network_only);
        }
        AppCommand::CancelDictation { session_id } => {
            dispatch_cancel_dictation(state, session_id);
        }
        AppCommand::ReadAloud {
            session_id,
            message_id,
            content,
            local_network_only,
        } => {
            dispatch_read_aloud(state, session_id, message_id, content, local_network_only);
        }
        AppCommand::StopReadAloud { session_id } => {
            dispatch_stop_read_aloud(state, session_id);
        }
        AppCommand::ListAudioModels {
            endpoint_url,
            capability,
        } => {
            dispatch_list_audio_models(state, endpoint_url, capability);
        }
        AppCommand::EnableSync {
            folder_path,
            passphrase,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Sync, async move {
                handle_enable_sync(&s, folder_path, passphrase).await;
            });
        }
        AppCommand::DisableSync => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Sync, async move {
                handle_disable_sync(&s).await;
            });
        }
        AppCommand::SyncNow => dispatch_sync_now(state, true),
        AppCommand::OpenUrl { url } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_open_url(&s, window_id, url).await;
            });
        }
        AppCommand::ImportFile { path } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_import_file(&s, window_id, path).await;
            });
        }
        AppCommand::ClaimMcpInstall {
            proposal_id,
            window_id: claiming_window_id,
        } => {
            handle_claim_mcp_install(state, &proposal_id, claiming_window_id);
        }
        AppCommand::ConfirmMcpInstall { proposal_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_confirm_mcp_install(&s, window_id, proposal_id).await;
            });
        }
        AppCommand::CancelMcpInstall { proposal_id } => {
            handle_cancel_mcp_install(state, &proposal_id);
        }
        AppCommand::LoadMessageRequest {
            window_id,
            request_seq,
            conversation_id,
            message_id,
        } => {
            dispatch_load_message_request(
                state,
                window_id,
                request_seq,
                conversation_id,
                message_id,
            );
        }
    }
}

fn sorted_unique_conversation_ids(mut ids: Vec<ConversationId>) -> Vec<ConversationId> {
    ids.sort_unstable();
    ids.dedup();
    ids
}
