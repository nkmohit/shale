//! Small types that several parts of the window state share: app mode, settings tabs, pending
//! work and the effect of an event.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::activity::ActivityEvent;
use shale_core::{
    AssistantPreset, Attachment, ConversationId, InstalledLocalModel, MessageId,
    MessageRequestSnapshot, ModelParams, PresetId, ProviderId, ProviderKind, ShaleThemeTokens,
};

use shale_core::SendMode;

use shale_core::PreferenceChange;

/// Item that a [`PendingDelete`] removes once the user confirms it.
#[derive(Debug, Clone, PartialEq)]
pub enum DeleteTarget {
    Conversation {
        conversation_id: ConversationId,
        message_count: usize,
        /// `None` until the engine has counted the branches of a thread that is not open.
        branch_count: Option<usize>,
    },
    Conversations {
        conversation_ids: Vec<ConversationId>,
        total_messages: usize,
    },
    ApiKey {
        provider_id: ProviderId,
        provider: ProviderKind,
        account: String,
    },
    WebSearchKey {
        backend: shale_core::WebSearchBackend,
    },
    ProviderConfig {
        provider_id: ProviderId,
    },
    Preset {
        preset_id: PresetId,
    },
    PromptTemplate {
        template_id: String,
        command: String,
    },
    KnowledgeFolder {
        folder_id: String,
        /// From [`KnowledgeFolder::remove_question`].
        question: String,
    },
    McpServer {
        server_id: String,
    },
    LocalModel {
        provider_id: ProviderId,
        /// Server that the dialog names. The model is deleted there or not at all.
        base_url: String,
        /// Replaced when the server lists the model again while the dialog is open.
        model: InstalledLocalModel,
    },
}

/// Delete request awaiting confirmation. Nothing is removed and no command is emitted until then.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingDelete {
    pub target: DeleteTarget,
    /// User-visible name of the item, shown in the dialog.
    pub name: String,
}

/// Incoming URL or opened file awaiting explicit user confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingOpenConfirm {
    ImportFile(shale_core::ImportFileProposal),
    McpInstall(shale_core::McpInstallProposal),
}

/// A [`PreferenceChange`] made in this window that no `PreferencesLoaded` has confirmed yet.
#[derive(Debug, Clone)]
pub struct UnconfirmedPreference {
    pub change: PreferenceChange,
    pub progress: PreferenceSaveProgress,
    /// When the user made the change, to order the changes of several windows.
    pub changed_at: std::time::Instant,
}

/// How far an [`UnconfirmedPreference`] got on its way to the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceSaveProgress {
    /// Waits for a pause in typing.
    Waiting,
    /// Sent to the engine, which has not answered yet.
    Sent,
    /// The engine could not save it. The window keeps showing it and sends it again with the
    /// next change, but a value stored later by another window is newer and replaces it.
    Failed,
}

static NEXT_CREATE_CONVERSATION_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a process-wide unique request ID for [`AppCommand::CreateConversation`] so
/// concurrent creates across multiple windows never collide.
#[must_use]
pub fn next_create_conversation_request_id() -> u64 {
    NEXT_CREATE_CONVERSATION_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

/// A model together with the provider instance that serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSelection {
    pub(crate) provider_id: Option<ProviderId>,
    pub(crate) provider: ProviderKind,
    pub(crate) model_id: String,
}

/// First message of a new chat. The engine has it already; this copy gives the text back when
/// the chat could not be created, and is dropped at the matching [`CoreEvent::ConversationCreated`].
#[derive(Debug, Clone)]
pub struct PendingSend {
    pub request_id: u64,
    pub content: String,
    pub attachments: Vec<Attachment>,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub params: ModelParams,
    pub use_knowledge: bool,
    /// Knowledge folder choices of the blank chat the message was sent from.
    pub knowledge_overrides: HashMap<String, bool>,
}

/// Top-level workspace mode shown in the title bar segmented switcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppMode {
    Chat,
    Arena,
    Settings,
}

impl AppMode {
    /// Human-readable segment label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Arena => "Arena",
            Self::Settings => "Settings",
        }
    }

    /// Key of the translated label in the message catalogs.
    #[must_use]
    pub const fn message_key(self) -> &'static str {
        match self {
            Self::Chat => "mode-chat",
            Self::Arena => "mode-arena",
            Self::Settings => "mode-settings",
        }
    }
}

