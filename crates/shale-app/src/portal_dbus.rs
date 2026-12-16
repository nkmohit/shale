//! Pure-Rust D-Bus wire protocol client for Linux `org.freedesktop.portal.GlobalShortcuts`.
//!
//! Keeps a persistent Unix-socket connection to the user's D-Bus session bus
//! with a blocking background reader thread (zero polling, zero external crates,
//! zero `unsafe`) so XDG Desktop Portal sessions remain alive and `Activated` /
//! `Deactivated` / `ShortcutsChanged` signals dispatch into [`HotkeyEventSink`]
//! with sub-millisecond latency.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::hotkey::{
    BackendAvailability, BoundPortalShortcut, LinuxSessionKind, PortalRequest, PortalShortcutSpec,
    PortalSignalCallback, PortalTransport, SessionEnv, XDG_GLOBAL_SHORTCUTS_INTERFACE,
    XDG_SESSION_INTERFACE, parse_shortcut,
};
#[cfg(unix)]
use crate::hotkey::{
    PortalSignal, XDG_PORTAL_BUS_NAME, XDG_PORTAL_OBJECT_PATH, XDG_REQUEST_INTERFACE,
};

#[cfg(unix)]
const DBUS_BUS_NAME: &str = "org.freedesktop.DBus";
#[cfg(unix)]
const DBUS_OBJECT_PATH: &str = "/org/freedesktop/DBus";
#[cfg(unix)]
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
#[cfg(unix)]
const DBUS_PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(unix)]
const DEFAULT_SESSION_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const DEFAULT_BIND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DBUS_MESSAGE_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_DBUS_HEADER_FIELDS_BYTES: usize = 256 * 1024;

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

// ---------------------------------------------------------------------------
// D-Bus Binary Wire Protocol Codec (v1, Little-Endian Writer, Dual-Endian Reader)
// ---------------------------------------------------------------------------

/// D-Bus message type byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbusMessageType {
    MethodCall = 1,
    MethodReturn = 2,
    Error = 3,
    Signal = 4,
}

impl DbusMessageType {
    fn from_u8(val: u8) -> Option<Self> {
        match val {
            1 => Some(Self::MethodCall),
            2 => Some(Self::MethodReturn),
            3 => Some(Self::Error),
            4 => Some(Self::Signal),
            _ => None,
        }
    }
}

/// Subset of D-Bus values used by `org.freedesktop.DBus` and
/// `org.freedesktop.portal.GlobalShortcuts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbusValue {
    Byte(u8),
    Bool(bool),
    Int16(i16),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    String(String),
    ObjectPath(String),
    Signature(String),
    Variant(Box<DbusValue>),
    Dict(BTreeMap<String, DbusValue>),
    ShortcutList(Vec<BoundPortalShortcut>),
    Unsupported(String),
}

impl DbusValue {
    /// Extracts a string or object path value (unwrapping one variant layer if present).
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) | Self::ObjectPath(s) => Some(s.as_str()),
            Self::Variant(inner) => inner.as_str(),
            _ => None,
        }
    }

    /// Extracts a `u32` value (unwrapping one variant layer if present).
    #[must_use]
    pub fn as_u32(&self) -> Option<u32> {
        match self {
            Self::Uint32(v) => Some(*v),
            Self::Variant(inner) => inner.as_u32(),
            _ => None,
        }
    }

    /// Extracts a decoded portal shortcut list (unwrapping one variant layer if present).
    #[must_use]
    pub fn as_shortcut_list(&self) -> Option<&[BoundPortalShortcut]> {
        match self {
            Self::ShortcutList(items) => Some(items.as_slice()),
            Self::Variant(inner) => inner.as_shortcut_list(),
            _ => None,
        }
    }
}

/// Decoded D-Bus wire message header + raw body bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbusMessage {
    pub little_endian: bool,
    pub msg_type: DbusMessageType,
    pub serial: u32,
    pub reply_serial: Option<u32>,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub signature: String,
    pub body: Vec<u8>,
}

/// Little-endian D-Bus wire buffer builder.
#[derive(Debug, Default)]
pub struct DbusWriter {
    buf: Vec<u8>,
}

