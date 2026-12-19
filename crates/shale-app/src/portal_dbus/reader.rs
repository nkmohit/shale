//! Dual-endian D-Bus v1 binary wire reader and portal payload decoders.

use std::collections::BTreeMap;

use crate::hotkey::{BoundPortalShortcut, parse_shortcut};

use super::codec::{DbusMessage, DbusMessageType, DbusValue};
use super::{MAX_DBUS_HEADER_FIELDS_BYTES, MAX_DBUS_MESSAGE_BODY_BYTES};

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

pub(super) fn decode_header_and_body(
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

pub(super) fn read_u32_raw(bytes: &[u8], little_endian: bool) -> u32 {
    let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if little_endian {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    }
}

pub(super) const fn align_up(offset: usize, alignment: usize) -> usize {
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
