//! Pure-Rust state machine for Wayland `org.freedesktop.portal.GlobalShortcuts` sessions.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::wayland::SessionEnv;
use super::{
    BackendKind, GlobalShortcut, HotkeyAction, HotkeyError, HotkeyEvent, Platform, ShortcutBinding,
    XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_BUS_NAME, XDG_PORTAL_OBJECT_PATH,
    XDG_SESSION_INTERFACE,
};

/// Shortcut entry returned by the XDG Desktop Portal `BindShortcuts` response
/// or `ShortcutsChanged` signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPortalShortcut {
    pub id: String,
    pub description: String,
    pub trigger_description: String,
    pub effective_shortcut: Option<GlobalShortcut>,
}

/// Outbound D-Bus call produced by [`XdgPortalSession`] transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalRequest {
    CreateSession {
        bus_name: &'static str,
        object_path: &'static str,
        interface: &'static str,
        handle_token: String,
        session_handle_token: String,
    },
    BindShortcuts {
        bus_name: &'static str,
        object_path: &'static str,
        interface: &'static str,
        session_handle: String,
        parent_window: String,
        handle_token: String,
        shortcuts: Vec<PortalShortcutSpec>,
    },
    ListShortcuts {
        bus_name: &'static str,
        object_path: &'static str,
        interface: &'static str,
        session_handle: String,
        handle_token: String,
    },
    CloseSession {
        bus_name: &'static str,
        session_handle: String,
        interface: &'static str,
    },
}

/// Wire representation of a single shortcut entry passed to `BindShortcuts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalShortcutSpec {
    pub id: String,
    pub description: String,
    pub preferred_trigger: String,
}

impl PortalShortcutSpec {
    /// Converts this spec into a JSON representation matching D-Bus `a(sa{sv})`.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "id": self.id,
            "options": {
                "description": self.description,
                "preferred_trigger": self.preferred_trigger,
            }
        })
    }
}

/// Lifecycle state of an `org.freedesktop.portal.GlobalShortcuts` session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalSessionState {
    Disconnected,
    CreatingSession {
        request_token: String,
        session_handle_token: String,
    },
    SessionOpen {
        session_handle: String,
    },
    BindingShortcuts {
        session_handle: String,
        request_token: String,
        pending_ids: Vec<String>,
    },
    Bound {
        session_handle: String,
    },
    Unavailable {
        reason: String,
    },
    Closed,
}

/// Pure-Rust protocol state machine for `org.freedesktop.portal.GlobalShortcuts`.
///
/// Tracks `CreateSession` -> `BindShortcuts` -> `Activated`/`Deactivated`/
/// `ShortcutsChanged` -> `Session.Close` transitions deterministically without
/// requiring an active D-Bus daemon in tests.
#[derive(Debug, Clone)]
pub struct XdgPortalSession {
    app_id: String,
    state: PortalSessionState,
    token_counter: u64,
    registered_actions: BTreeMap<String, (HotkeyAction, GlobalShortcut, String)>,
    bound_shortcuts: BTreeMap<String, BoundPortalShortcut>,
    pressed_shortcuts: BTreeMap<String, u64>,
}

impl XdgPortalSession {
    /// Creates a new disconnected XDG portal session for `app_id`.
    #[must_use]
    pub fn new(app_id: impl Into<String>) -> Self {
        Self {
            app_id: sanitize_dbus_token(&app_id.into()),
            state: PortalSessionState::Disconnected,
            token_counter: 0,
            registered_actions: BTreeMap::new(),
            bound_shortcuts: BTreeMap::new(),
            pressed_shortcuts: BTreeMap::new(),
        }
    }

    /// Returns the current session state.
    #[must_use]
    pub fn state(&self) -> &PortalSessionState {
        &self.state
    }

    /// Returns the active D-Bus session handle, if open or bound.
    #[must_use]
    pub fn session_handle(&self) -> Option<&str> {
        match &self.state {
            PortalSessionState::SessionOpen { session_handle }
            | PortalSessionState::BindingShortcuts { session_handle, .. }
            | PortalSessionState::Bound { session_handle } => Some(session_handle.as_str()),
            _ => None,
        }
    }

    /// Returns all currently bound shortcuts reported by the portal.
    #[must_use]
    pub fn bound_shortcuts(&self) -> &BTreeMap<String, BoundPortalShortcut> {
        &self.bound_shortcuts
    }

    /// Returns `true` if `shortcut_id` is currently pressed (between `Activated` and `Deactivated`).
    #[must_use]
    pub fn is_pressed(&self, shortcut_id: &str) -> bool {
        self.pressed_shortcuts.contains_key(shortcut_id)
    }