impl DbusWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128),
        }
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn align(&mut self, alignment: usize) {
        if alignment <= 1 {
            return;
        }
        let rem = self.buf.len() % alignment;
        if rem != 0 {
            self.buf.resize(self.buf.len() + (alignment - rem), 0);
        }
    }

    pub fn write_u8(&mut self, val: u8) {
        self.buf.push(val);
    }

    pub fn write_u32(&mut self, val: u32) {
        self.align(4);
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    pub fn write_u64(&mut self, val: u64) {
        self.align(8);
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    pub fn write_string(&mut self, s: &str) {
        self.write_u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    pub fn write_object_path(&mut self, path: &str) {
        self.write_string(path);
    }

    pub fn write_signature(&mut self, sig: &str) {
        self.write_u8(sig.len() as u8);
        self.buf.extend_from_slice(sig.as_bytes());
        self.buf.push(0);
    }

    pub fn write_variant_string(&mut self, s: &str) {
        self.write_signature("s");
        self.write_string(s);
    }

    pub fn write_variant_object_path(&mut self, path: &str) {
        self.write_signature("o");
        self.write_object_path(path);
    }

    pub fn write_variant_signature(&mut self, sig: &str) {
        self.write_signature("g");
        self.write_signature(sig);
    }

    pub fn write_variant_u32(&mut self, val: u32) {
        self.write_signature("u");
        self.write_u32(val);
    }

    /// Writes a D-Bus array whose elements require `elem_alignment` (1, 4, or 8).
    pub fn write_array(&mut self, elem_alignment: usize, write_elements: impl FnOnce(&mut Self)) {
        self.align(4);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&0u32.to_le_bytes());
        self.align(elem_alignment);
        let data_start = self.buf.len();
        write_elements(self);
        let data_len = (self.buf.len() - data_start) as u32;
        self.buf[len_pos..len_pos + 4].copy_from_slice(&data_len.to_le_bytes());
    }

    /// Writes an `a{sv}` dictionary with string values.
    pub fn write_string_variant_dict(&mut self, entries: &[(&str, &str)]) {
        self.write_array(8, |w| {
            for (k, v) in entries {
                w.align(8);
                w.write_string(k);
                w.write_variant_string(v);
            }
        });
    }
}

/// Encodes a D-Bus `METHOD_CALL` message into wire bytes.
#[must_use]
pub fn encode_method_call(
    serial: u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    signature: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut w = DbusWriter::new();
    w.write_u8(b'l');
    w.write_u8(DbusMessageType::MethodCall as u8);
    w.write_u8(0);
    w.write_u8(1);
    w.write_u32(body.len() as u32);
    w.write_u32(serial);

    w.write_array(8, |hw| {
        // Field 1: PATH (o)
        hw.align(8);
        hw.write_u8(1);
        hw.write_variant_object_path(path);

        // Field 2: INTERFACE (s)
        hw.align(8);
        hw.write_u8(2);
        hw.write_variant_string(interface);

        // Field 3: MEMBER (s)
        hw.align(8);
        hw.write_u8(3);
        hw.write_variant_string(member);

        // Field 6: DESTINATION (s)
        hw.align(8);
        hw.write_u8(6);
        hw.write_variant_string(destination);

        // Field 8: SIGNATURE (g)
        if !signature.is_empty() {
            hw.align(8);
            hw.write_u8(8);
            hw.write_variant_signature(signature);
        }
    });

    w.align(8);
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// Encodes a D-Bus `SIGNAL` message into wire bytes (used for tests and helpers).
#[must_use]
pub fn encode_signal(
    serial: u32,
    path: &str,
    interface: &str,
    member: &str,
    signature: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut w = DbusWriter::new();
    w.write_u8(b'l');
    w.write_u8(DbusMessageType::Signal as u8);
    w.write_u8(0);
    w.write_u8(1);
    w.write_u32(body.len() as u32);
    w.write_u32(serial);

    w.write_array(8, |hw| {
        hw.align(8);
        hw.write_u8(1);
        hw.write_variant_object_path(path);

        hw.align(8);
        hw.write_u8(2);
        hw.write_variant_string(interface);

        hw.align(8);
        hw.write_u8(3);
        hw.write_variant_string(member);

        if !signature.is_empty() {
            hw.align(8);
            hw.write_u8(8);
            hw.write_variant_signature(signature);
        }
    });

    w.align(8);
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// Encodes a D-Bus `METHOD_RETURN` message into wire bytes (used for tests).
#[must_use]
pub fn encode_method_return(
    serial: u32,
    reply_serial: u32,
    signature: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut w = DbusWriter::new();
    w.write_u8(b'l');
    w.write_u8(DbusMessageType::MethodReturn as u8);
    w.write_u8(0);
    w.write_u8(1);
    w.write_u32(body.len() as u32);
    w.write_u32(serial);

    w.write_array(8, |hw| {
        hw.align(8);
        hw.write_u8(5);
        hw.write_variant_u32(reply_serial);

        if !signature.is_empty() {
            hw.align(8);
            hw.write_u8(8);
            hw.write_variant_signature(signature);
        }
    });

    w.align(8);
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// Encodes body for `org.freedesktop.DBus.Properties.Get(s interface, s prop)`.
#[must_use]
pub fn encode_properties_get_body(interface: &str, property: &str) -> Vec<u8> {
    let mut w = DbusWriter::new();
    w.write_string(interface);
    w.write_string(property);
    w.into_bytes()
}

/// Encodes body for `org.freedesktop.DBus.AddMatch(s rule)`.
#[must_use]
pub fn encode_add_match_body(rule: &str) -> Vec<u8> {
    let mut w = DbusWriter::new();
    w.write_string(rule);
    w.into_bytes()
}

/// Encodes body for `org.freedesktop.portal.GlobalShortcuts.CreateSession(a{sv})`.
#[must_use]
pub fn encode_create_session_body(handle_token: &str, session_handle_token: &str) -> Vec<u8> {
    let mut w = DbusWriter::new();
    w.write_string_variant_dict(&[
        ("handle_token", handle_token),
        ("session_handle_token", session_handle_token),
    ]);
    w.into_bytes()
}

/// Encodes body for
/// `org.freedesktop.portal.GlobalShortcuts.BindShortcuts(o session, a(sa{sv}) shortcuts, s parent_window, a{sv} options)`.
#[must_use]
pub fn encode_bind_shortcuts_body(
    session_handle: &str,
    shortcuts: &[PortalShortcutSpec],
    parent_window: &str,
    handle_token: &str,
) -> Vec<u8> {
    let mut w = DbusWriter::new();
    w.write_object_path(session_handle);
    w.write_array(8, |aw| {
        for spec in shortcuts {
            aw.align(8);
            aw.write_string(&spec.id);
            aw.write_string_variant_dict(&[
                ("description", &spec.description),
                ("preferred_trigger", &spec.preferred_trigger),
            ]);
        }
    });
    w.write_string(parent_window);
    w.write_string_variant_dict(&[("handle_token", handle_token)]);
    w.into_bytes()
}

/// Stateful reader over a D-Bus wire slice with dual-endian support.
pub struct DbusReader<'a> {
    data: &'a [u8],
    pos: usize,
    little_endian: bool,
}

impl<'a> DbusReader<'a> {
    #[must_use]
    pub const fn new(data: &'a [u8], little_endian: bool) -> Self {
        Self {
            data,
            pos: 0,
            little_endian,
        }
    }

    pub fn align(&mut self, alignment: usize) -> Result<(), String> {
        if alignment <= 1 {
            return Ok(());
        }
        let rem = self.pos % alignment;
        if rem != 0 {
            let next = self.pos.saturating_add(alignment - rem);
            if next > self.data.len() {
                return Err("unexpected EOF while aligning D-Bus reader".to_owned());
            }
            self.pos = next;
        }
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.saturating_add(n);
        if end > self.data.len() {
            return Err("unexpected EOF in D-Bus message".to_owned());
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn read_u8(&mut self) -> Result<u8, String> {
        let b = self.take(1)?;
        Ok(b[0])
    }

    pub fn read_u16(&mut self) -> Result<u16, String> {
        self.align(2)?;
        let b = self.take(2)?;
        let arr = [b[0], b[1]];
        Ok(if self.little_endian {
            u16::from_le_bytes(arr)
        } else {
            u16::from_be_bytes(arr)
        })
    }

    pub fn read_i16(&mut self) -> Result<i16, String> {
        Ok(self.read_u16()? as i16)
    }

    pub fn read_u32(&mut self) -> Result<u32, String> {
        self.align(4)?;
        let b = self.take(4)?;
        let arr = [b[0], b[1], b[2], b[3]];
        Ok(if self.little_endian {
            u32::from_le_bytes(arr)
        } else {
            u32::from_be_bytes(arr)
        })
    }

    pub fn read_i32(&mut self) -> Result<i32, String> {
        Ok(self.read_u32()? as i32)
    }

    pub fn read_u64(&mut self) -> Result<u64, String> {
        self.align(8)?;
        let b = self.take(8)?;
        let arr = [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]];
        Ok(if self.little_endian {
            u64::from_le_bytes(arr)
        } else {
            u64::from_be_bytes(arr)
        })
    }

    pub fn read_i64(&mut self) -> Result<i64, String> {
        Ok(self.read_u64()? as i64)
    }

    pub fn read_bool(&mut self) -> Result<bool, String> {
        Ok(self.read_u32()? != 0)
    }

    pub fn read_string(&mut self) -> Result<String, String> {
        let len = self.read_u32()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        if nul != 0 {
            return Err("D-Bus string missing trailing NUL byte".to_owned());
        }
        String::from_utf8(bytes.to_vec()).map_err(|e| format!("invalid UTF-8 in D-Bus string: {e}"))
    }

    pub fn read_signature(&mut self) -> Result<String, String> {
        let len = self.read_u8()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        if nul != 0 {
            return Err("D-Bus signature missing trailing NUL byte".to_owned());
        }
        String::from_utf8(bytes.to_vec())
            .map_err(|e| format!("invalid UTF-8 in D-Bus signature: {e}"))
    }

    pub fn read_variant(&mut self) -> Result<DbusValue, String> {
        let sig = self.read_signature()?;
        let inner = self.read_value_by_signature(&sig)?;
        Ok(DbusValue::Variant(Box::new(inner)))
    }

    pub fn read_dict_sv(&mut self) -> Result<BTreeMap<String, DbusValue>, String> {
        let byte_len = self.read_u32()? as usize;
        self.align(8)?;
        let end = self.pos.saturating_add(byte_len);
        if end > self.data.len() {
            return Err("D-Bus a{sv} array extends past message boundary".to_owned());
        }
        let mut map = BTreeMap::new();
        while self.pos < end {
            self.align(8)?;
            let key = self.read_string()?;
            let val = self.read_variant()?;
            map.insert(key, val);
        }
        if self.pos != end {
            return Err("D-Bus a{sv} entry extended past array boundary".to_owned());
        }
        Ok(map)
    }

    /// Reads `a(sa{sv})` as used by `GlobalShortcuts.BindShortcuts` and `ShortcutsChanged`.
    pub fn read_portal_shortcut_list(&mut self) -> Result<Vec<BoundPortalShortcut>, String> {
        let byte_len = self.read_u32()? as usize;
        self.align(8)?;
        let end = self.pos.saturating_add(byte_len);
        if end > self.data.len() {
            return Err("D-Bus a(sa{sv}) array extends past message boundary".to_owned());
        }
        let mut list = Vec::new();
        while self.pos < end {
            self.align(8)?;
            let id = self.read_string()?;
            let props = self.read_dict_sv()?;
            let description = props
                .get("description")
                .and_then(DbusValue::as_str)
                .unwrap_or("")
                .to_owned();
            let trigger_description = props
                .get("trigger_description")
                .and_then(DbusValue::as_str)
                .unwrap_or("")
                .to_owned();
            let effective_shortcut = if trigger_description.is_empty() {
                None
            } else {
                parse_shortcut(&trigger_description).ok()
            };
            list.push(BoundPortalShortcut {
                id,
                description,
                trigger_description,
                effective_shortcut,
            });
        }
        if self.pos != end {
            return Err("D-Bus a(sa{sv}) entry extended past array boundary".to_owned());
        }
        Ok(list)
    }

    fn read_value_by_signature(&mut self, sig: &str) -> Result<DbusValue, String> {
        match sig {
            "y" => Ok(DbusValue::Byte(self.read_u8()?)),
            "b" => Ok(DbusValue::Bool(self.read_bool()?)),
            "n" => Ok(DbusValue::Int16(self.read_i16()?)),
            "q" => Ok(DbusValue::Uint16(self.read_u16()?)),
            "i" | "h" => Ok(DbusValue::Int32(self.read_i32()?)),
            "u" => Ok(DbusValue::Uint32(self.read_u32()?)),
            "x" => Ok(DbusValue::Int64(self.read_i64()?)),
            "t" => Ok(DbusValue::Uint64(self.read_u64()?)),
            "d" => {
                let _ = self.read_u64()?;
                Ok(DbusValue::Unsupported("d".to_owned()))
            }
            "s" => Ok(DbusValue::String(self.read_string()?)),
            "o" => Ok(DbusValue::ObjectPath(self.read_string()?)),
            "g" => Ok(DbusValue::Signature(self.read_signature()?)),
            "v" => self.read_variant(),
            "a{sv}" => Ok(DbusValue::Dict(self.read_dict_sv()?)),
            "a(sa{sv})" => Ok(DbusValue::ShortcutList(self.read_portal_shortcut_list()?)),
            other => {
                self.skip_value(other)?;
                Ok(DbusValue::Unsupported(other.to_owned()))
            }
        }
    }

    fn skip_value(&mut self, sig: &str) -> Result<(), String> {
        let mut rest = sig;
        while !rest.is_empty() {
            let (first, tail) = split_first_complete_type(rest)?;
            match first {
                "y" => {
                    let _ = self.read_u8()?;
                }
                "b" | "i" | "u" | "h" => {
                    let _ = self.read_u32()?;
                }
                "n" | "q" => {
                    let _ = self.read_u16()?;
                }
                "x" | "t" | "d" => {
                    let _ = self.read_u64()?;
                }
                "s" | "o" => {
                    let _ = self.read_string()?;
                }
                "g" => {
                    let _ = self.read_signature()?;
                }
                "v" => {
                    let inner_sig = self.read_signature()?;
                    self.skip_value(&inner_sig)?;
                }
                arr if arr.starts_with('a') => {
                    let elem_sig = &arr[1..];
                    let elem_align = signature_alignment(elem_sig);
                    let byte_len = self.read_u32()? as usize;
                    self.align(elem_align)?;
                    let _ = self.take(byte_len)?;
                }
                st if st.starts_with('(') && st.ends_with(')') => {
                    self.align(8)?;
                    self.skip_value(&st[1..st.len() - 1])?;
                }
                dict if dict.starts_with('{') && dict.ends_with('}') => {
                    self.align(8)?;
                    self.skip_value(&dict[1..dict.len() - 1])?;
                }
                _ => {
                    return Err(format!("unsupported D-Bus signature '{first}'"));
                }
            }
            rest = tail;
        }
        Ok(())
    }
}

fn signature_alignment(sig: &str) -> usize {
    match sig.as_bytes().first().copied() {
        Some(b'y' | b'g' | b'v') => 1,
        Some(b'n' | b'q') => 2,
        Some(b'b' | b'i' | b'u' | b's' | b'o' | b'a' | b'h') => 4,
        Some(b'x' | b't' | b'd' | b'(' | b'{') => 8,
        _ => 1,
    }
}

fn split_first_complete_type(sig: &str) -> Result<(&str, &str), String> {
    let bytes = sig.as_bytes();
    if bytes.is_empty() {
        return Err("empty D-Bus signature".to_owned());
    }
    match bytes[0] {
        b'a' => {
            let (elem, rest) = split_first_complete_type(&sig[1..])?;
            let total = 1 + elem.len();
            Ok((&sig[..total], rest))
        }
        b'(' | b'{' => {
            let open = bytes[0];
            let close = if open == b'(' { b')' } else { b'}' };
            let mut depth = 0usize;
            for (idx, &b) in bytes.iter().enumerate() {
                if b == open {
                    depth += 1;
                } else if b == close {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok((&sig[..=idx], &sig[idx + 1..]));
                    }
                }
            }
            Err(format!("unclosed container in D-Bus signature '{sig}'"))
        }
        _ => Ok((&sig[..1], &sig[1..])),
    }
}

/// Decodes a complete D-Bus message from raw bytes (header + body).
pub fn decode_message(raw: &[u8]) -> Result<DbusMessage, String> {
    if raw.len() < 16 {
        return Err("D-Bus message shorter than minimum header".to_owned());
    }
    let little_endian = match raw[0] {
        b'l' => true,
        b'B' => false,
        other => return Err(format!("invalid D-Bus endian byte: {other}")),
    };
    let msg_type = DbusMessageType::from_u8(raw[1])
        .ok_or_else(|| format!("unknown D-Bus message type {}", raw[1]))?;
    let body_len = read_u32_raw(&raw[4..8], little_endian) as usize;
    let serial = read_u32_raw(&raw[8..12], little_endian);
    let fields_len = read_u32_raw(&raw[12..16], little_endian) as usize;

    if fields_len > MAX_DBUS_HEADER_FIELDS_BYTES {
        return Err("D-Bus header fields exceed maximum size".to_owned());
    }
    if body_len > MAX_DBUS_MESSAGE_BODY_BYTES {
        return Err("D-Bus message body exceeds maximum size".to_owned());
    }

    let fields_end = 16usize + fields_len;
    let header_total = align_up(fields_end, 8);
    let total_len = header_total + body_len;
    if raw.len() < total_len {
        return Err("truncated D-Bus message".to_owned());
    }

    decode_header_and_body(
        little_endian,
        msg_type,
        serial,
        &raw[16..fields_end],
        raw[header_total..total_len].to_vec(),
    )
}

fn decode_header_and_body(
    little_endian: bool,
    msg_type: DbusMessageType,
    serial: u32,
    fields_bytes: &[u8],
    body: Vec<u8>,
) -> Result<DbusMessage, String> {
    let mut reader = DbusReader::new(fields_bytes, little_endian);
    let mut reply_serial = None;
    let mut path = None;
    let mut interface = None;
    let mut member = None;
    let mut error_name = None;
    let mut destination = None;
    let mut sender = None;
    let mut signature = String::new();

    while reader.pos < fields_bytes.len() {
        reader.align(8)?;
        let field_code = reader.read_u8()?;
        let val = reader.read_variant()?;
        match field_code {
            1 => path = val.as_str().map(str::to_owned),
            2 => interface = val.as_str().map(str::to_owned),
            3 => member = val.as_str().map(str::to_owned),
            4 => error_name = val.as_str().map(str::to_owned),
            5 => reply_serial = val.as_u32(),
            6 => destination = val.as_str().map(str::to_owned),
            7 => sender = val.as_str().map(str::to_owned),
            8 => {
                if let DbusValue::Variant(inner) = val
                    && let DbusValue::Signature(s) = *inner
                {
                    signature = s;
                }
            }
            _ => {}
        }
    }

    Ok(DbusMessage {
        little_endian,
        msg_type,
        serial,
        reply_serial,
        path,
        interface,
        member,
        error_name,
        destination,
        sender,
        signature,
        body,
    })
}

fn read_u32_raw(bytes: &[u8], little_endian: bool) -> u32 {
    let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if little_endian {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    }
}

const fn align_up(offset: usize, alignment: usize) -> usize {
    let rem = offset % alignment;
    if rem == 0 {
        offset
    } else {
        offset + (alignment - rem)
    }
}

/// Decodes `org.freedesktop.portal.Request::Response(u32 response, a{sv} results)`.
pub fn decode_portal_response_body(
    msg: &DbusMessage,
) -> Result<(u32, BTreeMap<String, DbusValue>), String> {
    let mut reader = DbusReader::new(&msg.body, msg.little_endian);
    let response_code = reader.read_u32()?;
    let results = reader.read_dict_sv()?;
    Ok((response_code, results))
}

/// Decodes `org.freedesktop.portal.GlobalShortcuts::Activated(o session_handle, s shortcut_id, t timestamp, a{sv} options)`.
pub fn decode_portal_activated_body(msg: &DbusMessage) -> Result<(String, String, u64), String> {
    let mut reader = DbusReader::new(&msg.body, msg.little_endian);
    let session_handle = reader.read_string()?;
    let shortcut_id = reader.read_string()?;
    let timestamp = reader.read_u64()?;
    Ok((session_handle, shortcut_id, timestamp))
}

/// Decodes `org.freedesktop.portal.GlobalShortcuts::Deactivated(o session_handle, s shortcut_id, t timestamp, a{sv} options)`.
pub fn decode_portal_deactivated_body(msg: &DbusMessage) -> Result<(String, String), String> {
    let mut reader = DbusReader::new(&msg.body, msg.little_endian);
    let session_handle = reader.read_string()?;
    let shortcut_id = reader.read_string()?;
    Ok((session_handle, shortcut_id))
}

/// Decodes `org.freedesktop.portal.GlobalShortcuts::ShortcutsChanged(o session_handle, a(sa{sv}) shortcuts)`.
pub fn decode_portal_shortcuts_changed_body(
    msg: &DbusMessage,
) -> Result<(String, Vec<BoundPortalShortcut>), String> {
    let mut reader = DbusReader::new(&msg.body, msg.little_endian);
    let session_handle = reader.read_string()?;
    let shortcuts = reader.read_portal_shortcut_list()?;
    Ok((session_handle, shortcuts))
}

// ---------------------------------------------------------------------------
// Live Unix-Socket D-Bus Portal Transport
// ---------------------------------------------------------------------------

#[cfg(unix)]
type PortalResponsePayload = (u32, BTreeMap<String, DbusValue>);
#[cfg(unix)]
type PendingReplyMap = HashMap<u32, mpsc::Sender<Result<DbusMessage, String>>>;
#[cfg(unix)]
type PendingResponseMap = HashMap<String, mpsc::Sender<PortalResponsePayload>>;

#[cfg(unix)]
struct PortalClientShared {
    pending_replies: PendingReplyMap,
    pending_responses: PendingResponseMap,
    signal_callback: Option<PortalSignalCallback>,
    disconnected: Option<String>,
}

#[cfg(unix)]
struct LivePortalClient {
    write_stream: Mutex<UnixStream>,
    unique_name: String,
    next_serial: AtomicU32,
    shared: Arc<Mutex<PortalClientShared>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl LivePortalClient {
    fn connect(
        endpoint: &DbusUnixEndpoint,
        connect_timeout: Duration,
        signal_callback: Option<PortalSignalCallback>,
    ) -> Result<Self, String> {
        let stream = connect_unix_endpoint(endpoint)?;
        let _ = stream.set_read_timeout(Some(connect_timeout));
        let _ = stream.set_write_timeout(Some(connect_timeout));

        let mut reader_stream = stream
            .try_clone()
            .map_err(|e| format!("failed to clone D-Bus socket: {e}"))?;
        let mut write_stream = stream;

        perform_sasl_external(&mut write_stream, &mut reader_stream)?;

        // Reader thread blocks on reads with no timeout (zero polling).
        let _ = reader_stream.set_read_timeout(None);

        let shared = Arc::new(Mutex::new(PortalClientShared {
            pending_replies: HashMap::new(),
            pending_responses: HashMap::new(),
            signal_callback,
            disconnected: None,
        }));
        let shared_for_reader = Arc::clone(&shared);

        let reader_thread = std::thread::Builder::new()
            .name("shale-xdg-portal-dbus".to_owned())
            .spawn(move || {
                run_dbus_reader_loop(reader_stream, shared_for_reader);
            })
            .map_err(|e| format!("failed to spawn D-Bus reader thread: {e}"))?;

        let mut client = Self {
            write_stream: Mutex::new(write_stream),
            unique_name: String::new(),
            next_serial: AtomicU32::new(1),
            shared,
            reader_thread: Some(reader_thread),
        };

        let hello_reply = client.call(
            DBUS_BUS_NAME,
            DBUS_OBJECT_PATH,
            DBUS_INTERFACE,
            "Hello",
            "",
            &[],
            connect_timeout,
        )?;
        let mut reader = DbusReader::new(&hello_reply.body, hello_reply.little_endian);
        client.unique_name = reader.read_string()?;

        Ok(client)
    }

    fn set_signal_callback(&self, cb: Option<PortalSignalCallback>) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.signal_callback = cb;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn call(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        body: &[u8],
        timeout: Duration,
    ) -> Result<DbusMessage, String> {
        let serial = self.next_serial.fetch_add(1, Ordering::Relaxed).max(1);
        let (tx, rx) = mpsc::channel();

        {
            let mut guard = self
                .shared
                .lock()
                .map_err(|_| "D-Bus client state mutex poisoned".to_owned())?;
            if let Some(reason) = &guard.disconnected {
                return Err(reason.clone());
            }
            guard.pending_replies.insert(serial, tx);
        }

        let wire = encode_method_call(
            serial,
            destination,
            path,
            interface,
            member,
            signature,
            body,
        );
        let write_result = {
            let mut guard = self
                .write_stream
                .lock()
                .map_err(|_| "D-Bus write stream mutex poisoned".to_owned())?;
            guard.write_all(&wire).and_then(|()| guard.flush())
        };

        if let Err(err) = write_result {
            if let Ok(mut guard) = self.shared.lock() {
                guard.pending_replies.remove(&serial);
            }
            return Err(format!("D-Bus write error: {err}"));
        }

        match rx.recv_timeout(timeout) {
            Ok(Ok(msg)) => Ok(msg),
            Ok(Err(err_text)) => Err(err_text),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Ok(mut guard) = self.shared.lock() {
                    guard.pending_replies.remove(&serial);
                    if let Some(reason) = &guard.disconnected {
                        return Err(reason.clone());
                    }
                }
                Err(format!(
                    "D-Bus session bus disconnected while waiting for reply to {interface}.{member}"
                ))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut guard) = self.shared.lock() {
                    guard.pending_replies.remove(&serial);
                }
                Err(format!(
                    "timed out waiting for D-Bus reply to {interface}.{member}"
                ))
            }
        }
    }

    fn subscribe_portal_signals(&self, timeout: Duration) -> Result<(), String> {
        let request_rule =
            format!("type='signal',interface='{XDG_REQUEST_INTERFACE}',member='Response'");
        let shortcuts_rule = format!("type='signal',interface='{XDG_GLOBAL_SHORTCUTS_INTERFACE}'");
        for rule in [request_rule, shortcuts_rule] {
            let body = encode_add_match_body(&rule);
            let _ = self.call(
                DBUS_BUS_NAME,
                DBUS_OBJECT_PATH,
                DBUS_INTERFACE,
                "AddMatch",
                "s",
                &body,
                timeout,
            )?;
        }
        Ok(())
    }

    fn register_request_waiter(
        &self,
        request_path: String,
    ) -> Result<mpsc::Receiver<PortalResponsePayload>, String> {
        let (tx, rx) = mpsc::channel();
        let mut guard = self
            .shared
            .lock()
            .map_err(|_| "D-Bus client state mutex poisoned".to_owned())?;
        if let Some(reason) = &guard.disconnected {
            return Err(reason.clone());
        }
        guard.pending_responses.insert(request_path, tx);
        Ok(rx)
    }

    fn unregister_request_waiter(&self, request_path: &str) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.pending_responses.remove(request_path);
        }
    }

    fn predicted_request_path(&self, handle_token: &str) -> String {
        let sender = portal_sender_token(&self.unique_name);
        format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}")
    }

    fn probe_global_shortcuts_version(&self, timeout: Duration) -> Result<u32, String> {
        let body = encode_properties_get_body(XDG_GLOBAL_SHORTCUTS_INTERFACE, "version");
        let reply = self.call(
            XDG_PORTAL_BUS_NAME,
            XDG_PORTAL_OBJECT_PATH,
            DBUS_PROPERTIES_INTERFACE,
            "Get",
            "ss",
            &body,
            timeout,
        )?;
        let mut reader = DbusReader::new(&reply.body, reply.little_endian);
        let variant = reader.read_variant()?;
        variant.as_u32().ok_or_else(|| {
            "org.freedesktop.portal.GlobalShortcuts version property was not a u32".to_owned()
        })
    }

    fn shutdown(&mut self) {
        if let Ok(guard) = self.write_stream.lock() {
            let _ = guard.shutdown(Shutdown::Both);
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
impl Drop for LivePortalClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(unix)]
fn connect_unix_endpoint(endpoint: &DbusUnixEndpoint) -> Result<UnixStream, String> {
    match endpoint {
        DbusUnixEndpoint::Path(path) => UnixStream::connect(path)
            .map_err(|e| format!("failed to connect to D-Bus socket '{path}': {e}")),
        #[cfg(target_os = "linux")]
        DbusUnixEndpoint::Abstract(name) => {
            use std::os::linux::net::SocketAddrExt as _;
            use std::os::unix::net::SocketAddr;

            let addr = SocketAddr::from_abstract_name(name.as_bytes())
                .map_err(|e| format!("invalid abstract D-Bus socket name '{name}': {e}"))?;
            UnixStream::connect_addr(&addr)
                .map_err(|e| format!("failed to connect to abstract D-Bus socket '{name}': {e}"))
        }
        #[cfg(not(target_os = "linux"))]
        DbusUnixEndpoint::Abstract(name) => Err(format!(
            "abstract Unix socket '{name}' is only supported on Linux"
        )),
    }
}

#[cfg(unix)]
fn current_uid_hex() -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;

    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let decimal = uid.to_string();
    let mut hex = String::with_capacity(decimal.len() * 2);
    for b in decimal.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Some(hex)
}

