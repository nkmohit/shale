//! Pure-Rust D-Bus wire protocol client for Linux `org.freedesktop.portal.GlobalShortcuts`.
//!
//! Keeps a persistent Unix-socket connection to the user's D-Bus session bus
//! with a blocking background reader thread (zero polling, zero external crates,
//! zero `unsafe`) so XDG Desktop Portal sessions remain alive and `Activated` /
//! `Deactivated` / `ShortcutsChanged` signals dispatch into [`HotkeyEventSink`]
//! with sub-millisecond latency.

#[cfg(unix)]
mod client;
mod codec;
mod reader;
mod session;
#[cfg(test)]
mod tests;

use std::time::Duration;

use crate::hotkey::SessionEnv;

pub use codec::{
    DbusMessage, DbusMessageType, DbusValue, DbusWriter, encode_add_match_body,
    encode_bind_shortcuts_body, encode_create_session_body, encode_method_call,
    encode_method_return, encode_properties_get_body, encode_signal,
};
pub use reader::{
    DbusReader, decode_message, decode_portal_activated_body, decode_portal_deactivated_body,
    decode_portal_response_body, decode_portal_shortcuts_changed_body,
};
pub use session::LinuxDbusPortalTransport;

#[cfg(unix)]
pub(super) const DBUS_BUS_NAME: &str = "org.freedesktop.DBus";
#[cfg(unix)]
pub(super) const DBUS_OBJECT_PATH: &str = "/org/freedesktop/DBus";
#[cfg(unix)]
pub(super) const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
#[cfg(unix)]
pub(super) const DBUS_PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

pub(super) const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(unix)]
pub(super) const DEFAULT_SESSION_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
pub(super) const DEFAULT_BIND_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_DBUS_MESSAGE_BODY_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_DBUS_HEADER_FIELDS_BYTES: usize = 256 * 1024;

// ---------------------------------------------------------------------------
// D-Bus Address Parsing
// ---------------------------------------------------------------------------

/// Parsed Unix-domain D-Bus session bus endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbusUnixEndpoint {
    /// Filesystem socket path (e.g. `unix:path=/run/user/1000/bus`).
    Path(String),
    /// Linux abstract namespace socket (e.g. `unix:abstract=/tmp/dbus-xxxx`).
    Abstract(String),
}

/// Resolves the D-Bus Unix socket endpoint from [`SessionEnv`].
#[must_use]
pub fn resolve_dbus_endpoint(env: &SessionEnv) -> Option<DbusUnixEndpoint> {
    if let Some(addr) = &env.dbus_session_bus_address
        && let Some(ep) = parse_dbus_unix_endpoint(addr)
    {
        return Some(ep);
    }
    env.xdg_runtime_dir
        .as_ref()
        .map(|dir| DbusUnixEndpoint::Path(format!("{}/bus", dir.trim_end_matches('/'))))
}

/// Parses a D-Bus `unix:` address string into a [`DbusUnixEndpoint`].
#[must_use]
pub fn parse_dbus_unix_endpoint(address: &str) -> Option<DbusUnixEndpoint> {
    for entry in address.split(';') {
        let Some(params) = entry.trim().strip_prefix("unix:") else {
            continue;
        };
        for kv in params.split(',') {
            let kv = kv.trim();
            if let Some(raw_path) = kv.strip_prefix("path=")
                && !raw_path.is_empty()
            {
                return Some(DbusUnixEndpoint::Path(percent_decode_dbus_value(raw_path)));
            }
            if let Some(raw_abs) = kv.strip_prefix("abstract=")
                && !raw_abs.is_empty()
            {
                return Some(DbusUnixEndpoint::Abstract(percent_decode_dbus_value(
                    raw_abs,
                )));
            }
        }
    }
    None
}

fn percent_decode_dbus_value(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[idx + 1]), hex_nibble(bytes[idx + 2]))
        {
            out.push((hi << 4) | lo);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Converts a D-Bus unique bus name (e.g. `":1.42"`) into the sender segment
/// used in XDG Portal request/session object paths (`"1_42"`).
#[must_use]
pub fn portal_sender_token(unique_name: &str) -> String {
    unique_name
        .trim_start_matches(':')
        .chars()
        .map(|c| if c == '.' { '_' } else { c })
        .collect()
}
