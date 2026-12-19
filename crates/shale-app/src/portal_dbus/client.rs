//! Live Unix-socket D-Bus client with SASL EXTERNAL auth and background reader loop.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crate::hotkey::{
    PortalSignal, PortalSignalCallback, XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_BUS_NAME,
    XDG_PORTAL_OBJECT_PATH, XDG_REQUEST_INTERFACE,
};

use super::codec::{
    DbusMessage, DbusMessageType, DbusValue, encode_add_match_body, encode_method_call,
    encode_properties_get_body,
};
use super::reader::{
    DbusReader, align_up, decode_header_and_body, decode_portal_activated_body,
    decode_portal_deactivated_body, decode_portal_response_body,
    decode_portal_shortcuts_changed_body, read_u32_raw,
};
use super::{
    DBUS_BUS_NAME, DBUS_INTERFACE, DBUS_OBJECT_PATH, DBUS_PROPERTIES_INTERFACE, DbusUnixEndpoint,
    MAX_DBUS_HEADER_FIELDS_BYTES, MAX_DBUS_MESSAGE_BODY_BYTES, portal_sender_token,
};

pub(super) type PortalResponsePayload = (u32, BTreeMap<String, DbusValue>);
type PendingReplyMap = HashMap<u32, mpsc::Sender<Result<DbusMessage, String>>>;
type PendingResponseMap = HashMap<String, mpsc::Sender<PortalResponsePayload>>;

/// Parameters for a synchronous D-Bus method call over [`LivePortalClient`].
pub(super) struct DbusMethodCall<'a> {
    pub destination: &'a str,
    pub path: &'a str,
    pub interface: &'a str,
    pub member: &'a str,
    pub signature: &'a str,
    pub body: &'a [u8],
    pub timeout: Duration,
}

struct PortalClientShared {
    pending_replies: PendingReplyMap,
    pending_responses: PendingResponseMap,
    signal_callback: Option<PortalSignalCallback>,
    disconnected: Option<String>,
}

pub(super) struct LivePortalClient {
    write_stream: Mutex<UnixStream>,
    unique_name: String,
    next_serial: AtomicU32,
    shared: Arc<Mutex<PortalClientShared>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
}

impl LivePortalClient {
    pub(super) fn connect(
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

        let hello_reply = client.call(DbusMethodCall {
            destination: DBUS_BUS_NAME,
            path: DBUS_OBJECT_PATH,
            interface: DBUS_INTERFACE,
            member: "Hello",
            signature: "",
            body: &[],
            timeout: connect_timeout,
        })?;
        let mut reader = DbusReader::new(&hello_reply.body, hello_reply.little_endian);
        client.unique_name = reader.read_string()?;

        Ok(client)
    }

    pub(super) fn set_signal_callback(&self, cb: Option<PortalSignalCallback>) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.signal_callback = cb;
        }
    }

    pub(super) fn call(&self, request: DbusMethodCall<'_>) -> Result<DbusMessage, String> {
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
            request.destination,
            request.path,
            request.interface,
            request.member,
            request.signature,
            request.body,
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

        match rx.recv_timeout(request.timeout) {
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
                    "D-Bus session bus disconnected while waiting for reply to {}.{}",
                    request.interface, request.member
                ))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut guard) = self.shared.lock() {
                    guard.pending_replies.remove(&serial);
                }
                Err(format!(
                    "timed out waiting for D-Bus reply to {}.{}",
                    request.interface, request.member
                ))
            }
        }
    }

    pub(super) fn subscribe_portal_signals(&self, timeout: Duration) -> Result<(), String> {
        let request_rule =
            format!("type='signal',interface='{XDG_REQUEST_INTERFACE}',member='Response'");
        let shortcuts_rule = format!("type='signal',interface='{XDG_GLOBAL_SHORTCUTS_INTERFACE}'");
        for rule in [request_rule, shortcuts_rule] {
            let body = encode_add_match_body(&rule);
            let _ = self.call(DbusMethodCall {
                destination: DBUS_BUS_NAME,
                path: DBUS_OBJECT_PATH,
                interface: DBUS_INTERFACE,
                member: "AddMatch",
                signature: "s",
                body: &body,
                timeout,
            })?;
        }
        Ok(())
    }

    pub(super) fn register_request_waiter(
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

    pub(super) fn unregister_request_waiter(&self, request_path: &str) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.pending_responses.remove(request_path);
        }
    }

    pub(super) fn predicted_request_path(&self, handle_token: &str) -> String {
        let sender = portal_sender_token(&self.unique_name);
        format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}")
    }

    pub(super) fn probe_global_shortcuts_version(&self, timeout: Duration) -> Result<u32, String> {
        let body = encode_properties_get_body(XDG_GLOBAL_SHORTCUTS_INTERFACE, "version");
        let reply = self.call(DbusMethodCall {
            destination: XDG_PORTAL_BUS_NAME,
            path: XDG_PORTAL_OBJECT_PATH,
            interface: DBUS_PROPERTIES_INTERFACE,
            member: "Get",
            signature: "ss",
            body: &body,
            timeout,
        })?;
        let mut reader = DbusReader::new(&reply.body, reply.little_endian);
        let variant = reader.read_variant()?;
        variant.as_u32().ok_or_else(|| {
            "org.freedesktop.portal.GlobalShortcuts version property was not a u32".to_owned()
        })
    }

    pub(super) fn shutdown(&mut self) {
        if let Ok(guard) = self.write_stream.lock() {
            let _ = guard.shutdown(Shutdown::Both);
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LivePortalClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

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
