//! End-to-end tests for the pure-Rust D-Bus wire codec and Wayland
//! `org.freedesktop.portal.GlobalShortcuts` portal transport.

use std::time::{Duration, Instant};

use shale_app::hotkey::{
    BackendAvailability, BackendKind, DaemonStartOutcome, HotkeyAction, HotkeyDaemon, HotkeyEvent,
    LinuxDbusPortalTransport, QUICK_ASK_SHORTCUT_ID, SessionEnv, ShortcutBinding,
    WaylandPortalBackend, XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_OBJECT_PATH,
    XDG_REQUEST_INTERFACE,
};
use shale_app::portal_dbus::{
    DbusMessageType, DbusReader, DbusUnixEndpoint, DbusWriter, decode_message,
    decode_portal_activated_body, decode_portal_response_body, encode_bind_shortcuts_body,
    encode_create_session_body, encode_method_call, encode_method_return, encode_signal,
    parse_dbus_unix_endpoint, portal_sender_token, resolve_dbus_endpoint,
};
use shale_core::GlobalHotkeyState;

#[test]
fn parses_dbus_unix_path_percent_encoded_and_abstract_endpoints() {
    assert_eq!(
        parse_dbus_unix_endpoint("unix:path=/run/user/1000/bus,guid=abc123"),
        Some(DbusUnixEndpoint::Path("/run/user/1000/bus".to_owned()))
    );
    assert_eq!(
        parse_dbus_unix_endpoint("unix:path=/tmp/my%20bus/sock"),
        Some(DbusUnixEndpoint::Path("/tmp/my bus/sock".to_owned()))
    );
    assert_eq!(
        parse_dbus_unix_endpoint("unix:abstract=/tmp/dbus-9a8b7c6d"),
        Some(DbusUnixEndpoint::Abstract("/tmp/dbus-9a8b7c6d".to_owned()))
    );
    assert_eq!(portal_sender_token(":1.42"), "1_42");

    let env = SessionEnv {
        xdg_runtime_dir: Some("/run/user/1000/".to_owned()),
        ..SessionEnv::default()
    };
    assert_eq!(
        resolve_dbus_endpoint(&env),
        Some(DbusUnixEndpoint::Path("/run/user/1000/bus".to_owned()))
    );
}

#[test]
fn dbus_wire_codec_roundtrips_portal_calls_and_signals() {
    let body = encode_create_session_body("req_1", "sess_1");
    let wire = encode_method_call(
        7,
        "org.freedesktop.portal.Desktop",
        XDG_PORTAL_OBJECT_PATH,
        XDG_GLOBAL_SHORTCUTS_INTERFACE,
        "CreateSession",
        "a{sv}",
        &body,
    );
    let msg = decode_message(&wire).expect("decode method call");
    assert_eq!(msg.msg_type, DbusMessageType::MethodCall);
    assert_eq!(msg.serial, 7);
    assert_eq!(msg.member.as_deref(), Some("CreateSession"));
    assert_eq!(msg.signature, "a{sv}");

    let mut reader = DbusReader::new(&msg.body, msg.little_endian);
    let opts = reader.read_dict_sv().expect("read a{sv}");
    assert_eq!(
        opts.get("handle_token").and_then(|v| v.as_str()),
        Some("req_1")
    );
    assert_eq!(
        opts.get("session_handle_token").and_then(|v| v.as_str()),
        Some("sess_1")
    );

    // Activated signal roundtrip.
    let mut act_body = DbusWriter::new();
    act_body.write_object_path("/org/freedesktop/portal/desktop/session/1_42/sess_1");
    act_body.write_string(QUICK_ASK_SHORTCUT_ID);
    act_body.write_u64(123_456);
    act_body.write_string_variant_dict(&[]);
    let act_wire = encode_signal(
        9,
        XDG_PORTAL_OBJECT_PATH,
        XDG_GLOBAL_SHORTCUTS_INTERFACE,
        "Activated",
        "osta{sv}",
        &act_body.into_bytes(),
    );
    let act_msg = decode_message(&act_wire).expect("decode activated signal");
    let (sess, id, ts) = decode_portal_activated_body(&act_msg).expect("decode activated body");
    assert_eq!(sess, "/org/freedesktop/portal/desktop/session/1_42/sess_1");
    assert_eq!(id, QUICK_ASK_SHORTCUT_ID);
    assert_eq!(ts, 123_456);

    // BindShortcuts body smoke check.
    let bind_body = encode_bind_shortcuts_body(
        "/org/freedesktop/portal/desktop/session/1_42/sess_1",
        &[shale_app::hotkey::PortalShortcutSpec {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            description: "Toggle Shale Quick Ask".to_owned(),
            preferred_trigger: "<Control><Shift>space".to_owned(),
        }],
        "",
        "bind_1",
    );
    assert!(!bind_body.is_empty());

    // Request::Response roundtrip.
    let mut resp_body = DbusWriter::new();
    resp_body.write_u32(0);
    resp_body.write_string_variant_dict(&[(
        "session_handle",
        "/org/freedesktop/portal/desktop/session/1_42/sess_1",
    )]);
    let resp_wire = encode_signal(
        10,
        "/org/freedesktop/portal/desktop/request/1_42/req_1",
        XDG_REQUEST_INTERFACE,
        "Response",
        "ua{sv}",
        &resp_body.into_bytes(),
    );
    let resp_msg = decode_message(&resp_wire).expect("decode response");
    let (code, results) = decode_portal_response_body(&resp_msg).expect("decode response body");
    assert_eq!(code, 0);
    assert_eq!(
        results.get("session_handle").and_then(|v| v.as_str()),
        Some("/org/freedesktop/portal/desktop/session/1_42/sess_1")
    );
}

