//! Hotkey diagnostic status snapshots, Quick Ask rebinding helper, and fallback guidance.

use super::{
    BackendAvailability, BackendKind, DaemonState, GlobalShortcut, HotkeyAction, HotkeyDaemon,
    HotkeyError, Platform, QUICK_ASK_SHORTCUT_ID, RegisteredShortcut, RegistrationFailureReason,
    ShortcutBinding, ShortcutRules, parse_shortcut, select_default_backend,
};

impl HotkeyDaemon {
    /// Snapshots the daemon's current lifecycle state, backend, and active binding
    /// for `shortcut_id` into a serializable [`shale_core::GlobalHotkeyStatus`]
    /// suitable for Settings UI diagnostics.
    #[must_use]
    pub fn status_snapshot(
        &self,
        shortcut_id: &str,
        fallback_shortcut: &str,
    ) -> shale_core::GlobalHotkeyStatus {
        let binding = self.bindings.get(shortcut_id);
        let shortcut = binding
            .map(|b| b.effective.format_for_platform(self.backend.platform()))
            .unwrap_or_else(|| {
                parse_shortcut(fallback_shortcut)
                    .map(|s| s.format_for_platform(self.backend.platform()))
                    .unwrap_or_else(|_| fallback_shortcut.to_owned())
            });
        let portal_trigger_description = binding.and_then(|b| b.portal_trigger_description.clone());

        match &self.state {
            DaemonState::Idle | DaemonState::Stopped => shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Inactive,
                backend: self.backend.kind().to_string(),
                shortcut,
                portal_trigger_description,
                diagnostic: Some("Global hotkey daemon is not running.".to_owned()),
                fallback_instructions: None,
            },
            DaemonState::Running { backend } => {
                if let Some(binding) = binding {
                    let platform = self.backend.platform();
                    match self.backend.binding_problem(shortcut_id) {
                        Some(problem) => lost_binding_status(binding, platform, problem),
                        None => active_binding_status(binding, platform),
                    }
                } else {
                    shale_core::GlobalHotkeyStatus {
                        state: shale_core::GlobalHotkeyState::Inactive,
                        backend: backend.to_string(),
                        shortcut,
                        portal_trigger_description: None,
                        diagnostic: Some(format!(
                            "Global shortcut '{shortcut_id}' is not currently bound."
                        )),
                        fallback_instructions: None,
                    }
                }
            }
            DaemonState::Degraded {
                backend,
                reason,
                fallback_instructions,
            } => {
                let state = if reason.to_ascii_lowercase().contains("permission")
                    || reason.to_ascii_lowercase().contains("accessibility")
                {
                    shale_core::GlobalHotkeyState::PermissionDenied
                } else {
                    shale_core::GlobalHotkeyState::Degraded
                };
                shale_core::GlobalHotkeyStatus {
                    state,
                    backend: backend.to_string(),
                    shortcut,
                    portal_trigger_description,
                    diagnostic: Some(reason.clone()),
                    fallback_instructions: Some(fallback_instructions.clone()),
                }
            }
        }
    }

    /// Reports the Quick Ask shortcut status, first retrying registration when a
    /// running daemon does not hold `configured_shortcut` (for example because
    /// another application owned it earlier). A degraded daemon probes its
    /// backend again first, because the desktop portal may have started since. A
    /// shortcut that was bound and has stopped working is bound again.
    ///
    /// Compares against the *requested* shortcut because a desktop portal may
    /// legitimately grant a different effective one, which must not be rebound
    /// on every refresh.
    pub fn refresh_quick_ask_status(
        &mut self,
        configured_shortcut: &str,
    ) -> shale_core::GlobalHotkeyStatus {
        self.reprobe_if_degraded();
        let platform = self.backend.platform();
        let holds_configured = match (
            self.bindings.get(QUICK_ASK_SHORTCUT_ID),
            parse_shortcut(configured_shortcut),
        ) {
            (Some(binding), Ok(configured)) => {
                binding.requested.normalize_for_platform(platform)
                    == configured.normalize_for_platform(platform)
            }
            _ => false,
        };
        let can_register = matches!(self.state, DaemonState::Idle | DaemonState::Running { .. });
        if can_register && !holds_configured {
            self.apply_quick_ask_shortcut(configured_shortcut)
        } else {
            if let Err(err) = self.restore_lost_binding(QUICK_ASK_SHORTCUT_ID) {
                tracing::info!(error = %err, "global Quick Ask shortcut still does not work");
            }
            self.status_snapshot(QUICK_ASK_SHORTCUT_ID, configured_shortcut)
        }
    }

    /// Parses, validates, and registers or rebinds the Quick Ask global shortcut
    /// on this live [`HotkeyDaemon`], returning an honest status snapshot reflecting
    /// the actual registration outcome.
    pub fn apply_quick_ask_shortcut(
        &mut self,
        shortcut_str: &str,
    ) -> shale_core::GlobalHotkeyStatus {
        let platform = self.backend.platform();
        let backend_name = self.backend.kind().to_string();

        let parsed = match parse_shortcut(shortcut_str) {
            Ok(shortcut) => shortcut,
            Err(parse_err) => {
                return shale_core::GlobalHotkeyStatus {
                    state: shale_core::GlobalHotkeyState::Error,
                    backend: backend_name,
                    shortcut: shortcut_str.to_owned(),
                    portal_trigger_description: None,
                    diagnostic: Some(format!("Invalid shortcut: {parse_err}")),
                    fallback_instructions: Some(
                        "Choose a shortcut with at least one modifier key (e.g. Ctrl+Shift+Space) or a function key (F1-F12)."
                            .to_owned(),
                    ),
                };
            }
        };

        let formatted_shortcut = parsed.format_for_platform(platform);
        if let Err(rejection) = self.rules.check(parsed) {
            return shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Error,
                backend: backend_name,
                shortcut: formatted_shortcut,
                portal_trigger_description: None,
                diagnostic: Some(rejection.to_string()),
                fallback_instructions: Some(conflict_fallback_instructions(platform, parsed)),
            };
        }

        self.reprobe_if_degraded();
        let outcome = if self.bindings.contains_key(QUICK_ASK_SHORTCUT_ID) {
            self.rebind(QUICK_ASK_SHORTCUT_ID, parsed)
        } else {
            self.register(ShortcutBinding::new(
                QUICK_ASK_SHORTCUT_ID,
                HotkeyAction::ToggleQuickAsk,
                parsed,
                HotkeyAction::ToggleQuickAsk.default_description(),
            ))
        };

        match outcome {
            Ok(_) => self.status_snapshot(QUICK_ASK_SHORTCUT_ID, shortcut_str),
            Err(HotkeyError::PermissionDenied {
                backend,
                detail,
                fallback_instructions,
            }) => shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::PermissionDenied,
                backend: backend.to_string(),
                shortcut: formatted_shortcut,
                portal_trigger_description: None,
                diagnostic: Some(detail),
                fallback_instructions: Some(fallback_instructions),
            },
            Err(HotkeyError::PortalUnavailable {
                backend,
                reason,
                fallback_instructions,
            }) => {
                let state = if reason.to_ascii_lowercase().contains("permission")
                    || reason.to_ascii_lowercase().contains("accessibility")
                {
                    shale_core::GlobalHotkeyState::PermissionDenied
                } else {
                    shale_core::GlobalHotkeyState::Degraded
                };
                shale_core::GlobalHotkeyStatus {
                    state,
                    backend: backend.to_string(),
                    shortcut: formatted_shortcut,
                    portal_trigger_description: None,
                    diagnostic: Some(reason),
                    fallback_instructions: Some(fallback_instructions),
                }
            }
            Err(err) => {
                let (_, fallback) = failure_details_from_error(&err, platform, parsed);
                shale_core::GlobalHotkeyStatus {
                    state: shale_core::GlobalHotkeyState::Error,
                    backend: backend_name,
                    shortcut: formatted_shortcut,
                    portal_trigger_description: None,
                    diagnostic: Some(err.to_string()),
                    fallback_instructions: Some(fallback),
                }
            }
        }
    }
}