    fn next_token(&mut self, prefix: &str) -> String {
        self.token_counter = self.token_counter.saturating_add(1);
        format!("{}_{}_{}", self.app_id, prefix, self.token_counter)
    }

    /// Begins `org.freedesktop.portal.GlobalShortcuts.CreateSession`.
    pub fn begin_create_session(&mut self) -> Result<PortalRequest, HotkeyError> {
        if !matches!(
            self.state,
            PortalSessionState::Disconnected | PortalSessionState::Closed
        ) {
            return Err(HotkeyError::BackendFailure {
                backend: BackendKind::WaylandXdgPortal,
                detail: format!("cannot call CreateSession from state {:?}", self.state),
            });
        }

        let handle_token = self.next_token("req");
        let session_handle_token = self.next_token("sess");
        self.state = PortalSessionState::CreatingSession {
            request_token: handle_token.clone(),
            session_handle_token: session_handle_token.clone(),
        };

        Ok(PortalRequest::CreateSession {
            bus_name: XDG_PORTAL_BUS_NAME,
            object_path: XDG_PORTAL_OBJECT_PATH,
            interface: XDG_GLOBAL_SHORTCUTS_INTERFACE,
            handle_token,
            session_handle_token,
        })
    }

    /// Handles the `org.freedesktop.portal.Request::Response` signal for `CreateSession`.
    ///
    /// Per the XDG Portal spec: `0` = Success, `1` = User cancelled, `2` = Other error.
    pub fn on_create_session_response(
        &mut self,
        response_code: u32,
        session_handle: Option<String>,
    ) -> Result<String, HotkeyError> {
        if !matches!(self.state, PortalSessionState::CreatingSession { .. }) {
            return Err(HotkeyError::BackendFailure {
                backend: BackendKind::WaylandXdgPortal,
                detail: "received CreateSession response while not awaiting session creation"
                    .to_owned(),
            });
        }

        match (response_code, session_handle) {
            (0, Some(handle)) if !handle.trim().is_empty() => {
                self.state = PortalSessionState::SessionOpen {
                    session_handle: handle.clone(),
                };
                Ok(handle)
            }
            (1, _) => {
                let reason = "user cancelled GlobalShortcuts portal session request".to_owned();
                self.state = PortalSessionState::Unavailable {
                    reason: reason.clone(),
                };
                Err(HotkeyError::PermissionDenied {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: reason,
                    fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
                })
            }
            (code, _) => {
                let reason = format!(
                    "GlobalShortcuts CreateSession failed with portal response code {code}"
                );
                self.state = PortalSessionState::Unavailable {
                    reason: reason.clone(),
                };
                Err(HotkeyError::PortalUnavailable {
                    backend: BackendKind::WaylandXdgPortal,
                    reason,
                    fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
                })
            }
        }
    }

