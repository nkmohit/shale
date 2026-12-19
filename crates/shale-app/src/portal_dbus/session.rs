//! `LinuxDbusPortalTransport` implementing [`PortalTransport`] over the live D-Bus client.

#[cfg(unix)]
use std::sync::mpsc;
use std::time::Duration;

#[cfg(unix)]
use crate::hotkey::XDG_PORTAL_BUS_NAME;
use crate::hotkey::{
    BackendAvailability, BoundPortalShortcut, LinuxSessionKind, PortalRequest,
    PortalSignalCallback, PortalTransport, SessionEnv, XDG_GLOBAL_SHORTCUTS_INTERFACE,
    XDG_SESSION_INTERFACE,
};

#[cfg(unix)]
use super::client::{DbusMethodCall, LivePortalClient};
#[cfg(unix)]
use super::codec::{DbusValue, encode_bind_shortcuts_body, encode_create_session_body};
#[cfg(unix)]
use super::reader::DbusReader;
#[cfg(unix)]
use super::{DEFAULT_BIND_TIMEOUT, DEFAULT_SESSION_TIMEOUT, DbusUnixEndpoint};
use super::{DEFAULT_PROBE_TIMEOUT, resolve_dbus_endpoint};

/// Native Linux D-Bus client transport for [`WaylandPortalBackend`](crate::hotkey::WaylandPortalBackend).
///
/// Connects directly to the user's D-Bus session bus over a Unix domain socket
/// (no elevated privileges, no external D-Bus crates), probes
/// `org.freedesktop.portal.GlobalShortcuts`, opens a persistent portal session,
/// binds shortcuts, and listens for live `Activated`/`Deactivated`/`ShortcutsChanged`
/// signals on a blocking background thread.
pub struct LinuxDbusPortalTransport {
    env: SessionEnv,
    probe_timeout: Duration,
    #[cfg(unix)]
    session_timeout: Duration,
    #[cfg(unix)]
    bind_timeout: Duration,
    #[cfg(unix)]
    client: Option<LivePortalClient>,
    #[cfg(unix)]
    signal_callback: Option<PortalSignalCallback>,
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
            .finish_non_exhaustive()
    }
}

impl LinuxDbusPortalTransport {
    /// Creates a new D-Bus portal transport targeting the given [`SessionEnv`].
    #[must_use]
    pub fn new(env: SessionEnv) -> Self {
        Self {
            env,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            #[cfg(unix)]
            session_timeout: DEFAULT_SESSION_TIMEOUT,
            #[cfg(unix)]
            bind_timeout: DEFAULT_BIND_TIMEOUT,
            #[cfg(unix)]
            client: None,
            #[cfg(unix)]
            signal_callback: None,
        }
    }

    /// Creates a transport with custom timeouts (useful for deterministic socket tests).
    #[must_use]
    pub fn with_timeouts(
        env: SessionEnv,
        probe_timeout: Duration,
        session_timeout: Duration,
        bind_timeout: Duration,
    ) -> Self {
        #[cfg(not(unix))]
        let _ = (session_timeout, bind_timeout);
        Self {
            env,
            probe_timeout,
            #[cfg(unix)]
            session_timeout,
            #[cfg(unix)]
            bind_timeout,
            #[cfg(unix)]
            client: None,
            #[cfg(unix)]
            signal_callback: None,
        }
    }
}

