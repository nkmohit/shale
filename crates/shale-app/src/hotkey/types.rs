//! Shared hotkey action, event, error, binding, and [`HotkeyBackend`] trait definitions.

use std::error::Error;
use std::fmt;

use shale_core::{CoreEvent, GlobalHotkeyStatus, NotificationLevel};
use tokio::sync::mpsc;

use super::{
    GlobalShortcut, Platform, QUICK_ASK_SHORTCUT_ID, ShortcutParseError, ShortcutRejection,
};

/// High-level Shale action invoked when a global shortcut fires.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    /// Toggle and focus the Quick Ask floating overlay.
    ToggleQuickAsk,
    /// Focus or restore the main Shale window.
    FocusMainWindow,
    /// Start a new conversation in the main window.
    NewConversation,
    /// Application-defined custom action identifier.
    Custom(String),
}

impl HotkeyAction {
    /// Returns a human-readable description suitable for OS/portal shortcut dialogs.
    #[must_use]
    pub fn default_description(&self) -> String {
        match self {
            Self::ToggleQuickAsk => "Toggle Shale Quick Ask".to_owned(),
            Self::FocusMainWindow => "Focus Shale Window".to_owned(),
            Self::NewConversation => "Start New Shale Conversation".to_owned(),
            Self::Custom(name) => format!("Shale Action: {name}"),
        }
    }
}

/// Identifies which hotkey backend implementation is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendKind {
    WaylandXdgPortal,
    X11,
    MacOs,
    Windows,
    HeadlessFallback,
    Mock,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WaylandXdgPortal => write!(f, "Wayland XDG GlobalShortcuts Portal"),
            Self::X11 => write!(f, "Linux X11 KeyGrab"),
            Self::MacOs => write!(f, "macOS Global Hotkey"),
            Self::Windows => write!(f, "Windows RegisterHotKey"),
            Self::HeadlessFallback => write!(f, "Headless Fallback"),
            Self::Mock => write!(f, "Mock Hotkey Backend"),
        }
    }
}

/// Desired shortcut registration request submitted to [`HotkeyDaemon`](super::HotkeyDaemon).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutBinding {
    pub id: String,
    pub action: HotkeyAction,
    pub shortcut: GlobalShortcut,
    pub description: String,
}

impl ShortcutBinding {
    /// Creates a new shortcut binding with an explicit description.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        action: HotkeyAction,
        shortcut: GlobalShortcut,
        description: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            action,
            shortcut,
            description: description.into(),
        }
    }

    /// Creates the default binding for toggling Quick Ask (`CmdOrCtrl+Shift+Space`).
    #[must_use]
    pub fn default_quick_ask() -> Self {
        Self {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            action: HotkeyAction::ToggleQuickAsk,
            shortcut: GlobalShortcut::default_quick_ask(),
            description: HotkeyAction::ToggleQuickAsk.default_description(),
        }
    }
}

/// Active shortcut registration confirmed by a [`HotkeyBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredShortcut {
    pub id: String,
    pub action: HotkeyAction,
    pub requested: GlobalShortcut,
    /// Effective shortcut normalized for the host platform (or reassigned by the XDG portal).
    pub effective: GlobalShortcut,
    pub description: String,
    pub backend: BackendKind,
    /// Optional human-readable trigger description returned by the desktop portal.
    pub portal_trigger_description: Option<String>,
}

/// Detailed reason a shortcut registration failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationFailureReason {
    Conflict {
        existing_id: Option<String>,
        detail: String,
    },
    PermissionDenied {
        detail: String,
    },
    ReservedBySystem {
        detail: String,
    },
    InvalidShortcut {
        detail: String,
    },
    BackendUnavailable {
        detail: String,
    },
    BackendError {
        detail: String,
    },
}

impl fmt::Display for RegistrationFailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict {
                existing_id: Some(existing),
                detail,
            } => write!(f, "conflicts with '{existing}' ({detail})"),
            Self::Conflict {
                existing_id: None,
                detail,
            } => write!(f, "already in use ({detail})"),
            Self::PermissionDenied { detail } => write!(f, "permission denied ({detail})"),
            Self::ReservedBySystem { detail } => write!(f, "reserved by OS ({detail})"),
            Self::InvalidShortcut { detail } => write!(f, "invalid shortcut ({detail})"),
            Self::BackendUnavailable { detail } => write!(f, "backend unavailable ({detail})"),
            Self::BackendError { detail } => write!(f, "{detail}"),
        }
    }
}

/// Events emitted asynchronously by the global hotkey subsystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyEvent {
    /// A registered global shortcut was triggered.
    Triggered {
        id: String,
        action: HotkeyAction,
        shortcut: GlobalShortcut,
        backend: BackendKind,
        timestamp_ms: Option<u64>,
    },
    /// Registering or rebinding a shortcut failed.
    RegistrationFailed {
        id: String,
        shortcut: GlobalShortcut,
        reason: RegistrationFailureReason,
        fallback_instructions: String,
    },
    /// The native global shortcut portal or display server is unavailable.
    PortalUnavailable {
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    },
    /// A shortcut stopped or started working without a request from Shale, for
    /// example because the keyboard layout changed or the desktop portal restarted.
    StatusChanged(GlobalHotkeyStatus),
}

