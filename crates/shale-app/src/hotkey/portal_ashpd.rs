//! Blocking facade over `ashpd`'s async `org.freedesktop.portal.GlobalShortcuts` client.
//!
//! [`PortalTransport`](super::PortalTransport) is synchronous, while `ashpd` is
//! async and its signal streams have to be polled for the whole session. Each
//! connection therefore owns a one-thread Tokio runtime. Callers wait on a
//! standard channel rather than in `block_on`, so a call is also safe from a
//! thread that already runs inside another Tokio runtime.

use std::ffi::OsString;
use std::future::Future;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut, Shortcut};
use ashpd::desktop::{ResponseError, Session};
use ashpd::zbus;
use ashpd::zbus::address::Address;
use ashpd::zbus::address::transport::{Transport, Unix, UnixSocket};
use ashpd::zbus::zvariant::OwnedValue;
use futures::StreamExt as _;
use futures::stream::BoxStream;

use super::{
    BoundPortalShortcut, PortalShortcutSpec, PortalSignal, PortalSignalCallback, SessionEnv,
    XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_BUS_NAME, XDG_PORTAL_OBJECT_PATH,
    XDG_SESSION_INTERFACE, parse_shortcut,
};

const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

/// Callback slot shared with the signal task, so it can be replaced while a session is live.
pub(super) type SharedSignalCallback = Arc<Mutex<Option<PortalSignalCallback>>>;

/// Why a portal request did not succeed.
#[derive(Debug)]
pub(super) enum PortalCallError {
    /// The portal answered with this non-zero `Request.Response` code.
    Rejected(u32),
    /// No usable answer arrived (bus, timeout, or protocol failure).
    Failed(String),
}

impl From<String> for PortalCallError {
    fn from(detail: String) -> Self {
        Self::Failed(detail)
    }
}

impl PortalCallError {
    fn from_ashpd(operation: &str, err: ashpd::Error) -> Self {
        match err {
            ashpd::Error::Response(ResponseError::Cancelled) => Self::Rejected(1),
            ashpd::Error::Response(ResponseError::Other) => Self::Rejected(2),
            // The response stream only ends when the bus connection does.
            ashpd::Error::NoResponse => Self::Failed(format!(
                "D-Bus session bus disconnected while waiting for {operation} portal response"
            )),
            other => Self::Failed(format!("{operation} failed: {other}")),
        }
    }
}

/// Dedicated one-thread runtime that drives a portal connection.
struct PortalRuntime(Option<tokio::runtime::Runtime>);

impl PortalRuntime {
    fn start() -> Result<Self, String> {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("shale-xdg-portal")
            .enable_all()
            .build()
            .map(|runtime| Self(Some(runtime)))
            .map_err(|err| format!("failed to start portal runtime: {err}"))
    }

