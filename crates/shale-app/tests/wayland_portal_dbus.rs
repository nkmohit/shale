//! End-to-end tests for the Wayland `org.freedesktop.portal.GlobalShortcuts`
//! transport against a mock session bus.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use shale_app::hotkey::{
    BackendAvailability, HotkeyDaemon, LinuxDbusPortalTransport, MockHotkeyBackend, Platform,
    PortalTransport, QUICK_ASK_SHORTCUT_ID, SessionEnv, parse_shortcut, parse_xdg_trigger,
    probe_default_hotkey_status,
};
use shale_core::GlobalHotkeyState;

#[test]
fn bare_function_keys_parse_and_bind_on_live_daemon() {
    let parsed = parse_shortcut("F8").expect("bare F8 should parse");
    assert_eq!(parsed.format_xdg_trigger(), "F8");
    let xdg_parsed = parse_xdg_trigger("F8").expect("bare XDG F8 should parse");
    assert_eq!(xdg_parsed, parsed);

    let (backend, _ctl) = MockHotkeyBackend::new(Platform::Linux);
    let (mut daemon, _rx) = HotkeyDaemon::new(Box::new(backend));

    // Before binding, a started daemon must NOT falsely report Active.
    let _ = daemon.start();
    let unbound = daemon.status_snapshot(QUICK_ASK_SHORTCUT_ID, "F8");
    assert_eq!(unbound.state, GlobalHotkeyState::Inactive);

    // apply_quick_ask_shortcut genuinely binds F8 and then reports Active.
    let bound = daemon.apply_quick_ask_shortcut("F8");
    assert_eq!(bound.state, GlobalHotkeyState::Active);
    assert_eq!(bound.shortcut, "F8");
    assert!(daemon.get_binding(QUICK_ASK_SHORTCUT_ID).is_some());

    // Probing without binding must never falsely claim Active.
    let probed = probe_default_hotkey_status("CmdOrCtrl+Shift+Space");
    assert_ne!(probed.state, GlobalHotkeyState::Active);
}

#[test]
fn non_wayland_session_reports_unavailable_without_connecting() {
    let env = SessionEnv {
        x11_display: Some(":0".to_owned()),
        xdg_session_type: Some("x11".to_owned()),
        ..SessionEnv::default()
    };
    let transport = LinuxDbusPortalTransport::new(env.clone());
    assert!(matches!(
        transport.probe(&env),
        BackendAvailability::Unavailable { ref reason, .. } if reason.contains("Wayland")
    ));
}

#[cfg(target_os = "linux")]
mod mock_bus_portal_tests {
    use super::*;
    use futures::StreamExt as _;
    use shale_app::hotkey::{
        BackendKind, DaemonStartOutcome, GlobalShortcut, HotkeyAction, HotkeyEvent,
        ShortcutBinding, WaylandPortalBackend, XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_BUS_NAME,
        XDG_PORTAL_OBJECT_PATH, XDG_REQUEST_INTERFACE, XDG_SESSION_INTERFACE,
    };
    use std::collections::HashMap;
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use zbus::message::{Message, Type};
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    /// Unique bus name the mock bus assigns to the client under test.
    const CLIENT: &str = ":1.99";
    /// Unique bus name that owns `org.freedesktop.portal.Desktop`.
    const PORTAL: &str = ":1.5";
    /// Unique bus name of an unrelated, hostile bus peer.
    const ATTACKER: &str = ":1.999";

    type Options = HashMap<String, OwnedValue>;

