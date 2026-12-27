//! Reactive UI state model, `CoreEvent` reducer, showcase fixture, and 10k-message dataset.
//!
//! `shale-ui` never performs disk or network I/O; all state mutations either stay
//! strictly local to the view or emit [`shale_core::AppCommand`] via [`CommandCallback`].

mod arena;
mod arena_text;
mod artifacts;
mod chat;
mod composer_menus;
mod drafts;
mod find;
mod fixtures;
mod knowledge;
mod mcp;
mod message_text;
mod models;
mod notifications;
mod overlays;
mod perf;
mod pictures;
mod presets;
mod providers;
mod quick_ask;
mod ratings;
mod reducer;
mod settings;
mod sidebar;
mod spending;
#[cfg(test)]
mod tests;
mod types;
mod voice;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;

use crate::activity::ActivityTracker;
use crate::fallback::StandIn;
use crate::selection::ChatSelection;
use crate::status::{AnnouncementQueue, NotificationLogEntry};
use chrono::FixedOffset;
use shale_core::local_runtime::OllamaSettings;
use shale_core::usage_by_day::UsageChart;
use shale_core::vision::ModelVisionSupport;
use shale_core::{
    AppCommand, AppPreferences, ArenaSession, ArenaTarget, AssistantPreset, Attachment,
    AttachmentBlobMaintenanceSummary, AttachmentId, AudioCapability, AutoTitleMode, ConversationId,
    ConversationSummary, ConversationTree, CostPeriod, CostSummary,
    DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, DEFAULT_MODEL_ID, DEFAULT_SYSTEM_DARK_THEME,
    DEFAULT_SYSTEM_LIGHT_THEME, DatabaseCompactionResult, DatabaseMaintenanceStatus,
    DiscoveredRuntimeSummary, EndpointClass, Folder, FolderId, GlobalHotkeyStatus,
    HtmlExportOptions, HtmlExportReport, ImportSummary, IndexedFileEntry, KnowledgePreviewHit,
    McpCatalog, McpServerAuth, McpServerConfig, McpServerStatus, McpToolSpec, MentionTrigger,
    MessageId, ModelInfo, ModelParams, ModelRatings, NotificationDuration, PresetId,
    PresetInstance, PromptLibrary, ProviderConfig, ProviderId, ProviderKind, ProviderPrice, Role,
    SearchArchivedScope, SearchHit, SearchIndexStatus, SearchSort, ShaleThemeTokens, StoredData,
    SyncStatus, ToolCallId, ToolRefusal, UiLocale, UpdateCheckStatus, UpdateDownloadStatus,
    VoiceConfig, WindowId, builtin_model_catalog, builtin_presets,
};

use crate::context_gauge::ContextGauge;
use crate::folder_setup::FolderUiState;
use crate::local_models::LocalModelsPanel;
use crate::model_picker::ModelPickerCache;

pub use shale_core::SendMode;

pub use shale_core::artifact::{
    ARTIFACT_PANE_DEFAULT_WIDTH, ARTIFACT_PANE_MAX_WIDTH, ARTIFACT_PANE_MIN_WIDTH,
};

pub use arena::{
    ARENA_HISTORY_PAGE_SIZE, ArenaBranchPoint, ArenaColumnBadges, ArenaHistoryState,
    ArenaLeaderboardState, MIN_ARENA_COLUMNS, PendingArenaLeave, blind_model_label,
    compute_arena_badges, shuffled_arena_order,
};
use arena_text::ArenaTextCache;
pub use artifacts::{ArtifactPaneState, ArtifactViewMode};
use chat::ActivePathCache;
pub use chat::ActivePathNode;
use composer_menus::IndexedFileMatchKeys;
pub use composer_menus::{
    BUILTIN_SLASH_ACTIONS, BUILTIN_SLASH_COMMANDS, McpPromptMenuItem, MentionEntry, SlashCommand,
    SlashMenuItem, filtered_slash_commands,
};
use drafts::ComposerDraft;
pub(crate) use drafts::text_below_draft;
pub use find::{InChatFindField, InChatFindMatch, find_case_insensitive_ranges};
pub use fixtures::{benchmark_10k_state, demo_math_mermaid_state, demo_showcase_state};
pub use knowledge::{
    KnowledgeCitation, KnowledgeFolder, KnowledgeIndexProgress, MAX_CACHED_MESSAGE_CITATIONS,
};
pub use mcp::{
    ComposerMcpStatus, McpBlankValue, McpSecretsForm, McpToolPermission, PendingMcpRequest,
};
use message_text::MessageTextCache;
pub use message_text::{
    format_branch_preview, format_message_timestamp_in, format_message_timestamp_local,
    relative_time_short, relative_time_short_at, word_count,
};
pub use models::{ModelPickerOption, ModelPickerTarget, format_model_count, short_model_label};
pub use notifications::{
    TOAST_ERROR_DURATION_MS, TOAST_INFO_DURATION_MS, TOAST_PROGRESS_DURATION_MS,
    TOAST_WARNING_DURATION_MS, ToastMessage, default_toast_duration_ms,
};
use overlays::BranchMapCache;
pub use overlays::{
    ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH, ExpandedSearchGroup, GLOBAL_SEARCH_MAX_REPEAT_LIMIT,
    GLOBAL_SEARCH_PAGE_SIZE, INSPECTOR_AUTO_COLLAPSE_WIDTH, search_hit_has_code,
};
pub use perf::{FrameTimingTracker, PerfMetrics};
pub use pictures::ComposerImageTotal;
use presets::ChatSettings;
pub use presets::{describe_model_params, short_preset_label};
pub use providers::{BUILTIN_PROVIDER_PRESETS, ProviderPreset};
pub use quick_ask::{
    MAX_QUICK_ASK_HISTORY, QuickAskHistoryEntry, QuickAskModelOption, QuickAskPaidAction,
    QuickAskState,
};
pub use ratings::RatingNoteEditor;
pub use settings::{
    format_global_shortcut_display, sanitized_export_filename, validate_global_shortcut_input,
};
use sidebar::SidebarCache;
pub use sidebar::{
    FolderKeyboardMove, SidebarDisplayRow, SidebarEmptyState, SidebarFocusTarget, SidebarSection,
};
pub use spending::{PaidAction, PendingPaidCommand};
pub(crate) use types::ModelSelection;
pub use types::{
    AppMode, CoreEventEffect, DeleteTarget, InspectedRequestState, InspectorTab, PendingDelete,
    PendingOpenConfirm, PendingSend, PreferenceSaveProgress, SettingsTab, UnconfirmedPreference,
    next_create_conversation_request_id,
};
pub use voice::{DictationPhase, DictationSession, ReadAloudSession};