/// Maps a [`HotkeyEvent`] from [`HotkeyDaemon`](super::HotkeyDaemon) into a UI-consumable [`CoreEvent`].
///
/// - [`HotkeyAction::ToggleQuickAsk`] triggers [`CoreEvent::QuickAskTriggered`]
///   so the hotkey router opens or toggles the floating Quick Ask panel.
/// - [`HotkeyEvent::RegistrationFailed`] surfaces an actionable warning
///   notification with fallback instructions.
/// - [`HotkeyEvent::PortalUnavailable`] is logged at `info` level without
///   emitting a repetitive startup toast on headless or unsupported desktops.
#[must_use]
pub fn hotkey_event_to_core_event(event: HotkeyEvent) -> Option<CoreEvent> {
    match event {
        HotkeyEvent::Triggered {
            id,
            action,
            shortcut,
            backend,
            timestamp_ms,
        } => {
            tracing::debug!(
                id = %id,
                action = ?action,
                shortcut = %shortcut,
                backend = %backend,
                timestamp_ms = ?timestamp_ms,
                "global hotkey triggered"
            );
            match action {
                HotkeyAction::ToggleQuickAsk => Some(CoreEvent::QuickAskTriggered),
                HotkeyAction::FocusMainWindow
                | HotkeyAction::NewConversation
                | HotkeyAction::Custom(_) => None,
            }
        }
        HotkeyEvent::RegistrationFailed {
            id,
            shortcut,
            reason,
            fallback_instructions,
        } => {
            tracing::warn!(
                id = %id,
                shortcut = %shortcut,
                reason = %reason,
                "global hotkey registration failed"
            );
            Some(CoreEvent::Notification {
                level: NotificationLevel::Warning,
                title: "Global Hotkey Unavailable".to_owned(),
                message: format!(
                    "Could not register global shortcut {shortcut} for '{id}': {reason}. {fallback_instructions}"
                ),
            })
        }
        HotkeyEvent::PortalUnavailable {
            backend,
            reason,
            fallback_instructions,
        } => {
            tracing::info!(
                backend = %backend,
                reason = %reason,
                fallback = %fallback_instructions,
                "global hotkey backend unavailable; falling back to in-app shortcut"
            );
            None
        }
        HotkeyEvent::StatusChanged(status) => {
            tracing::info!(
                state = ?status.state,
                backend = %status.backend,
                diagnostic = status.diagnostic.as_deref().unwrap_or_default(),
                "global hotkey status changed"
            );
            Some(CoreEvent::GlobalHotkeyStatusUpdated { status })
        }
    }
}

/// Hotkey events that can wait while the UI thread is busy.
const HOTKEY_EVENT_CAPACITY: usize = 64;

/// Slots that presses leave free, so that a failed registration always gets through.
const HOTKEY_SLOTS_FOR_FAILURES: usize = 32;

/// Non-blocking, thread-safe event sink delivering [`HotkeyEvent`]s without polling.
#[derive(Clone, Debug)]
pub struct HotkeyEventSink {
    tx: mpsc::Sender<HotkeyEvent>,
}

impl HotkeyEventSink {
    /// Creates a connected sink and receiver pair.
    #[must_use]
    pub fn channel() -> (Self, mpsc::Receiver<HotkeyEvent>) {
        let (tx, rx) = mpsc::channel(HOTKEY_EVENT_CAPACITY);
        (Self { tx }, rx)
    }

    /// Emits an event into the receiver queue without blocking.
    ///
    /// Presses beyond the ones that already wait are dropped: they would only open the
    /// same Quick Ask again. Returns `false` if the receiver has been dropped.
    pub fn emit(&self, event: HotkeyEvent) -> bool {
        if self.tx.is_closed() {
            return false;
        }
        if matches!(event, HotkeyEvent::Triggered { .. })
            && self.tx.capacity() <= HOTKEY_SLOTS_FOR_FAILURES
        {
            tracing::debug!("dropped a repeated hotkey press; earlier ones still wait");
            return true;
        }
        match self.tx.try_send(event) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(event)) => {
                tracing::warn!(?event, "hotkey event queue is full; dropped an event");
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }
}

/// Availability status reported by a [`HotkeyBackend`] before startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendAvailability {
    Available,
    Unavailable {
        reason: String,
        fallback_instructions: String,
    },
}