    /// Begins `org.freedesktop.portal.GlobalShortcuts.BindShortcuts`.
    pub fn begin_bind_shortcuts(
        &mut self,
        parent_window: &str,
        bindings: &[ShortcutBinding],
    ) -> Result<PortalRequest, HotkeyError> {
        let Some(session_handle) = self.session_handle().map(str::to_owned) else {
            return Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                reason: "portal session is not open".to_owned(),
                fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
            });
        };

        let mut specs = Vec::with_capacity(bindings.len());
        let mut pending_ids = Vec::with_capacity(bindings.len());

        for binding in bindings {
            let normalized = binding.shortcut.normalize_for_platform(Platform::Linux);
            self.registered_actions.insert(
                binding.id.clone(),
                (
                    binding.action.clone(),
                    normalized,
                    binding.description.clone(),
                ),
            );
            specs.push(PortalShortcutSpec {
                id: binding.id.clone(),
                description: binding.description.clone(),
                preferred_trigger: normalized.format_xdg_trigger(),
            });
            pending_ids.push(binding.id.clone());
        }

        let handle_token = self.next_token("bind");
        self.state = PortalSessionState::BindingShortcuts {
            session_handle: session_handle.clone(),
            request_token: handle_token.clone(),
            pending_ids,
        };

        Ok(PortalRequest::BindShortcuts {
            bus_name: XDG_PORTAL_BUS_NAME,
            object_path: XDG_PORTAL_OBJECT_PATH,
            interface: XDG_GLOBAL_SHORTCUTS_INTERFACE,
            session_handle,
            parent_window: parent_window.to_owned(),
            handle_token,
            shortcuts: specs,
        })
    }

    /// Handles the `Response` signal for `BindShortcuts`.
    pub fn on_bind_shortcuts_response(
        &mut self,
        response_code: u32,
        granted: Vec<BoundPortalShortcut>,
    ) -> Result<Vec<BoundPortalShortcut>, HotkeyError> {
        let session_handle = match &self.state {
            PortalSessionState::BindingShortcuts { session_handle, .. } => session_handle.clone(),
            _ => {
                return Err(HotkeyError::BackendFailure {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: "received BindShortcuts response without pending bind request"
                        .to_owned(),
                });
            }
        };

        match response_code {
            0 => {
                self.bound_shortcuts.clear();
                for entry in &granted {
                    self.bound_shortcuts.insert(entry.id.clone(), entry.clone());
                }
                self.state = PortalSessionState::Bound { session_handle };
                Ok(granted)
            }
            1 => {
                self.state = PortalSessionState::SessionOpen { session_handle };
                Err(HotkeyError::PermissionDenied {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: "user declined global shortcut binding in portal dialog".to_owned(),
                    fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
                })
            }
            code => {
                self.state = PortalSessionState::SessionOpen { session_handle };
                Err(HotkeyError::BackendFailure {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: format!("BindShortcuts failed with portal response code {code}"),
                })
            }
        }
    }

    /// Creates a `ListShortcuts` request for the active session.
    pub fn list_shortcuts_request(&mut self) -> Result<PortalRequest, HotkeyError> {
        let Some(session_handle) = self.session_handle().map(str::to_owned) else {
            return Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                reason: "portal session is not open".to_owned(),
                fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
            });
        };
        let handle_token = self.next_token("list");
        Ok(PortalRequest::ListShortcuts {
            bus_name: XDG_PORTAL_BUS_NAME,
            object_path: XDG_PORTAL_OBJECT_PATH,
            interface: XDG_GLOBAL_SHORTCUTS_INTERFACE,
            session_handle,
            handle_token,
        })
    }

    /// Processes an incoming `GlobalShortcuts::Activated` D-Bus signal and
    /// produces a [`HotkeyEvent::Triggered`] if the session and shortcut match.
    pub fn on_activated_signal(
        &mut self,
        session_handle: &str,
        shortcut_id: &str,
        timestamp_ms: u64,
    ) -> Option<HotkeyEvent> {
        if self.session_handle() != Some(session_handle) {
            return None;
        }
        let (action, fallback_shortcut, _) = self.registered_actions.get(shortcut_id)?;
        let effective = self
            .bound_shortcuts
            .get(shortcut_id)
            .and_then(|b| b.effective_shortcut)
            .unwrap_or(*fallback_shortcut);

        self.pressed_shortcuts
            .insert(shortcut_id.to_owned(), timestamp_ms);

        Some(HotkeyEvent::Triggered {
            id: shortcut_id.to_owned(),
            action: action.clone(),
            shortcut: effective,
            backend: BackendKind::WaylandXdgPortal,
            timestamp_ms: Some(timestamp_ms),
        })
    }

    /// Processes an incoming `GlobalShortcuts::Deactivated` D-Bus signal.
    pub fn on_deactivated_signal(&mut self, session_handle: &str, shortcut_id: &str) -> bool {
        if self.session_handle() != Some(session_handle) {
            return false;
        }
        self.pressed_shortcuts.remove(shortcut_id).is_some()
    }

    /// Processes an incoming `GlobalShortcuts::ShortcutsChanged` D-Bus signal
    /// when a user remaps bindings inside their desktop environment settings.
    pub fn on_shortcuts_changed_signal(
        &mut self,
        session_handle: &str,
        updated: Vec<BoundPortalShortcut>,
    ) -> bool {
        if self.session_handle() != Some(session_handle) {
            return false;
        }
        self.bound_shortcuts.clear();
        for entry in updated {
            self.bound_shortcuts.insert(entry.id.clone(), entry);
        }
        true
    }

    /// Closes the portal session and produces a `Session.Close` request if open.
    pub fn close(&mut self) -> Option<PortalRequest> {
        let handle = self.session_handle().map(str::to_owned);
        self.bound_shortcuts.clear();
        self.registered_actions.clear();
        self.pressed_shortcuts.clear();
        self.state = PortalSessionState::Closed;

        handle.map(|session_handle| PortalRequest::CloseSession {
            bus_name: XDG_PORTAL_BUS_NAME,
            session_handle,
            interface: XDG_SESSION_INTERFACE,
        })
    }
}

fn sanitize_dbus_token(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "shale".to_owned()
    } else {
        sanitized
    }
}
