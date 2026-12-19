//! Unit tests for D-Bus address parsing and binary wire codec internals.

use super::{
    DbusMessageType, DbusUnixEndpoint, DbusWriter, decode_message, decode_portal_activated_body,
    decode_portal_deactivated_body, decode_portal_response_body, encode_create_session_body,
    encode_method_call, encode_signal, parse_dbus_unix_endpoint, portal_sender_token,
    resolve_dbus_endpoint,
};
use crate::hotkey::{
    SessionEnv, XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_OBJECT_PATH, XDG_REQUEST_INTERFACE,
};

#[test]
fn parses_unix_path_and_abstract_addresses_with_percent_decoding() {
    assert_eq!(
        parse_dbus_unix_endpoint("unix:path=/run/user/1000/bus"),
        Some(DbusUnixEndpoint::Path("/run/user/1000/bus".to_owned()))
    );
    assert_eq!(
        parse_dbus_unix_endpoint("tcp:host=127.0.0.1;unix:path=/tmp/my%20bus/sock,guid=abc"),
        Some(DbusUnixEndpoint::Path("/tmp/my bus/sock".to_owned()))
    );
    assert_eq!(
        parse_dbus_unix_endpoint("unix:abstract=/tmp/dbus-test"),
        Some(DbusUnixEndpoint::Abstract("/tmp/dbus-test".to_owned()))
    );
    assert_eq!(parse_dbus_unix_endpoint("tcp:host=localhost"), None);
}

#[test]
fn resolves_endpoint_from_runtime_dir_when_bus_address_missing() {
    let env = SessionEnv {
        xdg_runtime_dir: Some("/run/user/1000/".to_owned()),
        ..SessionEnv::default()
    };
    assert_eq!(
        resolve_dbus_endpoint(&env),
        Some(DbusUnixEndpoint::Path("/run/user/1000/bus".to_owned()))
    );
    assert_eq!(portal_sender_token(":1.42"), "1_42");
}

#[test]
fn wire_codec_roundtrips_portal_method_call_and_signals() {
    let body = encode_create_session_body("req_tok", "sess_tok");
    let wire = encode_method_call(
        3,
        "org.freedesktop.portal.Desktop",
        XDG_PORTAL_OBJECT_PATH,
        XDG_GLOBAL_SHORTCUTS_INTERFACE,
        "CreateSession",
        "a{sv}",
        &body,
    );
    let msg = decode_message(&wire).expect("decode method call");
    assert_eq!(msg.msg_type, DbusMessageType::MethodCall);
    assert_eq!(msg.serial, 3);
    assert_eq!(msg.member.as_deref(), Some("CreateSession"));

    let mut resp = DbusWriter::new();
    resp.write_u32(0);
    resp.write_string_variant_dict(&[("session_handle", "/org/freedesktop/portal/session/1")]);
    let resp_wire = encode_signal(
        4,
        "/org/freedesktop/portal/desktop/request/1_1/req_tok",
        XDG_REQUEST_INTERFACE,
        "Response",
        "ua{sv}",
        &resp.into_bytes(),
    );
    let resp_msg = decode_message(&resp_wire).expect("decode response signal");
    let (code, results) = decode_portal_response_body(&resp_msg).expect("decode response body");
    assert_eq!(code, 0);
    assert_eq!(
        results.get("session_handle").and_then(|v| v.as_str()),
        Some("/org/freedesktop/portal/session/1")
    );

    let mut act = DbusWriter::new();
    act.write_object_path("/org/freedesktop/portal/session/1");
    act.write_string("toggle_quick_ask");
    act.write_u64(999);
    act.write_string_variant_dict(&[]);
    let act_wire = encode_signal(
        5,
        XDG_PORTAL_OBJECT_PATH,
        XDG_GLOBAL_SHORTCUTS_INTERFACE,
        "Activated",
        "osta{sv}",
        &act.into_bytes(),
    );
    let act_msg = decode_message(&act_wire).expect("decode activated signal");
    assert_eq!(
        decode_portal_activated_body(&act_msg).expect("activated body"),
        (
            "/org/freedesktop/portal/session/1".to_owned(),
            "toggle_quick_ask".to_owned(),
            999
        )
    );
    assert_eq!(
        decode_portal_deactivated_body(&act_msg).expect("deactivated body"),
        (
            "/org/freedesktop/portal/session/1".to_owned(),
            "toggle_quick_ask".to_owned()
        )
    );
}