/// Status of a shortcut that works.
pub(super) fn active_binding_status(
    registered: &RegisteredShortcut,
    platform: Platform,
) -> shale_core::GlobalHotkeyStatus {
    shale_core::GlobalHotkeyStatus {
        state: shale_core::GlobalHotkeyState::Active,
        backend: registered.backend.to_string(),
        shortcut: registered.effective.format_for_platform(platform),
        portal_trigger_description: registered.portal_trigger_description.clone(),
        diagnostic: ShortcutRules::for_platform(platform)
            .warning(registered.effective)
            .map(ToOwned::to_owned),
        fallback_instructions: None,
    }
}

/// Status of a shortcut that worked and does not now, because of `problem`.
pub(super) fn lost_binding_status(
    registered: &RegisteredShortcut,
    platform: Platform,
    problem: String,
) -> shale_core::GlobalHotkeyStatus {
    let in_app = GlobalShortcut::default_quick_ask().format_for_platform(platform);
    shale_core::GlobalHotkeyStatus {
        state: shale_core::GlobalHotkeyState::Degraded,
        backend: registered.backend.to_string(),
        shortcut: registered.effective.format_for_platform(platform),
        portal_trigger_description: None,
        diagnostic: Some(problem),
        fallback_instructions: Some(format!(
            "Press \"Re-probe portal\" to try again, or choose another shortcut. {in_app} opens Quick Ask while Shale is focused."
        )),
    }
}