    /// How a portal session ends without a request from the client.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum SessionEnd {
        /// The portal sends `Session.Closed`, for example because the user
        /// withdrew the permission.
        Closed,
        /// The portal service loses its bus name, as when it crashes or restarts.
        PortalGone,
        /// The bus closes the connection.
        BusGone,
    }

    /// How the mock portal answers `BindShortcuts`.
    #[derive(Clone, Copy, PartialEq)]
    enum BindBehavior {
        /// Grants the shortcut, then activates it.
        Grant,
        /// Like `Grant`, but a hostile peer races every portal signal with a forged one.
        GrantAmidForgeries,
        /// Grants the shortcut, then calls two methods on the client.
        GrantThenCallClient,
        /// Grants the shortcut, then ends the session in this way.
        GrantThenEnd(SessionEnd),
        /// Reports that the user cancelled, then activates the rejected shortcut.
        Cancel,
        /// Acknowledges the call, then drops the connection without a response.
        Disconnect,
    }

    /// What the mock bus saw on one client connection.
    #[derive(Debug, Default)]
    struct Observed {
        match_rules: Vec<String>,
        request_paths: Vec<String>,
        /// Trigger that each `BindShortcuts` call asked for.
        preferred_triggers: Vec<String>,
        /// `(member or error name)` of each answer to a call made to the client.
        client_answers: Vec<String>,
        closed: bool,
    }

    fn signal<B>(sender: &str, path: &str, interface: &str, member: &str, body: &B) -> Message
    where
        B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
    {
        Message::signal(path, interface, member)
            .and_then(|builder| builder.sender(sender))
            .and_then(|builder| builder.build(body))
            .expect("build mock signal")
    }

    fn activated(sender: &str, session: &str, timestamp_ms: u64) -> Message {
        signal(
            sender,
            XDG_PORTAL_OBJECT_PATH,
            XDG_GLOBAL_SHORTCUTS_INTERFACE,
            "Activated",
            &(
                ObjectPath::try_from(session).expect("session path"),
                QUICK_ASK_SHORTCUT_ID,
                timestamp_ms,
                HashMap::<&str, Value<'_>>::new(),
            ),
        )
    }

    fn token(options: &Options, key: &str) -> String {
        let value = options.get(key).expect("portal option");
        value.downcast_ref::<&str>().expect("string").to_owned()
    }

    fn client_path(kind: &str, token: &str) -> String {
        format!("{XDG_PORTAL_OBJECT_PATH}/{kind}/1_99/{token}")
    }

    /// Serves one client connection as both the message bus and the portal.
    ///
    /// `bind` is `None` when the bus has no `GlobalShortcuts` portal.
    async fn serve(stream: UnixStream, bind: Option<BindBehavior>) -> Observed {
        let mut observed = Observed::default();
        let Ok(mut messages) = zbus::connection::Builder::async_io_unix_stream(stream)
            .server(zbus::Guid::generate())
            .expect("server guid")
            .p2p()
            .build_message_stream()
            .await
        else {
            return observed;
        };
        let bus = zbus::Connection::from(&messages);
        let mut session = String::new();

        while let Some(Ok(message)) = messages.next().await {
            let header = message.header();
            match header.message_type() {
                Type::MethodCall => {}
                Type::MethodReturn => {
                    observed.client_answers.push("return".to_owned());
                    continue;
                }
                Type::Error => {
                    let name = header.error_name().expect("error name");
                    observed.client_answers.push(name.to_string());
                    continue;
                }
                Type::Signal => continue,
            }
            let body = message.body();
            let respond =
                |path: &str, sender: &str, code: u32, results: HashMap<&str, Value<'_>>| {
                    signal(
                        sender,
                        path,
                        XDG_REQUEST_INTERFACE,
                        "Response",
                        &(code, results),
                    )
                };
            match header.member().expect("member").as_str() {
                "Hello" => bus.reply(&header, &CLIENT).await.expect("reply"),
                "GetNameOwner" => bus.reply(&header, &PORTAL).await.expect("reply"),
                "AddMatch" => {
                    observed.match_rules.push(body.deserialize().expect("rule"));
                    bus.reply(&header, &()).await.expect("reply");
                }
                "RemoveMatch" => bus.reply(&header, &()).await.expect("reply"),
                "Get" | "GetAll" if bind.is_none() => bus
                    .reply_dbus_error(
                        &header,
                        zbus::fdo::Error::InvalidArgs(format!(
                            "No such interface {XDG_GLOBAL_SHORTCUTS_INTERFACE}"
                        )),
                    )
                    .await
                    .expect("reply"),
                "Get" => bus.reply(&header, &Value::from(1u32)).await.expect("reply"),
                "GetAll" => {
                    let properties = HashMap::from([("version", Value::from(1u32))]);
                    bus.reply(&header, &properties).await.expect("reply");
                }
                "CreateSession" => {
                    let options: Options = body.deserialize().expect("session options");
                    let request = client_path("request", &token(&options, "handle_token"));
                    session = client_path("session", &token(&options, "session_handle_token"));
                    observed.request_paths.push(request.clone());
                    let handle = ObjectPath::try_from(request.as_str()).expect("request path");
                    bus.reply(&header, &handle).await.expect("reply");
                    if bind == Some(BindBehavior::GrantAmidForgeries) {
                        let forged = respond(&request, ATTACKER, 2, HashMap::new());
                        bus.send(&forged).await.expect("send");
                    }
                    let results =
                        HashMap::from([("session_handle", Value::from(session.as_str()))]);
                    bus.send(&respond(&request, PORTAL, 0, results))
                        .await
                        .expect("send");
                }
                "BindShortcuts" => {
                    let (bound_session, requested, _parent, options): (
                        OwnedObjectPath,
                        Vec<(String, Options)>,
                        String,
                        Options,
                    ) = body.deserialize().expect("bind arguments");
                    assert_eq!(bound_session.as_str(), session);
                    assert_eq!(requested.len(), 1);
                    assert_eq!(requested[0].0, QUICK_ASK_SHORTCUT_ID);
                    let trigger = token(&requested[0].1, "preferred_trigger");
                    observed.preferred_triggers.push(trigger.clone());

                    let request = client_path("request", &token(&options, "handle_token"));
                    let handle = ObjectPath::try_from(request.as_str()).expect("request path");
                    bus.reply(&header, &handle).await.expect("reply");

                    let behavior = bind.expect("bind behavior");
                    if behavior == BindBehavior::Disconnect {
                        bus.close().await.expect("close connection");
                        return observed;
                    }
                    if behavior == BindBehavior::Cancel {
                        let cancelled = respond(&request, PORTAL, 1, HashMap::new());
                        bus.send(&cancelled).await.expect("send");
                        // Let the client roll back before the spurious activation.
                        std::thread::sleep(Duration::from_millis(50));
                        bus.send(&activated(PORTAL, &session, 42_000))
                            .await
                            .expect("send");
                        continue;
                    }

                    let properties = HashMap::from([
                        ("description", Value::from("Toggle Shale Quick Ask")),
                        ("trigger_description", Value::from(trigger)),
                    ]);
                    let granted = vec![(QUICK_ASK_SHORTCUT_ID, properties)];
                    let results = HashMap::from([("shortcuts", Value::from(granted))]);
                    bus.send(&respond(&request, PORTAL, 0, results))
                        .await
                        .expect("send");
                    if behavior == BindBehavior::GrantAmidForgeries {
                        bus.send(&activated(ATTACKER, &session, 666))
                            .await
                            .expect("send");
                    }
                    bus.send(&activated(PORTAL, &session, 42_000))
                        .await
                        .expect("send");
                    match behavior {
                        BindBehavior::GrantThenEnd(SessionEnd::Closed) => {
                            let details = HashMap::<&str, Value<'_>>::new();
                            let closed = signal(
                                PORTAL,
                                &session,
                                XDG_SESSION_INTERFACE,
                                "Closed",
                                &(details,),
                            );
                            bus.send(&closed).await.expect("send");
                        }
                        BindBehavior::GrantThenEnd(SessionEnd::PortalGone) => {
                            let gone = signal(
                                "org.freedesktop.DBus",
                                "/org/freedesktop/DBus",
                                "org.freedesktop.DBus",
                                "NameOwnerChanged",
                                &(XDG_PORTAL_BUS_NAME, PORTAL, ""),
                            );
                            bus.send(&gone).await.expect("send");
                        }
                        BindBehavior::GrantThenEnd(SessionEnd::BusGone) => {
                            bus.close().await.expect("close connection");
                            return observed;
                        }
                        _ => {}
                    }
                    if behavior == BindBehavior::GrantThenCallClient {
                        for member in ["Ping", "NoSuchMethod"] {
                            let call = Message::method_call("/", member)
                                .and_then(|call| call.sender(":1.7"))
                                .and_then(|call| call.destination(CLIENT))
                                .and_then(|call| call.interface("org.freedesktop.DBus.Peer"))
                                .and_then(|call| call.build(&()))
                                .expect("build call to client");
                            bus.send(&call).await.expect("send");
                        }
                    }
                }
                "Close" => {
                    observed.closed = true;
                    bus.reply(&header, &()).await.expect("reply");
                    return observed;
                }
                other => panic!("unexpected method call {other}"),
            }
        }
        observed
    }

    /// Starts a mock bus that serves `connections` clients one after another.
    fn spawn_bus(
        socket: &Path,
        connections: usize,
        bind: Option<BindBehavior>,
    ) -> JoinHandle<Vec<Observed>> {
        let listener = UnixListener::bind(socket).expect("bind mock bus socket");
        std::thread::spawn(move || {
            (0..connections)
                .map(|_| {
                    let (stream, _) = listener.accept().expect("accept client");
                    futures::executor::block_on(serve(stream, bind))
                })
                .collect()
        })
    }

    fn wayland_env(desktop: &str, address: Option<String>) -> SessionEnv {
        SessionEnv {
            wayland_display: Some("wayland-0".to_owned()),
            xdg_session_type: Some("wayland".to_owned()),
            xdg_current_desktop: Some(desktop.to_owned()),
            dbus_session_bus_address: address,
            ..SessionEnv::default()
        }
    }

    fn transport(env: &SessionEnv, bind_timeout: Duration) -> LinuxDbusPortalTransport {
        let limit = Duration::from_secs(5);
        LinuxDbusPortalTransport::with_timeouts(env.clone(), limit, limit, bind_timeout)
    }

    fn portal_daemon(
        desktop: &str,
        socket: &Path,
        bind_timeout: Duration,
    ) -> (HotkeyDaemon, tokio::sync::mpsc::Receiver<HotkeyEvent>) {
        let env = wayland_env(desktop, Some(format!("unix:path={}", socket.display())));
        let transport = transport(&env, bind_timeout);
        HotkeyDaemon::new(Box::new(WaylandPortalBackend::with_transport(
            env,
            Box::new(transport),
        )))
    }

    /// Waits for the next `Triggered` event and returns the shortcut it names.
    fn next_triggered_shortcut(
        events: &mut tokio::sync::mpsc::Receiver<HotkeyEvent>,
    ) -> GlobalShortcut {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(HotkeyEvent::Triggered { shortcut, .. }) = events.try_recv() {
                return shortcut;
            }
            assert!(
                Instant::now() < deadline,
                "no Triggered event from Activated"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Collects the timestamps of all `Triggered` events that arrive within `window`.
    fn triggered_timestamps(
        events: &mut tokio::sync::mpsc::Receiver<HotkeyEvent>,
        window: Duration,
    ) -> Vec<Option<u64>> {
        std::thread::sleep(window);
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                HotkeyEvent::Triggered { timestamp_ms, .. } => Some(timestamp_ms),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn portal_session_binds_triggers_and_closes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        // One connection for the probe and one for the live session.
        let server = spawn_bus(&socket, 2, Some(BindBehavior::Grant));
        let (mut daemon, mut events) = portal_daemon("Hyprland", &socket, Duration::from_secs(5));

        assert_eq!(
            daemon.start(),
            DaemonStartOutcome::Active {
                backend: BackendKind::WaylandXdgPortal
            }
        );
        let registered = daemon
            .register(ShortcutBinding::default_quick_ask())
            .expect("register Quick Ask over the mock portal");
        assert_eq!(
            registered.portal_trigger_description.as_deref(),
            Some("<Control><Shift>space")
        );

        let snapshot = daemon.status_snapshot(QUICK_ASK_SHORTCUT_ID, "CmdOrCtrl+Shift+Space");
        assert_eq!(snapshot.state, GlobalHotkeyState::Active);
        assert_eq!(snapshot.backend, "Wayland XDG GlobalShortcuts Portal");
        assert_eq!(
            snapshot.portal_trigger_description.as_deref(),
            Some("<Control><Shift>space")
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        let event = loop {
            if let Ok(event) = events.try_recv() {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "no Triggered event from Activated"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(matches!(
            event,
            HotkeyEvent::Triggered {
                ref id,
                action: HotkeyAction::ToggleQuickAsk,
                backend: BackendKind::WaylandXdgPortal,
                timestamp_ms: Some(42_000),
                ..
            } if id == QUICK_ASK_SHORTCUT_ID
        ));

        daemon.shutdown().expect("clean daemon shutdown");
        let connections = server.join().expect("mock bus thread");
        assert!(connections[1].closed, "Session.Close must be called");
    }

    /// The portal allows one `BindShortcuts` per session, so changing the
    /// shortcut has to close the session and bind the new one in a fresh one.
    #[test]
    fn rebind_replaces_the_portal_session_and_triggers_the_new_shortcut() {
        const REPLACEMENT: &str = "Ctrl+Alt+K";

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        // One connection for the probe and one for each of the two sessions.
        let server = spawn_bus(&socket, 3, Some(BindBehavior::Grant));
        let (mut daemon, mut events) = portal_daemon("GNOME", &socket, Duration::from_secs(5));
        assert!(matches!(daemon.start(), DaemonStartOutcome::Active { .. }));
        daemon
            .register(ShortcutBinding::default_quick_ask())
            .expect("register Quick Ask");
        assert_eq!(
            next_triggered_shortcut(&mut events),
            GlobalShortcut::default_quick_ask().normalize_for_platform(Platform::Linux)
        );

        let status = daemon.apply_quick_ask_shortcut(REPLACEMENT);
        assert_eq!(status.state, GlobalHotkeyState::Active, "{status:?}");
        assert_eq!(
            status.portal_trigger_description.as_deref(),
            Some("<Control><Alt>k")
        );
        // The signal callback must keep working on the second connection.
        assert_eq!(
            next_triggered_shortcut(&mut events),
            parse_shortcut(REPLACEMENT)
                .expect("replacement parses")
                .normalize_for_platform(Platform::Linux)
        );

        daemon.shutdown().expect("clean daemon shutdown");
        let connections = server.join().expect("mock bus thread");
        assert_eq!(
            connections[1].preferred_triggers,
            ["<Control><Shift>space"],
            "a session must not bind twice"
        );
        assert!(connections[1].closed, "the old session must be closed");
        assert_eq!(connections[2].preferred_triggers, ["<Control><Alt>k"]);
        assert!(connections[2].closed, "Session.Close must be called");
    }

    #[test]
    fn calls_work_from_a_thread_inside_a_tokio_runtime() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        let server = spawn_bus(&socket, 2, Some(BindBehavior::Grant));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");

        runtime.block_on(async {
            let (mut daemon, _events) = portal_daemon("GNOME", &socket, Duration::from_secs(5));
            assert!(matches!(daemon.start(), DaemonStartOutcome::Active { .. }));
            daemon.shutdown().expect("clean daemon shutdown");
        });
        server.join().expect("mock bus thread");
    }

    #[test]
    fn missing_portal_interface_degrades_gracefully() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        let server = spawn_bus(&socket, 1, None);
        let (mut daemon, mut events) = portal_daemon("KDE", &socket, Duration::from_secs(5));

        assert!(matches!(
            daemon.start(),
            DaemonStartOutcome::Degraded {
                backend: BackendKind::WaylandXdgPortal,
                ref reason,
                ref fallback_instructions,
            } if reason.contains("GlobalShortcuts") && fallback_instructions.contains("KDE Plasma")
        ));
        let snapshot = daemon.status_snapshot(QUICK_ASK_SHORTCUT_ID, "CmdOrCtrl+Shift+Space");
        assert_eq!(snapshot.state, GlobalHotkeyState::Degraded);
        assert!(
            snapshot
                .fallback_instructions
                .as_deref()
                .is_some_and(|text| text.contains("KDE Plasma"))
        );
        assert!(matches!(
            events.try_recv().expect("portal unavailable event"),
            HotkeyEvent::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                ..
            }
        ));
        server.join().expect("mock bus thread");
    }

    #[test]
    fn bus_disconnect_wakes_pending_bind_immediately() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        let server = spawn_bus(&socket, 2, Some(BindBehavior::Disconnect));
        // The long bind timeout proves that the disconnect ends the wait.
        let (mut daemon, _events) = portal_daemon("GNOME", &socket, Duration::from_secs(30));
        assert!(matches!(daemon.start(), DaemonStartOutcome::Active { .. }));

        let started = Instant::now();
        let status = daemon.apply_quick_ask_shortcut("CmdOrCtrl+Shift+Space");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "bind hung for {elapsed:?} after the bus disconnected"
        );
        assert_eq!(status.state, GlobalHotkeyState::Degraded);
        assert!(
            status
                .diagnostic
                .as_deref()
                .is_some_and(|text| text.contains("disconnected")),
            "expected disconnect diagnostic, got: {:?}",
            status.diagnostic
        );
        server.join().expect("mock bus thread");
    }

    #[test]
    fn cancelled_bind_clears_stale_signal_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        let server = spawn_bus(&socket, 2, Some(BindBehavior::Cancel));
        let (mut daemon, mut events) = portal_daemon("GNOME", &socket, Duration::from_secs(5));
        assert!(matches!(daemon.start(), DaemonStartOutcome::Active { .. }));

        let status = daemon.apply_quick_ask_shortcut("CmdOrCtrl+Shift+Space");
        assert_ne!(status.state, GlobalHotkeyState::Active);
        assert_eq!(
            triggered_timestamps(&mut events, Duration::from_millis(300)),
            [],
            "a rejected shortcut must not trigger"
        );

        daemon.shutdown().expect("clean shutdown");
        server.join().expect("mock bus thread");
    }

    #[test]
    fn every_end_of_the_session_is_reported() {
        for (end, reason) in [
            (SessionEnd::Closed, "closed the session"),
            (SessionEnd::PortalGone, "stopped or restarted"),
            (SessionEnd::BusGone, "D-Bus session bus ended"),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let socket = dir.path().join("bus");
            let server = spawn_bus(&socket, 2, Some(BindBehavior::GrantThenEnd(end)));
            let (mut daemon, mut events) = portal_daemon("GNOME", &socket, Duration::from_secs(5));
            assert!(matches!(daemon.start(), DaemonStartOutcome::Active { .. }));
            daemon
                .register(ShortcutBinding::default_quick_ask())
                .expect("register Quick Ask");

            let deadline = Instant::now() + Duration::from_secs(5);
            let snapshot = loop {
                let snapshot = daemon.status_snapshot(QUICK_ASK_SHORTCUT_ID, "");
                if snapshot.state != GlobalHotkeyState::Active {
                    break snapshot;
                }
                assert!(Instant::now() < deadline, "{end:?} was not noticed");
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(snapshot.state, GlobalHotkeyState::Degraded);
            let diagnostic = snapshot.diagnostic.expect("reason");
            assert!(diagnostic.contains(reason), "{end:?}: {diagnostic}");

            let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
            assert!(
                matches!(events[0], HotkeyEvent::Triggered { .. }),
                "a shortcut pressed before the end still counts: {events:?}"
            );
            let _ = daemon.shutdown();
            server.join().expect("mock bus thread");
        }
    }

    #[test]
    fn signals_from_other_bus_peers_are_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        let server = spawn_bus(&socket, 2, Some(BindBehavior::GrantAmidForgeries));
        let (mut daemon, mut events) = portal_daemon("GNOME", &socket, Duration::from_secs(5));

        // A forged `Response` with an error code arrives before the real one.
        assert!(matches!(daemon.start(), DaemonStartOutcome::Active { .. }));
        daemon
            .register(ShortcutBinding::default_quick_ask())
            .expect("register Quick Ask");
        assert_eq!(
            triggered_timestamps(&mut events, Duration::from_millis(300)),
            [Some(42_000)],
            "only the portal's own Activated signal may trigger"
        );
        daemon.shutdown().expect("clean shutdown");

        let connections = server.join().expect("mock bus thread");
        let live = &connections[1];
        for rule in live
            .match_rules
            .iter()
            .filter(|rule| rule.contains("org.freedesktop.portal"))
            .filter(|rule| !rule.contains("NameOwnerChanged"))
        {
            assert!(
                rule.contains("sender='org.freedesktop.portal.Desktop'"),
                "match rule without portal sender: {rule}"
            );
        }
        // Request paths must not be guessable from a counter.
        assert!(!live.request_paths[0].contains("shale_req_"));
    }

    #[test]
    fn method_calls_from_bus_peers_are_answered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        let server = spawn_bus(&socket, 2, Some(BindBehavior::GrantThenCallClient));
        let (mut daemon, mut events) = portal_daemon("GNOME", &socket, Duration::from_secs(5));
        assert!(matches!(daemon.start(), DaemonStartOutcome::Active { .. }));
        daemon
            .register(ShortcutBinding::default_quick_ask())
            .expect("register Quick Ask");
        let _ = triggered_timestamps(&mut events, Duration::from_millis(300));
        daemon.shutdown().expect("clean shutdown");

        let mut answers = server
            .join()
            .expect("mock bus thread")
            .remove(1)
            .client_answers;
        answers.sort();
        assert_eq!(
            answers,
            ["org.freedesktop.DBus.Error.UnknownMethod", "return"]
        );
    }

    #[test]
    fn probe_tries_every_listed_bus_address() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The space also covers percent decoding of `unix:` paths.
        let socket = dir.path().join("my bus");
        let server = spawn_bus(&socket, 1, Some(BindBehavior::Grant));
        let address = format!(
            "systemd:;unix:path={}/stale;unix:path={}",
            dir.path().display(),
            socket.display().to_string().replace(' ', "%20")
        );
        let env = wayland_env("GNOME", Some(address));

        let availability = transport(&env, Duration::from_secs(5)).probe(&env);
        assert_eq!(availability, BackendAvailability::Available);
        server.join().expect("mock bus thread");
    }

    #[test]
    fn runtime_dir_bus_is_used_only_without_a_bus_address() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = spawn_bus(&dir.path().join("bus"), 1, Some(BindBehavior::Grant));
        let runtime_dir = Some(dir.path().display().to_string());

        let unsupported = SessionEnv {
            xdg_runtime_dir: runtime_dir.clone(),
            ..wayland_env("GNOME", Some("systemd:".to_owned()))
        };
        assert!(matches!(
            transport(&unsupported, Duration::from_secs(5)).probe(&unsupported),
            BackendAvailability::Unavailable { ref reason, .. }
                if reason.contains("unsupported transport 'systemd'")
        ));

        let unset = SessionEnv {
            xdg_runtime_dir: runtime_dir,
            ..wayland_env("GNOME", None)
        };
        assert_eq!(
            transport(&unset, Duration::from_secs(5)).probe(&unset),
            BackendAvailability::Available
        );
        server.join().expect("mock bus thread");
    }

    /// Completes the SASL handshake by hand, so that malformed frames can follow it.
    fn accept_sasl(stream: &mut UnixStream) {
        let mut line = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).expect("read SASL byte");
            line.push(byte[0]);
            if !line.ends_with(b"\r\n") {
                continue;
            }
            let text = String::from_utf8_lossy(&line)
                .trim_matches(['\0', '\r', '\n'])
                .to_owned();
            line.clear();
            let answer: &[u8] = match text.split(' ').next() {
                Some("AUTH") => b"OK 0123456789abcdef0123456789abcdef\r\n",
                Some("NEGOTIATE_UNIX_FD") => b"AGREE_UNIX_FD\r\n",
                Some("BEGIN") => return,
                _ => b"ERROR\r\n",
            };
            stream.write_all(answer).expect("write SASL answer");
        }
    }

    #[test]
    fn deeply_nested_header_variant_is_rejected_without_stack_overflow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("bus");
        let listener = UnixListener::bind(&socket).expect("bind mock bus socket");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept client");
            accept_sasl(&mut stream);

            // One unknown header field whose value is a variant nested 80,000 deep.
            let mut fields = vec![9u8];
            for _ in 0..80_000 {
                fields.extend_from_slice(b"\x01v\0");
            }
            fields.extend_from_slice(b"\x01u\0");
            fields.resize(fields.len().next_multiple_of(4), 0);
            fields.extend_from_slice(&7u32.to_le_bytes());

            let mut frame = vec![b'l', 4, 0, 1];
            frame.extend_from_slice(&0u32.to_le_bytes());
            frame.extend_from_slice(&1u32.to_le_bytes());
            frame.extend_from_slice(&(fields.len() as u32).to_le_bytes());
            frame.extend_from_slice(&fields);
            frame.resize(frame.len().next_multiple_of(8), 0);
            // The client may hang up as soon as it has rejected the header.
            let _ = stream.write_all(&frame);
            let _ = stream.read_to_end(&mut Vec::new());
        });
        let env = wayland_env("GNOME", Some(format!("unix:path={}", socket.display())));

        // Reaching this assertion at all means that the process did not abort.
        assert!(matches!(
            transport(&env, Duration::from_secs(5)).probe(&env),
            BackendAvailability::Unavailable { ref reason, .. } if reason.contains("depth")
        ));
        server.join().expect("mock bus thread");
    }
}
