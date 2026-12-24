//! Global shortcut registry, conflict detection, and [`HotkeyDaemon`] lifecycle orchestration.

use std::collections::BTreeMap;

use tokio::sync::mpsc;

use super::status::{
    conflict_fallback_instructions, failure_details_from_error, generic_fallback_instructions,
};
use super::{
    BackendAvailability, BackendKind, ConflictReport, GlobalShortcut, HotkeyBackend, HotkeyError,
    HotkeyEvent, HotkeyEventSink, InAppShortcut, Platform, RegisteredShortcut,
    RegistrationFailureReason, ShortcutBinding, ShortcutRejection, ShortcutRules,
    select_default_backend,
};

/// Current lifecycle state of a [`HotkeyDaemon`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    /// Created but not yet started.
    Idle,
    /// Running with an active platform backend.
    Running { backend: BackendKind },
    /// Running in non-fatal degraded mode (headless or portal/permission unavailable).
    Degraded {
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    },
    /// Cleanly shut down with all shortcuts unregistered.
    Stopped,
}

/// Outcome returned by [`HotkeyDaemon::start`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStartOutcome {
    /// Backend initialized normally and is ready to register shortcuts.
    Active { backend: BackendKind },
    /// Backend is unavailable; daemon degraded non-fatally with user guidance.
    Degraded {
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    },
}

/// Cross-platform lifecycle manager for global hotkeys.
///
/// Handles validation, platform normalization, conflict detection, atomic
/// rebinding, non-fatal degradation when the desktop portal or display server
/// is unavailable, and clean unregistration on shutdown and [`Drop`].
pub struct HotkeyDaemon {
    pub(super) backend: Box<dyn HotkeyBackend>,
    sink: HotkeyEventSink,
    pub(super) state: DaemonState,
    pub(super) bindings: BTreeMap<String, RegisteredShortcut>,
    shortcut_index: BTreeMap<GlobalShortcut, String>,
    pub(super) rules: ShortcutRules,
}

impl HotkeyDaemon {
    /// Creates a new [`HotkeyDaemon`] wrapping `backend` and delivering events
    /// into a pre-created [`HotkeyEventSink`].
    #[must_use]
    pub fn with_sink(backend: Box<dyn HotkeyBackend>, sink: HotkeyEventSink) -> Self {
        let rules = ShortcutRules::for_platform(backend.platform());
        Self {
            backend,
            sink,
            state: DaemonState::Idle,
            bindings: BTreeMap::new(),
            shortcut_index: BTreeMap::new(),
            rules,
        }
    }

    /// Also refuses shortcuts that Shale uses inside its own window.
    #[must_use]
    pub fn with_in_app_shortcuts(mut self, in_app: Vec<InAppShortcut>) -> Self {
        self.rules =
            ShortcutRules::for_platform(self.backend.platform()).with_in_app_shortcuts(in_app);
        self
    }

    /// Creates a new [`HotkeyDaemon`] wrapping `backend` and returns its
    /// non-blocking [`HotkeyEvent`] receiver.
    #[must_use]
    pub fn new(backend: Box<dyn HotkeyBackend>) -> (Self, mpsc::UnboundedReceiver<HotkeyEvent>) {
        let (sink, rx) = HotkeyEventSink::channel();
        (Self::with_sink(backend, sink), rx)
    }

    /// Creates a [`HotkeyDaemon`] using the auto-detected backend for the
    /// current operating system and desktop session.
    #[must_use]
    pub fn with_default_backend() -> (Self, mpsc::UnboundedReceiver<HotkeyEvent>) {
        Self::new(select_default_backend())
    }

    /// Returns the daemon's current lifecycle state.
    #[must_use]
    pub fn state(&self) -> &DaemonState {
        &self.state
    }

    /// Returns the underlying backend kind.
    #[must_use]
    pub fn backend_kind(&self) -> BackendKind {
        self.backend.kind()
    }

    /// Returns the target platform of the configured backend.
    #[must_use]
    pub fn platform(&self) -> Platform {
        self.backend.platform()
    }

    /// Returns `true` if the daemon started in non-fatal degraded mode.
    #[must_use]
    pub fn is_degraded(&self) -> bool {
        matches!(self.state, DaemonState::Degraded { .. })
    }