#[cfg(unix)]
fn read_sasl_line(stream: &mut UnixStream) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    while bytes.len() < 1024 {
        stream
            .read_exact(&mut byte)
            .map_err(|e| format!("failed to read D-Bus SASL line: {e}"))?;
        bytes.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 in D-Bus SASL line: {e}"))
}

#[cfg(unix)]
fn perform_sasl_external(
    write_stream: &mut UnixStream,
    read_stream: &mut UnixStream,
) -> Result<(), String> {
    let auth_line = match current_uid_hex() {
        Some(hex_uid) => format!("\0AUTH EXTERNAL {hex_uid}\r\n"),
        None => "\0AUTH EXTERNAL\r\n".to_owned(),
    };
    write_stream
        .write_all(auth_line.as_bytes())
        .and_then(|()| write_stream.flush())
        .map_err(|e| format!("failed to send D-Bus SASL EXTERNAL auth: {e}"))?;

    let mut line = read_sasl_line(read_stream)?;

    if line.starts_with("DATA") {
        write_stream
            .write_all(b"DATA\r\n")
            .and_then(|()| write_stream.flush())
            .map_err(|e| format!("failed to send D-Bus SASL DATA response: {e}"))?;
        line = read_sasl_line(read_stream)?;
    }

    if !line.starts_with("OK ") {
        return Err(format!(
            "D-Bus SASL authentication rejected: {}",
            line.trim()
        ));
    }

    write_stream
        .write_all(b"BEGIN\r\n")
        .and_then(|()| write_stream.flush())
        .map_err(|e| format!("failed to send D-Bus SASL BEGIN: {e}"))?;
    Ok(())
}

