//! `LinuxDbusPortalTransport`, the live [`PortalTransport`] behind
//! [`WaylandPortalBackend`](super::WaylandPortalBackend).
//!
//! The type exists on every platform so backend selection stays testable
//! everywhere. D-Bus itself is only reachable on Linux, through `portal_ashpd`.

use std::time::Duration;

#[cfg(target_os = "linux")]
use super::portal_ashpd::{self, LivePortalSession, PortalCallError};
use super::{
    BackendAvailability, BoundPortalShortcut, LinuxSessionKind, PortalRequest,
    PortalSignalCallback, PortalTransport, SessionEnv, XDG_GLOBAL_SHORTCUTS_INTERFACE,
};

const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const DEFAULT_SESSION_TIMEOUT: Duration = Duration::from_secs(5);
/// Binding can show a permission dialog, so the user gets time to answer it.
const DEFAULT_BIND_TIMEOUT: Duration = Duration::from_secs(30);

/// Native Linux transport for [`WaylandPortalBackend`](super::WaylandPortalBackend),
/// backed by `ashpd`'s `GlobalShortcuts` portal client.
///
/// It probes `org.freedesktop.portal.GlobalShortcuts`, keeps one portal session
/// open, binds shortcuts, and forwards `Activated`/`Deactivated`/`ShortcutsChanged`
/// signals from a background thread. Calls block the calling thread up to the
/// configured timeouts, so they must stay off the UI thread.
pub struct LinuxDbusPortalTransport {
    env: SessionEnv,
    probe_timeout: Duration,
    session_timeout: Duration,
    bind_timeout: Duration,
    #[cfg(target_os = "linux")]
    live: Option<LivePortalSession>,
    #[cfg(target_os = "linux")]
    signal_callback: portal_ashpd::SharedSignalCallback,
}

impl Default for LinuxDbusPortalTransport {
    fn default() -> Self {
        Self::new(SessionEnv::from_process_env())
    }
}

impl std::fmt::Debug for LinuxDbusPortalTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxDbusPortalTransport")
            .field("env", &self.env)
            .field("probe_timeout", &self.probe_timeout)
            .field("session_timeout", &self.session_timeout)
            .field("bind_timeout", &self.bind_timeout)
            .finish_non_exhaustive()
    }
}

impl LinuxDbusPortalTransport {
    /// Creates a new portal transport targeting the given [`SessionEnv`].
    #[must_use]
    pub fn new(env: SessionEnv) -> Self {
        Self::with_timeouts(
            env,
            DEFAULT_PROBE_TIMEOUT,
            DEFAULT_SESSION_TIMEOUT,
            DEFAULT_BIND_TIMEOUT,
        )
    }

    /// Creates a transport with custom timeouts (useful for deterministic socket tests).
    #[must_use]
    pub fn with_timeouts(
        env: SessionEnv,
        probe_timeout: Duration,
        session_timeout: Duration,
        bind_timeout: Duration,
    ) -> Self {
        Self {
            env,
            probe_timeout,
            session_timeout,
            bind_timeout,
            #[cfg(target_os = "linux")]
            live: None,
            #[cfg(target_os = "linux")]
            signal_callback: portal_ashpd::SharedSignalCallback::default(),
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_portal(env: &SessionEnv, timeout: Duration) -> Result<(), String> {
    match portal_ashpd::probe_version(env, timeout)? {
        0 => Err(format!(
            "{XDG_GLOBAL_SHORTCUTS_INTERFACE} reported unsupported version 0"
        )),
        _ => Ok(()),
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_portal(_env: &SessionEnv, _timeout: Duration) -> Result<(), String> {
    Err(unsupported_platform())
}

#[cfg(not(target_os = "linux"))]
fn unsupported_platform() -> String {
    format!("{XDG_GLOBAL_SHORTCUTS_INTERFACE} is only available on Linux Wayland sessions")
}

impl PortalTransport for LinuxDbusPortalTransport {
    fn probe(&self, env: &SessionEnv) -> BackendAvailability {
        let probed = if env.detect_linux_session() == LinuxSessionKind::Wayland {
            probe_portal(env, self.probe_timeout)
        } else {
            Err("not running inside a Wayland graphical session".to_owned())
        };
        match probed {
            Ok(()) => BackendAvailability::Available,
            Err(reason) => BackendAvailability::Unavailable {
                reason,
                fallback_instructions: env.wayland_fallback_instructions(),
            },
        }
    }

    #[cfg(target_os = "linux")]
    fn attach_signal_callback(&mut self, callback: PortalSignalCallback) {
        *self
            .signal_callback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
    }

    #[cfg(not(target_os = "linux"))]
    fn attach_signal_callback(&mut self, _callback: PortalSignalCallback) {}

    /// Opens the portal session.
    ///
    /// `ashpd` picks its own random `handle_token` and `session_handle_token`,
    /// so the tokens in `request` are not sent. The returned handle is the real one.
    fn create_session(&mut self, request: &PortalRequest) -> Result<(u32, Option<String>), String> {
        if !matches!(request, PortalRequest::CreateSession { .. }) {
            return Err("expected PortalRequest::CreateSession".to_owned());
        }

        #[cfg(target_os = "linux")]
        {
            match LivePortalSession::open(
                &self.env,
                self.session_timeout,
                self.signal_callback.clone(),
            ) {
                Ok(live) => {
                    let handle = live.handle().to_owned();
                    self.live = Some(live);
                    Ok((0, Some(handle)))
                }
                Err(PortalCallError::Rejected(code)) => Ok((code, None)),
                Err(PortalCallError::Failed(detail)) => Err(detail),
            }
        }

        #[cfg(not(target_os = "linux"))]
        Err(unsupported_platform())
    }

    fn bind_shortcuts(
        &mut self,
        request: &PortalRequest,
    ) -> Result<(u32, Vec<BoundPortalShortcut>), String> {
        let PortalRequest::BindShortcuts { shortcuts, .. } = request else {
            return Err("expected PortalRequest::BindShortcuts".to_owned());
        };

        #[cfg(target_os = "linux")]
        {
            let live = self
                .live
                .as_ref()
                .ok_or_else(|| "D-Bus portal session is not connected".to_owned())?;
            match live.bind(shortcuts, self.bind_timeout) {
                Ok(bound) => Ok((0, bound)),
                Err(PortalCallError::Rejected(code)) => Ok((code, Vec::new())),
                Err(PortalCallError::Failed(detail)) => Err(detail),
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = shortcuts;
            Err(unsupported_platform())
        }
    }

    fn close_session(&mut self, _request: &PortalRequest) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        if let Some(live) = self.live.take() {
            return live.close();
        }
        Ok(())
    }
}