/// Errors returned by [`HotkeyDaemon`](super::HotkeyDaemon) and [`HotkeyBackend`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyError {
    Parse(ShortcutParseError),
    Conflict {
        id: String,
        shortcut: GlobalShortcut,
        conflicting_id: Option<String>,
        detail: String,
    },
    ReservedShortcut {
        shortcut: GlobalShortcut,
        reason: String,
    },
    UnsafeGlobalShortcut {
        shortcut: GlobalShortcut,
        reason: String,
    },
    DuplicateId {
        id: String,
    },
    NotRegistered {
        id: String,
    },
    PermissionDenied {
        backend: BackendKind,
        detail: String,
        fallback_instructions: String,
    },
    PortalUnavailable {
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    },
    BackendFailure {
        backend: BackendKind,
        detail: String,
    },
    AlreadyStopped,
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(err) => write!(f, "shortcut parse error: {err}"),
            Self::Conflict {
                id,
                shortcut,
                conflicting_id,
                detail,
            } => match conflicting_id {
                Some(existing) => write!(
                    f,
                    "shortcut {shortcut} for '{id}' conflicts with existing binding '{existing}': {detail}"
                ),
                None => write!(
                    f,
                    "shortcut {shortcut} for '{id}' is already in use: {detail}"
                ),
            },
            Self::ReservedShortcut { shortcut, reason } => {
                write!(f, "shortcut {shortcut} is reserved by the OS: {reason}")
            }
            Self::UnsafeGlobalShortcut { shortcut, reason } => {
                write!(f, "shortcut {shortcut} cannot be a global hotkey: {reason}")
            }
            Self::DuplicateId { id } => write!(f, "shortcut ID '{id}' is already registered"),
            Self::NotRegistered { id } => write!(f, "shortcut ID '{id}' is not registered"),
            Self::PermissionDenied {
                backend,
                detail,
                fallback_instructions,
            } => write!(
                f,
                "{backend} permission denied ({detail}). {fallback_instructions}"
            ),
            Self::PortalUnavailable {
                backend,
                reason,
                fallback_instructions,
            } => write!(
                f,
                "{backend} unavailable ({reason}). {fallback_instructions}"
            ),
            Self::BackendFailure { backend, detail } => {
                write!(f, "{backend} error: {detail}")
            }
            Self::AlreadyStopped => write!(f, "hotkey daemon has already been stopped"),
        }
    }
}

impl Error for HotkeyError {}

impl HotkeyError {
    /// Turns a refusal by [`ShortcutRules`](super::ShortcutRules) into a daemon error.
    pub(super) fn from_rejection(
        id: &str,
        shortcut: GlobalShortcut,
        rejection: ShortcutRejection,
    ) -> Self {
        match rejection {
            ShortcutRejection::Unsafe { reason } => Self::UnsafeGlobalShortcut { shortcut, reason },
            ShortcutRejection::Reserved { reason } => Self::ReservedShortcut { shortcut, reason },
            ShortcutRejection::InApp { reason } => Self::Conflict {
                id: id.to_owned(),
                shortcut,
                conflicting_id: None,
                detail: reason,
            },
        }
    }
}

impl From<ShortcutParseError> for HotkeyError {
    fn from(err: ShortcutParseError) -> Self {
        Self::Parse(err)
    }
}

/// Report describing a detected shortcut conflict for UI shortcut recorders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictReport {
    pub shortcut: GlobalShortcut,
    pub conflicting_id: Option<String>,
    pub is_system_reserved: bool,
    pub message: String,
}

/// Platform backend interface implemented by OS-specific global shortcut adapters.
pub trait HotkeyBackend: Send + Sync {
    /// Identifies this backend implementation.
    fn kind(&self) -> BackendKind;

    /// Target platform used for normalizing `CmdOrCtrl` shortcuts.
    fn platform(&self) -> Platform {
        Platform::current()
    }

    /// Probes whether the backend can operate in the current environment.
    fn availability(&self) -> BackendAvailability;

    /// Starts the backend listener and connects the non-blocking [`HotkeyEventSink`].
    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError>;

    /// Registers a platform-normalized shortcut with the OS or portal.
    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError>;

    /// Unregisters a previously registered shortcut by ID.
    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError>;

    /// Returns all currently active shortcut registrations held by this backend.
    fn active_bindings(&self) -> Vec<RegisteredShortcut>;

    /// Why the shortcut registered under `id` does not work now, although it was
    /// registered and nobody unregistered it. `None` while it works.
    fn binding_problem(&self, _id: &str) -> Option<String> {
        None
    }

    /// Registers a shortcut again that has a [`Self::binding_problem`]. This may
    /// show a dialog of the desktop, like [`Self::register`].
    fn restore_binding(&mut self, id: &str) -> Result<RegisteredShortcut, HotkeyError> {
        Err(HotkeyError::NotRegistered { id: id.to_owned() })
    }

    /// Asks the backend to report on `lost` each time the system drops its
    /// connection. Returns `false` if this backend has none that can be lost.
    fn watch_connection(&mut self, _lost: std::sync::mpsc::Sender<()>) -> bool {
        false
    }

    /// Opens a lost connection again. Never shows a dialog, so the shortcuts may
    /// still need [`Self::restore_binding`] afterwards.
    fn reconnect(&mut self) -> Result<(), HotkeyError> {
        Ok(())
    }

    /// Releases all registered shortcuts and stops any listener session.
    fn stop(&mut self) -> Result<(), HotkeyError>;
}