#[cfg(unix)]
fn read_next_dbus_message(stream: &mut UnixStream) -> Result<DbusMessage, String> {
    let mut fixed = [0u8; 16];
    stream
        .read_exact(&mut fixed)
        .map_err(|e| format!("D-Bus read closed: {e}"))?;

    let little_endian = match fixed[0] {
        b'l' => true,
        b'B' => false,
        other => return Err(format!("invalid D-Bus endian byte: {other}")),
    };
    let msg_type = DbusMessageType::from_u8(fixed[1])
        .ok_or_else(|| format!("unknown D-Bus message type {}", fixed[1]))?;
    let body_len = read_u32_raw(&fixed[4..8], little_endian) as usize;
    let serial = read_u32_raw(&fixed[8..12], little_endian);
    let fields_len = read_u32_raw(&fixed[12..16], little_endian) as usize;

    if fields_len > MAX_DBUS_HEADER_FIELDS_BYTES {
        return Err("D-Bus header fields exceed maximum size".to_owned());
    }
    if body_len > MAX_DBUS_MESSAGE_BODY_BYTES {
        return Err("D-Bus message body exceeds maximum size".to_owned());
    }

    let padded_fields_len = align_up(16 + fields_len, 8) - 16;
    let mut fields_padded = vec![0u8; padded_fields_len];
    stream
        .read_exact(&mut fields_padded)
        .map_err(|e| format!("D-Bus header read error: {e}"))?;

    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        stream
            .read_exact(&mut body)
            .map_err(|e| format!("D-Bus body read error: {e}"))?;
    }

    decode_header_and_body(
        little_endian,
        msg_type,
        serial,
        &fields_padded[..fields_len],
        body,
    )
}

