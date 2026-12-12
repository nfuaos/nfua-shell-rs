//! Pure-Rust AT-SPI2 D-Bus wire format, bus discovery, XML introspection,
//! and non-blocking accessibility event dispatcher.
//!
//! When [`crate::a11y::is_a11y_active()`] is `false` (default), [`A11yBridge`]
//! allocates zero threads, opens zero sockets, and treats [`A11yBridge::publish_tree`],
//! [`A11yBridge::announce`], and [`A11yBridge::notify_focus`] as immediate no-ops.

use crate::a11y::speech::SpeechClient;
use crate::a11y::tree::{
    describe_for_speech, object_path_for_id, A11yEvent, A11yNode, A11yRole, A11yState,
    A11yStateFlag, A11yTree,
};
use crate::paths;
use std::env;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

pub const AT_SPI_BUS_ENV: &str = "AT_SPI_BUS_ADDRESS";
pub const DBUS_SESSION_ENV: &str = "DBUS_SESSION_BUS_ADDRESS";
pub const A11Y_BUS_NAME: &str = "org.a11y.Bus";
pub const A11Y_BUS_PATH: &str = "/org/a11y/bus";
pub const A11Y_BUS_IFACE: &str = "org.a11y.Bus";
pub const ATSPI_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
pub const ATSPI_NODE_PREFIX: &str = "/org/a11y/atspi/accessible/";

pub const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
pub const IFACE_APPLICATION: &str = "org.a11y.atspi.Application";
pub const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
pub const IFACE_ACTION: &str = "org.a11y.atspi.Action";
pub const IFACE_VALUE: &str = "org.a11y.atspi.Value";
pub const IFACE_EVENT_OBJECT: &str = "org.a11y.atspi.Event.Object";
pub const IFACE_EVENT_FOCUS: &str = "org.a11y.atspi.Event.Focus";

const BUS_TIMEOUT: Duration = Duration::from_millis(150);
const DISPATCH_QUEUE_CAP: usize = 64;

/// Core AT-SPI2 D-Bus introspection XML covering `Accessible`, `Component`, `Action`, and `Value`.
pub const ATSPI_CORE_INTERFACES_XML: &str = r#"  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect">
      <arg name="xml_data" type="s" direction="out"/>
    </method>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get">
      <arg name="interface_name" type="s" direction="in"/>
      <arg name="property_name" type="s" direction="in"/>
      <arg name="value" type="v" direction="out"/>
    </method>
    <method name="GetAll">
      <arg name="interface_name" type="s" direction="in"/>
      <arg name="properties" type="a{sv}" direction="out"/>
    </method>
    <signal name="PropertiesChanged">
      <arg name="interface_name" type="s"/>
      <arg name="changed_properties" type="a{sv}"/>
      <arg name="invalidated_properties" type="as"/>
    </signal>
  </interface>
  <interface name="org.a11y.atspi.Accessible">
    <property name="Name" type="s" access="read"/>
    <property name="Description" type="s" access="read"/>
    <property name="Parent" type="(so)" access="read"/>
    <property name="ChildCount" type="i" access="read"/>
    <property name="Locale" type="s" access="read"/>
    <property name="AccessibleId" type="s" access="read"/>
    <method name="GetChildAtIndex">
      <arg name="index" type="i" direction="in"/>
      <arg name="child" type="(so)" direction="out"/>
    </method>
    <method name="GetChildren">
      <arg name="children" type="a(so)" direction="out"/>
    </method>
    <method name="GetIndexInParent">
      <arg name="index" type="i" direction="out"/>
    </method>
    <method name="GetRelationSet">
      <arg name="relations" type="a(ua(so))" direction="out"/>
    </method>
    <method name="GetRole">
      <arg name="role" type="u" direction="out"/>
    </method>
    <method name="GetRoleName">
      <arg name="role_name" type="s" direction="out"/>
    </method>
    <method name="GetLocalizedRoleName">
      <arg name="role_name" type="s" direction="out"/>
    </method>
    <method name="GetState">
      <arg name="state" type="au" direction="out"/>
    </method>
    <method name="GetAttributes">
      <arg name="attributes" type="a{ss}" direction="out"/>
    </method>
    <method name="GetApplication">
      <arg name="application" type="(so)" direction="out"/>
    </method>
    <method name="GetInterfaces">
      <arg name="interfaces" type="as" direction="out"/>
    </method>
  </interface>
  <interface name="org.a11y.atspi.Component">
    <method name="Contains">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
      <arg name="coord_type" type="u" direction="in"/>
      <arg name="contains" type="b" direction="out"/>
    </method>
    <method name="GetAccessibleAtPoint">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
      <arg name="coord_type" type="u" direction="in"/>
      <arg name="accessible" type="(so)" direction="out"/>
    </method>
    <method name="GetExtents">
      <arg name="coord_type" type="u" direction="in"/>
      <arg name="extents" type="(iiii)" direction="out"/>
    </method>
    <method name="GetPosition">
      <arg name="coord_type" type="u" direction="in"/>
      <arg name="x" type="i" direction="out"/>
      <arg name="y" type="i" direction="out"/>
    </method>
    <method name="GetSize">
      <arg name="width" type="i" direction="out"/>
      <arg name="height" type="i" direction="out"/>
    </method>
    <method name="GetLayer">
      <arg name="layer" type="u" direction="out"/>
    </method>
    <method name="GetMDIZOrder">
      <arg name="order" type="n" direction="out"/>
    </method>
    <method name="GrabFocus">
      <arg name="success" type="b" direction="out"/>
    </method>
    <method name="GetAlpha">
      <arg name="alpha" type="d" direction="out"/>
    </method>
  </interface>
  <interface name="org.a11y.atspi.Action">
    <property name="NActions" type="i" access="read"/>
    <method name="GetDescription">
      <arg name="index" type="i" direction="in"/>
      <arg name="description" type="s" direction="out"/>
    </method>
    <method name="GetName">
      <arg name="index" type="i" direction="in"/>
      <arg name="name" type="s" direction="out"/>
    </method>
    <method name="GetLocalizedName">
      <arg name="index" type="i" direction="in"/>
      <arg name="name" type="s" direction="out"/>
    </method>
    <method name="GetKeyBinding">
      <arg name="index" type="i" direction="in"/>
      <arg name="key_binding" type="s" direction="out"/>
    </method>
    <method name="DoAction">
      <arg name="index" type="i" direction="in"/>
      <arg name="success" type="b" direction="out"/>
    </method>
  </interface>
  <interface name="org.a11y.atspi.Value">
    <property name="CurrentValue" type="d" access="readwrite"/>
    <property name="MinimumValue" type="d" access="read"/>
    <property name="MaximumValue" type="d" access="read"/>
    <property name="MinimumIncrement" type="d" access="read"/>
    <method name="SetCurrentValue">
      <arg name="value" type="d" direction="in"/>
    </method>
    <method name="GetText">
      <arg name="text" type="s" direction="out"/>
    </method>
  </interface>"#;