/// Callback invoked by the UI whenever user interaction emits a [`shale_core::AppCommand`].
pub type CommandCallback = Arc<dyn Fn(AppCommand) + Send + Sync>;

/// Complete presentation state for [`crate::ShaleRootView`].
#[derive(Debug, Clone)]
pub struct ShaleUiState {
    /// The user's home directory. `shale-app` sets it, because this crate must not read the
    /// environment. Save dialogs start in its Downloads folder.
    pub home_dir: Option<std::path::PathBuf>,
    pub mode: AppMode,
    pub settings_tab: SettingsTab,
    pub sidebar_collapsed: bool,
    /// Sidebar row with the keyboard focus. It may be hidden or gone: use
    /// [`Self::visible_sidebar_focus`] before acting on it.
    pub sidebar_focus: Option<SidebarFocusTarget>,
    pub inspector_collapsed: bool,
    pub inspector_user_pinned_open: bool,
    pub inspector_tab: InspectorTab,
    pub inspected_message_id: Option<MessageId>,
    pub inspected_request_state: InspectedRequestState,
    pub inspected_request_seq: u64,
    pub inspected_request_round: usize,
    pub inspected_request_copied_id: Option<MessageId>,
    pub inspected_request_raw_json: bool,
    pub artifact_pane: ArtifactPaneState,
    pub inspector_system_prompt_open: bool,
    pub reduced_motion: bool,
    pub always_visible_focus_rings: bool,
    /// Interface language chosen in Settings.
    pub language: UiLocale,
    /// Language that this window was opened with.
    pub(crate) language_at_start: UiLocale,
    pub show_perf_chip: bool,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    pub command_palette_selected: usize,
    pub command_palette_no_match_feedback: bool,
    pub global_search_open: bool,
    pub global_search_role_filter: Option<Role>,
    pub global_search_has_code_only: bool,
    pub global_search_sort: SearchSort,
    pub global_search_group_by_conversation: bool,
    pub global_search_archived: SearchArchivedScope,
    pub global_search_tag_filter: Option<String>,
    pub global_search_folder_filter: Option<FolderId>,
    pub global_search_selected: usize,
    pub keyboard_cheatsheet_open: bool,
    pub notification_history_open: bool,
    pub quick_ask_open: bool,
    /// Destructive action waiting for the user's answer in the confirmation dialog.
    pub pending_delete: Option<PendingDelete>,
    /// OS-routed file import or MCP install requests awaiting explicit confirmation.
    pub pending_open_confirm: VecDeque<PendingOpenConfirm>,
    pub slash_menu_open: bool,
    pub slash_menu_selected: usize,
    /// `true` once the arrow keys moved the picker highlight for the current draft.
    pub slash_menu_navigated: bool,
    pub mention_menu_open: bool,
    pub mention_trigger: Option<MentionTrigger>,
    pub mention_selected: usize,
    /// Written only by the [`CoreEvent::IndexedFilesLoaded`] reducer, which keeps
    /// `indexed_file_match_keys` in step.
    pub(crate) indexed_files: Vec<IndexedFileEntry>,
    /// Folded names of `indexed_files`, index for index, computed once per load because
    /// [`Self::mention_entries`] runs on every composer render.
    indexed_file_match_keys: Vec<IndexedFileMatchKeys>,
    pub knowledge_preview_hits: Vec<KnowledgePreviewHit>,
    pub pending_url_fetches: Vec<String>,
    /// Images pasted into the current composer contents that are still being converted to PNG,
    /// by the id their attachment will have. Sending waits for them.
    pub(crate) pending_image_conversions: Vec<AttachmentId>,
    pub preview_attachment_id: Option<AttachmentId>,
    /// Attachment of a sent message whose preview is open, by position in the message.
    pub opened_message_attachment: Option<(MessageId, usize)>,
    pub in_chat_find_open: bool,
    pub in_chat_find_query: String,
    pub in_chat_find_matches: Vec<InChatFindMatch>,
    /// Maps each matching `MessageId` to its contiguous index range in `in_chat_find_matches`.
    pub in_chat_find_matches_by_message: HashMap<MessageId, Range<usize>>,
    /// Sorted, deduplicated active-branch row indices that currently contain at least one match.
    pub in_chat_find_matched_rows: Vec<usize>,
    /// Messages whose collapsible reasoning block was auto-expanded by In-Chat Find.
    pub in_chat_find_auto_expanded_reasoning: HashSet<MessageId>,
    /// Tool calls whose collapsible output block was auto-expanded by In-Chat Find.
    pub in_chat_find_auto_expanded_tool_outputs: HashSet<ToolCallId>,
    pub in_chat_find_current: usize,
    pub sidebar_search_query: String,
    pub search_query: String,
    pub search_hits: Vec<SearchHit>,
    pub search_elapsed_ms: u64,
    pub search_has_more: bool,
    pub search_next_offset: usize,
    pub search_loading_more: bool,
    pub search_query_truncated: bool,
    /// Monotonic per-window sequence number of the latest Global Search request issued by this window.
    pub search_request_seq: u64,
    /// Highest Global Search request sequence applied to this window's search results.
    pub last_applied_search_seq: u64,
    /// Monotonic counter incremented when query, filters, sort, or grouping changes.
    /// Separate from `search_request_seq` so paging keeps expanded groups intact.
    pub search_group_seq: u64,
    /// Expanded per-conversation hit lists when grouped by chat.
    pub expanded_search_groups: HashMap<ConversationId, ExpandedSearchGroup>,
    /// Whether the engine's search index covers every message.
    pub search_index_status: SearchIndexStatus,
    /// Whether `search_hits` can lack messages because the search index was incomplete.
    /// Stays set after the index is ready until the repeated search has answered.
    pub search_results_incomplete: bool,
    /// The search in flight repeats the shown one, so its answer keeps the selected hit.
    search_is_repeat: bool,
    pub highlighted_message_id: Option<MessageId>,
    pub pending_scroll_message_id: Option<MessageId>,
    /// Whether the reload may activate another branch to show `pending_scroll_message_id`.
    ///
    /// False when the message was on the active branch as the jump started. If it is not there
    /// any more, the branch changed since (for example by a compaction) and that change stands.
    pub pending_scroll_may_switch_branch: bool,
    pub is_dark: bool,
    /// The theme on screen. While [`Self::theme_follows_system`] is on, it is one of the pair.
    pub active_theme_name: String,
    pub theme_follows_system: bool,
    pub system_light_theme: String,
    pub system_dark_theme: String,
    /// Whether the system last reported a dark appearance for this window.
    pub system_is_dark: bool,
    /// The system's setting at startup, where it was known before GPUI could tell. On Linux
    /// GPUI says light until the desktop portal answers.
    pub reported_system_is_dark: Option<bool>,
    pub custom_themes: Vec<ShaleThemeTokens>,
    pub ui_font_scale: f32,
    pub prose_size_px: f32,
    pub code_size_px: f32,
    pub line_height: f32,
    pub compact_density: bool,
    pub send_mode: SendMode,
    /// Stable per-window scope identifier used to isolate window-local commands and results.
    pub window_id: WindowId,
    /// When true (multi-window mode), ignores broadcast `ConversationLoaded` events for
    /// conversations this window did not explicitly request.
    pub multi_window_scoped: bool,
    /// When true (secondary windows), the window takes over the app-wide theme that is already
    /// applied instead of applying its own defaults, which would restyle every open window.
    pub inherit_global_theme: bool,
    /// When true on a newly launched primary window, allows the first bootstrap
    /// `ConversationLoaded` event to populate `active_tree` once. Blank secondary
    /// windows keep this `false` so they never hijack clicks from another window.
    pub accept_initial_conversation: bool,
    /// Set by the first `ConversationsLoaded` event. Until then an empty `conversations`
    /// list means "still loading", not "this profile has no conversations".
    pub conversations_loaded: bool,
    /// Tracks whether this window has already hydrated persisted preferences at least once,
    /// so subsequent `PreferencesLoaded` broadcasts do not clobber window-local pane collapse state.
    pub preferences_hydrated: bool,
    /// Changes made here that win over `PreferencesLoaded` until one of them carries the
    /// new value. Another window's save would otherwise undo text still being typed.
    pub unconfirmed_preferences: Vec<UnconfirmedPreference>,
    /// The stored preferences as last received, without this window's unconfirmed changes.
    pub last_loaded_preferences: Option<Box<AppPreferences>>,
    /// The defaults and the preferences after each change made before this window was
    /// hydrated. All are sent again with the next change, because the engine may have refused
    /// them. Empty while nothing was changed, and after hydration.
    pub preference_states_before_hydration: Vec<AppPreferences>,
    /// The budget the user asked to save, until the engine reports whether it was saved.
    pub budget_awaiting_confirmation: Option<f64>,
    /// Chat settings that new windows start with, as last loaded or saved.
    default_chat_settings: Option<ChatSettings>,
    /// This window's chat settings when they were last loaded or saved. While they are
    /// unchanged, saving some other preference leaves the shared default alone.
    saved_chat_settings: Option<ChatSettings>,
    /// Set when the app decides which window shows a toast of the engine. This window then
    /// shows only the [`CoreEvent::Notification`]s it is given, and no toast for other events.
    pub notices_shown_by_app: bool,
    /// Preferences as last loaded from or sent to the engine. Saving sends only
    /// what differs from them.
    pub preferences_base: AppPreferences,
    /// Conversation this window selected and is still waiting to load.
    pub pending_conversation_id: Option<ConversationId>,
    /// Set while [`Self::pending_conversation_id`] is the chat of the last launch, which the user
    /// did not pick. Text typed before it has loaded belongs to it.
    pub initial_conversation_id: Option<ConversationId>,
    /// Open conversation that missed engine events and was not reloaded, because the lag
    /// resync asked for [`Self::pending_conversation_id`] instead.
    pub unrefreshed_conversation_id: Option<ConversationId>,
    /// Correlation token of the create this window will switch to once it succeeds. Cleared when
    /// the user opens another chat first; sends in [`Self::pending_sends`] still go out, but
    /// without switching the window.
    pub pending_create_request_id: Option<u64>,
    pub auto_title_conversations: bool,
    pub auto_title_mode: AutoTitleMode,
    pub show_timestamps: bool,
    /// Optional explicit timezone offset for message header timestamps.
    ///
    /// When `None` (default), message headers format timestamps in the system's
    /// local timezone (`chrono::Local`). Setting a fixed offset enables deterministic
    /// timezone rendering in tests and previews.
    pub timestamp_offset: Option<FixedOffset>,
    pub update_check_status: Option<String>,
    pub update_check_result: Option<UpdateCheckStatus>,
    pub update_download_status: Option<UpdateDownloadStatus>,
    pub global_quick_ask_shortcut: String,
    /// User-customized in-app keybinding overrides persisted in `AppPreferences::keybindings`.
    pub keybindings: Vec<shale_core::shortcut::KeymapOverrideBlock>,
    /// Optional keymap overrides loaded from `keymap.json` next to the database (not saved to preferences).
    pub file_keybindings: Vec<shale_core::shortcut::KeymapOverrideBlock>,
    /// Carried through saves unchanged; see [`AppPreferences::keep_in_tray`].
    pub keep_in_tray: bool,
    /// Whether the next launch opens the chat that was used last.
    pub restore_last_conversation: bool,
    pub global_hotkey_status: GlobalHotkeyStatus,
    pub recording_global_shortcut: bool,
    pub global_shortcut_conflict: Option<String>,
    /// Fully qualified GPUI action name currently recording a new in-app shortcut (e.g. `shale::ToggleSidebar`).
    pub recording_in_app_action: Option<String>,
    pub in_app_shortcut_conflict: Option<String>,
    /// Deduplicates repeated warning notifications for invalid keymap entries.
    pub last_keymap_issues: Vec<String>,
    pub conversations: Vec<ConversationSummary>,
    pub folders: Vec<Folder>,
    pub folder_ui: FolderUiState,
    pub collapsed_folders: HashSet<FolderId>,
    pub creating_folder: bool,
    pub renaming_folder_id: Option<FolderId>,
    pub show_archived: bool,
    pub active_tag_filter: Option<String>,
    pub selected_conversation_ids: HashSet<ConversationId>,
    pub last_selected_conversation_id: Option<ConversationId>,
    pub bulk_move_picker_open: bool,
    pub tagging_conversation_id: Option<ConversationId>,
    pub active_thread_menu_id: Option<ConversationId>,
    /// Message whose permanent deletion (with every reply below it) awaits confirmation.
    pub pending_delete_message_id: Option<MessageId>,
    /// Deletions confirmed in any window that the engine has not answered yet. Edits and
    /// "Continue" wait for them, because the message these commands name may be about to
    /// disappear.
    pub deleting_messages: HashSet<(ConversationId, MessageId)>,
    pub renaming_conversation_id: Option<ConversationId>,
    pub active_tree: Option<ConversationTree>,
    pub active_provider_id: Option<ProviderId>,
    /// See [`AppPreferences::active_provider_id_is_exact`].
    pub active_provider_id_is_exact: bool,
    /// See [`AppPreferences::active_model_was_picked`].
    pub active_model_was_picked: bool,
    /// What `active_provider_id` was before `repair_active_provider_id` filled it in. `None`
    /// while it comes from the user, a preset or the stored preferences.
    pub(crate) provider_id_before_repair: Option<Option<ProviderId>>,
    /// Whether `adopt_local_promise_of_default` marked the default as local only. Another preset
    /// from a different window then takes that back, because its preferences came without a mark.
    pub(crate) local_promise_was_adopted: bool,
    /// The preset with which the user has just named a provider, until
    /// `repair_active_provider_id` can use that answer.
    pub(crate) preset_with_open_answer: Option<PresetId>,
    /// The provider named in an edit of the active preset that the engine has not saved yet.
    pub(crate) unsaved_answer: Option<(PresetId, PresetInstance)>,
    /// Presets sent from the preset editor of this window that the engine has not saved yet.
    pub(crate) submitted_presets: Vec<AssistantPreset>,
    /// Stored data that the engine could not read, with the reason.
    pub(crate) unreadable_data: Vec<(StoredData, String)>,
    /// Address of the scanned server behind a selection without a card, see
    /// [`AppPreferences::active_scanned_url`].
    pub active_scanned_url: Option<String>,
    pub active_provider: ProviderKind,
    pub active_model_id: String,
    /// Whether Shale chose the default for new chats, see [`crate::fallback`].
    pub(crate) default_stand_in: StandIn,
    /// Whether a scan for local servers has reported at least once.
    pub(crate) local_runtimes_probed: bool,
    pub model_params: ModelParams,
    /// Whether the user picked the active model for this chat, see
    /// [`shale_core::ModelBinding::chosen_by_user`].
    pub(crate) active_model_chosen: bool,
    /// Where the active card pointed when its model was chosen for this chat.
    pub(crate) active_endpoint: Option<EndpointClass>,
    /// Workspace default parked while `active_*` holds the open conversation's selection.
    pub(crate) workspace_selection: Option<ChatSelection>,
    /// `true` while the active selection is the conversation's own, unchanged by the user.
    pub(crate) selection_follows_conversation: bool,
    /// The user typed in the system prompt of the open chat, and it is not saved yet.
    pub(crate) system_prompt_edited: bool,
    /// Selection this window saved on the open chat, until the engine confirms it.
    pub(crate) unconfirmed_selection: Option<(ConversationId, ChatSelection)>,
    pub models: Vec<ModelInfo>,
    pub models_by_provider_id: HashMap<ProviderId, Vec<ModelInfo>>,
    /// Image support that providers reported in an earlier session, used until their model list
    /// is loaded again.
    pub saved_model_vision: HashMap<ProviderId, ModelVisionSupport>,
    /// Models whose server refused tools. They may be in no loaded list.
    pub tool_refusals: Vec<ToolRefusal>,
    pub providers: Vec<ProviderConfig>,
    /// Whether `providers` holds the stored cards rather than the built-in defaults.
    pub providers_loaded: bool,
    /// Last Arena request of this window, until the engine accepts it or asks about it.
    pub(crate) submitted_arena_command: Option<AppCommand>,
    pub(crate) pending_arena_leave: Option<PendingArenaLeave>,
    pub configured_keys: Vec<ProviderKind>,
    pub configured_provider_ids: Vec<ProviderId>,
    /// Providers whose key is held in memory only.
    pub session_only_provider_ids: Vec<ProviderId>,
    /// See [`CoreEvent::ProviderKeysUnreadable`].
    pub(crate) unreadable_key_provider_ids: Vec<ProviderId>,
    pub discovered_runtimes: Vec<DiscoveredRuntimeSummary>,
    pub local_discovery_in_progress: bool,
    /// Model management on the Ollama and LM Studio cards in Settings.
    pub local_models: HashMap<ProviderId, LocalModelsPanel>,
    pub last_import_summary: Option<ImportSummary>,
    /// What the next HTML export includes.
    pub html_export_options: HtmlExportOptions,
    /// The latest HTML export or redaction count of any conversation.
    pub last_html_export: Option<HtmlExportReport>,
    /// Multi-device sync setup and progress; the default means sync is off.
    pub sync_status: SyncStatus,
    pub last_external_config_import: Option<(String, usize, usize)>,
    /// A database restore waits for the next start.
    pub database_restore_prepared: bool,
    /// Backup that the user chose and has not confirmed yet.
    pub database_restore_candidate: Option<String>,
    /// Current compaction and attachment-blob maintenance state reported by the engine.
    pub database_maintenance: DatabaseMaintenanceStatus,
    /// Outcome of the most recent explicit manual compaction run.
    pub last_database_compaction: Option<DatabaseCompactionResult>,
    /// Outcome of the most recent non-destructive attachment-blob audit & GC pass.
    pub last_attachment_blob_gc: Option<AttachmentBlobMaintenanceSummary>,
    pub presets: Vec<AssistantPreset>,
    /// `false` until the engine has sent the stored presets. `presets` holds the
    /// built-in ones before that.
    pub presets_loaded: bool,
    pub active_preset_id: Option<PresetId>,
    pub prompt_library: PromptLibrary,
    pub mcp_servers: Vec<(McpServerConfig, McpServerStatus)>,
    /// MCP requests for user input that wait for an answer, oldest first.
    pub elicitations: Vec<shale_core::ElicitationRequest>,
    pub mcp_tools: Vec<McpToolSpec>,
    pub mcp_catalog: McpCatalog,
    pub pending_mcp_requests: Vec<PendingMcpRequest>,
    /// OAuth sign-in state of remote MCP servers.
    pub mcp_auth: Vec<McpServerAuth>,
    /// Servers that the engine paused for the MCP button in the composer, as it last
    /// reported them. Use [`Self::composer_mcp_status`] to read the button's state.
    pub mcp_paused_servers: Vec<String>,
    /// Tools shown as always allowed. For display only: this copy can be out of
    /// date, so the engine alone decides whether a call may run without asking.
    pub always_allow_tools: HashSet<String>,
    /// Pending tool calls whose `Always allow` switch is toggled on but not yet approved.
    /// Kept separate from [`Self::always_allow_tools`] so denying or stopping drops the grant.
    pub staged_always_allow: HashMap<ToolCallId, Option<serde_json::Value>>,
    /// Tools that ask again although their grant could not be removed from disk.
    pub unsaved_always_allow_revocations: HashSet<String>,
    /// MCP servers whose tool permissions are unfolded in Settings.
    pub expanded_mcp_permissions: HashSet<String>,
    /// Scoped key of the tool whose definition is unfolded in that list.
    pub expanded_mcp_definition: Option<String>,
    pub expanded_reasoning: HashSet<MessageId>,
    pub expanded_tool_outputs: HashSet<ToolCallId>,
    /// Tool calls whose argument preview the user expanded past the safety cut.
    pub expanded_tool_args: HashSet<ToolCallId>,
    pub expanded_sources: HashSet<MessageId>,
    /// Failed messages whose expandable technical details are open.
    pub expanded_error_details: HashSet<MessageId>,
    /// Arena column indices whose expandable technical details are open.
    pub expanded_arena_error_details: HashSet<usize>,
    pub knowledge_rag_enabled: bool,
    pub knowledge_embeddings: shale_core::KnowledgeEmbeddingConfig,
    pub web_search: shale_core::WebSearchConfig,
    /// Search backends with a stored API key.
    pub web_search_keys: Vec<shale_core::WebSearchBackend>,
    /// The backends of `web_search_keys` whose key is held in memory only.
    pub session_only_web_search_keys: Vec<shale_core::WebSearchBackend>,
    pub voice: VoiceConfig,
    pub dictation: Option<DictationSession>,
    pub read_aloud: Option<ReadAloudSession>,
    /// Audio models last listed for each capability, kept out of [`Self::models`].
    pub audio_models: HashMap<AudioCapability, Vec<String>>,
    pub knowledge_folders: Vec<KnowledgeFolder>,
    /// Dropped folders waiting for the user to confirm them, oldest first.
    pub pending_folder_proposals: Vec<shale_core::KnowledgeFolderProposal>,
    /// Queued and running folder indexes by folder id.
    pub knowledge_index_progress: HashMap<String, KnowledgeIndexProgress>,
    /// Knowledge folder ids whose list of skipped files is open in Settings.
    pub expanded_knowledge_reports: HashSet<String>,
    /// Per-conversation folder choices by folder ID. Folders without an entry
    /// follow [`KnowledgeFolder::enabled`].
    pub conversation_knowledge_overrides: HashMap<ConversationId, HashMap<String, bool>>,
    /// Folder choices for a new chat that has no persisted conversation yet.
    pub draft_knowledge_overrides: HashMap<String, bool>,
    pub message_citations: HashMap<MessageId, Vec<KnowledgeCitation>>,
    /// Owning conversation for each cached citation entry so `ConversationDeleted` can prune
    /// inactive conversations' citations without loading their message trees.
    message_citation_conversations: HashMap<MessageId, ConversationId>,
    /// Insertion/recency order (oldest at front, most recent at back) for bounded citation eviction.
    message_citation_order: VecDeque<MessageId>,
    /// Finished replies that storage has not accepted yet, so they exist only in memory.
    pub unsaved_reply_ids: HashSet<MessageId>,
    pub copied_message_id: Option<MessageId>,
    pub copied_plain_message_id: Option<MessageId>,
    pub editing_message_id: Option<MessageId>,
    pub composer_attachments: Vec<Attachment>,
    /// Names of the attachments that the notification on screen says were refused.
    refused_attachments: Vec<String>,
    /// Draft replaced by [`Self::begin_message_edit`], restored by [`Self::end_message_edit`].
    stashed_composer_draft: Option<ComposerDraft>,
    /// Model the restored draft in the composer was written for. It applies to that one message
    /// and never changes the window's own model. Read it through [`Self::composer_model`].
    pub(crate) composer_draft_model: Option<ModelSelection>,
    pub arena_session: Option<ArenaSession>,
    /// Provider and model per comparison column. Request parameters are resolved separately by
    /// [`Self::resolved_arena_targets`], so `params` here may be out of date.
    pub arena_slots: Vec<ArenaTarget>,
    /// Per-column parameter overrides, indexed like `arena_slots`. A missing or `None` entry
    /// inherits the active chat preset and parameters.
    arena_param_overrides: Vec<Option<ModelParams>>,
    /// Whether [`Self::arena_param_overrides`] come from a past run that continued a chat.
    arena_overrides_are_from_a_chat: bool,
    /// Column whose parameter editor is open.
    pub arena_param_editor: Option<usize>,
    pub arena_history: ArenaHistoryState,
    pub arena_leaderboard: ArenaLeaderboardState,
    pub arena_slots_customized: bool,
    /// Branch the next run continues, or `None` to send the prompt on its own.
    pub arena_branch_point: Option<ArenaBranchPoint>,
    pub arena_sync_scroll: bool,
    pub arena_diff_mode: bool,
    pub arena_blind_mode: bool,
    arena_blind_revealed: bool,
    arena_display_order: Vec<usize>,
    pub model_picker_target: Option<ModelPickerTarget>,
    pub model_picker_query: String,
    pub model_picker_selected: usize,
    pub quick_ask: QuickAskState,
    pub cost_summary: CostSummary,
    pub cost_summaries: HashMap<CostPeriod, CostSummary>,
    pub monthly_cost_summary: CostSummary,
    pub cost_period: CostPeriod,
    /// Spend over time per period, made once per update so that drawing it is cheap.
    pub usage_charts: HashMap<CostPeriod, Arc<UsageChart>>,
    /// Periods whose latest request failed.
    pub usage_failures: HashSet<CostPeriod>,
    /// Period this window asked for and has no answer to yet.
    awaited_usage_period: Option<CostPeriod>,
    /// Whether the chart's figures are also listed as text.
    pub usage_table_open: bool,
    /// Providers whose model rows are hidden in the Usage & Cost table.
    pub collapsed_usage_providers: HashSet<ProviderKind>,
    /// Ratings per model for each period the engine has reported.
    pub rating_summaries: HashMap<CostPeriod, Vec<ModelRatings>>,
    pub rating_note_editor: Option<RatingNoteEditor>,
    pub monthly_budget_usd: f64,
    pub budget_warning_pct: f64,
    /// Seconds a chat request may wait for response headers before it fails.
    pub response_header_timeout_secs: u32,
    /// Maximum number of consecutive tool-calling rounds per turn (`1..=100`).
    pub max_tool_rounds: u32,
    /// Automatic context-window handling when a branch exceeds the model's limit.
    pub auto_context_mode: shale_core::AutoContextMode,
    /// Utilization percentage (`50..=100`) at which auto-compaction triggers.
    pub auto_compact_threshold_pct: u8,
    /// Latest `(round, max_rounds)` reported for active tool-calling replies.
    pub tool_round_progress: HashMap<(ConversationId, MessageId), (u32, u32)>,
    /// Number of earlier messages omitted from the outgoing request for a reply.
    pub context_trimmed_counts: HashMap<(ConversationId, MessageId), usize>,
    /// Context size and residency choices for each Ollama provider card.
    pub ollama: BTreeMap<ProviderId, OllamaSettings>,
    pub confirm_over_budget_send: bool,
    /// Prices the user has set, see [`AppPreferences::provider_prices`].
    pub provider_prices: Vec<ProviderPrice>,
    pub context_budget_popover_open: bool,
    pub pending_over_budget_confirm: bool,
    /// A send was held because the prompt exceeds the active model's known context window.
    pub pending_over_context_confirm: bool,
    /// Preserves a prior over-budget confirmation across an over-context confirmation prompt.
    pub pending_over_context_bypass_budget: bool,
    /// Price of the picture that the held draft asks for, or 0.
    pub(crate) held_draft_cost_usd: f64,
    /// A send was held because the active model is known not to accept the staged images.
    pub pending_text_only_images_confirm: bool,
    pub pending_arena_over_budget_confirm: bool,
    /// Regenerate, Continue, compaction, or retitle command awaiting over-budget confirmation.
    pub pending_paid_command: Option<PendingPaidCommand>,
    /// Column whose retry the over-budget confirmation is about, or `None` for a whole run.
    pub pending_arena_retry_column: Option<usize>,
    pub compaction_in_progress: bool,
    pub compacting_conversation_id: Option<ConversationId>,
    pub perf: PerfMetrics,
    pub token_rate_samples: Vec<f32>,
    pub notifications: Vec<ToastMessage>,
    /// How long new toasts stay visible.
    pub notification_duration: NotificationDuration,
    /// Whether the user allows system notifications while Shale is not in front.
    pub system_notifications: bool,
    /// Opt-in startup update check preference (defaults to `false`).
    pub check_updates_on_startup: bool,
    /// Replies, waiting tools and Arena results in every conversation, also those not open here.
    pub(crate) activity: ActivityTracker,
    /// Set while another window or application is in front, which also suspends toast countdowns.
    pub(crate) window_inactive: bool,
    /// Recent notifications, oldest first, capped at [`crate::status::MAX_NOTIFICATION_LOG_ENTRIES`].
    pub notification_log: VecDeque<NotificationLogEntry>,
    /// Texts for the polite screen reader live region.
    pub polite_announcements: AnnouncementQueue,
    /// Texts for the assertive screen reader live region.
    pub assertive_announcements: AnnouncementQueue,
    /// Replies in any conversation whose start was announced and that have not ended yet.
    pub(crate) announced_reply_ids: HashSet<MessageId>,
    /// Whether a screen reader was running when the last frame was drawn.
    pub(crate) screen_reader_was_active: bool,
    /// Set while applying an event that every window receives, if another window announces the
    /// toast it shows.
    pub toasts_announced_elsewhere: bool,
    pub standalone_quick_ask: bool,
    pub local_ollama_detected: bool,
    pub secret_store_volatile: bool,
    /// Set to `(found, supported)` when a newer Shale build migrated the database
    /// schema underneath this running instance.
    pub schema_updated_restart_required: Option<(i64, i64)>,
    /// First messages whose conversation is being created, matched by `request_id`. The engine
    /// has them already. They are kept to give the text back if the create fails.
    pub pending_sends: Vec<PendingSend>,
    /// First messages whose create failed, kept until the user restores or discards them.
    pub failed_sends: Vec<PendingSend>,
    next_toast_id: u64,
    /// Where [`Self::sidebar_focus`] was last seen among the focusable rows, so the arrow keys
    /// continue from there after its row disappears.
    sidebar_focus_position: usize,
    sidebar_generation: u64,
    branch_map_generation: u64,
    context_gauge: ContextGauge,
    active_path_cache: RefCell<ActivePathCache>,
    arena_text_cache: RefCell<ArenaTextCache>,
    message_text_cache: RefCell<MessageTextCache>,
    /// Same as `message_text_cache`, for the reasoning text of messages.
    reasoning_text_cache: RefCell<MessageTextCache>,
    sidebar_cache: RefCell<SidebarCache>,
    branch_map_cache: RefCell<BranchMapCache>,
    pub(crate) model_picker_cache: RefCell<ModelPickerCache>,
}