    /// Runs `future` on the portal thread and blocks the caller until it finishes.
    fn run<T, E>(&self, future: impl Future<Output = Result<T, E>> + Send + 'static) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<String> + Send + 'static,
    {
        let runtime = self
            .0
            .as_ref()
            .ok_or_else(|| "portal runtime has stopped".to_owned())?;
        let (tx, rx) = mpsc::channel();
        runtime.spawn(async move {
            let _ = tx.send(future.await);
        });
        rx.recv()
            .map_err(|_| "portal task ended without a result".to_owned())?
    }
}

impl Drop for PortalRuntime {
    fn drop(&mut self) {
        // A plain `Runtime` drop panics inside an async context and waits for
        // blocking tasks. Neither may happen while the app shuts down.
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

async fn with_timeout<T, E: From<String>>(
    limit: Duration,
    operation: &str,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::time::timeout(limit, future)
        .await
        .unwrap_or_else(|_| Err(format!("timed out waiting for {operation}").into()))
}

/// Lists the session bus addresses to try, in order.
///
/// `$XDG_RUNTIME_DIR/bus` is used only when `DBUS_SESSION_BUS_ADDRESS` is unset:
/// if it is set but unusable, the runtime directory may hold a different bus.
fn session_bus_candidates(env: &SessionEnv) -> Result<Vec<Result<Address, String>>, String> {
    if let Some(list) = &env.dbus_session_bus_address {
        // `Address` parses a single entry, so the `;` separated list is split here.
        return Ok(list
            .split(';')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| parse_bus_address(entry).map_err(|err| format!("'{entry}': {err}")))
            .collect());
    }
    let runtime_dir = env
        .xdg_runtime_dir
        .as_ref()
        .ok_or("DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR are unset")?;
    let socket = std::path::Path::new(runtime_dir).join("bus");
    Ok(vec![Ok(Transport::Unix(Unix::new(UnixSocket::File(
        socket,
    )))
    .into())])
}

fn parse_bus_address(entry: &str) -> zbus::Result<Address> {
    let address: Address = entry.parse()?;
    // zbus keeps percent escapes of `unix:` values as written, but the D-Bus
    // specification requires them to be decoded.
    let Transport::Unix(unix) = address.transport() else {
        return Ok(address);
    };
    let socket = match unix.path() {
        UnixSocket::File(path) => UnixSocket::File(percent_decode(path.as_os_str()).into()),
        UnixSocket::Abstract(name) => UnixSocket::Abstract(percent_decode(name)),
        _ => return Ok(address),
    };
    let decoded = Address::from(Transport::Unix(Unix::new(socket)));
    match address.guid() {
        Some(guid) => decoded.set_guid(guid.to_owned()),
        None => Ok(decoded),
    }
}

fn percent_decode(input: &std::ffi::OsStr) -> OsString {
    let hex = |byte: u8| char::from(byte).to_digit(16);
    let mut rest = input.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    while let [first, tail @ ..] = rest {
        if let (b'%', [high, low, after @ ..]) = (first, tail)
            && let (Some(high), Some(low)) = (hex(*high), hex(*low))
        {
            out.push((high * 16 + low) as u8);
            rest = after;
        } else {
            out.push(*first);
            rest = tail;
        }
    }
    OsString::from_vec(out)
}

/// Connects to the first session bus address that accepts the connection.
async fn connect_session_bus(
    env: &SessionEnv,
    timeout: Duration,
) -> Result<zbus::Connection, String> {
    let mut failures = Vec::new();
    for candidate in session_bus_candidates(env)? {
        let attempt = async {
            zbus::connection::Builder::address(candidate?)
                .map_err(|err| err.to_string())?
                .build()
                .await
                .map_err(|err| err.to_string())
        };
        match with_timeout(timeout, "D-Bus session bus connection", attempt).await {
            Ok(connection) => return Ok(connection),
            Err(err) => failures.push(err),
        }
    }
    Err(format!(
        "unable to reach D-Bus session bus: {}",
        failures.join("; ")
    ))
}

/// Reads the version of the `GlobalShortcuts` portal over a short-lived connection.
///
/// `ashpd` reports version 1 when the property cannot be read, which would make
/// a missing portal look available. The property is therefore queried directly.
pub(super) fn probe_version(env: &SessionEnv, timeout: Duration) -> Result<u32, String> {
    let env = env.clone();
    PortalRuntime::start()?.run(async move {
        let connection = connect_session_bus(&env, timeout).await?;
        let version = async {
            let reply = connection
                .call_method(
                    Some(XDG_PORTAL_BUS_NAME),
                    XDG_PORTAL_OBJECT_PATH,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(XDG_GLOBAL_SHORTCUTS_INTERFACE, "version"),
                )
                .await?;
            let value: OwnedValue = reply.body().deserialize()?;
            Ok::<u32, zbus::Error>(u32::try_from(value)?)
        };
        with_timeout(timeout, "GlobalShortcuts version", async {
            version.await.map_err(|err| err.to_string())
        })
        .await
        .map_err(|err| {
            format!(
                "{XDG_GLOBAL_SHORTCUTS_INTERFACE} is not exposed by {XDG_PORTAL_BUS_NAME}: {err}"
            )
        })
    })
}

/// An open portal session together with the connection and thread that keep it alive.
pub(super) struct LivePortalSession {
    // Declared first so the signal task is cancelled before the connection drops.
    runtime: PortalRuntime,
    shortcuts: Arc<GlobalShortcuts>,
    session: Arc<Session<GlobalShortcuts>>,
    handle: String,
}

impl LivePortalSession {
    /// Connects to the session bus, subscribes to portal signals and creates a session.
    pub(super) fn open(
        env: &SessionEnv,
        timeout: Duration,
        callback: SharedSignalCallback,
    ) -> Result<Self, PortalCallError> {
        const OPERATION: &str = "GlobalShortcuts.CreateSession";

        let runtime = PortalRuntime::start()?;
        let env = env.clone();
        let (shortcuts, session, handle) = runtime.run(async move {
            let connection = connect_session_bus(&env, timeout).await?;
            // Starting the object server makes zbus answer incoming method calls
            // (`Peer.Ping`, or `UnknownMethod`) instead of letting callers time out.
            let _ = connection.object_server();
            with_timeout(timeout, OPERATION, async {
                let to_call_error = |err| PortalCallError::from_ashpd(OPERATION, err);
                let shortcuts = GlobalShortcuts::with_connection(connection)
                    .await
                    .map_err(to_call_error)?;
                // Before the session exists, so that none of its signals is missed.
                let signals = subscribe_to_shortcuts(&shortcuts)
                    .await
                    .map_err(to_call_error)?;
                let session = shortcuts
                    .create_session(Default::default())
                    .await
                    .map_err(to_call_error)?;
                // `Session::path` is private to ashpd; the session serializes as its object path.
                let handle = serde_json::to_value(&session)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .ok_or_else(|| "portal session has no object path".to_owned())?;
                // After it exists, because `CreateSession` may be what starts the portal.
                let ended = session_end(&shortcuts, handle.clone())
                    .await
                    .map_err(to_call_error)?;
                forward_signals(signals, ended, handle.clone(), callback);
                Ok::<_, PortalCallError>((Arc::new(shortcuts), Arc::new(session), handle))
            })
            .await
        })?;

        Ok(Self {
            runtime,
            shortcuts,
            session,
            handle,
        })
    }