/// Sub-navigation pages inside the Settings workspace mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsTab {
    General,
    Providers,
    Mcp,
    Appearance,
    Presets,
    Prompts,
    Keybindings,
    UsageCost,
    Data,
}

impl SettingsTab {
    /// Ordered list of all settings sections.
    pub const ALL: &'static [Self] = &[
        Self::General,
        Self::Providers,
        Self::Mcp,
        Self::Appearance,
        Self::Presets,
        Self::Prompts,
        Self::Keybindings,
        Self::UsageCost,
        Self::Data,
    ];

    /// Human-readable navigation label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Providers => "Providers",
            Self::Mcp => "MCP servers",
            Self::Appearance => "Appearance",
            Self::Presets => "Presets",
            Self::Prompts => "Prompts",
            Self::Keybindings => "Keyboard shortcuts",
            Self::UsageCost => "Usage & cost",
            Self::Data => "Data",
        }
    }

    /// Stable suffix used for `settings-nav-*` element and focus identifiers.
    #[must_use]
    pub const fn nav_id_suffix(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Providers => "Providers",
            Self::Mcp => "MCP Servers",
            Self::Appearance => "Appearance",
            Self::Presets => "Presets",
            Self::Prompts => "Prompts",
            Self::Keybindings => "Keybindings",
            Self::UsageCost => "Usage & Cost",
            Self::Data => "Data",
        }
    }

    /// Key of the translated navigation label in the message catalogs.
    #[must_use]
    pub const fn message_key(self) -> &'static str {
        match self {
            Self::General => "settings-tab-general",
            Self::Providers => "settings-tab-providers",
            Self::Mcp => "settings-tab-mcp",
            Self::Appearance => "settings-tab-appearance",
            Self::Presets => "settings-tab-presets",
            Self::Prompts => "settings-tab-prompts",
            Self::Keybindings => "settings-tab-keybindings",
            Self::UsageCost => "settings-tab-usage",
            Self::Data => "settings-tab-data",
        }
    }
}

/// Side effects requested by [`ShaleUiState::apply_core_event`] for the view layer.
#[derive(Debug, Default)]
pub struct CoreEventEffect {
    pub reset_scroller: Option<usize>,
    /// True when the active conversation changed to a different thread or was closed/deleted,
    /// signaling the view layer to clear per-conversation render and preview caches.
    pub conversation_changed: bool,
    pub remeasure_row: Option<usize>,
    /// Additional active-timeline row indices to remeasure alongside [`Self::remeasure_row`]
    /// (for example when bounded citation eviction removes an earlier active row's citations
    /// while adding citations to an incoming row).
    pub extra_remeasure_rows: Vec<usize>,
    pub scroll_to_end: bool,
    pub scroll_to_row: Option<usize>,
    /// Message on an inactive branch that the view must ask the engine to reveal.
    pub reveal_message: Option<(ConversationId, MessageId)>,
    pub imported_theme: Option<ShaleThemeTokens>,
    pub apply_preferences_theme: bool,
    pub apply_keybindings: bool,
    pub sync_send_mode: Option<SendMode>,
    pub sync_monthly_budget: Option<f64>,
    pub sync_knowledge_embeddings: bool,
    pub sync_web_search: bool,
    pub sync_voice: bool,
    /// Transcript to insert into the composer draft.
    pub insert_dictation: Option<String>,
    pub sync_provider_urls: bool,
    pub sync_provider_prices: bool,
    pub sync_secret_store_placeholders: bool,
    pub sync_model_params: bool,
    /// Save the preferences, because a provider that an earlier version stored turned out
    /// to be unreliable. Without this a restart would trust the stored ID again.
    pub persist_preferences: bool,
    /// A preset that this window could not save. Its text belongs back in the preset editor.
    pub unsaved_preset: Option<AssistantPreset>,
    /// Entry of [`ShaleUiState::failed_sends`] the view may put back into the composer, provided
    /// the composer (whose text only the view can read) is still empty.
    pub restore_failed_send: Option<u64>,
    /// Folder choices made before the conversation existed, to persist for it now.
    pub persist_knowledge_overrides: Option<(ConversationId, HashMap<String, bool>)>,
    pub open_quick_ask: bool,
    /// The open conversation changed in storage and must be loaded again.
    pub reload_conversation: Option<ConversationId>,
    /// Send [`ShaleUiState::repeat_global_search`], whose results can now be complete.
    pub repeat_global_search: bool,
    /// Text the composer must show because the event ended Edit & Branch mode. The matching
    /// attachments are already back in [`ShaleUiState::composer_attachments`].
    pub restore_composer_text: Option<String>,
    /// Arena prompt of this window that the engine did not send and that belongs back in the
    /// Arena composer.
    pub returned_arena_prompt: Option<String>,
    /// News for a user who may be looking elsewhere.
    pub activity: Option<ActivityEvent>,
    /// The open message's request snapshot should be (re)loaded if the Inspector Request tab is visible.
    pub refresh_inspected_request: bool,
}