#[cfg(unix)]
mod unix_socket_portal_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn read_sasl_line(stream: &mut UnixStream) -> Option<String> {
        let mut bytes = Vec::with_capacity(64);
        let mut b = [0u8; 1];
        while bytes.len() < 1024 {
            stream.read_exact(&mut b).ok()?;
            bytes.push(b[0]);
            if b[0] == b'\n' {
                break;
            }
        }
        String::from_utf8(bytes).ok()
    }

    fn read_msg(stream: &mut UnixStream) -> Option<shale_app::portal_dbus::DbusMessage> {
        let mut fixed = [0u8; 16];
        stream.read_exact(&mut fixed).ok()?;
        let body_len = u32::from_le_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]) as usize;
        let fields_len = u32::from_le_bytes([fixed[12], fixed[13], fixed[14], fixed[15]]) as usize;
        let padded = (16 + fields_len).div_ceil(8) * 8 - 16;
        let mut rest = vec![0u8; padded + body_len];
        stream.read_exact(&mut rest).ok()?;
        let mut full = Vec::with_capacity(16 + rest.len());
        full.extend_from_slice(&fixed);
        full.extend_from_slice(&rest);
        decode_message(&full).ok()
    }

    fn server_sasl_handshake(stream: &mut UnixStream) -> bool {
        let mut nul = [0u8; 1];
        if stream.read_exact(&mut nul).is_err() || nul[0] != 0 {
            return false;
        }
        let Some(auth) = read_sasl_line(stream) else {
            return false;
        };
        if !auth.starts_with("AUTH EXTERNAL") {
            return false;
        }
        if stream.write_all(b"OK deadbeef01234567\r\n").is_err() {
            return false;
        }
        let Some(begin) = read_sasl_line(stream) else {
            return false;
        };
        begin.starts_with("BEGIN")
    }

    fn encode_dbus_error(serial: u32, reply_serial: u32, err_name: &str, msg: &str) -> Vec<u8> {
        let mut body = DbusWriter::new();
        body.write_string(msg);
        let body_bytes = body.into_bytes();

        let mut w = DbusWriter::new();
        w.write_u8(b'l');
        w.write_u8(DbusMessageType::Error as u8);
        w.write_u8(0);
        w.write_u8(1);
        w.write_u32(body_bytes.len() as u32);
        w.write_u32(serial);
        w.write_array(8, |hw| {
            hw.align(8);
            hw.write_u8(4);
            hw.write_variant_string(err_name);
            hw.align(8);
            hw.write_u8(5);
            hw.write_variant_u32(reply_serial);
            hw.align(8);
            hw.write_u8(8);
            hw.write_variant_signature("s");
        });
        w.align(8);
        let mut bytes = w.into_bytes();
        bytes.extend_from_slice(&body_bytes);
        bytes
    }

    #[test]
    fn live_unix_socket_wayland_portal_session_bind_trigger_and_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("bus");
        let listener = UnixListener::bind(&sock_path).expect("bind mock dbus socket");

        let close_called = Arc::new(AtomicBool::new(false));
        let close_called_srv = Arc::clone(&close_called);
        let server_connections = Arc::new(AtomicUsize::new(0));
        let server_connections_srv = Arc::clone(&server_connections);

        let server = std::thread::spawn(move || {
            // Handle 2 connections: 1) probe(), 2) live session (create -> bind -> activated -> close).
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                server_connections_srv.fetch_add(1, Ordering::SeqCst);
                if !server_sasl_handshake(&mut stream) {
                    continue;
                }
                let mut srv_serial = 100u32;
                let session_handle = "/org/freedesktop/portal/desktop/session/1_99/shale_sess_2";

                while let Some(msg) = read_msg(&mut stream) {
                    let member = msg.member.as_deref().unwrap_or("");
                    match member {
                        "Hello" => {
                            let mut b = DbusWriter::new();
                            b.write_string(":1.99");
                            srv_serial += 1;
                            let reply =
                                encode_method_return(srv_serial, msg.serial, "s", &b.into_bytes());
                            let _ = stream.write_all(&reply);
                        }
                        "Get" => {
                            // Properties.Get(GlobalShortcuts, version) -> variant u32(1)
                            let mut b = DbusWriter::new();
                            b.write_variant_u32(1);
                            srv_serial += 1;
                            let reply =
                                encode_method_return(srv_serial, msg.serial, "v", &b.into_bytes());
                            let _ = stream.write_all(&reply);
                        }
                        "AddMatch" => {
                            srv_serial += 1;
                            let reply = encode_method_return(srv_serial, msg.serial, "", &[]);
                            let _ = stream.write_all(&reply);
                        }
                        "CreateSession" => {
                            let mut r = DbusReader::new(&msg.body, msg.little_endian);
                            let opts = r.read_dict_sv().expect("create session options");
                            let token = opts
                                .get("handle_token")
                                .and_then(|v| v.as_str())
                                .unwrap_or("req")
                                .to_owned();
                            let req_path =
                                format!("/org/freedesktop/portal/desktop/request/1_99/{token}");

                            let mut rb = DbusWriter::new();
                            rb.write_object_path(&req_path);
                            srv_serial += 1;
                            let reply =
                                encode_method_return(srv_serial, msg.serial, "o", &rb.into_bytes());
                            let _ = stream.write_all(&reply);

                            let mut sb = DbusWriter::new();
                            sb.write_u32(0);
                            sb.write_string_variant_dict(&[("session_handle", session_handle)]);
                            srv_serial += 1;
                            let sig = encode_signal(
                                srv_serial,
                                &req_path,
                                XDG_REQUEST_INTERFACE,
                                "Response",
                                "ua{sv}",
                                &sb.into_bytes(),
                            );
                            let _ = stream.write_all(&sig);
                        }
                        "BindShortcuts" => {
                            let mut r = DbusReader::new(&msg.body, msg.little_endian);
                            let _sess = r.read_string().expect("session handle");
                            let _shortcuts = r.read_portal_shortcut_list().expect("shortcuts");
                            let _parent = r.read_string().expect("parent window");
                            let opts = r.read_dict_sv().expect("bind options");
                            let token = opts
                                .get("handle_token")
                                .and_then(|v| v.as_str())
                                .unwrap_or("bind")
                                .to_owned();
                            let req_path =
                                format!("/org/freedesktop/portal/desktop/request/1_99/{token}");

                            let mut rb = DbusWriter::new();
                            rb.write_object_path(&req_path);
                            srv_serial += 1;
                            let reply =
                                encode_method_return(srv_serial, msg.serial, "o", &rb.into_bytes());
                            let _ = stream.write_all(&reply);

                            // Response(0, { "shortcuts": a(sa{sv}) })
                            let mut sb = DbusWriter::new();
                            sb.write_u32(0);
                            sb.write_array(8, |dw| {
                                dw.align(8);
                                dw.write_string("shortcuts");
                                dw.write_signature("a(sa{sv})");
                                dw.write_array(8, |aw| {
                                    aw.align(8);
                                    aw.write_string(QUICK_ASK_SHORTCUT_ID);
                                    aw.write_string_variant_dict(&[
                                        ("description", "Toggle Shale Quick Ask"),
                                        ("trigger_description", "<Control><Shift>space"),
                                    ]);
                                });
                            });
                            srv_serial += 1;
                            let sig = encode_signal(
                                srv_serial,
                                &req_path,
                                XDG_REQUEST_INTERFACE,
                                "Response",
                                "ua{sv}",
                                &sb.into_bytes(),
                            );
                            let _ = stream.write_all(&sig);

                            // Immediately fire a live Activated signal after binding.
                            let mut ab = DbusWriter::new();
                            ab.write_object_path(session_handle);
                            ab.write_string(QUICK_ASK_SHORTCUT_ID);
                            ab.write_u64(42_000);
                            ab.write_string_variant_dict(&[]);
                            srv_serial += 1;
                            let act_sig = encode_signal(
                                srv_serial,
                                XDG_PORTAL_OBJECT_PATH,
                                XDG_GLOBAL_SHORTCUTS_INTERFACE,
                                "Activated",
                                "osta{sv}",
                                &ab.into_bytes(),
                            );
                            let _ = stream.write_all(&act_sig);
                        }
                        "Close" => {
                            close_called_srv.store(true, Ordering::SeqCst);
                            srv_serial += 1;
                            let reply = encode_method_return(srv_serial, msg.serial, "", &[]);
                            let _ = stream.write_all(&reply);
                            break;
                        }
                        _ => {}
                    }
                }
            }
        });

        let env = SessionEnv {
            wayland_display: Some("wayland-0".to_owned()),
            xdg_session_type: Some("wayland".to_owned()),
            xdg_current_desktop: Some("Hyprland".to_owned()),
            dbus_session_bus_address: Some(format!("unix:path={}", sock_path.display())),
            ..SessionEnv::default()
        };
        let transport = LinuxDbusPortalTransport::with_timeouts(
            env.clone(),
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let backend = WaylandPortalBackend::with_transport(env, Box::new(transport));
        let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));

        let outcome = daemon.start();
        assert_eq!(
            outcome,
            DaemonStartOutcome::Active {
                backend: BackendKind::WaylandXdgPortal
            }
        );

        let start = Instant::now();
        let registered = daemon
            .register(ShortcutBinding::default_quick_ask())
            .expect("register Quick Ask over live mock D-Bus portal");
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

        // Wait for live Activated signal from the background reader thread (< 50 ms warm target).
        let event = {
            let mut found = None;
            for _ in 0..100 {
                if let Ok(ev) = rx.try_recv() {
                    found = Some(ev);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            found.expect("expected live HotkeyEvent::Triggered from D-Bus Activated signal")
        };
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "trigger delivery took unexpectedly long"
        );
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
        server.join().expect("mock dbus server thread");
        assert!(close_called.load(Ordering::SeqCst));
        assert_eq!(server_connections.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn live_unix_socket_degrades_gracefully_when_portal_interface_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("bus-no-portal");
        let listener = UnixListener::bind(&sock_path).expect("bind mock dbus socket");

        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept()
                && server_sasl_handshake(&mut stream)
            {
                let mut srv_serial = 10u32;
                while let Some(msg) = read_msg(&mut stream) {
                    match msg.member.as_deref().unwrap_or("") {
                        "Hello" => {
                            let mut b = DbusWriter::new();
                            b.write_string(":1.50");
                            srv_serial += 1;
                            let reply =
                                encode_method_return(srv_serial, msg.serial, "s", &b.into_bytes());
                            let _ = stream.write_all(&reply);
                        }
                        "Get" => {
                            srv_serial += 1;
                            let err = encode_dbus_error(
                                srv_serial,
                                msg.serial,
                                "org.freedesktop.DBus.Error.InvalidArgs",
                                "No such interface org.freedesktop.portal.GlobalShortcuts",
                            );
                            let _ = stream.write_all(&err);
                            break;
                        }
                        _ => {}
                    }
                }
            }
        });

        let env = SessionEnv {
            wayland_display: Some("wayland-0".to_owned()),
            xdg_session_type: Some("wayland".to_owned()),
            xdg_current_desktop: Some("KDE".to_owned()),
            dbus_session_bus_address: Some(format!("unix:path={}", sock_path.display())),
            ..SessionEnv::default()
        };
        let transport = LinuxDbusPortalTransport::with_timeouts(
            env.clone(),
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let backend = WaylandPortalBackend::with_transport(env, Box::new(transport));
        let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));

        let outcome = daemon.start();
        assert!(matches!(
            outcome,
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
                .is_some_and(|s| s.contains("KDE Plasma"))
        );

        let ev = rx.try_recv().expect("portal unavailable event");
        assert!(matches!(
            ev,
            HotkeyEvent::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                ..
            }
        ));

        server.join().expect("mock server thread");
    }

    #[test]
    fn non_wayland_session_reports_unavailable_without_connecting() {
        let env = SessionEnv {
            x11_display: Some(":0".to_owned()),
            xdg_session_type: Some("x11".to_owned()),
            ..SessionEnv::default()
        };
        let transport = LinuxDbusPortalTransport::new(env.clone());
        let avail = shale_app::hotkey::PortalTransport::probe(&transport, &env);
        assert!(matches!(
            avail,
            BackendAvailability::Unavailable { ref reason, .. }
                if reason.contains("Wayland")
        ));
    }
}