    /// Returns fallback instructions if the daemon is currently degraded.
    #[must_use]
    pub fn fallback_instructions(&self) -> Option<&str> {
        match &self.state {
            DaemonState::Degraded {
                fallback_instructions,
                ..
            } => Some(fallback_instructions.as_str()),
            _ => None,
        }
    }

    /// Returns all currently registered shortcuts managed by this daemon.
    #[must_use]
    pub fn registered_shortcuts(&self) -> Vec<RegisteredShortcut> {
        self.bindings.values().cloned().collect()
    }

    /// Looks up a registered shortcut by its ID.
    #[must_use]
    pub fn get_binding(&self, id: &str) -> Option<&RegisteredShortcut> {
        self.bindings.get(id)
    }

    /// Starts the hotkey daemon.
    ///
    /// If the backend reports unavailability (e.g. headless session, missing
    /// XDG GlobalShortcuts portal, or missing OS permissions), this method
    /// degrades cleanly instead of failing app startup, emits
    /// [`HotkeyEvent::PortalUnavailable`], and returns
    /// [`DaemonStartOutcome::Degraded`].
    pub fn start(&mut self) -> DaemonStartOutcome {
        if let Some(outcome) = self.current_outcome() {
            return outcome;
        }

        let backend_kind = self.backend.kind();
        if let BackendAvailability::Unavailable {
            reason,
            fallback_instructions,
        } = self.backend.availability()
        {
            return self.enter_degraded(backend_kind, reason, fallback_instructions);
        }

        match self.backend.start(self.sink.clone()) {
            Ok(()) => {
                self.state = DaemonState::Running {
                    backend: backend_kind,
                };
                DaemonStartOutcome::Active {
                    backend: backend_kind,
                }
            }
            Err(HotkeyError::PortalUnavailable {
                backend,
                reason,
                fallback_instructions,
            }) => self.enter_degraded(backend, reason, fallback_instructions),
            Err(HotkeyError::PermissionDenied {
                backend,
                detail,
                fallback_instructions,
            }) => self.enter_degraded(backend, detail, fallback_instructions),
            Err(other) => {
                let reason = other.to_string();
                let fallback_instructions =
                    generic_fallback_instructions(self.backend.platform(), backend_kind);
                self.enter_degraded(backend_kind, reason, fallback_instructions)
            }
        }
    }

    /// Probes the backend of a degraded daemon again, for example because the
    /// desktop portal started after Shale did. Does nothing in any other state.
    pub(super) fn reprobe_if_degraded(&mut self) {
        if !self.is_degraded() {
            return;
        }
        // A start that failed halfway can leave a backend session half open,
        // which would make the next start fail for that reason alone.
        if let Err(err) = self.backend.stop() {
            tracing::debug!(error = %err, "failed to reset hotkey backend before probing again");
        }
        self.state = DaemonState::Idle;
        self.start();
    }

    /// Start outcome matching the current state, or `None` when not started.
    pub(super) fn current_outcome(&self) -> Option<DaemonStartOutcome> {
        match &self.state {
            DaemonState::Running { backend } => {
                Some(DaemonStartOutcome::Active { backend: *backend })
            }
            DaemonState::Degraded {
                backend,
                reason,
                fallback_instructions,
            } => Some(DaemonStartOutcome::Degraded {
                backend: *backend,
                reason: reason.clone(),
                fallback_instructions: fallback_instructions.clone(),
            }),
            DaemonState::Idle | DaemonState::Stopped => None,
        }
    }

    /// Starts the daemon and registers the default Quick Ask global shortcut
    /// when the backend is active.
    ///
    /// Degraded startup or registration failures are logged and emitted on the
    /// event channel without failing application startup.
    pub fn start_with_quick_ask(&mut self) -> DaemonStartOutcome {
        self.start_with_quick_ask_shortcut(GlobalShortcut::default_quick_ask())
    }