impl PortalTransport for LinuxDbusPortalTransport {
    fn probe(&self, env: &SessionEnv) -> BackendAvailability {
        if env.detect_linux_session() != LinuxSessionKind::Wayland {
            return BackendAvailability::Unavailable {
                reason: "not running inside a Wayland graphical session".to_owned(),
                fallback_instructions: env.wayland_fallback_instructions(),
            };
        }

        let Some(endpoint) = resolve_dbus_endpoint(env) else {
            return BackendAvailability::Unavailable {
                reason: "DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR are unset".to_owned(),
                fallback_instructions: env.wayland_fallback_instructions(),
            };
        };

        #[cfg(unix)]
        {
            if let DbusUnixEndpoint::Path(path) = &endpoint
                && !std::path::Path::new(path).exists()
            {
                return BackendAvailability::Unavailable {
                    reason: format!("D-Bus session bus socket not found at {path}"),
                    fallback_instructions: env.wayland_fallback_instructions(),
                };
            }

            match LivePortalClient::connect(&endpoint, self.probe_timeout, None) {
                Ok(client) => match client.probe_global_shortcuts_version(self.probe_timeout) {
                    Ok(version) if version >= 1 => BackendAvailability::Available,
                    Ok(version) => BackendAvailability::Unavailable {
                        reason: format!(
                            "{XDG_GLOBAL_SHORTCUTS_INTERFACE} reported unsupported version {version}"
                        ),
                        fallback_instructions: env.wayland_fallback_instructions(),
                    },
                    Err(err) => BackendAvailability::Unavailable {
                        reason: format!(
                            "{XDG_GLOBAL_SHORTCUTS_INTERFACE} is not exposed by {XDG_PORTAL_BUS_NAME}: {err}"
                        ),
                        fallback_instructions: env.wayland_fallback_instructions(),
                    },
                },
                Err(err) => BackendAvailability::Unavailable {
                    reason: format!("unable to reach D-Bus session bus: {err}"),
                    fallback_instructions: env.wayland_fallback_instructions(),
                },
            }
        }

        #[cfg(not(unix))]
        {
            let _ = endpoint;
            BackendAvailability::Unavailable {
                reason: format!(
                    "{XDG_GLOBAL_SHORTCUTS_INTERFACE} is only available on Linux Wayland sessions"
                ),
                fallback_instructions: env.wayland_fallback_instructions(),
            }
        }
    }