#[cfg(unix)]
fn run_dbus_reader_loop(mut stream: UnixStream, shared: Arc<Mutex<PortalClientShared>>) {
    let disconnect_reason = loop {
        let msg = match read_next_dbus_message(&mut stream) {
            Ok(msg) => msg,
            Err(err) => break format!("D-Bus session bus disconnected: {err}"),
        };
        match msg.msg_type {
            DbusMessageType::MethodReturn => {
                if let Some(reply_serial) = msg.reply_serial
                    && let Ok(mut guard) = shared.lock()
                    && let Some(tx) = guard.pending_replies.remove(&reply_serial)
                {
                    let _ = tx.send(Ok(msg));
                }
            }
            DbusMessageType::Error => {
                if let Some(reply_serial) = msg.reply_serial {
                    let err_name = msg
                        .error_name
                        .clone()
                        .unwrap_or_else(|| "org.freedesktop.DBus.Error.Failed".to_owned());
                    let detail = DbusReader::new(&msg.body, msg.little_endian)
                        .read_string()
                        .unwrap_or_default();
                    let full = if detail.is_empty() {
                        err_name
                    } else {
                        format!("{err_name}: {detail}")
                    };
                    if let Ok(mut guard) = shared.lock()
                        && let Some(tx) = guard.pending_replies.remove(&reply_serial)
                    {
                        let _ = tx.send(Err(full));
                    }
                }
            }
            DbusMessageType::Signal => {
                dispatch_incoming_signal(&msg, &shared);
            }
            DbusMessageType::MethodCall => {}
        }
    };

    if let Ok(mut guard) = shared.lock() {
        guard.disconnected = Some(disconnect_reason.clone());
        for (_, tx) in guard.pending_replies.drain() {
            let _ = tx.send(Err(disconnect_reason.clone()));
        }
        guard.pending_responses.clear();
    }
}