    /// Like [`Self::start_with_quick_ask`], but binds Quick Ask to `shortcut`
    /// (the user's saved preference) instead of the built-in default.
    pub fn start_with_quick_ask_shortcut(
        &mut self,
        shortcut: GlobalShortcut,
    ) -> DaemonStartOutcome {
        let outcome = self.start();
        if let DaemonStartOutcome::Active { backend } = &outcome {
            match self.register(ShortcutBinding {
                shortcut,
                ..ShortcutBinding::default_quick_ask()
            }) {
                Ok(registered) => {
                    tracing::info!(
                        backend = %backend,
                        shortcut = %registered.effective,
                        "registered global Quick Ask hotkey"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        backend = %backend,
                        error = %err,
                        "failed to register global Quick Ask hotkey"
                    );
                }
            }
        }
        outcome
    }

    fn enter_degraded(
        &mut self,
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    ) -> DaemonStartOutcome {
        tracing::info!(
            backend = %backend,
            reason = %reason,
            "global hotkey daemon entering non-fatal degraded mode"
        );
        self.sink.emit(HotkeyEvent::PortalUnavailable {
            backend,
            reason: reason.clone(),
            fallback_instructions: fallback_instructions.clone(),
        });
        self.state = DaemonState::Degraded {
            backend,
            reason: reason.clone(),
            fallback_instructions: fallback_instructions.clone(),
        };
        DaemonStartOutcome::Degraded {
            backend,
            reason,
            fallback_instructions,
        }
    }

    /// Checks whether `shortcut` conflicts with an existing binding or the shortcut rules.
    #[must_use]
    pub fn detect_conflict(
        &self,
        shortcut: GlobalShortcut,
        ignore_id: Option<&str>,
    ) -> Option<ConflictReport> {
        let platform = self.backend.platform();
        let normalized = shortcut.normalize_for_platform(platform);

        if let Err(rejection) = self.rules.check(normalized) {
            return Some(ConflictReport {
                shortcut: normalized,
                conflicting_id: None,
                is_system_reserved: matches!(rejection, ShortcutRejection::Reserved { .. }),
                message: rejection.to_string(),
            });
        }

        if let Some(existing_id) = self.shortcut_index.get(&normalized)
            && ignore_id != Some(existing_id.as_str())
        {
            return Some(ConflictReport {
                shortcut: normalized,
                conflicting_id: Some(existing_id.clone()),
                is_system_reserved: false,
                message: format!(
                    "{} is already assigned to '{existing_id}'",
                    normalized.format_for_platform(platform)
                ),
            });
        }

        None
    }