    fn attach_signal_callback(&mut self, callback: PortalSignalCallback) {
        #[cfg(unix)]
        {
            self.signal_callback = Some(callback.clone());
            if let Some(client) = &self.client {
                client.set_signal_callback(Some(callback));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = callback;
        }
    }

    fn create_session(&mut self, request: &PortalRequest) -> Result<(u32, Option<String>), String> {
        let PortalRequest::CreateSession {
            bus_name,
            object_path,
            interface,
            handle_token,
            session_handle_token,
        } = request
        else {
            return Err("expected PortalRequest::CreateSession".to_owned());
        };

        #[cfg(unix)]
        {
            let endpoint = resolve_dbus_endpoint(&self.env).ok_or_else(|| {
                "DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR are unset".to_owned()
            })?;
            let client = LivePortalClient::connect(
                &endpoint,
                self.session_timeout,
                self.signal_callback.clone(),
            )?;
            client.subscribe_portal_signals(self.session_timeout)?;

            let predicted_path = client.predicted_request_path(handle_token);
            let response_rx = client.register_request_waiter(predicted_path.clone())?;

            let body = encode_create_session_body(handle_token, session_handle_token);
            let reply = client.call(DbusMethodCall {
                destination: bus_name,
                path: object_path,
                interface,
                member: "CreateSession",
                signature: "a{sv}",
                body: &body,
                timeout: self.session_timeout,
            })?;

            let mut reader = DbusReader::new(&reply.body, reply.little_endian);
            let actual_req_path = reader.read_string()?;

            let rx = if actual_req_path == predicted_path {
                response_rx
            } else {
                client.unregister_request_waiter(&predicted_path);
                client.register_request_waiter(actual_req_path.clone())?
            };

            let (code, results) = rx.recv_timeout(self.session_timeout).map_err(|err| {
                client.unregister_request_waiter(&actual_req_path);
                match err {
                    mpsc::RecvTimeoutError::Disconnected => {
                        "D-Bus session bus disconnected while waiting for GlobalShortcuts.CreateSession portal response"
                            .to_owned()
                    }
                    mpsc::RecvTimeoutError::Timeout => {
                        "timed out waiting for GlobalShortcuts.CreateSession portal response"
                            .to_owned()
                    }
                }
            })?;

            let session_handle = results
                .get("session_handle")
                .and_then(DbusValue::as_str)
                .map(str::to_owned);

            if code == 0 && session_handle.is_some() {
                self.client = Some(client);
            }
            Ok((code, session_handle))
        }

        #[cfg(not(unix))]
        {
            let _ = (
                bus_name,
                object_path,
                interface,
                handle_token,
                session_handle_token,
            );
            Err(format!(
                "{XDG_GLOBAL_SHORTCUTS_INTERFACE} is only supported on Linux Wayland"
            ))
        }
    }

    fn bind_shortcuts(
        &mut self,
        request: &PortalRequest,
    ) -> Result<(u32, Vec<BoundPortalShortcut>), String> {
        let PortalRequest::BindShortcuts {
            bus_name,
            object_path,
            interface,
            session_handle,
            parent_window,
            handle_token,
            shortcuts,
        } = request
        else {
            return Err("expected PortalRequest::BindShortcuts".to_owned());
        };

        #[cfg(unix)]
        {
            let client = self
                .client
                .as_ref()
                .ok_or_else(|| "D-Bus portal session is not connected".to_owned())?;

            let predicted_path = client.predicted_request_path(handle_token);
            let response_rx = client.register_request_waiter(predicted_path.clone())?;

            let body =
                encode_bind_shortcuts_body(session_handle, shortcuts, parent_window, handle_token);
            let reply = client.call(DbusMethodCall {
                destination: bus_name,
                path: object_path,
                interface,
                member: "BindShortcuts",
                signature: "oa(sa{sv})sa{sv}",
                body: &body,
                timeout: self.session_timeout,
            })?;

            let mut reader = DbusReader::new(&reply.body, reply.little_endian);
            let actual_req_path = reader.read_string()?;

            let rx = if actual_req_path == predicted_path {
                response_rx
            } else {
                client.unregister_request_waiter(&predicted_path);
                client.register_request_waiter(actual_req_path.clone())?
            };

            let (code, results) = rx.recv_timeout(self.bind_timeout).map_err(|err| {
                client.unregister_request_waiter(&actual_req_path);
                match err {
                    mpsc::RecvTimeoutError::Disconnected => {
                        "D-Bus session bus disconnected while waiting for GlobalShortcuts.BindShortcuts portal response"
                            .to_owned()
                    }
                    mpsc::RecvTimeoutError::Timeout => {
                        "timed out waiting for GlobalShortcuts.BindShortcuts portal response"
                            .to_owned()
                    }
                }
            })?;

            let bound = results
                .get("shortcuts")
                .and_then(DbusValue::as_shortcut_list)
                .map(|slice| slice.to_vec())
                .unwrap_or_default();

            Ok((code, bound))
        }

        #[cfg(not(unix))]
        {
            let _ = (
                bus_name,
                object_path,
                interface,
                session_handle,
                parent_window,
                handle_token,
                shortcuts,
            );
            Err(format!(
                "{XDG_GLOBAL_SHORTCUTS_INTERFACE} is only supported on Linux Wayland"
            ))
        }
    }

    fn close_session(&mut self, request: &PortalRequest) -> Result<(), String> {
        let PortalRequest::CloseSession {
            bus_name,
            session_handle,
            interface,
        } = request
        else {
            return Ok(());
        };

        #[cfg(unix)]
        {
            if let Some(mut client) = self.client.take() {
                let _ = client.call(DbusMethodCall {
                    destination: bus_name,
                    path: session_handle,
                    interface,
                    member: "Close",
                    signature: "",
                    body: &[],
                    timeout: Duration::from_millis(250),
                });
                client.shutdown();
            }
            let _ = XDG_SESSION_INTERFACE;
            Ok(())
        }

        #[cfg(not(unix))]
        {
            let _ = (bus_name, session_handle, interface, XDG_SESSION_INTERFACE);
            Ok(())
        }
    }
}
