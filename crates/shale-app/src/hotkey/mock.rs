//! Deterministic in-memory [`MockHotkeyBackend`] and [`MockHotkeyController`] for testing.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::{
    BackendAvailability, BackendKind, GlobalShortcut, HotkeyBackend, HotkeyError, HotkeyEvent,
    HotkeyEventSink, Platform, RegisteredShortcut, ShortcutBinding,
};

#[derive(Debug)]
struct MockBackendState {
    platform: Platform,
    availability: BackendAvailability,
    permission_denied_on_start: bool,
    external_conflicts: BTreeMap<GlobalShortcut, String>,
    active: BTreeMap<String, RegisteredShortcut>,
    sink: Option<HotkeyEventSink>,
    started: bool,
    stopped_count: usize,
    unregister_history: Vec<String>,
}

/// External test handle paired with [`MockHotkeyBackend`] for injecting triggers,
/// OS conflicts, permission failures, and inspecting cleanup invariants.
#[derive(Clone, Debug)]
pub struct MockHotkeyController {
    state: Arc<Mutex<MockBackendState>>,
}

impl MockHotkeyController {
    fn with_state<R>(&self, f: impl FnOnce(&mut MockBackendState) -> R) -> R {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    /// Configures the backend's reported availability.
    pub fn set_availability(&self, availability: BackendAvailability) {
        self.with_state(|s| s.availability = availability);
    }

    /// Causes `start()` to fail with [`HotkeyError::PermissionDenied`].
    pub fn set_permission_denied_on_start(&self, denied: bool) {
        self.with_state(|s| s.permission_denied_on_start = denied);
    }

    /// Simulates an external desktop app claiming `shortcut`.
    pub fn inject_external_conflict(&self, shortcut: GlobalShortcut, owner: impl Into<String>) {
        self.with_state(|s| {
            let normalized = shortcut.normalize_for_platform(s.platform);
            s.external_conflicts.insert(normalized, owner.into());
        });
    }

    /// Clears a previously injected external shortcut conflict.
    pub fn clear_external_conflict(&self, shortcut: GlobalShortcut) {
        self.with_state(|s| {
            let normalized = shortcut.normalize_for_platform(s.platform);
            s.external_conflicts.remove(&normalized);
        });
    }

    /// Simulates the user pressing the shortcut registered under `id`.
    ///
    /// Returns `true` if `id` was active and the [`HotkeyEvent::Triggered`]
    /// event was delivered into the sink.
    pub fn simulate_trigger(&self, id: &str, timestamp_ms: Option<u64>) -> bool {
        self.with_state(|s| {
            if !s.started {
                return false;
            }
            let Some(reg) = s.active.get(id) else {
                return false;
            };
            let Some(sink) = &s.sink else {
                return false;
            };
            sink.emit(HotkeyEvent::Triggered {
                id: reg.id.clone(),
                action: reg.action.clone(),
                shortcut: reg.effective,
                backend: BackendKind::Mock,
                timestamp_ms,
            })
        })
    }

    /// Simulates pressing a physical [`GlobalShortcut`], matching whichever active
    /// registration owns it.
    pub fn simulate_shortcut_press(
        &self,
        shortcut: GlobalShortcut,
        timestamp_ms: Option<u64>,
    ) -> bool {
        self.with_state(|s| {
            if !s.started {
                return false;
            }
            let normalized = shortcut.normalize_for_platform(s.platform);
            let Some(reg) = s.active.values().find(|r| r.effective == normalized) else {
                return false;
            };
            let Some(sink) = &s.sink else {
                return false;
            };
            sink.emit(HotkeyEvent::Triggered {
                id: reg.id.clone(),
                action: reg.action.clone(),
                shortcut: reg.effective,
                backend: BackendKind::Mock,
                timestamp_ms,
            })
        })
    }

    /// Returns a snapshot of currently active backend registrations.
    #[must_use]
    pub fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.with_state(|s| s.active.values().cloned().collect())
    }

    /// Returns the list of shortcut IDs unregistered on this backend so far.
    #[must_use]
    pub fn unregister_history(&self) -> Vec<String> {
        self.with_state(|s| s.unregister_history.clone())
    }

    /// Returns the number of times `stop()` was called.
    #[must_use]
    pub fn stopped_count(&self) -> usize {
        self.with_state(|s| s.stopped_count)
    }
}

/// Deterministic in-memory [`HotkeyBackend`] for unit and integration testing.
#[derive(Debug)]
pub struct MockHotkeyBackend {
    state: Arc<Mutex<MockBackendState>>,
}

impl MockHotkeyBackend {
    /// Creates a new mock backend targeting `platform` together with its [`MockHotkeyController`].
    #[must_use]
    pub fn new(platform: Platform) -> (Self, MockHotkeyController) {
        let state = Arc::new(Mutex::new(MockBackendState {
            platform,
            availability: BackendAvailability::Available,
            permission_denied_on_start: false,
            external_conflicts: BTreeMap::new(),
            active: BTreeMap::new(),
            sink: None,
            started: false,
            stopped_count: 0,
            unregister_history: Vec::new(),
        }));
        let controller = MockHotkeyController {
            state: Arc::clone(&state),
        };
        (Self { state }, controller)
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut MockBackendState) -> R) -> R {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }
}

impl HotkeyBackend for MockHotkeyBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Mock
    }

    fn platform(&self) -> Platform {
        self.with_state(|s| s.platform)
    }

    fn availability(&self) -> BackendAvailability {
        self.with_state(|s| s.availability.clone())
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        self.with_state(|s| {
            if s.permission_denied_on_start {
                return Err(HotkeyError::PermissionDenied {
                    backend: BackendKind::Mock,
                    detail: "simulated OS accessibility permission denial".to_owned(),
                    fallback_instructions: "Grant the permission in the system settings."
                        .to_owned(),
                });
            }
            if let BackendAvailability::Unavailable {
                reason,
                fallback_instructions,
            } = &s.availability
            {
                return Err(HotkeyError::PortalUnavailable {
                    backend: BackendKind::Mock,
                    reason: reason.clone(),
                    fallback_instructions: fallback_instructions.clone(),
                });
            }
            s.sink = Some(sink);
            s.started = true;
            Ok(())
        })
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        self.with_state(|s| {
            let effective = binding.shortcut.normalize_for_platform(s.platform);
            if let Some(owner) = s.external_conflicts.get(&effective) {
                return Err(HotkeyError::Conflict {
                    id: binding.id.clone(),
                    shortcut: effective,
                    conflicting_id: None,
                    detail: format!("already claimed by external application '{owner}'"),
                });
            }
            let registered = RegisteredShortcut {
                id: binding.id.clone(),
                action: binding.action.clone(),
                requested: binding.shortcut,
                effective,
                description: binding.description.clone(),
                backend: BackendKind::Mock,
                portal_trigger_description: None,
            };
            s.active.insert(binding.id.clone(), registered.clone());
            Ok(registered)
        })
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.with_state(|s| {
            s.active.remove(id);
            s.unregister_history.push(id.to_owned());
            Ok(())
        })
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.with_state(|s| s.active.values().cloned().collect())
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        self.with_state(|s| {
            s.active.clear();
            s.sink = None;
            s.started = false;
            s.stopped_count = s.stopped_count.saturating_add(1);
            Ok(())
        })
    }
}