    /// Registers a global shortcut binding after validation and conflict checks.
    ///
    /// If the daemon is still [`DaemonState::Idle`], this starts it first.
    pub fn register(
        &mut self,
        binding: ShortcutBinding,
    ) -> Result<RegisteredShortcut, HotkeyError> {
        if matches!(self.state, DaemonState::Stopped) {
            return Err(HotkeyError::AlreadyStopped);
        }
        if matches!(self.state, DaemonState::Idle) {
            let _ = self.start();
        }

        let platform = self.backend.platform();
        let normalized = binding.shortcut.normalize_for_platform(platform);

        if let Err(rejection) = self.rules.check(binding.shortcut) {
            let err = HotkeyError::from_rejection(&binding.id, binding.shortcut, rejection);
            self.report_refusal(
                &binding.id,
                normalized,
                &err,
                conflict_fallback_instructions(platform, normalized),
            );
            return Err(err);
        }

        if self.bindings.contains_key(&binding.id) {
            let err = HotkeyError::DuplicateId {
                id: binding.id.clone(),
            };
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: binding.id.clone(),
                shortcut: normalized,
                reason: RegistrationFailureReason::Conflict {
                    existing_id: Some(binding.id),
                    detail: err.to_string(),
                },
                fallback_instructions: conflict_fallback_instructions(platform, normalized),
            });
            return Err(err);
        }

        if let Some(existing_id) = self.shortcut_index.get(&normalized).cloned() {
            let detail = format!(
                "{} is already bound to '{existing_id}'",
                normalized.format_for_platform(platform)
            );
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: binding.id.clone(),
                shortcut: normalized,
                reason: RegistrationFailureReason::Conflict {
                    existing_id: Some(existing_id.clone()),
                    detail: detail.clone(),
                },
                fallback_instructions: conflict_fallback_instructions(platform, normalized),
            });
            return Err(HotkeyError::Conflict {
                id: binding.id,
                shortcut: normalized,
                conflicting_id: Some(existing_id),
                detail,
            });
        }

        if let DaemonState::Degraded {
            backend,
            reason,
            fallback_instructions,
        } = &self.state
        {
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: binding.id,
                shortcut: normalized,
                reason: RegistrationFailureReason::BackendUnavailable {
                    detail: reason.clone(),
                },
                fallback_instructions: fallback_instructions.clone(),
            });
            return Err(HotkeyError::PortalUnavailable {
                backend: *backend,
                reason: reason.clone(),
                fallback_instructions: fallback_instructions.clone(),
            });
        }

        let normalized_binding = ShortcutBinding {
            id: binding.id,
            action: binding.action,
            shortcut: normalized,
            description: binding.description,
        };

        match self.backend.register(&normalized_binding) {
            Ok(mut registered) => {
                registered.requested = binding.shortcut;
                let effective_normalized = registered.effective.normalize_for_platform(platform);
                registered.effective = effective_normalized;
                self.shortcut_index
                    .insert(effective_normalized, registered.id.clone());
                self.bindings
                    .insert(registered.id.clone(), registered.clone());
                Ok(registered)
            }
            Err(err) => {
                let (reason, fallback) = failure_details_from_error(&err, platform, normalized);
                self.sink.emit(HotkeyEvent::RegistrationFailed {
                    id: normalized_binding.id,
                    shortcut: normalized,
                    reason,
                    fallback_instructions: fallback,
                });
                Err(err)
            }
        }
    }

    /// Tells the user that the rules refused `shortcut`.
    pub(super) fn report_refusal(
        &self,
        id: &str,
        shortcut: GlobalShortcut,
        err: &HotkeyError,
        fallback_instructions: String,
    ) {
        let (reason, _) = failure_details_from_error(err, self.backend.platform(), shortcut);
        self.sink.emit(HotkeyEvent::RegistrationFailed {
            id: id.to_owned(),
            shortcut,
            reason,
            fallback_instructions,
        });
    }

    /// Rebinds an existing shortcut ID to a new shortcut, rolling back to the
    /// prior shortcut if registering the new one fails.
    pub fn rebind(
        &mut self,
        id: &str,
        new_shortcut: GlobalShortcut,
    ) -> Result<RegisteredShortcut, HotkeyError> {
        if matches!(self.state, DaemonState::Stopped) {
            return Err(HotkeyError::AlreadyStopped);
        }
        let Some(previous) = self.bindings.get(id).cloned() else {
            return Err(HotkeyError::NotRegistered { id: id.to_owned() });
        };

        let platform = self.backend.platform();
        let normalized_new = new_shortcut.normalize_for_platform(platform);
        self.rules
            .check(new_shortcut)
            .map_err(|rejection| HotkeyError::from_rejection(id, new_shortcut, rejection))?;

        if let Some(conflict) = self.detect_conflict(normalized_new, Some(id)) {
            let err = HotkeyError::Conflict {
                id: id.to_owned(),
                shortcut: normalized_new,
                conflicting_id: conflict.conflicting_id.clone(),
                detail: conflict.message.clone(),
            };
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: id.to_owned(),
                shortcut: normalized_new,
                reason: RegistrationFailureReason::Conflict {
                    existing_id: conflict.conflicting_id,
                    detail: conflict.message,
                },
                fallback_instructions: conflict_fallback_instructions(platform, normalized_new),
            });
            return Err(err);
        }

        if normalized_new == previous.effective {
            return self.restore_lost_binding(id);
        }

        // Release old shortcut before acquiring the new one.
        self.unregister(id)?;

        let replacement = ShortcutBinding {
            id: previous.id.clone(),
            action: previous.action.clone(),
            shortcut: new_shortcut,
            description: previous.description.clone(),
        };

        match self.register(replacement) {
            Ok(updated) => Ok(updated),
            Err(err) => {
                // Best-effort rollback to preserve previous working shortcut.
                let rollback = ShortcutBinding {
                    id: previous.id,
                    action: previous.action,
                    shortcut: previous.requested,
                    description: previous.description,
                };
                if let Err(rollback_err) = self.register(rollback) {
                    tracing::warn!(
                        error = %rollback_err,
                        "failed to restore previous global shortcut after rebind error"
                    );
                }
                Err(err)
            }
        }
    }

    /// Registers a bound shortcut again if it has stopped working. The binding
    /// stays if that fails, so that it can be tried once more later.
    pub(super) fn restore_lost_binding(
        &mut self,
        id: &str,
    ) -> Result<RegisteredShortcut, HotkeyError> {
        let Some(previous) = self.bindings.get(id).cloned() else {
            return Err(HotkeyError::NotRegistered { id: id.to_owned() });
        };
        if self.backend.binding_problem(id).is_none() {
            return Ok(previous);
        }
        let restored = self.backend.restore_binding(id)?;
        self.shortcut_index.remove(&previous.effective);
        let registered = RegisteredShortcut {
            requested: previous.requested,
            effective: restored
                .effective
                .normalize_for_platform(self.backend.platform()),
            ..restored
        };
        self.shortcut_index
            .insert(registered.effective, id.to_owned());
        self.bindings.insert(id.to_owned(), registered.clone());
        Ok(registered)
    }

    /// Tries once to get a Quick Ask shortcut back after the backend lost its
    /// connection. Returns whether to try again later.
    ///
    /// Binding may show a dialog of the desktop. `may_bind` therefore allows it
    /// only once, and a user who declines or misses it is not asked again.
    pub(super) fn recover_quick_ask(&mut self, may_bind: &mut bool) -> bool {
        let id = super::QUICK_ASK_SHORTCUT_ID;
        let Some(binding) = self.bindings.get(id) else {
            return false;
        };
        let shortcut = binding.effective;
        if self.backend.binding_problem(id).is_none() {
            return false;
        }
        if let Err(err) = self.backend.reconnect() {
            tracing::debug!(error = %err, "global hotkey backend cannot reconnect yet");
            return true;
        }
        if std::mem::take(may_bind)
            && let Err(err) = self.restore_lost_binding(id)
        {
            tracing::warn!(error = %err, "failed to bind the global Quick Ask shortcut again");
        }
        let status = self.status_snapshot(id, &shortcut.to_string());
        if let (Some(problem), Some(fallback_instructions)) = (
            self.backend.binding_problem(id),
            status.fallback_instructions.clone(),
        ) {
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: id.to_owned(),
                shortcut,
                reason: RegistrationFailureReason::BackendUnavailable { detail: problem },
                fallback_instructions,
            });
        }
        self.sink.emit(HotkeyEvent::StatusChanged(status));
        false
    }

    /// Lets the backend report on `lost` when the system drops its connection.
    pub(super) fn watch_connection(&mut self, lost: std::sync::mpsc::Sender<()>) -> bool {
        self.backend.watch_connection(lost)
    }

    /// Unregisters a previously registered shortcut by ID.
    pub fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        let Some(existing) = self.bindings.remove(id) else {
            return Err(HotkeyError::NotRegistered { id: id.to_owned() });
        };
        self.shortcut_index.remove(&existing.effective);
        self.backend.unregister(id)
    }

    /// Cleanly unregisters all active shortcuts and stops the underlying backend.
    ///
    /// Safe to call multiple times (idempotent).
    pub fn shutdown(&mut self) -> Result<(), HotkeyError> {
        if matches!(self.state, DaemonState::Stopped) {
            return Ok(());
        }

        let ids: Vec<String> = self.bindings.keys().cloned().collect();
        let mut first_error: Option<HotkeyError> = None;

        for id in ids {
            if let Some(removed) = self.bindings.remove(&id) {
                self.shortcut_index.remove(&removed.effective);
            }
            if let Err(err) = self.backend.unregister(&id)
                && first_error.is_none()
            {
                first_error = Some(err);
            }
        }

        if let Err(err) = self.backend.stop()
            && first_error.is_none()
        {
            first_error = Some(err);
        }

        self.state = DaemonState::Stopped;
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for HotkeyDaemon {
    fn drop(&mut self) {
        if let Err(err) = self.shutdown() {
            tracing::debug!(error = %err, "error while shutting down hotkey daemon on drop");
        }
    }
}