const ATSPI_APPLICATION_IFACE_XML: &str = r#"  <interface name="org.a11y.atspi.Application">
    <property name="ToolkitName" type="s" access="read"/>
    <property name="Version" type="s" access="read"/>
    <property name="AtspiVersion" type="s" access="read"/>
    <property name="Id" type="i" access="readwrite"/>
    <method name="GetLocale">
      <arg name="lctype" type="u" direction="in"/>
      <arg name="locale" type="s" direction="out"/>
    </method>
  </interface>"#;

/// Render complete D-Bus Introspection XML for `node_id` in `tree` (or the generic
/// full AT-SPI2 descriptor when `node_id` is `"root"` without a custom tree).
pub fn introspect_xml(tree: &A11yTree, node_id: &str) -> Option<String> {
    let node = tree.get(node_id)?;
    let mut xml = String::from(
        "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n\
         \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n<node>\n",
    );
    xml.push_str(ATSPI_CORE_INTERFACES_XML);
    xml.push('\n');
    if node.id == tree.root_id || node.role == A11yRole::Application {
        xml.push_str(ATSPI_APPLICATION_IFACE_XML);
        xml.push('\n');
    }
    for cid in &node.children {
        let seg = crate::a11y::tree::sanitize_dbus_segment(cid);
        xml.push_str(&format!("  <node name=\"{seg}\"/>\n"));
    }
    xml.push_str("</node>\n");
    Some(xml)
}

/// Static full AT-SPI2 XML introspection descriptor for root objects.
pub fn full_introspection_xml() -> String {
    format!(
        "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n\
         \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n<node>\n\
         {ATSPI_CORE_INTERFACES_XML}\n\
         {ATSPI_APPLICATION_IFACE_XML}\n\
         </node>\n"
    )
}

/// Parsed Unix D-Bus transport endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbusUnixTarget {
    Path(PathBuf),
    Abstract(String),
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse the first `unix:path=...` or `unix:abstract=...` endpoint in a D-Bus address string.
pub fn parse_dbus_unix_address(addr: &str) -> Option<DbusUnixTarget> {
    for entry in addr.split(';') {
        let entry = entry.trim();
        let Some(params) = entry.strip_prefix("unix:") else {
            continue;
        };
        for kv in params.split(',') {
            if let Some(p) = kv.strip_prefix("path=") {
                let decoded = percent_decode(p.trim());
                if !decoded.is_empty() {
                    return Some(DbusUnixTarget::Path(PathBuf::from(decoded)));
                }
            } else if let Some(abs) = kv.strip_prefix("abstract=") {
                let decoded = percent_decode(abs.trim());
                if !decoded.is_empty() {
                    return Some(DbusUnixTarget::Abstract(decoded));
                }
            }
        }
    }
    None
}

pub(crate) fn connect_dbus_unix(target: &DbusUnixTarget) -> io::Result<UnixStream> {
    let stream = match target {
        DbusUnixTarget::Path(path) => UnixStream::connect(path)?,
        DbusUnixTarget::Abstract(name) => {
            let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
            UnixStream::connect_addr(&addr)?
        }
    };
    stream.set_read_timeout(Some(BUS_TIMEOUT))?;
    stream.set_write_timeout(Some(BUS_TIMEOUT))?;
    Ok(stream)
}