#[cfg(unix)]
fn dispatch_incoming_signal(msg: &DbusMessage, shared: &Arc<Mutex<PortalClientShared>>) {
    let iface = msg.interface.as_deref().unwrap_or("");
    let member = msg.member.as_deref().unwrap_or("");

    if iface == XDG_REQUEST_INTERFACE && member == "Response" {
        if let (Some(req_path), Ok((code, results))) =
            (msg.path.as_deref(), decode_portal_response_body(msg))
            && let Ok(mut guard) = shared.lock()
            && let Some(tx) = guard.pending_responses.remove(req_path)
        {
            let _ = tx.send((code, results));
        }
        return;
    }

    if iface != XDG_GLOBAL_SHORTCUTS_INTERFACE {
        return;
    }

    let signal = match member {
        "Activated" => decode_portal_activated_body(msg).ok().map(
            |(session_handle, shortcut_id, timestamp_ms)| PortalSignal::Activated {
                session_handle,
                shortcut_id,
                timestamp_ms,
            },
        ),
        "Deactivated" => {
            decode_portal_deactivated_body(msg)
                .ok()
                .map(|(session_handle, shortcut_id)| PortalSignal::Deactivated {
                    session_handle,
                    shortcut_id,
                })
        }
        "ShortcutsChanged" => {
            decode_portal_shortcuts_changed_body(msg)
                .ok()
                .map(
                    |(session_handle, shortcuts)| PortalSignal::ShortcutsChanged {
                        session_handle,
                        shortcuts,
                    },
                )
        }
        _ => None,
    };

    if let Some(sig) = signal {
        let cb = shared
            .lock()
            .ok()
            .and_then(|guard| guard.signal_callback.clone());
        if let Some(callback) = cb {
            callback(sig);
        }
    }
}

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
            let reply = client.call(
                bus_name,
                object_path,
                interface,
                "CreateSession",
                "a{sv}",
                &body,
                self.session_timeout,
            )?;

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
            let reply = client.call(
                bus_name,
                object_path,
                interface,
                "BindShortcuts",
                "oa(sa{sv})sa{sv}",
                &body,
                self.session_timeout,
            )?;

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
                let _ = client.call(
                    bus_name,
                    session_handle,
                    interface,
                    "Close",
                    "",
                    &[],
                    Duration::from_millis(250),
                );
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
