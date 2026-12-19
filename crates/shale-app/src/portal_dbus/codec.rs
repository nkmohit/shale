//! D-Bus v1 binary wire message types and little-endian encoder.

use std::collections::BTreeMap;

use crate::hotkey::{BoundPortalShortcut, PortalShortcutSpec};

/// D-Bus message type byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbusMessageType {
    MethodCall = 1,
    MethodReturn = 2,
    Error = 3,
    Signal = 4,
}

impl DbusMessageType {
    pub(super) fn from_u8(val: u8) -> Option<Self> {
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