/// Probes the host's default global hotkey backend and validates `configured_shortcut`,
/// returning a diagnostic [`shale_core::GlobalHotkeyStatus`] without registering OS grabs.
#[must_use]
pub fn probe_default_hotkey_status(configured_shortcut: &str) -> shale_core::GlobalHotkeyStatus {
    let backend = select_default_backend();
    let platform = backend.platform();
    let backend_name = backend.kind().to_string();

    let parsed = parse_shortcut(configured_shortcut);
    let formatted_shortcut = parsed
        .as_ref()
        .map(|s| s.format_for_platform(platform))
        .unwrap_or_else(|_| configured_shortcut.to_owned());

    let shortcut = match parsed {
        Ok(shortcut) => shortcut,
        Err(parse_err) => {
            return shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Error,
                backend: backend_name,
                shortcut: formatted_shortcut,
                portal_trigger_description: None,
                diagnostic: Some(format!("Invalid shortcut: {parse_err}")),
                fallback_instructions: Some(
                    "Choose a shortcut with at least one modifier key (e.g. Ctrl+Shift+Space)."
                        .to_owned(),
                ),
            };
        }
    };

    if let Err(rejection) = ShortcutRules::for_platform(platform).check(shortcut) {
        return shale_core::GlobalHotkeyStatus {
            state: shale_core::GlobalHotkeyState::Error,
            backend: backend_name,
            shortcut: formatted_shortcut,
            portal_trigger_description: None,
            diagnostic: Some(rejection.to_string()),
            fallback_instructions: Some(conflict_fallback_instructions(platform, shortcut)),
        };
    }

    match backend.availability() {
        BackendAvailability::Available => shale_core::GlobalHotkeyStatus {
            state: shale_core::GlobalHotkeyState::Inactive,
            backend: backend_name,
            shortcut: formatted_shortcut,
            portal_trigger_description: Some(shortcut.format_xdg_trigger()),
            diagnostic: Some(
                "Backend is available, but the global shortcut has not been bound yet.".to_owned(),
            ),
            fallback_instructions: None,
        },
        BackendAvailability::Unavailable {
            reason,
            fallback_instructions,
        } => {
            let state = if reason.to_ascii_lowercase().contains("permission")
                || reason.to_ascii_lowercase().contains("accessibility")
            {
                shale_core::GlobalHotkeyState::PermissionDenied
            } else {
                shale_core::GlobalHotkeyState::Degraded
            };
            shale_core::GlobalHotkeyStatus {
                state,
                backend: backend_name,
                shortcut: formatted_shortcut,
                portal_trigger_description: None,
                diagnostic: Some(reason),
                fallback_instructions: Some(fallback_instructions),
            }
        }
    }
}

pub(super) fn failure_details_from_error(
    err: &HotkeyError,
    platform: Platform,
    shortcut: GlobalShortcut,
) -> (RegistrationFailureReason, String) {
    match err {
        HotkeyError::Conflict {
            conflicting_id,
            detail,
            ..
        } => (
            RegistrationFailureReason::Conflict {
                existing_id: conflicting_id.clone(),
                detail: detail.clone(),
            },
            conflict_fallback_instructions(platform, shortcut),
        ),
        HotkeyError::PermissionDenied {
            detail,
            fallback_instructions,
            ..
        } => (
            RegistrationFailureReason::PermissionDenied {
                detail: detail.clone(),
            },
            fallback_instructions.clone(),
        ),
        HotkeyError::ReservedShortcut { reason, .. } => (
            RegistrationFailureReason::ReservedBySystem {
                detail: reason.clone(),
            },
            conflict_fallback_instructions(platform, shortcut),
        ),
        HotkeyError::UnsafeGlobalShortcut { reason, .. } => (
            RegistrationFailureReason::InvalidShortcut {
                detail: reason.clone(),
            },
            conflict_fallback_instructions(platform, shortcut),
        ),
        HotkeyError::PortalUnavailable {
            reason,
            fallback_instructions,
            ..
        } => (
            RegistrationFailureReason::BackendUnavailable {
                detail: reason.clone(),
            },
            fallback_instructions.clone(),
        ),
        other => (
            RegistrationFailureReason::BackendError {
                detail: other.to_string(),
            },
            generic_fallback_instructions(platform, BackendKind::HeadlessFallback),
        ),
    }
}

pub(super) fn conflict_fallback_instructions(
    platform: Platform,
    shortcut: GlobalShortcut,
) -> String {
    let label = shortcut.format_for_platform(platform);
    format!(
        "Shortcut {label} is unavailable or already claimed. Choose a different shortcut in Shale Settings -> Shortcuts, or invoke `shale --quick-ask` from your desktop launcher."
    )
}

pub(super) fn generic_fallback_instructions(platform: Platform, backend: BackendKind) -> String {
    let local_shortcut = GlobalShortcut::default_quick_ask().format_for_platform(platform);
    format!(
        "{backend} is unavailable in this session. You can still open Quick Ask inside Shale with {local_shortcut} or bind `shale --quick-ask` in your desktop environment settings."
    )
}