impl Default for ShaleUiState {
    fn default() -> Self {
        let presets = builtin_presets();
        let active_preset_id = presets.first().map(|p| p.id);
        let mut state = Self {
            home_dir: None,
            mode: AppMode::Chat,
            settings_tab: SettingsTab::Providers,
            sidebar_collapsed: false,
            sidebar_focus: None,
            inspector_collapsed: true,
            inspector_user_pinned_open: false,
            inspector_tab: InspectorTab::default(),
            inspected_message_id: None,
            inspected_request_state: InspectedRequestState::default(),
            inspected_request_seq: 0,
            inspected_request_round: 0,
            inspected_request_copied_id: None,
            inspected_request_raw_json: false,
            artifact_pane: ArtifactPaneState::default(),
            inspector_system_prompt_open: false,
            reduced_motion: false,
            always_visible_focus_rings: false,
            language: UiLocale::En,
            language_at_start: UiLocale::En,
            show_perf_chip: false,
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            command_palette_no_match_feedback: false,
            global_search_open: false,
            global_search_role_filter: None,
            global_search_has_code_only: false,
            global_search_sort: SearchSort::Relevance,
            global_search_group_by_conversation: false,
            global_search_archived: SearchArchivedScope::Exclude,
            global_search_tag_filter: None,
            global_search_folder_filter: None,
            global_search_selected: 0,
            keyboard_cheatsheet_open: false,
            notification_history_open: false,
            quick_ask_open: false,
            pending_delete: None,
            pending_open_confirm: VecDeque::new(),
            slash_menu_open: false,
            slash_menu_selected: 0,
            slash_menu_navigated: false,
            mention_menu_open: false,
            mention_trigger: None,
            mention_selected: 0,
            indexed_files: Vec::new(),
            indexed_file_match_keys: Vec::new(),
            knowledge_preview_hits: Vec::new(),
            pending_url_fetches: Vec::new(),
            pending_image_conversions: Vec::new(),
            preview_attachment_id: None,
            opened_message_attachment: None,
            in_chat_find_open: false,
            in_chat_find_query: String::new(),
            in_chat_find_matches: Vec::new(),
            in_chat_find_matches_by_message: HashMap::new(),
            in_chat_find_matched_rows: Vec::new(),
            in_chat_find_auto_expanded_reasoning: HashSet::new(),
            in_chat_find_auto_expanded_tool_outputs: HashSet::new(),
            in_chat_find_current: 0,
            sidebar_search_query: String::new(),
            search_query: String::new(),
            search_hits: Vec::new(),
            search_elapsed_ms: 0,
            search_has_more: false,
            search_next_offset: 0,
            search_loading_more: false,
            search_query_truncated: false,
            search_request_seq: 0,
            last_applied_search_seq: 0,
            search_group_seq: 0,
            expanded_search_groups: HashMap::new(),
            search_index_status: SearchIndexStatus::Ready,
            search_results_incomplete: false,
            search_is_repeat: false,
            highlighted_message_id: None,
            pending_scroll_message_id: None,
            pending_scroll_may_switch_branch: false,
            is_dark: true,
            active_theme_name: "Shale Dark".into(),
            theme_follows_system: false,
            system_light_theme: DEFAULT_SYSTEM_LIGHT_THEME.into(),
            system_dark_theme: DEFAULT_SYSTEM_DARK_THEME.into(),
            system_is_dark: true,
            reported_system_is_dark: None,
            custom_themes: Vec::new(),
            ui_font_scale: 1.0,
            prose_size_px: 14.0,
            code_size_px: 13.0,
            line_height: 1.55,
            compact_density: false,
            send_mode: SendMode::EnterSends,
            window_id: WindowId::new(),
            multi_window_scoped: false,
            inherit_global_theme: false,
            accept_initial_conversation: false,
            conversations_loaded: false,
            preferences_hydrated: false,
            preference_states_before_hydration: Vec::new(),
            budget_awaiting_confirmation: None,
            unconfirmed_preferences: Vec::new(),
            last_loaded_preferences: None,
            default_chat_settings: None,
            saved_chat_settings: None,
            notices_shown_by_app: false,
            preferences_base: AppPreferences::default(),
            pending_conversation_id: None,
            initial_conversation_id: None,
            unrefreshed_conversation_id: None,
            pending_create_request_id: None,
            auto_title_conversations: true,
            auto_title_mode: AutoTitleMode::ActiveModel,
            show_timestamps: true,
            timestamp_offset: None,
            update_check_status: None,
            update_check_result: None,
            update_download_status: None,
            global_quick_ask_shortcut: DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into(),
            keybindings: Vec::new(),
            file_keybindings: Vec::new(),
            keep_in_tray: false,
            restore_last_conversation: true,
            global_hotkey_status: GlobalHotkeyStatus::default(),
            recording_global_shortcut: false,
            global_shortcut_conflict: None,
            recording_in_app_action: None,
            in_app_shortcut_conflict: None,
            last_keymap_issues: Vec::new(),
            conversations: Vec::new(),
            folders: Vec::new(),
            collapsed_folders: HashSet::new(),
            creating_folder: false,
            renaming_folder_id: None,
            show_archived: false,
            active_tag_filter: None,
            selected_conversation_ids: HashSet::new(),
            last_selected_conversation_id: None,
            bulk_move_picker_open: false,
            tagging_conversation_id: None,
            folder_ui: FolderUiState::default(),
            active_thread_menu_id: None,
            pending_delete_message_id: None,
            deleting_messages: HashSet::new(),
            renaming_conversation_id: None,
            active_tree: None,
            active_provider_id: None,
            active_provider_id_is_exact: false,
            active_model_was_picked: false,
            provider_id_before_repair: None,
            local_promise_was_adopted: false,
            preset_with_open_answer: None,
            unsaved_answer: None,
            submitted_presets: Vec::new(),
            unreadable_data: Vec::new(),
            active_scanned_url: None,
            active_provider: ProviderKind::Anthropic,
            active_model_id: DEFAULT_MODEL_ID.into(),
            model_params: ModelParams::default(),
            workspace_selection: None,
            active_model_chosen: false,
            active_endpoint: None,
            selection_follows_conversation: false,
            default_stand_in: StandIn::No,
            local_runtimes_probed: false,
            system_prompt_edited: false,
            unconfirmed_selection: None,
            models: builtin_model_catalog(),
            models_by_provider_id: HashMap::new(),
            saved_model_vision: HashMap::new(),
            tool_refusals: Vec::new(),
            providers: ProviderConfig::default_configs(),
            providers_loaded: false,
            submitted_arena_command: None,
            pending_arena_leave: None,
            configured_keys: Vec::new(),
            unreadable_key_provider_ids: Vec::new(),
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
            discovered_runtimes: Vec::new(),
            local_discovery_in_progress: false,
            local_models: HashMap::new(),
            last_import_summary: None,
            html_export_options: HtmlExportOptions::default(),
            last_html_export: None,
            sync_status: SyncStatus::default(),
            last_external_config_import: None,
            database_restore_prepared: false,
            database_restore_candidate: None,
            database_maintenance: DatabaseMaintenanceStatus::default(),
            last_database_compaction: None,
            last_attachment_blob_gc: None,
            presets,
            presets_loaded: false,
            active_preset_id,
            prompt_library: PromptLibrary::with_defaults(),
            mcp_servers: Vec::new(),
            elicitations: Vec::new(),
            mcp_tools: Vec::new(),
            mcp_catalog: McpCatalog::default(),
            pending_mcp_requests: Vec::new(),
            mcp_auth: Vec::new(),
            mcp_paused_servers: Vec::new(),
            always_allow_tools: HashSet::new(),
            staged_always_allow: HashMap::new(),
            unsaved_always_allow_revocations: HashSet::new(),
            expanded_mcp_permissions: HashSet::new(),
            expanded_mcp_definition: None,
            expanded_reasoning: HashSet::new(),
            expanded_tool_outputs: HashSet::new(),
            expanded_tool_args: HashSet::new(),
            expanded_sources: HashSet::new(),
            expanded_error_details: HashSet::new(),
            expanded_arena_error_details: HashSet::new(),
            knowledge_rag_enabled: true,
            knowledge_embeddings: shale_core::KnowledgeEmbeddingConfig::default(),
            web_search: shale_core::WebSearchConfig::default(),
            web_search_keys: Vec::new(),
            session_only_web_search_keys: Vec::new(),
            voice: VoiceConfig::default(),
            dictation: None,
            read_aloud: None,
            audio_models: HashMap::new(),
            knowledge_folders: Vec::new(),
            pending_folder_proposals: Vec::new(),
            knowledge_index_progress: HashMap::new(),
            expanded_knowledge_reports: HashSet::new(),
            conversation_knowledge_overrides: HashMap::new(),
            draft_knowledge_overrides: HashMap::new(),
            message_citations: HashMap::new(),
            message_citation_conversations: HashMap::new(),
            message_citation_order: VecDeque::new(),
            unsaved_reply_ids: HashSet::new(),
            copied_message_id: None,
            copied_plain_message_id: None,
            editing_message_id: None,
            composer_attachments: Vec::new(),
            refused_attachments: Vec::new(),
            stashed_composer_draft: None,
            composer_draft_model: None,
            arena_session: None,
            arena_slots: Vec::new(),
            arena_param_overrides: Vec::new(),
            arena_overrides_are_from_a_chat: false,
            arena_param_editor: None,
            arena_history: ArenaHistoryState::default(),
            arena_leaderboard: ArenaLeaderboardState::default(),
            arena_slots_customized: false,
            arena_branch_point: None,
            arena_sync_scroll: true,
            arena_diff_mode: false,
            arena_blind_mode: false,
            arena_blind_revealed: false,
            arena_display_order: Vec::new(),
            model_picker_target: None,
            model_picker_query: String::new(),
            model_picker_selected: 0,
            quick_ask: QuickAskState::default(),
            cost_summary: CostSummary::default(),
            cost_summaries: HashMap::new(),
            monthly_cost_summary: CostSummary::default(),
            cost_period: CostPeriod::Last30Days,
            usage_charts: HashMap::new(),
            usage_failures: HashSet::new(),
            awaited_usage_period: None,
            usage_table_open: false,
            collapsed_usage_providers: HashSet::new(),
            rating_summaries: HashMap::new(),
            rating_note_editor: None,
            monthly_budget_usd: 25.0,
            budget_warning_pct: 80.0,
            response_header_timeout_secs: shale_core::DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS,
            max_tool_rounds: shale_core::DEFAULT_MAX_TOOL_ROUNDS,
            auto_context_mode: shale_core::AutoContextMode::Off,
            auto_compact_threshold_pct: shale_core::DEFAULT_AUTO_COMPACT_THRESHOLD_PCT,
            tool_round_progress: HashMap::new(),
            context_trimmed_counts: HashMap::new(),
            ollama: BTreeMap::new(),
            confirm_over_budget_send: false,
            provider_prices: Vec::new(),
            context_budget_popover_open: false,
            pending_over_budget_confirm: false,
            pending_over_context_confirm: false,
            pending_over_context_bypass_budget: false,
            held_draft_cost_usd: 0.0,
            pending_text_only_images_confirm: false,
            pending_arena_over_budget_confirm: false,
            pending_paid_command: None,
            pending_arena_retry_column: None,
            compaction_in_progress: false,
            compacting_conversation_id: None,
            perf: PerfMetrics::default(),
            token_rate_samples: Vec::new(),
            notifications: Vec::new(),
            notification_duration: NotificationDuration::default(),
            system_notifications: false,
            check_updates_on_startup: false,
            activity: ActivityTracker::default(),
            window_inactive: false,
            notification_log: VecDeque::new(),
            polite_announcements: AnnouncementQueue::default(),
            assertive_announcements: AnnouncementQueue::default(),
            announced_reply_ids: HashSet::new(),
            screen_reader_was_active: false,
            toasts_announced_elsewhere: false,
            standalone_quick_ask: false,
            local_ollama_detected: false,
            secret_store_volatile: false,
            schema_updated_restart_required: None,
            pending_sends: Vec::new(),
            failed_sends: Vec::new(),
            next_toast_id: 1,
            sidebar_focus_position: 0,
            sidebar_generation: 1,
            branch_map_generation: 1,
            context_gauge: ContextGauge::default(),
            active_path_cache: RefCell::new(ActivePathCache::default()),
            arena_text_cache: RefCell::new(ArenaTextCache::default()),
            message_text_cache: RefCell::new(MessageTextCache::default()),
            reasoning_text_cache: RefCell::new(MessageTextCache::default()),
            sidebar_cache: RefCell::new(SidebarCache::default()),
            branch_map_cache: RefCell::new(BranchMapCache::default()),
            model_picker_cache: RefCell::new(ModelPickerCache::default()),
        };
        state.sync_default_arena_slots();
        state.preferences_base = state.to_preferences();
        state
    }
}