fn encode_uid_hex() -> String {
    let uid = paths::effective_uid().to_string();
    let mut hex = String::with_capacity(uid.len() * 2);
    for b in uid.as_bytes() {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

pub(crate) fn dbus_auth_external(stream: &mut UnixStream) -> Result<(), String> {
    let auth = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", encode_uid_hex());
    stream
        .write_all(auth.as_bytes())
        .map_err(|e| format!("dbus auth write: {e}"))?;
    stream.flush().map_err(|e| format!("dbus auth flush: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("dbus auth reply: {e}"))?;
    if n == 0 || !line.starts_with("OK ") {
        return Err(format!("dbus auth rejected: {}", line.trim()));
    }
    Ok(())
}

pub(crate) fn pad_to(buf: &mut Vec<u8>, align: usize) {
    let rem = buf.len() % align;
    if rem != 0 {
        buf.resize(buf.len() + (align - rem), 0);
    }
}

pub(crate) fn write_dbus_string(buf: &mut Vec<u8>, s: &str) {
    pad_to(buf, 4);
    let len = s.len() as u32;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

pub(crate) fn write_dbus_sig(buf: &mut Vec<u8>, sig: &str) {
    buf.push(sig.len() as u8);
    buf.extend_from_slice(sig.as_bytes());
    buf.push(0);
}

fn push_header_str_field(fields: &mut Vec<u8>, code: u8, sig_char: &str, val: &str) {
    pad_to(fields, 8);
    fields.push(code);
    write_dbus_sig(fields, sig_char);
    write_dbus_string(fields, val);
}

/// D-Bus header metadata for [`build_dbus_message`].
#[derive(Debug, Clone, Copy)]
pub struct DbusMessageHeader<'a> {
    pub msg_type: u8,
    pub flags: u8,
    pub serial: u32,
    pub dest: Option<&'a str>,
    pub path: &'a str,
    pub iface: &'a str,
    pub member: &'a str,
    pub body_sig: Option<&'a str>,
}

/// AT-SPI2 signal payload fields for [`build_atspi_signal_frame`].
#[derive(Debug, Clone, Copy)]
pub struct AtspiSignalSpec<'a> {
    pub serial: u32,
    pub path: &'a str,
    pub iface: &'a str,
    pub member: &'a str,
    pub detail: &'a str,
    pub detail1: i32,
    pub detail2: i32,
    pub any_data_str: &'a str,
}

/// Build a little-endian D-Bus wire message (`METHOD_CALL = 1` or `SIGNAL = 4`).
pub fn build_dbus_message(header: &DbusMessageHeader<'_>, body: &[u8]) -> Vec<u8> {
    let mut fields = Vec::with_capacity(96);
    push_header_str_field(&mut fields, 1, "o", header.path);
    push_header_str_field(&mut fields, 2, "s", header.iface);
    push_header_str_field(&mut fields, 3, "s", header.member);
    if let Some(d) = header.dest {
        push_header_str_field(&mut fields, 6, "s", d);
    }
    if let Some(sig) = header.body_sig {
        pad_to(&mut fields, 8);
        fields.push(8);
        write_dbus_sig(&mut fields, "g");
        write_dbus_sig(&mut fields, sig);
    }

    let fields_len = fields.len() as u32;
    let body_len = body.len() as u32;

    let mut msg = Vec::with_capacity(16 + fields.len() + 8 + body.len());
    msg.push(b'l');
    msg.push(header.msg_type);
    msg.push(header.flags);
    msg.push(1); // D-Bus protocol v1
    msg.extend_from_slice(&body_len.to_le_bytes());
    msg.extend_from_slice(&header.serial.to_le_bytes());
    msg.extend_from_slice(&fields_len.to_le_bytes());
    msg.extend_from_slice(&fields);
    pad_to(&mut msg, 8);
    msg.extend_from_slice(body);
    msg
}

/// Build an AT-SPI2 D-Bus signal wire frame with canonical signature `siiva{sv}`.
pub fn build_atspi_signal_frame(sig: &AtspiSignalSpec<'_>) -> Vec<u8> {
    let mut body = Vec::with_capacity(64 + sig.detail.len() + sig.any_data_str.len());
    write_dbus_string(&mut body, sig.detail);
    pad_to(&mut body, 4);
    body.extend_from_slice(&sig.detail1.to_le_bytes());
    pad_to(&mut body, 4);
    body.extend_from_slice(&sig.detail2.to_le_bytes());
    // Variant `v` containing string `s`.
    write_dbus_sig(&mut body, "s");
    write_dbus_string(&mut body, sig.any_data_str);
    // Empty `a{sv}` dictionary: 4-byte length `0`, followed by 8-byte alignment
    // for element type `{sv}` per D-Bus specification.
    pad_to(&mut body, 4);
    body.extend_from_slice(&0u32.to_le_bytes());
    pad_to(&mut body, 8);

    build_dbus_message(
        &DbusMessageHeader {
            msg_type: 4, // SIGNAL
            flags: 1,    // NO_REPLY_EXPECTED
            serial: sig.serial,
            dest: None,
            path: sig.path,
            iface: sig.iface,
            member: sig.member,
            body_sig: Some("siiva{sv}"),
        },
        &body,
    )
}

pub(crate) fn read_u32_endian(bytes: &[u8], little: bool) -> u32 {
    let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if little {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    }
}

fn read_dbus_message(stream: &mut UnixStream) -> Result<(u8, Vec<u8>), String> {
    let mut hdr = [0u8; 16];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("read dbus header: {e}"))?;
    let little = match hdr[0] {
        b'l' => true,
        b'B' => false,
        other => return Err(format!("invalid dbus endian byte: {other}")),
    };
    let msg_type = hdr[1];
    let body_len = read_u32_endian(&hdr[4..8], little) as usize;
    let fields_len = read_u32_endian(&hdr[12..16], little) as usize;
    if body_len > 1024 * 1024 || fields_len > 64 * 1024 {
        return Err("dbus frame exceeds sanity limit".to_string());
    }

    let padded_fields = (fields_len + 7) & !7;
    let mut rest = vec![0u8; padded_fields + body_len];
    stream
        .read_exact(&mut rest)
        .map_err(|e| format!("read dbus payload: {e}"))?;
    let body = rest.split_off(padded_fields);
    Ok((msg_type, body))
}

fn extract_dbus_string_body(body: &[u8], little: bool) -> Option<String> {
    if body.len() < 5 {
        return None;
    }
    let len = read_u32_endian(&body[..4], little) as usize;
    if body.len() < 4 + len + 1 {
        return None;
    }
    String::from_utf8(body[4..4 + len].to_vec()).ok()
}

/// Query `org.a11y.Bus.GetAddress` on an explicit session D-Bus address over pure Unix IPC.
pub fn query_a11y_bus_address_on(session_bus_addr: &str) -> Option<String> {
    let target = parse_dbus_unix_address(session_bus_addr)?;
    let mut stream = connect_dbus_unix(&target).ok()?;
    dbus_auth_external(&mut stream).ok()?;

    let hello = build_dbus_message(
        &DbusMessageHeader {
            msg_type: 1,
            flags: 0,
            serial: 1,
            dest: Some("org.freedesktop.DBus"),
            path: "/org/freedesktop/DBus",
            iface: "org.freedesktop.DBus",
            member: "Hello",
            body_sig: None,
        },
        &[],
    );
    stream.write_all(&hello).ok()?;
    stream.flush().ok()?;
    // Consume Hello reply (or initial NameAcquired signals until METHOD_RETURN).
    for _ in 0..8 {
        let (mt, _) = read_dbus_message(&mut stream).ok()?;
        if mt == 2 {
            break;
        }
        if mt == 3 {
            return None;
        }
    }

    let get_addr = build_dbus_message(
        &DbusMessageHeader {
            msg_type: 1,
            flags: 0,
            serial: 2,
            dest: Some(A11Y_BUS_NAME),
            path: A11Y_BUS_PATH,
            iface: A11Y_BUS_IFACE,
            member: "GetAddress",
            body_sig: None,
        },
        &[],
    );
    stream.write_all(&get_addr).ok()?;
    stream.flush().ok()?;

    for _ in 0..8 {
        let (mt, body) = read_dbus_message(&mut stream).ok()?;
        if mt == 2 {
            let addr = extract_dbus_string_body(&body, true)?;
            let trimmed = addr.trim();
            if !trimmed.is_empty() && parse_dbus_unix_address(trimmed).is_some() {
                return Some(trimmed.to_string());
            }
            return None;
        }
        if mt == 3 {
            return None;
        }
    }
    None
}

/// Resolve the AT-SPI2 bus address from explicit values (`AT_SPI_BUS_ADDRESS`, else
/// `org.a11y.Bus.GetAddress` on `session_bus_env` when `allow_session_query` is true).
pub fn resolve_bus_address_with(
    atspi_env: Option<&str>,
    session_bus_env: Option<&str>,
    allow_session_query: bool,
) -> Option<String> {
    if let Some(raw) = atspi_env {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && parse_dbus_unix_address(trimmed).is_some() {
            return Some(trimmed.to_string());
        }
    }
    if !allow_session_query {
        return None;
    }
    let session_addr = session_bus_env.map(str::trim).filter(|s| !s.is_empty())?;
    query_a11y_bus_address_on(session_addr)
}

/// Resolve the current session's AT-SPI2 accessibility bus address.
///
/// Strictly avoids touching the host session D-Bus when running inside tests.
pub fn resolve_bus_address() -> Option<String> {
    let atspi_env = env::var(AT_SPI_BUS_ENV).ok();
    let session_env = env::var(DBUS_SESSION_ENV).ok();
    let allow_query = !cfg!(test) && !paths::in_test();
    resolve_bus_address_with(atspi_env.as_deref(), session_env.as_deref(), allow_query)
}

/// Recorded AT-SPI2 wire dispatch emitted in [`A11yBridge`] test mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtspiDispatchRecord {
    pub path: String,
    pub interface: String,
    pub member: String,
    pub detail: String,
    pub detail1: i32,
    pub detail2: i32,
    pub data: String,
    pub wire_bytes: Vec<u8>,
}

enum BridgeCommand {
    Signal(AtspiDispatchRecord),
    Speak { text: String, interrupt: bool },
}

/// Non-blocking AT-SPI2 & speech dispatcher bridge for NFUA OS applications.
#[derive(Debug)]
pub struct A11yBridge {
    app_name: String,
    prev_tree: Option<A11yTree>,
    serial: u32,
    test_mode: bool,
    active_override: Option<bool>,
    recorded: Vec<AtspiDispatchRecord>,
    speech: Option<SpeechClient>,
    worker_tx: Option<SyncSender<BridgeCommand>>,
    worker_failed: bool,
}

impl A11yBridge {
    /// Construct a lightweight bridge. Allocates zero threads/sockets until active.
    pub fn new(app_name: impl Into<String>) -> Self {
        Self {
            app_name: app_name.into(),
            prev_tree: None,
            serial: 1,
            test_mode: false,
            active_override: None,
            recorded: Vec::new(),
            speech: None,
            worker_tx: None,
            worker_failed: false,
        }
    }

    /// Construct a test-mode bridge that records AT-SPI2 signals in memory without
    /// touching host D-Bus sockets or spawning threads.
    pub fn new_test(app_name: impl Into<String>) -> Self {
        let mut b = Self::new(app_name);
        b.test_mode = true;
        b
    }

    pub fn app_name(&self) -> &str {
        &self.app_name
    }

    pub fn set_active_override_for_test(&mut self, active: Option<bool>) {
        self.active_override = active;
    }

    pub fn attach_speech(&mut self, client: SpeechClient) {
        self.speech = Some(client);
    }

    pub fn speech(&self) -> Option<&SpeechClient> {
        self.speech.as_ref()
    }

    pub fn speech_mut(&mut self) -> Option<&mut SpeechClient> {
        self.speech.as_mut()
    }

    pub fn last_tree(&self) -> Option<&A11yTree> {
        self.prev_tree.as_ref()
    }

    pub fn recorded_events(&self) -> &[AtspiDispatchRecord] {
        &self.recorded
    }

    pub fn clear_recorded(&mut self) {
        self.recorded.clear();
    }

    /// Fast gate check (`1` atomic load when unoverridden).
    #[inline(always)]
    pub fn is_active(&self) -> bool {
        self.active_override
            .unwrap_or_else(crate::a11y::is_a11y_active)
    }

    /// Publish a full widget accessibility tree, diffing against the previous tree
    /// and emitting AT-SPI2 & screen-reader events without blocking the UI thread.
    pub fn publish_tree(&mut self, tree: &A11yTree) {
        if !self.is_active() {
            return;
        }
        let events = match &self.prev_tree {
            Some(prev) => A11yTree::diff_events(prev, tree),
            None => {
                let mut initial = Vec::new();
                if let Some(focused) = tree.focused_node() {
                    initial.push(A11yEvent::FocusChanged {
                        node_id: focused.id.clone(),
                        focused: true,
                        speech: describe_for_speech(focused),
                    });
                }
                for node in tree.nodes() {
                    let is_live = node.role == A11yRole::Alert
                        || node.live_region != crate::a11y::tree::A11yLiveRegion::Off;
                    if is_live && node.states.contains(A11yState::SHOWING) {
                        let message = describe_for_speech(node);
                        if !message.is_empty() {
                            initial.push(A11yEvent::AlertAnnounced {
                                node_id: node.id.clone(),
                                message,
                                assertive: node.live_region
                                    == crate::a11y::tree::A11yLiveRegion::Assertive
                                    || node.role == A11yRole::Alert,
                            });
                        }
                    }
                }
                initial
            }
        };
        self.prev_tree = Some(tree.clone());

        for ev in &events {
            self.dispatch_tree_event(tree, ev);
        }
    }

    /// Immediately notify assistive technologies of keyboard/accessibility focus on `node`.
    pub fn notify_focus(&mut self, node: &A11yNode) {
        if !self.is_active() {
            return;
        }
        let path = object_path_for_id(&node.id, A11yTree::ROOT_ID);
        self.emit_signal(
            &path,
            IFACE_EVENT_FOCUS,
            "Focus",
            "",
            0,
            0,
            &node.name,
        );
        self.emit_signal(
            &path,
            IFACE_EVENT_OBJECT,
            "StateChanged",
            A11yStateFlag::Focused.atspi_name(),
            1,
            0,
            &node.name,
        );
        let spoken = describe_for_speech(node);
        self.dispatch_speech(&spoken, false);
    }

    /// Speak and publish an accessibility live announcement (`assertive` interrupts prior speech).
    pub fn announce(&mut self, message: &str, assertive: bool) {
        if !self.is_active() {
            return;
        }
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return;
        }
        let politeness = if assertive { 1 } else { 0 };
        self.emit_signal(
            ATSPI_ROOT_PATH,
            IFACE_EVENT_OBJECT,
            "Announcement",
            if assertive { "assertive" } else { "polite" },
            politeness,
            0,
            trimmed,
        );
        self.dispatch_speech(trimmed, assertive);
    }

    fn dispatch_tree_event(&mut self, tree: &A11yTree, event: &A11yEvent) {
        match event {
            A11yEvent::FocusChanged {
                node_id,
                focused,
                speech,
            } => {
                let path = tree.object_path(node_id);
                let name = tree
                    .get(node_id)
                    .map(|n| n.name.as_str())
                    .unwrap_or("");
                self.emit_signal(
                    &path,
                    IFACE_EVENT_FOCUS,
                    "Focus",
                    "",
                    if *focused { 1 } else { 0 },
                    0,
                    name,
                );
                if *focused && !speech.is_empty() {
                    self.dispatch_speech(speech, false);
                }
            }
            A11yEvent::StateChanged {
                node_id,
                state,
                active,
            } => {
                let path = tree.object_path(node_id);
                let name = tree
                    .get(node_id)
                    .map(|n| n.name.as_str())
                    .unwrap_or("");
                self.emit_signal(
                    &path,
                    IFACE_EVENT_OBJECT,
                    "StateChanged",
                    state.atspi_name(),
                    if *active { 1 } else { 0 },
                    0,
                    name,
                );
            }
            A11yEvent::NameChanged {
                node_id, new_name, ..
            } => {
                let path = tree.object_path(node_id);
                self.emit_signal(
                    &path,
                    IFACE_EVENT_OBJECT,
                    "PropertyChange",
                    "accessible-name",
                    0,
                    0,
                    new_name,
                );
            }
            A11yEvent::ValueChanged {
                node_id, new_value, ..
            } => {
                let path = tree.object_path(node_id);
                let val_str = new_value.as_deref().unwrap_or("");
                self.emit_signal(
                    &path,
                    IFACE_EVENT_OBJECT,
                    "PropertyChange",
                    "accessible-value",
                    0,
                    0,
                    val_str,
                );
            }
            A11yEvent::ChildrenChanged {
                parent_id,
                child_id,
                added,
                index,
            } => {
                let parent_path = tree.object_path(parent_id);
                let child_path = tree.object_path(child_id);
                self.emit_signal(
                    &parent_path,
                    IFACE_EVENT_OBJECT,
                    "ChildrenChanged",
                    if *added { "add" } else { "remove" },
                    *index as i32,
                    0,
                    &child_path,
                );
            }
            A11yEvent::AlertAnnounced {
                node_id,
                message,
                assertive,
            } => {
                let path = tree.object_path(node_id);
                self.emit_signal(
                    &path,
                    IFACE_EVENT_OBJECT,
                    "StateChanged",
                    A11yStateFlag::Showing.atspi_name(),
                    1,
                    0,
                    message,
                );
                self.dispatch_speech(message, *assertive);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_signal(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        detail: &str,
        detail1: i32,
        detail2: i32,
        data: &str,
    ) {
        let serial = self.serial;
        self.serial = self.serial.wrapping_add(1).max(1);
        let wire_bytes = build_atspi_signal_frame(&AtspiSignalSpec {
            serial,
            path,
            iface,
            member,
            detail,
            detail1,
            detail2,
            any_data_str: data,
        });
        let rec = AtspiDispatchRecord {
            path: path.to_string(),
            interface: iface.to_string(),
            member: member.to_string(),
            detail: detail.to_string(),
            detail1,
            detail2,
            data: data.to_string(),
            wire_bytes,
        };
        if self.test_mode {
            self.recorded.push(rec);
            return;
        }
        if let Some(tx) = self.ensure_worker() {
            let _ = tx.try_send(BridgeCommand::Signal(rec));
        }
    }

    fn dispatch_speech(&mut self, text: &str, interrupt: bool) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.test_mode {
            if let Some(sp) = self.speech.as_mut() {
                if interrupt {
                    let _ = sp.cancel();
                }
                let _ = sp.speak(trimmed);
            }
            return;
        }
        if self.speech.is_some() {
            if let Some(tx) = self.ensure_worker() {
                let _ = tx.try_send(BridgeCommand::Speak {
                    text: trimmed.to_string(),
                    interrupt,
                });
            }
        }
    }

    fn ensure_worker(&mut self) -> Option<&SyncSender<BridgeCommand>> {
        if self.worker_failed {
            return None;
        }
        if self.worker_tx.is_none() {
            let (tx, rx) = mpsc::sync_channel::<BridgeCommand>(DISPATCH_QUEUE_CAP);
            let app = self.app_name.clone();
            let speech = self.speech.take();
            match thread::Builder::new()
                .name(format!("nfua-a11y-{}", app))
                .spawn(move || run_bridge_worker(rx, speech))
            {
                Ok(_) => self.worker_tx = Some(tx),
                Err(_) => {
                    self.worker_failed = true;
                    return None;
                }
            }
        }
        self.worker_tx.as_ref()
    }
}

fn connect_and_hello_atspi() -> Option<UnixStream> {
    let addr = resolve_bus_address()?;
    let target = parse_dbus_unix_address(&addr)?;
    let mut stream = connect_dbus_unix(&target).ok()?;
    dbus_auth_external(&mut stream).ok()?;
    let hello = build_dbus_message(
        &DbusMessageHeader {
            msg_type: 1,
            flags: 1,
            serial: 1,
            dest: Some("org.freedesktop.DBus"),
            path: "/org/freedesktop/DBus",
            iface: "org.freedesktop.DBus",
            member: "Hello",
            body_sig: None,
        },
        &[],
    );
    stream.write_all(&hello).ok()?;
    stream.flush().ok()?;
    Some(stream)
}

const ATSPI_RECONNECT_COOLDOWN: Duration = Duration::from_secs(2);

fn run_bridge_worker(
    rx: mpsc::Receiver<BridgeCommand>,
    mut speech: Option<SpeechClient>,
) {
    let mut last_connect_attempt = Instant::now();
    let mut bus_stream: Option<UnixStream> = connect_and_hello_atspi();
    while let Ok(cmd) = rx.recv() {
        match cmd {
            BridgeCommand::Signal(rec) => {
                if bus_stream.is_none()
                    && last_connect_attempt.elapsed() >= ATSPI_RECONNECT_COOLDOWN
                {
                    last_connect_attempt = Instant::now();
                    bus_stream = connect_and_hello_atspi();
                }
                if let Some(stream) = bus_stream.as_mut() {
                    if stream.write_all(&rec.wire_bytes).is_err() || stream.flush().is_err() {
                        bus_stream = None;
                        last_connect_attempt = Instant::now();
                    }
                }
            }
            BridgeCommand::Speak { text, interrupt } => {
                if let Some(sp) = speech.as_mut() {
                    if interrupt {
                        let _ = sp.cancel();
                    }
                    let _ = sp.speak(&text);
                }
            }
        }
    }
}

/// Build an accessible widget state baseline helper for callers integrating [`A11yNode`].
pub const fn default_interactive_state() -> A11yState {
    A11yState::interactive()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a11y::tree::A11yBounds;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    static BUS_SEQ: AtomicU64 = AtomicU64::new(0);

    fn encode_dbus_method_return(reply_serial: u32, payload: &str) -> Vec<u8> {
        let mut body = Vec::new();
        write_dbus_string(&mut body, payload);

        let mut fields = Vec::new();
        pad_to(&mut fields, 8);
        fields.push(5); // REPLY_SERIAL
        write_dbus_sig(&mut fields, "u");
        pad_to(&mut fields, 4);
        fields.extend_from_slice(&reply_serial.to_le_bytes());

        pad_to(&mut fields, 8);
        fields.push(8); // SIGNATURE
        write_dbus_sig(&mut fields, "g");
        write_dbus_sig(&mut fields, "s");

        let fields_len = fields.len() as u32;
        let body_len = body.len() as u32;
        let mut msg = vec![b'l', 2, 0, 1];
        msg.extend_from_slice(&body_len.to_le_bytes());
        msg.extend_from_slice(&reply_serial.to_le_bytes());
        msg.extend_from_slice(&fields_len.to_le_bytes());
        msg.extend_from_slice(&fields);
        pad_to(&mut msg, 8);
        msg.extend_from_slice(&body);
        msg
    }

    #[test]
    fn test_bus_address_resolution_and_mock_get_address_rpc() {
        // Explicit AT_SPI_BUS_ADDRESS short-circuits immediately.
        let direct = resolve_bus_address_with(
            Some("unix:path=/tmp/mock-atspi-bus"),
            Some("unix:path=/should/not/connect"),
            false,
        );
        assert_eq!(direct.as_deref(), Some("unix:path=/tmp/mock-atspi-bus"));

        // Abstract socket parsing works cleanly.
        assert_eq!(
            parse_dbus_unix_address("unix:abstract=/tmp/dbus-abc123,guid=deadbeef"),
            Some(DbusUnixTarget::Abstract("/tmp/dbus-abc123".to_string()))
        );

        // Guarded when allow_session_query = false.
        assert_eq!(
            resolve_bus_address_with(None, Some("unix:path=/tmp/unused"), false),
            None
        );

        // Real D-Bus SASL EXTERNAL + Hello + org.a11y.Bus.GetAddress against mock /tmp UnixListener.
        let seq = BUS_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("nfua-atspi-bus-test-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("session.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut buf = [0u8; 256];
            let n = conn.read(&mut buf).unwrap();
            let auth_req = String::from_utf8_lossy(&buf[..n]);
            assert!(auth_req.contains("AUTH EXTERNAL"));
            assert!(auth_req.contains("BEGIN"));
            conn.write_all(b"OK 0123456789abcdef\r\n").unwrap();

            // Read Hello call and respond with unique name.
            let (mt1, _) = read_dbus_message(&mut conn).unwrap();
            assert_eq!(mt1, 1);
            conn.write_all(&encode_dbus_method_return(1, ":1.77")).unwrap();

            // Read GetAddress call and respond with accessibility bus path.
            let (mt2, _) = read_dbus_message(&mut conn).unwrap();
            assert_eq!(mt2, 1);
            conn.write_all(&encode_dbus_method_return(2, "unix:path=/tmp/a11y-mock-bus"))
                .unwrap();
        });

        let session_addr = format!("unix:path={}", sock_path.display());
        let resolved = resolve_bus_address_with(None, Some(&session_addr), true);
        server.join().unwrap();
        assert_eq!(resolved.as_deref(), Some("unix:path=/tmp/a11y-mock-bus"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_xml_introspection_contains_required_atspi_interfaces_and_paths() {
        let mut tree = A11yTree::with_frame(
            "nfua-settings",
            "Settings",
            A11yBounds::new(0, 0, 800, 600),
        );
        tree.push_widget(
            "btn:apply",
            A11yRole::Button,
            "Apply",
            A11yBounds::new(10, 20, 100, 32),
            default_interactive_state(),
        );

        assert_eq!(tree.object_path("root"), ATSPI_ROOT_PATH);
        assert_eq!(
            tree.object_path("btn:apply"),
            "/org/a11y/atspi/accessible/btn_3aapply"
        );

        let root_xml = introspect_xml(&tree, "root").unwrap();
        for required in [
            "org.a11y.atspi.Accessible",
            "org.a11y.atspi.Component",
            "org.a11y.atspi.Action",
            "org.a11y.atspi.Value",
            "org.a11y.atspi.Application",
            "<node name=\"frame\"/>",
        ] {
            assert!(root_xml.contains(required), "missing {required} in root XML");
        }
        assert!(full_introspection_xml().contains("org.a11y.atspi.Value"));
    }

    #[test]
    fn test_bridge_noop_when_inactive_and_emits_signals_when_active() {
        let _guard = crate::a11y::lock_gate_for_test();
        let prev = crate::a11y::is_a11y_active();

        crate::a11y::set_a11y_active(false);
        let mut inactive_bridge = A11yBridge::new_test("nfua-settings");
        inactive_bridge.attach_speech(SpeechClient::new_test("nfua-settings"));
        let mut tree = A11yTree::with_frame(
            "nfua-settings",
            "Settings",
            A11yBounds::new(0, 0, 800, 600),
        );
        tree.push_widget(
            "mode:dark",
            A11yRole::RadioButton,
            "Dark",
            A11yBounds::new(20, 40, 120, 32),
            A11yState::interactive() | A11yState::CHECKED | A11yState::FOCUSED,
        );

        inactive_bridge.publish_tree(&tree);
        inactive_bridge.announce("Saved", true);
        inactive_bridge.notify_focus(tree.get("mode:dark").unwrap());
        assert!(inactive_bridge.recorded_events().is_empty());
        assert!(inactive_bridge.last_tree().is_none());
        assert!(inactive_bridge
            .speech()
            .unwrap()
            .recorded_commands()
            .is_empty());

        // Now test active bridge using isolated override.
        let mut active_bridge = A11yBridge::new_test("nfua-settings");
        active_bridge.set_active_override_for_test(Some(true));
        active_bridge.attach_speech(SpeechClient::new_test("nfua-settings"));
        active_bridge.publish_tree(&tree);
        active_bridge.announce("Applied changes", true);

        let recs = active_bridge.recorded_events();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].interface, IFACE_EVENT_FOCUS);
        assert_eq!(recs[0].path, "/org/a11y/atspi/accessible/mode_3adark");
        assert_eq!(recs[0].wire_bytes[0], b'l');
        assert_eq!(recs[0].wire_bytes[1], 4); // D-Bus SIGNAL
        assert_eq!(recs[0].wire_bytes[3], 1); // D-Bus protocol v1
        let body_len = u32::from_le_bytes(recs[0].wire_bytes[4..8].try_into().unwrap()) as usize;
        let fields_len = u32::from_le_bytes(recs[0].wire_bytes[12..16].try_into().unwrap()) as usize;
        let body_offset = 16 + ((fields_len + 7) & !7);
        assert_eq!(body_offset + body_len, recs[0].wire_bytes.len());
        assert_eq!(recs[1].path, ATSPI_ROOT_PATH);
        assert_eq!(recs[1].member, "Announcement");
        assert_eq!(recs[1].detail, "assertive");

        let spoken = active_bridge.speech().unwrap().recorded_commands();
        assert!(spoken.iter().any(|l| l == "Dark, radio button, checked"));
        assert!(spoken.iter().any(|l| l == "CANCEL SELF"));
        assert!(spoken.iter().any(|l| l == "Applied changes"));

        crate::a11y::set_a11y_active(prev);
    }
}