    /// Object path that identifies this session in portal signals.
    pub(super) fn handle(&self) -> &str {
        &self.handle
    }

    /// Binds `specs`, waiting up to `timeout` for the user to answer the portal dialog.
    pub(super) fn bind(
        &self,
        specs: &[PortalShortcutSpec],
        timeout: Duration,
    ) -> Result<Vec<BoundPortalShortcut>, PortalCallError> {
        const OPERATION: &str = "GlobalShortcuts.BindShortcuts";

        let requested: Vec<NewShortcut> = specs
            .iter()
            .map(|spec| {
                NewShortcut::new(&spec.id, &spec.description)
                    .preferred_trigger(spec.preferred_trigger.as_str())
            })
            .collect();
        let shortcuts = Arc::clone(&self.shortcuts);
        let session = Arc::clone(&self.session);
        self.runtime
            .run(with_timeout(timeout, OPERATION, async move {
                shortcuts
                    .bind_shortcuts(&session, &requested, None, Default::default())
                    .await
                    .and_then(|request| request.response())
                    .map(|response| response.shortcuts().iter().map(to_bound_shortcut).collect())
                    .map_err(|err| PortalCallError::from_ashpd(OPERATION, err))
            }))
    }

    /// Asks the portal to close the session, then drops the connection.
    pub(super) fn close(self) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        self.runtime
            .run(with_timeout(CLOSE_TIMEOUT, "Session.Close", async move {
                session.close().await.map_err(|err| err.to_string())
            }))
    }
}

fn to_bound_shortcut(shortcut: &Shortcut) -> BoundPortalShortcut {
    BoundPortalShortcut {
        id: shortcut.id().to_owned(),
        description: shortcut.description().to_owned(),
        trigger_description: shortcut.trigger_description().to_owned(),
        effective_shortcut: parse_shortcut(shortcut.trigger_description()).ok(),
    }
}

/// Subscribes to the signals of the `GlobalShortcuts` portal.
///
/// zbus only delivers signals whose sender currently owns the portal bus name,
/// so other bus peers cannot forge them.
async fn subscribe_to_shortcuts(
    shortcuts: &GlobalShortcuts,
) -> Result<BoxStream<'static, PortalSignal>, ashpd::Error> {
    let activated = shortcuts
        .receive_activated()
        .await?
        .map(|signal| PortalSignal::Activated {
            session_handle: signal.session_handle().to_string(),
            shortcut_id: signal.shortcut_id().to_owned(),
            timestamp_ms: signal.timestamp().as_millis() as u64,
        });
    let deactivated =
        shortcuts
            .receive_deactivated()
            .await?
            .map(|signal| PortalSignal::Deactivated {
                session_handle: signal.session_handle().to_string(),
                shortcut_id: signal.shortcut_id().to_owned(),
            });
    let changed =
        shortcuts
            .receive_shortcuts_changed()
            .await?
            .map(|signal| PortalSignal::ShortcutsChanged {
                session_handle: signal.session_handle().to_string(),
                shortcuts: signal.shortcuts().iter().map(to_bound_shortcut).collect(),
            });

    Ok(
        futures::stream::select_all([activated.boxed(), deactivated.boxed(), changed.boxed()])
            .boxed(),
    )
}

/// Yields the reason when the portal closes the session or the portal service stops.
///
/// A portal that stops or crashes does not close its sessions, so the owner of
/// its bus name is watched too.
async fn session_end(
    shortcuts: &GlobalShortcuts,
    session_handle: String,
) -> Result<BoxStream<'static, &'static str>, ashpd::Error> {
    // `Session::receive_closed` drops a signal without the optional details.
    let session = zbus::Proxy::new(
        shortcuts.connection(),
        XDG_PORTAL_BUS_NAME,
        session_handle,
        XDG_SESSION_INTERFACE,
    )
    .await?;
    let closed = session
        .receive_signal("Closed")
        .await?
        .map(|_| "The desktop portal closed the session of the shortcut");
    let restarted = shortcuts
        .receive_owner_changed()
        .await?
        .map(|_| "The desktop portal stopped or restarted");
    Ok(futures::stream::select(closed, restarted).boxed())
}

/// Forwards `signals` to `callback` until the session ends or the bus disconnects.
///
/// Must run inside the portal runtime.
fn forward_signals(
    mut signals: BoxStream<'static, PortalSignal>,
    mut ended: BoxStream<'static, &'static str>,
    session_handle: String,
    callback: SharedSignalCallback,
) {
    let deliver = move |signal| {
        // Clone the callback out so it never runs while the slot is locked.
        let current = callback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(deliver) = current {
            deliver(signal);
        }
    };
    tokio::spawn(async move {
        // Every stream ends when the bus connection does.
        let reason = loop {
            tokio::select! {
                biased;
                signal = signals.next() => match signal {
                    Some(signal) => deliver(signal),
                    None => break None,
                },
                reason = ended.next() => break reason,
            }
        };
        deliver(PortalSignal::SessionLost {
            session_handle,
            reason: reason
                .unwrap_or("The connection to the D-Bus session bus ended")
                .to_owned(),
        });
    });
}