/// Active tab inside the right Inspector panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    #[default]
    Overview,
    Message,
    Request,
}

/// Single-slot cache for the currently inspected message's redacted request snapshot.
///
/// Keeping at most one snapshot in memory avoids inflating working-set RSS across large chats.
#[derive(Debug, Clone, Default)]
pub enum InspectedRequestState {
    #[default]
    Idle,
    Loading {
        message_id: MessageId,
        request_seq: u64,
    },
    Loaded {
        message_id: MessageId,
        snapshot: Option<Arc<MessageRequestSnapshot>>,
        pretty_json: Option<gpui_kit::SharedString>,
    },
}

impl InspectedRequestState {
    /// Returns the loaded snapshot when it belongs to `message_id`.
    #[must_use]
    pub fn loaded_for(
        &self,
        message_id: MessageId,
    ) -> Option<Option<&Arc<MessageRequestSnapshot>>> {
        match self {
            Self::Loaded {
                message_id: loaded_id,
                snapshot,
                ..
            } if *loaded_id == message_id => Some(snapshot.as_ref()),
            _ => None,
        }
    }

    /// Returns the cached pretty-printed, redacted JSON for `message_id`, if loaded.
    #[must_use]
    pub fn pretty_json_for(&self, message_id: MessageId) -> Option<&gpui_kit::SharedString> {
        match self {
            Self::Loaded {
                message_id: loaded_id,
                pretty_json,
                ..
            } if *loaded_id == message_id => pretty_json.as_ref(),
            _ => None,
        }
    }

    /// Returns `true` if a request snapshot fetch is already in flight for `message_id`.
    #[must_use]
    pub fn is_loading(&self, message_id: MessageId) -> bool {
        matches!(self, Self::Loading { message_id: id, .. } if *id == message_id)
    }

    /// Returns the message ID associated with the current loading or loaded slot.
    #[must_use]
    pub const fn message_id(&self) -> Option<MessageId> {
        match self {
            Self::Idle => None,
            Self::Loading { message_id: id, .. } | Self::Loaded { message_id: id, .. } => Some(*id),
        }
    }
}

impl CoreEventEffect {
    /// Records an active-timeline row index that needs height remeasurement.
    ///
    /// The first row populates [`Self::remeasure_row`] to keep single-row hot paths
    /// allocation-free; any subsequent distinct rows are appended to
    /// [`Self::extra_remeasure_rows`].
    pub fn push_remeasure_row(&mut self, row_ix: usize) {
        match self.remeasure_row {
            None => self.remeasure_row = Some(row_ix),
            Some(existing) if existing == row_ix => {}
            Some(_) => {
                if !self.extra_remeasure_rows.contains(&row_ix) {
                    self.extra_remeasure_rows.push(row_ix);
                }
            }
        }
    }

    /// Returns all distinct row indices requested for height remeasurement.
    #[must_use]
    pub fn remeasure_rows(&self) -> Vec<usize> {
        let mut rows = Vec::with_capacity(
            usize::from(self.remeasure_row.is_some()) + self.extra_remeasure_rows.len(),
        );
        if let Some(row) = self.remeasure_row {
            rows.push(row);
        }
        for &row in &self.extra_remeasure_rows {
            if !rows.contains(&row) {
                rows.push(row);
            }
        }
        rows
    }
}
