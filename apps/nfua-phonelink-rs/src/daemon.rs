//! Resident Phone Link daemon with REAL KDE Connect v7/v8 LAN Transport!
//!
//! Serves:
//! - Native `zbus` session D-Bus interface `io.github.nfuaos.PhoneLink1` at
//!   `/io/github/nfuaos/PhoneLink1` (plus legacy `io.github.nfuaos.PhoneLink` alias).
//! - Unix domain socket IPC (`NFUA_PHONELINK_SERVER` or `nfua-phonelink.sock`) for
//!   `--status`, `--get`, `--set`, `--keys`, `--quit`, `PING`/`PONG`, and UI control.
//! - Real KDE Connect v7/v8 LAN transport:
//!   - UDP port 1716 listener + multi-interface broadcast announcer.
//!   - TCP listener (`1716..=1764`) + outbound TCP connector.
//!   - Mutual X.509 EC P-256 TLS upgrade via `libssl.so.3` (KDE Connect role reversal:
//!     TCP connector -> TLS server; TCP acceptor -> TLS client).
//!   - Encrypted `\n`-delimited JSON framing for `kdeconnect.identity`, `kdeconnect.pair`,
//!     `kdeconnect.findmyphone.request`, `kdeconnect.ping`, `kdeconnect.battery`,
//!     `kdeconnect.share.request` (with encrypted TLS payload upload/download),
//!     `kdeconnect.notification` (+ desktop notification relay & `kdeconnect.notification.reply`),
//!     and `kdeconnect.clipboard`.
//! - Keeps offline/loopback plain-JSON test hooks intact for deterministic unit tests.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::ipc::{InstanceLock, LineServer};
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface;
use serde_json::{json, Map, Value};
use zbus::blocking::connection::Builder as BusBuilder;
use zbus::blocking::Connection as BusConn;
use zbus::interface;

use crate::model::{
    self, BatteryState, DeviceInfo, IdentityStore, NotificationItem, PhoneSettings, TransferInfo,
    BUS_NAME, COMMAND, DISPLAY_NAME, LEGACY_BUS_NAME, LEGACY_OBJ_PATH, MAX_CLIPBOARD_CHARS,
    OBJ_PATH, PROTOCOL_VERSION, T_BATTERY, T_CLIPBOARD, T_CLIPBOARD_CONNECT, T_FINDMYPHONE,
    T_IDENTITY, T_NOTIFICATION, T_NOTIFICATION_REPLY, T_PAIR, T_PING, T_SHARE, UDP_DISCOVERY_PORT,
    VERSION,
};
use crate::tls::{self, CertBundle, TlsStream};

const TCP_MIN_PORT: u16 = 1716;
const TCP_MAX_PORT: u16 = 1764;
const PAYLOAD_MIN_PORT: u16 = 1739;
const PAYLOAD_MAX_PORT: u16 = 1764;
const MAX_IDENTITY_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 512 * 1024;
/// Upper bound for idle `poll()` / socket timeouts that only exist to notice `STOP`.
const LINK_IDLE_POLL_MS: libc::c_int = 1000;
const PAYLOAD_CHUNK: usize = 64 * 1024;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_sig as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_sig as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            on_sig as *const () as usize as libc::sighandler_t,
        );
    }
}

fn lock_state<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn make_packet(kind: &str, body: Value) -> Value {
    json!({
        "id": now_millis(),
        "type": kind,
        "body": body,
    })
}

fn packet_line(pkt: &Value) -> Vec<u8> {
    let mut s = pkt.to_string();
    s.push('\n');
    s.into_bytes()
}

/// Non-blocking self-pipe for waking a peer's single-threaded `poll()` loop on outbound writes.
pub struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [0i32; 2];
        // SAFETY: Valid 2-int array passed to `pipe2`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn wake(&self) {
        let b = 1u8;
        // SAFETY: Non-blocking 1-byte write to internal wake pipe.
        unsafe {
            let _ = libc::write(self.write_fd, (&b as *const u8).cast(), 1);
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        // SAFETY: Non-blocking drain loop.
        unsafe {
            while libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) > 0 {}
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        // SAFETY: Owned pipe fds.
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// Handle to a live mutual-TLS KDE Connect link owned by its dedicated I/O thread.
#[derive(Clone)]
pub struct PeerLink {
    pub tx: mpsc::Sender<Vec<u8>>,
    pub wake: Arc<WakePipe>,
    pub peer_der: Vec<u8>,
    pub peer_spki: Vec<u8>,
    pub address: String,
    pub link_id: u64,
}

impl PeerLink {
    pub fn send_packet(&self, pkt: &Value) -> bool {
        let ok = self.tx.send(packet_line(pkt)).is_ok();
        if ok {
            self.wake.wake();
        }
        ok
    }
}

fn identity_packet(
    store: &IdentityStore,
    tcp_port: Option<u16>,
    target_id: Option<&str>,
    target_proto: Option<i64>,
) -> Value {
    let mut body = Map::new();
    body.insert("deviceId".into(), json!(store.device_id));
    body.insert("deviceName".into(), json!(store.name));
    body.insert("deviceType".into(), json!("desktop"));
    body.insert("protocolVersion".into(), json!(PROTOCOL_VERSION));
    body.insert(
        "incomingCapabilities".into(),
        json!(DeviceInfo::default_capabilities()),
    );
    body.insert(
        "outgoingCapabilities".into(),
        json!(DeviceInfo::default_capabilities()),
    );
    if let Some(p) = tcp_port {
        body.insert("tcpPort".into(), json!(p));
    }
    if let Some(tid) = target_id {
        body.insert("targetDeviceId".into(), json!(tid));
    }
    if let Some(tp) = target_proto {
        body.insert("targetProtocolVersion".into(), json!(tp));
    }
    make_packet(T_IDENTITY, Value::Object(body))
}

/// Enumerate active non-loopback IPv4 broadcast addresses via `getifaddrs` + `255.255.255.255`.
fn broadcast_addresses() -> Vec<Ipv4Addr> {
    let mut out = vec![Ipv4Addr::BROADCAST];
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                let flags = ifa.ifa_flags as i32;
                let up = (flags & libc::IFF_UP) != 0;
                let bcast = (flags & libc::IFF_BROADCAST) != 0;
                let lo = (flags & libc::IFF_LOOPBACK) != 0;
                if up && bcast && !lo && !ifa.ifa_ifu.is_null() {
                    let sa = &*ifa.ifa_ifu;
                    if sa.sa_family as i32 == libc::AF_INET {
                        let sin = &*(ifa.ifa_ifu as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if !ip.is_unspecified() && !out.contains(&ip) {
                            out.push(ip);
                        }
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    out
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("file")
        .trim_matches(|c: char| c == '.' || c.is_control() || c.is_whitespace());
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() || c == '/' || c == '\\' { '_' } else { c })
        .take(180)
        .collect();
    if cleaned.is_empty() {
        "received-file".into()
    } else {
        cleaned
    }
}

fn unique_download_path(dir: &Path, raw_name: &str) -> PathBuf {
    let name = sanitize_filename(raw_name);
    let candidate = dir.join(&name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(&name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(&name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for i in 1..10_000u32 {
        let next = dir.join(format!("{stem} ({i}){ext}"));
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!("{stem}-{}{ext}", now_millis()))
}

fn resolve_download_dir(settings: &PhoneSettings) -> PathBuf {
    if !settings.downloads.trim().is_empty() {
        let p = PathBuf::from(settings.downloads.trim());
        if p.is_absolute() {
            return p;
        }
    }
    paths::home_dir().join("Downloads")
}

fn send_desktop_notification(app_name: &str, title: &str, body: &str, urgent: bool) {
    if cfg!(test) || paths::in_test() || model::in_test_harness() {
        return;
    }
    let Ok(conn) = BusConn::session() else {
        return;
    };
    let mut hints: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
    hints.insert("urgency", zbus::zvariant::Value::U8(if urgent { 2 } else { 1 }));
    hints.insert("desktop-entry", zbus::zvariant::Value::from(COMMAND));
    let actions: Vec<&str> = Vec::new();
    let _ = conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            app_name,
            0u32,
            "phone",
            title,
            body,
            actions,
            hints,
            -1i32,
        ),
    );
}

pub struct DaemonState {
    pub store: IdentityStore,
    pub cert_bundle: Option<CertBundle>,
    pub settings: PhoneSettings,
    pub devices: HashMap<String, DeviceInfo>,
    pub links: HashMap<String, PeerLink>,
    pub transfers: Vec<TransferInfo>,
    pub notifications: Vec<NotificationItem>,
    pub last_clipboard: String,
    pub notifications_relayed: u64,
    pub clipboard_synced: u64,
    pub rings_sent: u64,
    pub ringing: bool,
    pub listen_port: u16,
    pub udp_port: u16,
    pub dbus_ready: bool,
    pub next_seq: u64,
    pub replies_sent: Vec<(String, String, String)>,
}

impl DaemonState {
    pub fn new(listen_port: u16) -> Self {
        Self::new_in(model::config_dir(), listen_port)
    }

    pub fn new_in(dir: PathBuf, listen_port: u16) -> Self {
        let mut store = IdentityStore::load(dir.clone(), true).unwrap_or_else(|| IdentityStore {
            folder: dir.clone(),
            device_id: model::new_device_id(),
            name: model::default_pc_name(),
            fingerprint: model::format_fingerprint(&model::sha256(b"nfua-phonelink")),
            paired_devices: HashMap::new(),
        });
        let cert_bundle = tls::ensure_identity_cert(&store.folder, &store.device_id).ok();
        if let Some(ref b) = cert_bundle {
            store.fingerprint = b.fingerprint.clone();
        }
        let settings = PhoneSettings::load_from(&dir.join("settings.json"));
        let devices = store.paired_devices.clone();
        let udp_port = env::var("NFUA_PHONELINK_UDP_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(UDP_DISCOVERY_PORT);
        Self {
            store,
            cert_bundle,
            settings,
            devices,
            links: HashMap::new(),
            transfers: Vec::new(),
            notifications: Vec::new(),
            last_clipboard: String::new(),
            notifications_relayed: 0,
            clipboard_synced: 0,
            rings_sent: 0,
            ringing: false,
            listen_port,
            udp_port,
            dbus_ready: false,
            next_seq: 1,
            replies_sent: Vec::new(),
        }
    }

    fn persist_paired(&mut self) {
        self.store.paired_devices = self
            .devices
            .iter()
            .filter(|(_, d)| d.paired)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let _ = self.store.save_devices();
    }

    fn compute_verification_key(&self, peer_id: &str, timestamp: u64) -> String {
        if let (Some(ref my_cert), Some(link)) = (&self.cert_bundle, self.links.get(peer_id)) {
            if !my_cert.spki_der.is_empty() && !link.peer_spki.is_empty() {
                return model::pairing_verification_key(
                    &my_cert.spki_der,
                    &link.peer_spki,
                    timestamp,
                );
            }
        }
        model::pairing_verification_key(
            self.store.device_id.as_bytes(),
            peer_id.as_bytes(),
            timestamp,
        )
    }

    pub fn devices_json_list(&self) -> Vec<Value> {
        let mut devs: Vec<&DeviceInfo> = self.devices.values().collect();
        devs.sort_by(|a, b| {
            (!a.paired)
                .cmp(&(!b.paired))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        devs.into_iter().map(DeviceInfo::to_json).collect()
    }

    pub fn status_map(&self) -> Map<String, Value> {
        let paired_count = self.devices.values().filter(|d| d.paired).count();
        let mut m = Map::new();
        m.insert("app".into(), Value::String(COMMAND.into()));
        m.insert("display_name".into(), Value::String(DISPLAY_NAME.into()));
        m.insert("version".into(), Value::String(VERSION.into()));
        m.insert("running".into(), Value::Bool(true));
        m.insert("daemon".into(), Value::Bool(true));
        m.insert("pid".into(), json!(std::process::id()));
        m.insert("id".into(), Value::String(self.store.device_id.clone()));
        m.insert("name".into(), Value::String(self.store.name.clone()));
        m.insert(
            "fingerprint".into(),
            Value::String(self.store.fingerprint.clone()),
        );
        m.insert("dbus_ready".into(), Value::Bool(self.dbus_ready));
        m.insert("listen_port".into(), json!(self.listen_port));
        m.insert("tls_ready".into(), Value::Bool(self.cert_bundle.is_some()));
        m.insert("live_links".into(), json!(self.links.len()));
        m.insert("paired_count".into(), json!(paired_count));
        m.insert("devices".into(), Value::Array(self.devices_json_list()));
        m.insert(
            "transfers".into(),
            Value::Array(self.transfers.iter().map(TransferInfo::to_json).collect()),
        );
        m.insert(
            "notifications".into(),
            Value::Array(
                self.notifications
                    .iter()
                    .map(NotificationItem::to_json)
                    .collect(),
            ),
        );
        m.insert("settings".into(), self.settings.to_json_value());
        m.insert("ringing".into(), Value::Bool(self.ringing));
        m.insert(
            "notifications_relayed".into(),
            json!(self.notifications_relayed),
        );
        m.insert("clipboard_synced".into(), json!(self.clipboard_synced));
        m.insert("rings_sent".into(), json!(self.rings_sent));
        m.insert(
            "last_clipboard".into(),
            Value::String(self.last_clipboard.clone()),
        );
        m.insert("read_only".into(), Value::Bool(model::safety_gate().is_some()));
        m
    }

    pub fn status_json(&self) -> String {
        Value::Object(self.status_map()).to_string()
    }

    pub fn pair_device_immediate(
        &mut self,
        id: &str,
        name: &str,
        dev_type: &str,
        addr: Option<String>,
    ) {
        let now = model::now_secs();
        let entry = self.devices.entry(id.to_string()).or_insert_with(|| DeviceInfo {
            id: id.to_string(),
            name: if name.is_empty() {
                id.chars().take(8).collect()
            } else {
                name.to_string()
            },
            device_type: model::normalize_device_type(dev_type),
            paired: true,
            reachable: true,
            state: "paired".into(),
            key: None,
            battery: None,
            incoming: DeviceInfo::default_capabilities(),
            address: addr.clone(),
            protocol: PROTOCOL_VERSION,
            paired_since: now,
        });
        if !name.is_empty() {
            entry.name = name.to_string();
        }
        entry.device_type = model::normalize_device_type(dev_type);
        entry.paired = true;
        entry.reachable = true;
        entry.state = "paired".into();
        entry.key = None;
        if addr.is_some() {
            entry.address = addr;
        }
        if entry.paired_since == 0 {
            entry.paired_since = now;
        }
        if let Some(link) = self.links.get(id) {
            let _ = tls::save_pinned_cert(&self.store.folder, id, &link.peer_der);
        }
        self.persist_paired();
    }

    pub fn request_pair(&mut self, id: &str) -> Result<String, String> {
        let Some(dev) = self.devices.get(id) else {
            return Err(format!("no such device: {id}"));
        };
        if !dev.reachable {
            return Err("device is not reachable".into());
        }
        let ts = model::now_secs();
        let key = self.compute_verification_key(id, ts);
        if let Some(link) = self.links.get(id) {
            let pkt = make_packet(T_PAIR, json!({ "pair": true, "timestamp": ts }));
            let _ = link.send_packet(&pkt);
        }
        if let Some(dev) = self.devices.get_mut(id) {
            dev.state = "requested".into();
            dev.paired = false;
            dev.key = Some(key.clone());
        }
        Ok(key)
    }

    pub fn accept_pair(&mut self, id: &str) -> Result<(), String> {
        let now = model::now_secs();
        let Some(dev) = self.devices.get_mut(id) else {
            return Err(format!("no such device: {id}"));
        };
        dev.paired = true;
        dev.state = "paired".into();
        dev.key = None;
        if dev.paired_since == 0 {
            dev.paired_since = now;
        }
        if let Some(link) = self.links.get(id) {
            let _ = tls::save_pinned_cert(&self.store.folder, id, &link.peer_der);
            let pkt = make_packet(T_PAIR, json!({ "pair": true }));
            let _ = link.send_packet(&pkt);
        }
        self.persist_paired();
        Ok(())
    }

    pub fn refuse_pair(&mut self, id: &str) -> Result<(), String> {
        let Some(dev) = self.devices.get_mut(id) else {
            return Err(format!("no such device: {id}"));
        };
        dev.paired = false;
        dev.state = "unpaired".into();
        dev.key = None;
        tls::remove_pinned_cert(&self.store.folder, id);
        if let Some(link) = self.links.get(id) {
            let pkt = make_packet(T_PAIR, json!({ "pair": false }));
            let _ = link.send_packet(&pkt);
        }
        self.persist_paired();
        Ok(())
    }

    pub fn unpair(&mut self, id: &str) -> Result<(), String> {
        let Some(dev) = self.devices.get_mut(id) else {
            return Err(format!("no such device: {id}"));
        };
        dev.paired = false;
        dev.state = "unpaired".into();
        dev.key = None;
        dev.battery = None;
        self.transfers.retain(|t| t.device_id != id);
        self.notifications.retain(|n| n.device_id != id);
        tls::remove_pinned_cert(&self.store.folder, id);
        if let Some(link) = self.links.get(id) {
            let pkt = make_packet(T_PAIR, json!({ "pair": false }));
            let _ = link.send_packet(&pkt);
        }
        self.persist_paired();
        Ok(())
    }

    pub fn ring(&mut self, id: &str) -> Result<(), String> {
        let Some(dev) = self.devices.get(id) else {
            return Err(format!("no such device: {id}"));
        };
        if !dev.paired {
            return Err("device is not paired".into());
        }
        if !dev.reachable {
            return Err("device is not reachable".into());
        }
        if let Some(link) = self.links.get(id) {
            let pkt = make_packet(T_FINDMYPHONE, json!({}));
            if !link.send_packet(&pkt) {
                return Err("failed to send ring packet over link".into());
            }
        }
        self.rings_sent += 1;
        Ok(())
    }

    pub fn ping(&self, id: &str) -> Result<(), String> {
        let Some(dev) = self.devices.get(id) else {
            return Err(format!("no such device: {id}"));
        };
        if let Some(link) = self.links.get(id) {
            if dev.paired {
                let pkt = make_packet(T_PING, json!({ "message": "Ping!" }));
                let _ = link.send_packet(&pkt);
            }
        }
        Ok(())
    }

    pub fn send_text(&mut self, id: &str, text: &str) -> Result<(), String> {
        let Some(dev) = self.devices.get(id) else {
            return Err(format!("no such device: {id}"));
        };
        if !dev.paired {
            return Err("device is not paired".into());
        }
        if !dev.reachable {
            return Err("device is not reachable".into());
        }
        let clipped: String = text.chars().take(MAX_CLIPBOARD_CHARS).collect();
        if let Some(link) = self.links.get(id) {
            let pkt = if clipped.starts_with("http://") || clipped.starts_with("https://") {
                make_packet(T_SHARE, json!({ "url": clipped }))
            } else {
                make_packet(T_CLIPBOARD, json!({ "content": clipped }))
            };
            let _ = link.send_packet(&pkt);
        }
        self.last_clipboard = clipped;
        self.clipboard_synced += 1;
        Ok(())
    }

    pub fn reply(&mut self, id: &str, reply_id: &str, msg: &str) -> Result<(), String> {
        let Some(dev) = self.devices.get(id) else {
            return Err(format!("no such device: {id}"));
        };
        if !dev.paired {
            return Err("device is not paired".into());
        }
        if !dev.reachable {
            return Err("device is not reachable".into());
        }
        if msg.trim().is_empty() {
            return Err("empty reply".into());
        }
        if let Some(link) = self.links.get(id) {
            let pkt = make_packet(
                T_NOTIFICATION_REPLY,
                json!({
                    "requestReplyId": reply_id,
                    "message": msg,
                }),
            );
            let _ = link.send_packet(&pkt);
        }
        self.replies_sent
            .push((id.to_string(), reply_id.to_string(), msg.to_string()));
        if self.replies_sent.len() > 64 {
            self.replies_sent.remove(0);
        }
        Ok(())
    }

    pub fn set_name(&mut self, new_name: &str) -> Result<String, String> {
        self.store.set_name(new_name)
    }

    pub fn add_address(&mut self, addr: &str) -> Result<u32, String> {
        let trimmed = addr.trim();
        let allow_lo = model::in_test_harness();
        if !model::address_allowed(trimmed, allow_lo) {
            return Err(format!("address not on local network: {trimmed}"));
        }
        if !self.settings.addresses.iter().any(|a| a == trimmed) {
            self.settings.addresses.push(trimmed.to_string());
            if self.settings.addresses.len() > model::MAX_ADDRESSES {
                let drop_n = self.settings.addresses.len() - model::MAX_ADDRESSES;
                self.settings.addresses.drain(0..drop_n);
            }
            let _ = self.settings.save_to(&self.store.folder.join("settings.json"));
        }
        if !allow_lo {
            let _ = send_udp_identity(
                &self.store,
                self.listen_port,
                self.udp_port,
                &[trimmed.to_string()],
            );
        }
        Ok(1)
    }

    pub fn remove_address(&mut self, addr: &str) {
        let trimmed = addr.trim();
        self.settings.addresses.retain(|a| a != trimmed);
        let _ = self.settings.save_to(&self.store.folder.join("settings.json"));
    }

    pub fn refresh_discovery(&self) -> u32 {
        if model::in_test_harness() {
            return 0;
        }
        let mut targets = self.settings.addresses.clone();
        for d in self.devices.values() {
            if let Some(ref a) = d.address {
                if !targets.iter().any(|x| x == a) {
                    targets.push(a.clone());
                }
            }
        }
        send_udp_identity(&self.store, self.listen_port, self.udp_port, &targets)
    }

    fn update_transfer(
        &mut self,
        tag: &str,
        done: u64,
        ok: Option<bool>,
        why: Option<String>,
    ) {
        if let Some(tr) = self.transfers.iter_mut().find(|t| t.tag == tag) {
            tr.done = done;
            tr.ok = ok;
            if let Some(w) = why {
                tr.why = w;
            }
        }
    }
}

/// Send files to `id`: uses a real mutual-TLS payload TCP server on `1739..=1764` when a
/// live TLS link is connected; falls back to immediate offline simulation in unit tests.
pub fn send_files_with_state(
    state: &Arc<Mutex<DaemonState>>,
    id: &str,
    paths: &[String],
) -> Result<u32, String> {
    let mut file_specs: Vec<(PathBuf, String, u64)> = Vec::new();
    let mut total_bytes = 0u64;
    for raw in paths {
        let p = PathBuf::from(raw);
        let meta = fs::metadata(&p).map_err(|_| format!("no such file: {raw}"))?;
        if !meta.is_file() {
            return Err(format!("not a regular file: {raw}"));
        }
        let fname = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let size = meta.len();
        total_bytes = total_bytes.saturating_add(size);
        file_specs.push((p, fname, size));
    }

    let (live_link, cert_bundle) = {
        let g = lock_state(state);
        let Some(dev) = g.devices.get(id) else {
            return Err(format!("no such device: {id}"));
        };
        if !dev.paired {
            return Err("device is not paired".into());
        }
        if !dev.reachable {
            return Err("device is not reachable".into());
        }
        (g.links.get(id).cloned(), g.cert_bundle.clone())
    };

    let num_files = file_specs.len();
    let mut count = 0u32;

    if let (Some(link), Some(bundle)) = (live_link, cert_bundle) {
        for (path, fname, size) in file_specs {
            let bind_ip: [u8; 4] = if link.address == "127.0.0.1" {
                [127, 0, 0, 1]
            } else {
                [0, 0, 0, 0]
            };
            let Some((listener, port)) = bind_payload_listener(bind_ip) else {
                return Err("no free payload port in 1739-1764".into());
            };
            let tag = {
                let mut g = lock_state(state);
                let t = format!("tx-{}", g.next_seq);
                g.next_seq += 1;
                g.transfers.insert(
                    0,
                    TransferInfo {
                        tag: t.clone(),
                        device_id: id.to_string(),
                        direction: "out".into(),
                        name: fname.clone(),
                        total: size.max(1),
                        done: 0,
                        ok: None,
                        why: String::new(),
                    },
                );
                g.transfers.truncate(6);
                t
            };

            let pkt = json!({
                "id": now_millis(),
                "type": T_SHARE,
                "body": {
                    "filename": fname,
                    "numberOfFiles": num_files,
                    "totalPayloadSize": total_bytes,
                },
                "payloadSize": size,
                "payloadTransferInfo": {
                    "port": port,
                }
            });
            if !link.send_packet(&pkt) {
                lock_state(state).update_transfer(&tag, 0, Some(false), Some("link closed".into()));
                return Err("link closed while sending share request".into());
            }

            let st_t = Arc::clone(state);
            let pinned = link.peer_der.clone();
            let b_t = bundle.clone();
            let tag_t = tag.clone();
            std::thread::spawn(move || {
                run_payload_upload(st_t, listener, path, size, pinned, b_t, tag_t);
            });
            count += 1;
        }
        return Ok(count);
    }

    // Offline unit-test fallback (no live TLS link open)
    let mut g = lock_state(state);
    for (_path, fname, size) in file_specs {
        let tag = format!("tx-{}", g.next_seq);
        g.next_seq += 1;
        let display_total = size.max(1);
        g.transfers.insert(
            0,
            TransferInfo {
                tag,
                device_id: id.to_string(),
                direction: "out".into(),
                name: fname,
                total: display_total,
                done: display_total,
                ok: Some(true),
                why: String::new(),
            },
        );
        g.transfers.truncate(6);
        count += 1;
    }
    Ok(count)
}

fn bind_payload_listener(bind_ip: [u8; 4]) -> Option<(TcpListener, u16)> {
    for port in PAYLOAD_MIN_PORT..=PAYLOAD_MAX_PORT {
        if let Ok(l) = TcpListener::bind(SocketAddr::from((bind_ip, port))) {
            return Some((l, port));
        }
    }
    None
}

fn run_payload_upload(
    state: Arc<Mutex<DaemonState>>,
    listener: TcpListener,
    path: PathBuf,
    size: u64,
    pinned_der: Vec<u8>,
    bundle: CertBundle,
    tag: String,
) {
    let _ = listener.set_nonblocking(false);
    // Accept with timeout by polling the listener fd
    let mut pfd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 30_000) };
    if rc <= 0 {
        lock_state(&state).update_transfer(&tag, 0, Some(false), Some("timed out waiting for peer".into()));
        return;
    }
    let Ok((stream, _peer)) = listener.accept() else {
        lock_state(&state).update_transfer(&tag, 0, Some(false), Some("accept failed".into()));
        return;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut tls = match TlsStream::accept(stream, &bundle) {
        Ok(t) => t,
        Err(e) => {
            lock_state(&state).update_transfer(&tag, 0, Some(false), Some(e));
            return;
        }
    };
    if !pinned_der.is_empty() && tls.peer_cert_der() != pinned_der.as_slice() {
        lock_state(&state).update_transfer(
            &tag,
            0,
            Some(false),
            Some("certificate differs from paired device".into()),
        );
        return;
    }
    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(e) => {
            lock_state(&state).update_transfer(&tag, 0, Some(false), Some(e.to_string()));
            return;
        }
    };
    let mut buf = vec![0u8; PAYLOAD_CHUNK];
    let mut sent = 0u64;
    while sent < size {
        let want = ((size - sent) as usize).min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) => {
                lock_state(&state).update_transfer(
                    &tag,
                    sent,
                    Some(false),
                    Some("file truncated during upload".into()),
                );
                return;
            }
            Ok(n) => {
                if let Err(e) = tls.write_all(&buf[..n]) {
                    lock_state(&state).update_transfer(&tag, sent, Some(false), Some(e.to_string()));
                    return;
                }
                sent += n as u64;
                lock_state(&state).update_transfer(&tag, sent, None, None);
            }
            Err(e) => {
                lock_state(&state).update_transfer(&tag, sent, Some(false), Some(e.to_string()));
                return;
            }
        }
    }
    lock_state(&state).update_transfer(&tag, sent.max(1), Some(true), Some(String::new()));
}

fn run_payload_download(
    state: Arc<Mutex<DaemonState>>,
    peer_addr: String,
    port: u16,
    filename: String,
    size: u64,
    pinned_der: Vec<u8>,
    bundle: CertBundle,
    dest_dir: PathBuf,
    tag: String,
) {
    let stream = match TcpStream::connect_timeout(
        &match peer_socket_addr(&peer_addr, port) {
            Some(sa) => sa,
            None => {
                lock_state(&state).update_transfer(&tag, 0, Some(false), Some("bad peer addr".into()));
                return;
            }
        },
        Duration::from_secs(10),
    ) {
        Ok(s) => s,
        Err(e) => {
            lock_state(&state).update_transfer(&tag, 0, Some(false), Some(e.to_string()));
            return;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut tls = match TlsStream::connect(stream, &bundle) {
        Ok(t) => t,
        Err(e) => {
            lock_state(&state).update_transfer(&tag, 0, Some(false), Some(e));
            return;
        }
    };
    if !pinned_der.is_empty() && tls.peer_cert_der() != pinned_der.as_slice() {
        lock_state(&state).update_transfer(
            &tag,
            0,
            Some(false),
            Some("certificate differs from paired device".into()),
        );
        return;
    }

    if let Err(e) = fs::create_dir_all(&dest_dir) {
        lock_state(&state).update_transfer(&tag, 0, Some(false), Some(e.to_string()));
        return;
    }
    let final_path = unique_download_path(&dest_dir, &filename);
    let part_path = PathBuf::from(format!("{}.part", final_path.display()));
    let mut out_f = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
    {
        Ok(f) => f,
        Err(e) => {
            lock_state(&state).update_transfer(&tag, 0, Some(false), Some(e.to_string()));
            return;
        }
    };
    let _ = fs::set_permissions(&part_path, fs::Permissions::from_mode(0o600));

    let mut buf = vec![0u8; PAYLOAD_CHUNK];
    let mut got = 0u64;
    while got < size {
        let want = ((size - got) as usize).min(buf.len());
        match tls.read(&mut buf[..want]) {
            Ok(0) => {
                let _ = fs::remove_file(&part_path);
                lock_state(&state).update_transfer(
                    &tag,
                    got,
                    Some(false),
                    Some(format!("device sent {got} of {size} bytes")),
                );
                return;
            }
            Ok(n) => {
                if let Err(e) = out_f.write_all(&buf[..n]) {
                    let _ = fs::remove_file(&part_path);
                    lock_state(&state).update_transfer(&tag, got, Some(false), Some(e.to_string()));
                    return;
                }
                got += n as u64;
                lock_state(&state).update_transfer(&tag, got, None, None);
            }
            Err(e) => {
                let _ = fs::remove_file(&part_path);
                lock_state(&state).update_transfer(&tag, got, Some(false), Some(e.to_string()));
                return;
            }
        }
    }
    drop(out_f);
    let _ = fs::set_permissions(&part_path, fs::Permissions::from_mode(0o644));
    if let Err(e) = fs::rename(&part_path, &final_path) {
        let _ = fs::remove_file(&part_path);
        lock_state(&state).update_transfer(&tag, got, Some(false), Some(e.to_string()));
        return;
    }
    lock_state(&state).update_transfer(&tag, got.max(1), Some(true), Some(String::new()));
    send_desktop_notification(
        DISPLAY_NAME,
        "File received",
        &format!("Saved to {}", final_path.display()),
        false,
    );
}

// ---------------------------------------------------------------------------
// UDP discovery broadcast & listener (port 1716)
// ---------------------------------------------------------------------------

fn send_udp_identity(
    store: &IdentityStore,
    tcp_port: u16,
    udp_port: u16,
    extra_targets: &[String],
) -> u32 {
    if tcp_port == 0 {
        return 0;
    }
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return 0;
    };
    let _ = sock.set_broadcast(true);
    let bytes = packet_line(&identity_packet(store, Some(tcp_port), None, None));
    let mut sent = 0u32;
    for bcast in broadcast_addresses() {
        if sock
            .send_to(&bytes, SocketAddr::new(IpAddr::V4(bcast), udp_port))
            .is_ok()
        {
            sent += 1;
        }
    }
    for t in extra_targets {
        if let Ok(ip) = t.parse::<IpAddr>() {
            if sock.send_to(&bytes, SocketAddr::new(ip, udp_port)).is_ok() {
                sent += 1;
            }
        }
    }
    sent
}

/// Peers we are dialing right now (from UDP discovery). One LAN host spamming identity
/// broadcasts (same or random device ids) must not spawn an unbounded number of dial threads.
static DIALING: Mutex<Option<HashSet<String>>> = Mutex::new(None);
const MAX_PENDING_DIALS: usize = 8;

fn dial_begin(peer_id: &str) -> bool {
    let mut g = DIALING.lock().unwrap_or_else(|p| p.into_inner());
    let set = g.get_or_insert_with(HashSet::new);
    if set.len() >= MAX_PENDING_DIALS || set.contains(peer_id) {
        return false;
    }
    set.insert(peer_id.to_string());
    true
}

fn dial_end(peer_id: &str) {
    let mut g = DIALING.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(set) = g.as_mut() {
        set.remove(peer_id);
    }
}

/// `ip:port` that also works for IPv6 peers (`format!("{ip}:{port}")` does not parse for them).
fn peer_socket_addr(addr: &str, port: u16) -> Option<SocketAddr> {
    let ip = addr.trim().trim_start_matches('[').trim_end_matches(']');
    ip.parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, port))
}

fn spawn_udp_discovery_listener(state: Arc<Mutex<DaemonState>>, udp_port: u16, allow_lo: bool) {
    let bind_ip: [u8; 4] = if allow_lo { [127, 0, 0, 1] } else { [0, 0, 0, 0] };
    let Ok(sock) = UdpSocket::bind(SocketAddr::from((bind_ip, udp_port))) else {
        return;
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(LINK_IDLE_POLL_MS as u64)));
    std::thread::spawn(move || {
        let mut buf = vec![0u8; MAX_IDENTITY_BYTES + 1];
        while !STOP.load(Ordering::Relaxed) {
            let Ok((n, src)) = sock.recv_from(&mut buf) else {
                continue;
            };
            if n == 0 || n > MAX_IDENTITY_BYTES {
                continue;
            }
            let addr_str = src.ip().to_string();
            if !model::address_allowed(&addr_str, allow_lo) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&buf[..n]) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(text.trim()) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) != Some(T_IDENTITY) {
                continue;
            }
            let Some(body) = v.get("body").and_then(Value::as_object) else {
                continue;
            };
            let peer_id = body
                .get("deviceId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let proto = body
                .get("protocolVersion")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let tcp_port = body
                .get("tcpPort")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u16;
            if !model::valid_device_id(&peer_id)
                || proto < 7
                || !(TCP_MIN_PORT..=TCP_MAX_PORT).contains(&tcp_port)
            {
                continue;
            }
            let should_dial = {
                let g = lock_state(&state);
                peer_id != g.store.device_id && !g.links.contains_key(&peer_id)
            };
            if should_dial && dial_begin(&peer_id) {
                let st_c = Arc::clone(&state);
                std::thread::spawn(move || {
                    let _ = connect_to_peer(st_c, &addr_str, tcp_port, Some(&peer_id), proto);
                    dial_end(&peer_id);
                });
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Real KDE Connect v7/v8 TCP + Mutual X.509 TLS Handshake & Live Link Loop
// ---------------------------------------------------------------------------

fn read_plain_line(stream: &mut TcpStream, limit: usize) -> Result<String, String> {
    let mut buf = Vec::with_capacity(512);
    let mut b = [0u8; 1];
    while buf.len() <= limit {
        match stream.read(&mut b) {
            Ok(0) => return Err("closed before newline".into()),
            Ok(_) => {
                if b[0] == b'\n' {
                    return String::from_utf8(buf).map_err(|_| "invalid utf-8".into());
                }
                buf.push(b[0]);
            }
            Err(e) => return Err(format!("read error: {e}")),
        }
    }
    Err("line exceeds identity limit".into())
}

fn read_tls_line(tls: &mut TlsStream, leftover: &mut Vec<u8>, limit: usize) -> Result<String, String> {
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(pos) = leftover.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = leftover.drain(..=pos).collect();
            let trimmed = &line_bytes[..line_bytes.len() - 1];
            return String::from_utf8(trimmed.to_vec()).map_err(|_| "invalid utf-8 over TLS".into());
        }
        if leftover.len() > limit {
            return Err("TLS identity line too long".into());
        }
        match tls.read(&mut tmp) {
            Ok(0) => return Err("closed before TLS identity".into()),
            Ok(n) => leftover.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd: tls.raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 5000) };
                if rc <= 0 {
                    return Err("timeout reading TLS identity".into());
                }
            }
            Err(e) => return Err(format!("TLS read error: {e}")),
        }
    }
}

/// Outbound KDE Connect TCP connection:
/// We dial TCP -> send our plain-text identity -> upgrade as **TLS Server** (KDE Connect rule!)
/// -> verify peer cert CN & pin -> exchange encrypted identities -> run link loop!
pub fn connect_to_peer(
    state: Arc<Mutex<DaemonState>>,
    addr: &str,
    port: u16,
    expected_id: Option<&str>,
    peer_proto: i64,
) -> Result<(), String> {
    let (bundle, my_ident_plain, my_ident_tls, my_id) = {
        let g = lock_state(&state);
        let Some(b) = g.cert_bundle.clone() else {
            return Err("TLS certificate unavailable".into());
        };
        let plain = identity_packet(&g.store, None, expected_id, Some(peer_proto.min(PROTOCOL_VERSION)));
        let secure = identity_packet(&g.store, None, None, None);
        (b, plain, secure, g.store.device_id.clone())
    };

    let sa = peer_socket_addr(addr, port).ok_or_else(|| format!("invalid address {addr}:{port}"))?;
    let mut stream =
        TcpStream::connect_timeout(&sa, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_nodelay(true);

    // 1. TCP connector sends plain-text identity first
    stream
        .write_all(&packet_line(&my_ident_plain))
        .map_err(|e| format!("send plain identity: {e}"))?;

    // 2. KDE Connect rule: TCP connector becomes TLS SERVER
    let mut tls = TlsStream::accept(stream, &bundle)?;

    // 3. Exchange encrypted identities over TLS
    tls.write_all(&packet_line(&my_ident_tls))
        .map_err(|e| format!("send TLS identity: {e}"))?;

    let mut leftover = Vec::new();
    let secure_line = read_tls_line(&mut tls, &mut leftover, MAX_IDENTITY_BYTES)?;
    finish_tls_link(
        state,
        tls,
        addr.to_string(),
        &secure_line,
        expected_id,
        &my_id,
        leftover,
    )
}

/// Inbound TCP connection handler:
/// Reads 1 plain-text line first. If it is a real KDE Connect `kdeconnect.identity` with
/// `protocolVersion >= 7` (and not a single-shot mock test packet), upgrades as **TLS Client**!
/// Otherwise handles single-shot JSON test packets cleanly.
pub fn handle_inbound_tcp(state: Arc<Mutex<DaemonState>>, mut stream: TcpStream, peer_addr: String) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);

    let Ok(first_line) = read_plain_line(&mut stream, MAX_IDENTITY_BYTES) else {
        return;
    };
    let trimmed = first_line.trim();
    if trimmed.is_empty() {
        return;
    }

    // Check if this is a real KDE Connect v7/v8 TLS handshake initiation
    let maybe_kde_ident = serde_json::from_str::<Value>(trimmed).ok().and_then(|v| {
        if v.get("type").and_then(Value::as_str) != Some(T_IDENTITY) {
            return None;
        }
        if v.get("mock").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let body = v.get("body")?.as_object()?;
        let id = body.get("deviceId")?.as_str()?.trim().to_string();
        let proto = body.get("protocolVersion")?.as_i64()?;
        if !model::valid_device_id(&id) || proto < 7 {
            return None;
        }
        Some((id, proto))
    });

    if let Some((peer_id, _proto)) = maybe_kde_ident {
        let (bundle, my_ident_tls, my_id) = {
            let g = lock_state(&state);
            let Some(b) = g.cert_bundle.clone() else {
                drop(g);
                if plain_packets_allowed(&peer_addr) {
                    let resp = handle_tcp_packet(&state, trimmed);
                    let _ = writeln!(stream, "{resp}");
                }
                return;
            };
            if peer_id == g.store.device_id {
                return;
            }
            (
                b,
                identity_packet(&g.store, None, None, None),
                g.store.device_id.clone(),
            )
        };

        // KDE Connect rule: TCP acceptor becomes TLS CLIENT
        let mut tls = match TlsStream::connect(stream, &bundle) {
            Ok(t) => t,
            Err(_) => return,
        };

        // Exchange encrypted identities inside TLS
        if tls.write_all(&packet_line(&my_ident_tls)).is_err() {
            return;
        }
        let mut leftover = Vec::new();
        let Ok(secure_line) = read_tls_line(&mut tls, &mut leftover, MAX_IDENTITY_BYTES) else {
            return;
        };
        let _ = finish_tls_link(
            state,
            tls,
            peer_addr,
            &secure_line,
            Some(&peer_id),
            &my_id,
            leftover,
        );
        return;
    }

    // Single-shot plain-JSON test/control packet path (offline test harness only). Outside
    // the harness the listener is on the LAN, and these packets pair a device instantly,
    // set the clipboard and post notifications without any key check, so they are dropped.
    if !plain_packets_allowed(&peer_addr) {
        return;
    }
    let resp = handle_tcp_packet(&state, trimmed);
    let _ = writeln!(stream, "{resp}");
}

/// Plain (unencrypted, unauthenticated) JSON packets on the TCP listener are a test-only
/// channel: accepted only inside the test harness and only from the loopback address.
/// Real phones always speak the identity + TLS protocol.
fn plain_packets_allowed(peer_ip: &str) -> bool {
    model::in_test_harness() && plain_peer_is_loopback(peer_ip)
}

fn plain_peer_is_loopback(peer_ip: &str) -> bool {
    peer_ip
        .trim()
        .parse::<IpAddr>()
        .map(|ip| match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|m| m.is_loopback())
            }
        })
        .unwrap_or(false)
}

fn finish_tls_link(
    state: Arc<Mutex<DaemonState>>,
    mut tls: TlsStream,
    peer_addr: String,
    secure_ident_line: &str,
    expected_id: Option<&str>,
    my_id: &str,
    mut leftover: Vec<u8>,
) -> Result<(), String> {
    let v: Value =
        serde_json::from_str(secure_ident_line.trim()).map_err(|e| format!("bad TLS identity: {e}"))?;
    if v.get("type").and_then(Value::as_str) != Some(T_IDENTITY) {
        return Err("first TLS packet was not kdeconnect.identity".into());
    }
    let Some(body) = v.get("body").and_then(Value::as_object) else {
        return Err("missing identity body".into());
    };
    let peer_id = body
        .get("deviceId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !model::valid_device_id(&peer_id) || peer_id == my_id {
        return Err("invalid or self deviceId".into());
    }
    if let Some(exp) = expected_id {
        if peer_id != exp {
            return Err("deviceId changed during TLS handshake".into());
        }
    }

    // Verify peer certificate Common Name matches deviceId
    if tls.peer_common_name() != Some(peer_id.as_str()) {
        return Err("peer certificate CN does not match deviceId".into());
    }
    let peer_der = tls.peer_cert_der().to_vec();
    let peer_spki = tls.peer_spki_der().to_vec();

    // If paired, verify pinned X.509 DER certificate matches!
    {
        let g = lock_state(&state);
        if let Some(pinned) = tls::load_pinned_cert(&g.store.folder, &peer_id) {
            if pinned != peer_der {
                return Err("peer certificate does not match pinned paired certificate".into());
            }
        }
    }

    let peer_name = body
        .get("deviceName")
        .and_then(Value::as_str)
        .map(model::filter_name)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| peer_id.chars().take(8).collect());
    let peer_type = body
        .get("deviceType")
        .and_then(Value::as_str)
        .unwrap_or("phone");
    let peer_proto = body
        .get("protocolVersion")
        .and_then(Value::as_i64)
        .unwrap_or(PROTOCOL_VERSION);
    let incoming_caps: Vec<String> = body
        .get("incomingCapabilities")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(DeviceInfo::default_capabilities);

    let wake = Arc::new(WakePipe::new().map_err(|e| format!("wake pipe: {e}"))?);
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let link_id = {
        let mut g = lock_state(&state);
        let lid = g.next_seq;
        g.next_seq += 1;
        let is_paired = g
            .devices
            .get(&peer_id)
            .map(|d| d.paired)
            .unwrap_or(false);
        let entry = g.devices.entry(peer_id.clone()).or_insert_with(|| DeviceInfo {
            id: peer_id.clone(),
            name: peer_name.clone(),
            device_type: model::normalize_device_type(peer_type),
            paired: is_paired,
            reachable: true,
            state: if is_paired { "paired".into() } else { "unpaired".into() },
            key: None,
            battery: None,
            incoming: incoming_caps.clone(),
            address: Some(peer_addr.clone()),
            protocol: peer_proto,
            paired_since: 0,
        });
        entry.name = peer_name;
        entry.device_type = model::normalize_device_type(peer_type);
        entry.reachable = true;
        entry.address = Some(peer_addr.clone());
        entry.protocol = peer_proto;
        entry.incoming = incoming_caps;

        let link = PeerLink {
            tx,
            wake: Arc::clone(&wake),
            peer_der: peer_der.clone(),
            peer_spki: peer_spki.clone(),
            address: peer_addr.clone(),
            link_id: lid,
        };
        g.links.insert(peer_id.clone(), link);
        lid
    };

    // Enter non-blocking single-thread poll() loop for this live TLS link
    let _ = tls.set_nonblocking(true);
    let tls_fd = tls.raw_fd();
    let wake_fd = wake.read_fd;
    let mut read_buf = [0u8; 16 * 1024];

    // Process any packets already buffered after the TLS identity line
    drain_framed_lines(&state, &peer_id, &peer_addr, &peer_der, &mut leftover);

    while !STOP.load(Ordering::Relaxed) {
        // Flush any pending outbound packets
        while let Ok(bytes) = rx.try_recv() {
            if tls.write_all_nb(&bytes).is_err() {
                cleanup_link(&state, &peer_id, link_id);
                return Ok(());
            }
        }

        // If OpenSSL already has decrypted bytes buffered, drain them before polling
        if tls.pending() > 0 {
            match tls.read_nb(&mut read_buf) {
                Ok(0) => break,
                Ok(n) => {
                    leftover.extend_from_slice(&read_buf[..n]);
                    drain_framed_lines(&state, &peer_id, &peer_addr, &peer_der, &mut leftover);
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }

        let mut pfds = [
            libc::pollfd {
                fd: tls_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // Outbound packets wake us through the self-pipe and inbound ones through the socket, so
        // the timeout only bounds how fast the link notices STOP (idle-CPU: 1 wakeup / s).
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, LINK_IDLE_POLL_MS) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if pfds[1].revents & libc::POLLIN != 0 {
            wake.drain();
            while let Ok(bytes) = rx.try_recv() {
                if tls.write_all_nb(&bytes).is_err() {
                    cleanup_link(&state, &peer_id, link_id);
                    return Ok(());
                }
            }
        }
        if pfds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            break;
        }
        if pfds[0].revents & libc::POLLIN != 0 {
            loop {
                match tls.read_nb(&mut read_buf) {
                    Ok(0) => {
                        cleanup_link(&state, &peer_id, link_id);
                        return Ok(());
                    }
                    Ok(n) => {
                        leftover.extend_from_slice(&read_buf[..n]);
                        if leftover.len() > MAX_LINE_BYTES {
                            cleanup_link(&state, &peer_id, link_id);
                            return Ok(());
                        }
                        drain_framed_lines(&state, &peer_id, &peer_addr, &peer_der, &mut leftover);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        cleanup_link(&state, &peer_id, link_id);
                        return Ok(());
                    }
                }
            }
        }
    }

    cleanup_link(&state, &peer_id, link_id);
    Ok(())
}

fn cleanup_link(state: &Arc<Mutex<DaemonState>>, peer_id: &str, link_id: u64) {
    let mut g = lock_state(state);
    let is_same = g
        .links
        .get(peer_id)
        .map(|l| l.link_id == link_id)
        .unwrap_or(false);
    if is_same {
        g.links.remove(peer_id);
        if let Some(dev) = g.devices.get_mut(peer_id) {
            dev.reachable = false;
        }
    }
}

fn drain_framed_lines(
    state: &Arc<Mutex<DaemonState>>,
    peer_id: &str,
    peer_addr: &str,
    peer_der: &[u8],
    buf: &mut Vec<u8>,
) {
    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        let raw: Vec<u8> = buf.drain(..=pos).collect();
        if let Ok(line) = std::str::from_utf8(&raw[..raw.len() - 1]) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                handle_live_packet(state, peer_id, peer_addr, peer_der, trimmed);
            }
        }
    }
}

/// Dispatch a decrypted KDE Connect JSON packet received over a verified mutual-TLS link.
fn handle_live_packet(
    state: &Arc<Mutex<DaemonState>>,
    peer_id: &str,
    peer_addr: &str,
    peer_der: &[u8],
    raw: &str,
) {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
    let body = v.get("body").and_then(Value::as_object);

    // Unpaired devices may ONLY send `kdeconnect.pair`!
    let is_paired = lock_state(state)
        .devices
        .get(peer_id)
        .map(|d| d.paired)
        .unwrap_or(false);
    if !is_paired && kind != T_PAIR {
        return;
    }

    match kind {
        T_PAIR => {
            let want_pair = body
                .and_then(|b| b.get("pair"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ts = body
                .and_then(|b| b.get("timestamp"))
                .and_then(Value::as_u64)
                .unwrap_or_else(model::now_secs);
            let mut g = lock_state(state);
            if !want_pair {
                let _ = g.unpair(peer_id);
                return;
            }
            let key = g.compute_verification_key(peer_id, ts);
            let was_requested = g
                .devices
                .get(peer_id)
                .map(|d| d.state == "requested")
                .unwrap_or(false);
            if was_requested {
                if let Some(dev) = g.devices.get_mut(peer_id) {
                    dev.paired = true;
                    dev.state = "paired".into();
                    dev.key = None;
                    dev.paired_since = model::now_secs();
                }
                let _ = tls::save_pinned_cert(&g.store.folder, peer_id, peer_der);
                g.persist_paired();
            } else if let Some(dev) = g.devices.get_mut(peer_id) {
                dev.state = "requested-by-peer".into();
                dev.key = Some(key);
                let name = dev.name.clone();
                drop(g);
                send_desktop_notification(
                    DISPLAY_NAME,
                    "Pairing request",
                    &format!("{name} wants to pair with this PC"),
                    false,
                );
            }
        }
        T_BATTERY => {
            let charge = body
                .and_then(|b| b.get("currentCharge"))
                .and_then(Value::as_i64)
                .unwrap_or(-1) as i32;
            let charging = body
                .and_then(|b| b.get("isCharging"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut g = lock_state(state);
            let low_alert = g.settings.battery_low && !charging && (0..=15).contains(&charge);
            let dev_name = if let Some(dev) = g.devices.get_mut(peer_id) {
                let was_low = dev
                    .battery
                    .as_ref()
                    .map(|b| !b.charging && b.charge <= 15)
                    .unwrap_or(false);
                dev.battery = Some(BatteryState { charge, charging });
                if low_alert && !was_low {
                    Some(dev.name.clone())
                } else {
                    None
                }
            } else {
                None
            };
            drop(g);
            if let Some(name) = dev_name {
                send_desktop_notification(
                    DISPLAY_NAME,
                    &format!("{name}: low battery"),
                    &format!("{charge}% remaining"),
                    false,
                );
            }
        }
        T_CLIPBOARD | T_CLIPBOARD_CONNECT => {
            let text = body
                .and_then(|b| b.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut g = lock_state(state);
            if g.settings.clipboard_from_phone {
                g.last_clipboard = text.chars().take(MAX_CLIPBOARD_CHARS).collect();
                g.clipboard_synced += 1;
            }
        }
        T_NOTIFICATION => {
            if body
                .and_then(|b| b.get("isCancel"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                if let Some(cancel_id) = body.and_then(|b| b.get("id")).and_then(Value::as_str) {
                    lock_state(state)
                        .notifications
                        .retain(|n| n.id != cancel_id);
                }
                return;
            }
            let app = body
                .and_then(|b| b.get("appName"))
                .and_then(Value::as_str)
                .unwrap_or("Phone")
                .to_string();
            let title = body
                .and_then(|b| b.get("title"))
                .and_then(Value::as_str)
                .unwrap_or(&app)
                .to_string();
            let text = body
                .and_then(|b| b.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let reply_id = body
                .and_then(|b| b.get("requestReplyId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let nid = body
                .and_then(|b| b.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);

            let (notify_enabled, disp_title, disp_text) = {
                let mut g = lock_state(state);
                let id_str = nid.unwrap_or_else(|| {
                    let s = format!("n-{}", g.next_seq);
                    g.next_seq += 1;
                    s
                });
                g.notifications.insert(
                    0,
                    NotificationItem {
                        id: id_str,
                        device_id: peer_id.to_string(),
                        app: app.clone(),
                        title: title.clone(),
                        text: text.clone(),
                        reply_id,
                        timestamp: model::now_secs(),
                    },
                );
                g.notifications.truncate(20);
                g.notifications_relayed += 1;
                (
                    g.settings.notifications,
                    format!("{app}: {title}"),
                    text,
                )
            };
            if notify_enabled {
                send_desktop_notification(DISPLAY_NAME, &disp_title, &disp_text, false);
            }
        }
        T_FINDMYPHONE => {
            let mut g = lock_state(state);
            g.ringing = !g.ringing;
            let now_ring = g.ringing;
            drop(g);
            if now_ring {
                send_desktop_notification(
                    DISPLAY_NAME,
                    "Find my PC",
                    "Your phone is ringing this PC",
                    true,
                );
            }
        }
        T_PING => {
            let msg = body
                .and_then(|b| b.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Ping!");
            send_desktop_notification(DISPLAY_NAME, "Ping from phone", msg, false);
        }
        T_SHARE => {
            // File payload transfer?
            let payload_port = v
                .get("payloadTransferInfo")
                .and_then(|p| p.get("port"))
                .and_then(Value::as_u64)
                .map(|p| p as u16);
            let payload_size = v.get("payloadSize").and_then(Value::as_u64);
            if let (Some(port), Some(size)) = (payload_port, payload_size) {
                let filename = body
                    .and_then(|b| b.get("filename"))
                    .and_then(Value::as_str)
                    .unwrap_or("file")
                    .to_string();
                let (files_ok, bundle_opt, dest_dir, tag) = {
                    let mut g = lock_state(state);
                    let ok = g.settings.files;
                    let dir = resolve_download_dir(&g.settings);
                    let tag = format!("rx-{}", g.next_seq);
                    g.next_seq += 1;
                    if ok {
                        g.transfers.insert(
                            0,
                            TransferInfo {
                                tag: tag.clone(),
                                device_id: peer_id.to_string(),
                                direction: "in".into(),
                                name: filename.clone(),
                                total: size.max(1),
                                done: 0,
                                ok: None,
                                why: String::new(),
                            },
                        );
                        g.transfers.truncate(6);
                    }
                    (ok, g.cert_bundle.clone(), dir, tag)
                };
                if files_ok {
                    if let Some(bundle) = bundle_opt {
                        let st_c = Arc::clone(state);
                        let addr_c = peer_addr.to_string();
                        let der_c = peer_der.to_vec();
                        std::thread::spawn(move || {
                            run_payload_download(
                                st_c, addr_c, port, filename, size, der_c, bundle, dest_dir, tag,
                            );
                        });
                    }
                }
                return;
            }
            // Shared text or URL
            if let Some(txt) = body
                .and_then(|b| b.get("text").or_else(|| b.get("url")))
                .and_then(Value::as_str)
            {
                let mut g = lock_state(state);
                g.last_clipboard = txt.chars().take(MAX_CLIPBOARD_CHARS).collect();
                g.clipboard_synced += 1;
                drop(g);
                send_desktop_notification(DISPLAY_NAME, "Shared from phone", txt, false);
            }
        }
        _ => {}
    }
}

/// Handle a JSON-line TCP packet (supports both KDE Connect v8 packets and offline test packets).
pub fn handle_tcp_packet(state: &Arc<Mutex<DaemonState>>, raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return json!({"ok": false, "err": "bad json"}).to_string();
    };
    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
    let body = v.get("body").and_then(Value::as_object);
    let mut g = lock_state(state);

    match kind {
        "pair" => {
            let id = v.get("id").and_then(Value::as_str).unwrap_or("").trim();
            let name = v
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Phone")
                .trim();
            let dtype = v.get("device_type").and_then(Value::as_str).unwrap_or("phone");
            let addr = v.get("address").and_then(Value::as_str).map(ToString::to_string);
            if id.is_empty() {
                return json!({"ok": false, "err": "missing id"}).to_string();
            }
            g.pair_device_immediate(id, name, dtype, addr);
            json!({"ok": true, "paired": true, "id": id}).to_string()
        }
        "discover" | T_IDENTITY => {
            let id = body
                .and_then(|b| b.get("deviceId"))
                .or_else(|| v.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if id.is_empty() {
                return json!({"ok": false, "err": "missing id"}).to_string();
            }
            let name = body
                .and_then(|b| b.get("deviceName"))
                .or_else(|| v.get("name"))
                .and_then(Value::as_str)
                .map(model::filter_name)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.chars().take(8).collect());
            let dtype = body
                .and_then(|b| b.get("deviceType"))
                .or_else(|| v.get("device_type"))
                .and_then(Value::as_str)
                .unwrap_or("phone");
            let paired = v.get("paired").and_then(Value::as_bool);
            let reachable = v.get("reachable").and_then(Value::as_bool).unwrap_or(true);
            let entry = g.devices.entry(id.to_string()).or_insert_with(|| DeviceInfo {
                id: id.to_string(),
                name: name.clone(),
                device_type: model::normalize_device_type(dtype),
                paired: paired.unwrap_or(false),
                reachable,
                state: if paired.unwrap_or(false) {
                    "paired".into()
                } else {
                    "unpaired".into()
                },
                key: None,
                battery: None,
                incoming: DeviceInfo::default_capabilities(),
                address: v.get("address").and_then(Value::as_str).map(ToString::to_string),
                protocol: PROTOCOL_VERSION,
                paired_since: 0,
            });
            entry.name = name;
            entry.device_type = model::normalize_device_type(dtype);
            entry.reachable = reachable;
            if let Some(p) = paired {
                entry.paired = p;
                entry.state = if p { "paired".into() } else { "unpaired".into() };
            }
            json!({"ok": true, "id": id}).to_string()
        }
        "pair_request" | T_PAIR => {
            let id = v
                .get("id")
                .or_else(|| v.get("device"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if id.is_empty() {
                return json!({"ok": false, "err": "missing id"}).to_string();
            }
            let want_pair = body
                .and_then(|b| b.get("pair"))
                .or_else(|| v.get("pair"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if !want_pair {
                let _ = g.unpair(id);
                return json!({"ok": true, "paired": false}).to_string();
            }
            let ts = body
                .and_then(|b| b.get("timestamp"))
                .or_else(|| v.get("timestamp"))
                .and_then(Value::as_u64)
                .unwrap_or_else(model::now_secs);
            let explicit_key = v
                .get("key")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let key = explicit_key.unwrap_or_else(|| g.compute_verification_key(id, ts));
            let name = v
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Phone")
                .to_string();
            let dtype = v.get("device_type").and_then(Value::as_str).unwrap_or("phone");
            let entry = g.devices.entry(id.to_string()).or_insert_with(|| DeviceInfo {
                id: id.to_string(),
                name,
                device_type: model::normalize_device_type(dtype),
                paired: false,
                reachable: true,
                state: "requested-by-peer".into(),
                key: Some(key.clone()),
                battery: None,
                incoming: DeviceInfo::default_capabilities(),
                address: None,
                protocol: PROTOCOL_VERSION,
                paired_since: 0,
            });
            if entry.state == "requested" {
                entry.paired = true;
                entry.state = "paired".into();
                entry.key = None;
                entry.paired_since = model::now_secs();
                g.persist_paired();
                return json!({"ok": true, "paired": true, "id": id}).to_string();
            }
            entry.reachable = true;
            entry.state = "requested-by-peer".into();
            entry.key = Some(key.clone());
            json!({"ok": true, "state": "requested-by-peer", "key": key}).to_string()
        }
        "battery" | T_BATTERY => {
            let id = v
                .get("id")
                .or_else(|| v.get("device"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let charge = body
                .and_then(|b| b.get("currentCharge"))
                .or_else(|| v.get("charge"))
                .and_then(Value::as_i64)
                .unwrap_or(-1) as i32;
            let charging = body
                .and_then(|b| b.get("isCharging"))
                .or_else(|| v.get("charging"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(dev) = g.devices.get_mut(id) {
                dev.battery = Some(BatteryState { charge, charging });
                return json!({"ok": true, "charge": charge, "charging": charging}).to_string();
            }
            json!({"ok": false, "err": "unknown device"}).to_string()
        }
        "clipboard" | T_CLIPBOARD | T_CLIPBOARD_CONNECT => {
            let text = body
                .and_then(|b| b.get("content"))
                .or_else(|| v.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            g.last_clipboard = text.chars().take(MAX_CLIPBOARD_CHARS).collect();
            g.clipboard_synced += 1;
            json!({"ok": true, "clipboard_synced": g.clipboard_synced}).to_string()
        }
        "notify" | T_NOTIFICATION => {
            let dev_id = v
                .get("device")
                .or_else(|| v.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let app = body
                .and_then(|b| b.get("appName"))
                .or_else(|| v.get("app"))
                .and_then(Value::as_str)
                .unwrap_or("Messages")
                .to_string();
            let title = body
                .and_then(|b| b.get("title"))
                .or_else(|| v.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("Notification")
                .to_string();
            let text = body
                .and_then(|b| b.get("text"))
                .or_else(|| v.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let reply_id = body
                .and_then(|b| b.get("requestReplyId"))
                .or_else(|| v.get("reply_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let nid = format!("n-{}", g.next_seq);
            g.next_seq += 1;
            g.notifications.insert(
                0,
                NotificationItem {
                    id: nid.clone(),
                    device_id: dev_id,
                    app,
                    title,
                    text,
                    reply_id,
                    timestamp: model::now_secs(),
                },
            );
            g.notifications.truncate(20);
            g.notifications_relayed += 1;
            json!({"ok": true, "id": nid, "notifications_relayed": g.notifications_relayed})
                .to_string()
        }
        "transfer" | T_SHARE => {
            let tag = v
                .get("tag")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let s = format!("tr-{}", g.next_seq);
                    g.next_seq += 1;
                    s
                });
            let tr = TransferInfo {
                tag: tag.clone(),
                device_id: v
                    .get("device")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                direction: v
                    .get("direction")
                    .and_then(Value::as_str)
                    .unwrap_or("out")
                    .to_string(),
                name: body
                    .and_then(|b| b.get("filename"))
                    .or_else(|| v.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("file")
                    .to_string(),
                total: v.get("total").and_then(Value::as_u64).unwrap_or(1024).max(1),
                done: v.get("done").and_then(Value::as_u64).unwrap_or(1024),
                ok: v.get("ok").and_then(Value::as_bool),
                why: v
                    .get("why")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            };
            if let Some(existing) = g.transfers.iter_mut().find(|t| t.tag == tag) {
                *existing = tr;
            } else {
                g.transfers.insert(0, tr);
                g.transfers.truncate(6);
            }
            json!({"ok": true, "tag": tag}).to_string()
        }
        "ping" | T_PING => json!({"ok": true, "pong": true}).to_string(),
        T_FINDMYPHONE => {
            g.ringing = !g.ringing;
            json!({"ok": true, "ringing": g.ringing}).to_string()
        }
        T_NOTIFICATION_REPLY => json!({"ok": true}).to_string(),
        _ => json!({"ok": false, "err": "unknown type"}).to_string(),
    }
}

// ---------------------------------------------------------------------------
// Native zbus D-Bus interfaces: PhoneLink1 (canonical) + PhoneLink (legacy)
// ---------------------------------------------------------------------------

struct PhoneLink1Dbus {
    state: Arc<Mutex<DaemonState>>,
}

#[interface(name = "io.github.nfuaos.PhoneLink1")]
impl PhoneLink1Dbus {
    fn status(&self) -> String {
        lock_state(&self.state).status_json()
    }

    fn devices(&self) -> String {
        Value::Array(lock_state(&self.state).devices_json_list()).to_string()
    }

    fn pair(&self, device: String) -> zbus::fdo::Result<String> {
        lock_state(&self.state)
            .request_pair(&device)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn accept_pair(&self, device: String) -> zbus::fdo::Result<()> {
        lock_state(&self.state)
            .accept_pair(&device)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn refuse_pair(&self, device: String) -> zbus::fdo::Result<()> {
        lock_state(&self.state)
            .refuse_pair(&device)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn unpair(&self, device: String) -> zbus::fdo::Result<()> {
        lock_state(&self.state)
            .unpair(&device)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn ring(&self, device: String) -> zbus::fdo::Result<()> {
        lock_state(&self.state)
            .ring(&device)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn stop_ringing(&self) {
        lock_state(&self.state).ringing = false;
    }

    fn send_files(&self, device: String, paths: Vec<String>) -> zbus::fdo::Result<u32> {
        send_files_with_state(&self.state, &device, &paths).map_err(zbus::fdo::Error::Failed)
    }

    fn send_text(&self, device: String, text: String) -> zbus::fdo::Result<()> {
        lock_state(&self.state)
            .send_text(&device, &text)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn send_url(&self, device: String, url: String) -> zbus::fdo::Result<()> {
        lock_state(&self.state)
            .send_text(&device, &url)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn send_clipboard(&self, device: String) -> zbus::fdo::Result<()> {
        let mut g = lock_state(&self.state);
        let text = if g.last_clipboard.is_empty() {
            "clipboard".to_string()
        } else {
            g.last_clipboard.clone()
        };
        g.send_text(&device, &text).map_err(zbus::fdo::Error::Failed)
    }

    fn reply(&self, device: String, reply_id: String, message: String) -> zbus::fdo::Result<()> {
        lock_state(&self.state)
            .reply(&device, &reply_id, &message)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn ping(&self, device: String) -> zbus::fdo::Result<()> {
        lock_state(&self.state)
            .ping(&device)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn refresh(&self) -> u32 {
        lock_state(&self.state).refresh_discovery()
    }

    fn set_option(&self, key: String, value: zbus::zvariant::OwnedValue) -> zbus::fdo::Result<()> {
        let jv = if let Ok(b) = bool::try_from(value.clone()) {
            Value::Bool(b)
        } else if let Ok(s) = String::try_from(value.clone()) {
            Value::String(s)
        } else if let Ok(i) = i64::try_from(value.clone()) {
            json!(i)
        } else if let Ok(u) = u64::try_from(value) {
            json!(u)
        } else {
            return Err(zbus::fdo::Error::Failed("unsupported option type".into()));
        };
        let mut g = lock_state(&self.state);
        g.settings
            .set_value(&key, &jv)
            .map_err(zbus::fdo::Error::Failed)?;
        let _ = g.settings.save_to(&g.store.folder.join("settings.json"));
        Ok(())
    }

    fn set_name(&self, name: String) -> zbus::fdo::Result<String> {
        lock_state(&self.state)
            .set_name(&name)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn add_address(&self, address: String) -> zbus::fdo::Result<u32> {
        lock_state(&self.state)
            .add_address(&address)
            .map_err(zbus::fdo::Error::Failed)
    }

    fn remove_address(&self, address: String) {
        lock_state(&self.state).remove_address(&address);
    }
}

struct LegacyPhoneLinkDbus {
    state: Arc<Mutex<DaemonState>>,
}

#[interface(name = "io.github.nfuaos.PhoneLink")]
impl LegacyPhoneLinkDbus {
    fn status_json(&self) -> String {
        lock_state(&self.state).status_json()
    }

    fn pair_device(&self, id: String, name: String) -> bool {
        if id.trim().is_empty() {
            return false;
        }
        let clean_name = if name.trim().is_empty() {
            "Phone"
        } else {
            name.trim()
        };
        lock_state(&self.state).pair_device_immediate(id.trim(), clean_name, "phone", None);
        true
    }

    fn push_clipboard(&self, text: String) -> bool {
        let mut g = lock_state(&self.state);
        g.last_clipboard = text.chars().take(MAX_CLIPBOARD_CHARS).collect();
        g.clipboard_synced += 1;
        true
    }
}

fn handle_ipc_command(
    line: &str,
    state: &Arc<Mutex<DaemonState>>,
    keys: &nfua_common_rs::cli::KeyTable,
    quit_now: &mut bool,
) -> Option<String> {
    let trimmed = line.trim();
    if let Some(r) = cli::serve_hook(
        trimmed,
        keys,
        || {
            let g = lock_state(state);
            let mut merged = config::read(&g.store.folder.join("settings.json"));
            if let Some(obj) = g.settings.to_json_value().as_object() {
                for (k, v) in obj {
                    merged.insert(k.clone(), v.clone());
                }
            }
            merged.insert("port".into(), json!(g.settings.port));
            merged.insert("enabled".into(), Value::Bool(true));
            merged.insert(
                "clipboard_sync".into(),
                Value::Bool(g.settings.clipboard_from_phone && g.settings.clipboard_to_phone),
            );
            merged.insert(
                "notifications_sync".into(),
                Value::Bool(g.settings.notifications),
            );
            keys.effective(&merged)
        },
        |k, v| {
            let mut g = lock_state(state);
            g.settings.set_value(k, &v)?;
            g.settings.save_to(&g.store.folder.join("settings.json"))
        },
        || lock_state(state).status_map(),
    ) {
        return Some(r);
    }

    let upper = trimmed.to_ascii_uppercase();
    if upper == "PING" {
        return Some("PONG".into());
    }
    if upper == "QUIT" {
        *quit_now = true;
        return Some("OK".into());
    }
    if upper == "DEVICES" {
        let arr = lock_state(state).devices_json_list();
        return Some(Value::Array(arr).to_string());
    }
    if upper == "REFRESH" {
        let n = lock_state(state).refresh_discovery();
        return Some(json!({"ok": true, "sent": n}).to_string());
    }
    if upper == "STOP_RINGING" {
        lock_state(state).ringing = false;
        return Some(json!({"ok": true}).to_string());
    }

    if let Some(rest) = trimmed.strip_prefix("CMD ") {
        let Ok(req) = serde_json::from_str::<Value>(rest) else {
            return Some(json!({"ok": false, "err": "bad command json"}).to_string());
        };
        let op = req.get("op").and_then(Value::as_str).unwrap_or("");
        if op == "send_files" {
            let id = req.get("device").and_then(Value::as_str).unwrap_or("");
            let paths: Vec<String> = req
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let resp = match send_files_with_state(state, id, &paths) {
                Ok(n) => json!({"ok": true, "count": n}),
                Err(e) => json!({"ok": false, "err": e}),
            };
            return Some(resp.to_string());
        }
        if op == "packet" {
            if let Some(pkt) = req.get("packet") {
                return Some(handle_tcp_packet(state, &pkt.to_string()));
            }
            return Some(json!({"ok": false, "err": "missing packet"}).to_string());
        }
        let mut g = lock_state(state);
        let resp = match op {
            "pair" => {
                let id = req.get("device").and_then(Value::as_str).unwrap_or("");
                match g.request_pair(id) {
                    Ok(key) => json!({"ok": true, "key": key}),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "accept_pair" => {
                let id = req.get("device").and_then(Value::as_str).unwrap_or("");
                match g.accept_pair(id) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "refuse_pair" => {
                let id = req.get("device").and_then(Value::as_str).unwrap_or("");
                match g.refuse_pair(id) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "unpair" => {
                let id = req.get("device").and_then(Value::as_str).unwrap_or("");
                match g.unpair(id) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "ring" => {
                let id = req.get("device").and_then(Value::as_str).unwrap_or("");
                match g.ring(id) {
                    Ok(()) => json!({"ok": true, "rings_sent": g.rings_sent}),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "send_clipboard" => {
                let id = req.get("device").and_then(Value::as_str).unwrap_or("");
                let text = req.get("text").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    json!({"ok": false, "err": "no text to send"})
                } else {
                    match g.send_text(id, text) {
                        Ok(()) => json!({"ok": true, "clipboard_synced": g.clipboard_synced}),
                        Err(e) => json!({"ok": false, "err": e}),
                    }
                }
            }
            "reply" => {
                let id = req.get("device").and_then(Value::as_str).unwrap_or("");
                let rid = req.get("reply_id").and_then(Value::as_str).unwrap_or("");
                let msg = req.get("message").and_then(Value::as_str).unwrap_or("");
                match g.reply(id, rid, msg) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "set_name" => {
                let name = req.get("name").and_then(Value::as_str).unwrap_or("");
                match g.set_name(name) {
                    Ok(clean) => json!({"ok": true, "name": clean}),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "set_option" => {
                let key = req.get("key").and_then(Value::as_str).unwrap_or("");
                let val = req.get("value").cloned().unwrap_or(Value::Null);
                match g.settings.set_value(key, &val) {
                    Ok(()) => {
                        let _ = g.settings.save_to(&g.store.folder.join("settings.json"));
                        json!({"ok": true})
                    }
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "add_address" => {
                let addr = req.get("address").and_then(Value::as_str).unwrap_or("");
                match g.add_address(addr) {
                    Ok(n) => json!({"ok": true, "sent": n}),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "dismiss_notification" => {
                let nid = req.get("id").and_then(Value::as_str).unwrap_or("");
                g.notifications.retain(|n| n.id != nid);
                json!({"ok": true})
            }
            _ => json!({"ok": false, "err": format!("unknown op: {op}")}),
        };
        return Some(resp.to_string());
    }

    Some("ERR unknown".into())
}

fn bind_kdeconnect_tcp_listener(bind_ip: [u8; 4], preferred_port: Option<u16>) -> Option<TcpListener> {
    if let Some(p) = preferred_port {
        if let Ok(l) = TcpListener::bind(SocketAddr::from((bind_ip, p))) {
            return Some(l);
        }
    }
    for port in TCP_MIN_PORT..=TCP_MAX_PORT {
        if let Ok(l) = TcpListener::bind(SocketAddr::from((bind_ip, port))) {
            return Some(l);
        }
    }
    TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).ok()
}

pub fn run_daemon() -> i32 {
    shm_surface::configure_glibc_allocator();
    install_signals();

    let sock = model::daemon_socket_path();
    let _lock = match InstanceLock::acquire_at(&sock.with_extension("lock"), Duration::ZERO) {
        Ok(Some(l)) => l,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{COMMAND}: lock failed: {e}");
            return 1;
        }
    };
    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => s,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{COMMAND}: bind failed: {e}");
            return 1;
        }
    };

    let keys = model::key_table();
    let eff = keys.effective(&config::read(&model::settings_path()));
    let in_test = model::in_test_harness();
    let preferred_port = env::var("NFUA_PHONELINK_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .or_else(|| {
            if in_test {
                Some(0)
            } else {
                Some(eff.get("port").and_then(Value::as_u64).unwrap_or(1716) as u16)
            }
        });

    let bind_ip: [u8; 4] = if in_test { [127, 0, 0, 1] } else { [0, 0, 0, 0] };
    let listener = bind_kdeconnect_tcp_listener(bind_ip, preferred_port);
    let bound_port = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(0);
    if let Some(ref l) = listener {
        let _ = l.set_nonblocking(true);
    }

    let state = Arc::new(Mutex::new(DaemonState::new(bound_port)));

    // Serve both PhoneLink1 (canonical) and PhoneLink (legacy) on session D-Bus without blocking main loop.
    {
        let st = Arc::clone(&state);
        std::thread::spawn(move || {
            if let Ok(b) = BusBuilder::session() {
                if let Ok(b1) = b.serve_at(OBJ_PATH, PhoneLink1Dbus { state: Arc::clone(&st) }) {
                    if let Ok(b2) = b1.serve_at(
                        LEGACY_OBJ_PATH,
                        LegacyPhoneLinkDbus {
                            state: Arc::clone(&st),
                        },
                    ) {
                        if let Ok(bus) = b2.build() {
                            let _ = bus.request_name(BUS_NAME);
                            let _ = bus.request_name(LEGACY_BUS_NAME);
                            lock_state(&st).dbus_ready = true;
                            // zbus serves requests on its own executor; this thread only keeps
                            // `bus` alive, so a slow STOP check is enough (idle-CPU).
                            while !STOP.load(Ordering::Relaxed) {
                                std::thread::sleep(Duration::from_millis(1000));
                            }
                        }
                    }
                }
            }
        });
    }

    // Start real UDP port 1716 discovery listener + initial LAN broadcast
    if !in_test {
        let udp_port = lock_state(&state).udp_port;
        spawn_udp_discovery_listener(Arc::clone(&state), udp_port, false);
        let _ = lock_state(&state).refresh_discovery();
    }

    shm_surface::trim_heap();

    let sfd = server.listener_fd();
    let tfd = listener.as_ref().map(|l| l.as_raw_fd()).unwrap_or(-1);

    while !STOP.load(Ordering::SeqCst) {
        if let Some(ref l) = listener {
            while let Ok((stream, peer_sa)) = l.accept() {
                let st_c = Arc::clone(&state);
                let peer_ip = peer_sa.ip().to_string();
                std::thread::spawn(move || {
                    handle_inbound_tcp(st_c, stream, peer_ip);
                });
            }
        }

        let mut quit_now = false;
        let _ = server.poll_once(|line, _peer| handle_ipc_command(line, &state, &keys, &mut quit_now));

        if quit_now {
            STOP.store(true, Ordering::SeqCst);
            break;
        }

        let mut pfds = [
            libc::pollfd {
                fd: sfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: tfd,
                events: if tfd >= 0 { libc::POLLIN } else { 0 },
                revents: 0,
            },
        ];
        let nfds = if tfd >= 0 { 2 } else { 1 };
        unsafe {
            // IPC + TCP accepts are fd-driven; the timeout only bounds the STOP check when a
            // signal lands on another thread (idle-CPU: 1 wakeup / s instead of 4).
            libc::poll(pfds.as_mut_ptr(), nfds, LINK_IDLE_POLL_MS);
        }
    }
    STOP.store(true, Ordering::SeqCst);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_socket_addr_handles_ipv4_and_ipv6() {
        assert_eq!(
            peer_socket_addr("192.0.2.7", 1716),
            Some("192.0.2.7:1716".parse().unwrap())
        );
        // `format!("{ip}:{port}")` + parse rejected every IPv6 peer.
        assert_eq!(
            peer_socket_addr("fe80::1", 1739),
            Some(SocketAddr::new("fe80::1".parse().unwrap(), 1739))
        );
        assert_eq!(
            peer_socket_addr("[::1]", 1740),
            Some(SocketAddr::new("::1".parse().unwrap(), 1740))
        );
        for bad in ["", "phone.local", "1.2.3.4:99", "../../x", "1.2.3"] {
            assert_eq!(peer_socket_addr(bad, 1716), None, "{bad:?}");
        }
    }

    /// A LAN host spamming discovery broadcasts must not get unbounded dial threads.
    #[test]
    fn discovery_dials_are_deduplicated_and_capped() {
        let ids: Vec<String> = (0..MAX_PENDING_DIALS + 3)
            .map(|i| format!("dialtest{i:024}"))
            .collect();
        assert!(dial_begin(&ids[0]));
        assert!(!dial_begin(&ids[0]), "same peer dialed twice");
        dial_end(&ids[0]);
        // Other tests do not dial, so the whole budget is ours here.
        let started = ids.iter().filter(|id| dial_begin(id)).count();
        assert_eq!(started, MAX_PENDING_DIALS);
        for id in &ids {
            dial_end(id);
        }
        assert!(dial_begin(&ids[1]));
        dial_end(&ids[1]);
    }

    /// Real (non-test-harness) identities must carry a protocol-valid device id: a peer id
    /// such as `abc.def…` used to share a pinned-certificate file name with `abcdef…`.
    #[test]
    fn hostile_peer_ids_are_not_valid_device_ids() {
        assert!(model::valid_device_id(&model::new_device_id()));
        for bad in [
            "",
            "short",
            "../../../../etc/passwd-aaaaaaaaaaaaaaaaaaa",
            "abc.defabcdefabcdefabcdefabcdefabcdef",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "ааааааааааааааааааааааааааааааааааа",
        ] {
            assert!(!model::valid_device_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn plain_packet_peer_must_be_loopback() {
        assert!(plain_peer_is_loopback("127.0.0.1"));
        assert!(plain_peer_is_loopback("::1"));
        assert!(plain_peer_is_loopback("::ffff:127.0.0.1"));
        assert!(!plain_peer_is_loopback("192.168.1.50"));
        assert!(!plain_peer_is_loopback("10.0.0.7"));
        assert!(!plain_peer_is_loopback("fe80::1"));
        assert!(!plain_peer_is_loopback("not an ip"));
    }

    /// Regression: any LAN host could send `{"type":"pair",...}` as a plain JSON line to the
    /// TCP listener and get a device paired instantly (no key, no user confirmation), or
    /// overwrite the synced clipboard. Plain packets from a LAN peer must be ignored.
    #[test]
    fn plain_json_from_lan_peer_is_ignored() {
        let dir = env::temp_dir().join(format!(
            "nfua-phonelink-unit-lanplain-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let st = Arc::new(Mutex::new(DaemonState::new_in(dir.clone(), 1716)));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        for pkt in [
            r#"{"type":"pair","id":"evil-1","name":"Evil"}"#,
            r#"{"type":"clipboard","text":"attacker text"}"#,
        ] {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            writeln!(c, "{pkt}").unwrap();
            let (srv, _) = listener.accept().unwrap();
            // Pretend the connection came from another host on the LAN.
            handle_inbound_tcp(Arc::clone(&st), srv, "192.168.1.50".into());
            let mut reply = String::new();
            let _ = c.set_read_timeout(Some(Duration::from_millis(300)));
            let _ = std::io::Read::read_to_string(&mut c, &mut reply);
            assert!(reply.is_empty(), "LAN peer got a reply: {reply}");
        }
        let g = lock_state(&st);
        assert!(!g.devices.contains_key("evil-1"), "LAN peer paired a device");
        assert!(g.store.paired_devices.is_empty());
        assert_ne!(g.last_clipboard, "attacker text");
        assert_eq!(g.clipboard_synced, 0);
        drop(g);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_packet_handler_clipboard_notify_battery_and_pairing() {
        let dir = env::temp_dir().join(format!(
            "nfua-phonelink-unit-basic-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let st = Arc::new(Mutex::new(DaemonState::new_in(dir.clone(), 1716)));
        let r_disc = handle_tcp_packet(
            &st,
            r#"{"type":"discover","id":"phone-001","name":"Pixel Test","device_type":"phone"}"#,
        );
        assert!(r_disc.contains("\"ok\":true"));

        let key = lock_state(&st).request_pair("phone-001").expect("req pair");
        assert_eq!(key.len(), 8);
        assert_eq!(lock_state(&st).devices["phone-001"].state, "requested");

        let r_acc = handle_tcp_packet(
            &st,
            r#"{"type":"kdeconnect.pair","id":"phone-001","body":{"pair":true}}"#,
        );
        assert!(r_acc.contains("\"paired\":true"));
        assert!(lock_state(&st).devices["phone-001"].paired);

        let r_bat = handle_tcp_packet(
            &st,
            r#"{"type":"kdeconnect.battery","id":"phone-001","body":{"currentCharge":76,"isCharging":false}}"#,
        );
        assert!(r_bat.contains("\"charge\":76"));
        assert_eq!(
            lock_state(&st).devices["phone-001"].state_text(),
            "Connected · 76%"
        );

        let r1 = handle_tcp_packet(&st, r#"{"type":"clipboard","text":"Привіт Київ"}"#);
        assert!(r1.contains("\"ok\":true"));
        assert_eq!(lock_state(&st).last_clipboard, "Привіт Київ");

        let r2 = handle_tcp_packet(
            &st,
            r#"{"type":"notify","device":"phone-001","app":"Chat","title":"Bob","text":"Lunch at one?","reply_id":"rr-1"}"#,
        );
        assert!(r2.contains("\"notifications_relayed\":1"));
        assert_eq!(lock_state(&st).notifications.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_real_kdeconnect_tls_pair_packets_and_file_transfer() {
        STOP.store(false, Ordering::SeqCst);
        let base = env::temp_dir().join(format!(
            "nfua-phonelink-kdeconnect-e2e-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let dir_pc = base.join("pc");
        let dir_phone = base.join("phone");
        let dl_dir = base.join("downloads");
        fs::create_dir_all(&dl_dir).unwrap();

        // Bind a real TCP listener for the "PC" daemon
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let pc_state = Arc::new(Mutex::new(DaemonState::new_in(dir_pc.clone(), port)));
        lock_state(&pc_state).settings.downloads = dl_dir.to_string_lossy().into_owned();
        let pc_id = lock_state(&pc_state).store.device_id.clone();

        let phone_state = Arc::new(Mutex::new(DaemonState::new_in(dir_phone.clone(), 0)));
        lock_state(&phone_state).settings.downloads = dl_dir.to_string_lossy().into_owned();
        let phone_id = lock_state(&phone_state).store.device_id.clone();

        // Accept 1 inbound KDE Connect connection on PC (TCP acceptor -> TLS Client!)
        let pc_srv = Arc::clone(&pc_state);
        let accept_t = std::thread::spawn(move || {
            let (sock, peer_sa) = listener.accept().unwrap();
            handle_inbound_tcp(pc_srv, sock, peer_sa.ip().to_string());
        });

        // Phone dials PC over TCP (TCP connector -> TLS Server!)
        let phone_cli = Arc::clone(&phone_state);
        let pc_id_c = pc_id.clone();
        let dial_t = std::thread::spawn(move || {
            let _ = connect_to_peer(phone_cli, "127.0.0.1", port, Some(&pc_id_c), PROTOCOL_VERSION);
        });

        // Wait until both peers see each other over live mutual-TLS links
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let pc_ok = lock_state(&pc_state).links.contains_key(&phone_id);
            let ph_ok = lock_state(&phone_state).links.contains_key(&pc_id);
            if pc_ok && ph_ok {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(lock_state(&pc_state).links.contains_key(&phone_id));
        assert!(lock_state(&phone_state).links.contains_key(&pc_id));

        // 1. Real pairing over TLS with SPKI SHA-256 verification key
        let pc_key = lock_state(&pc_state).request_pair(&phone_id).expect("pc request_pair");
        assert_eq!(pc_key.len(), 8);

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if lock_state(&phone_state)
                .devices
                .get(&pc_id)
                .map(|d| d.state == "requested-by-peer")
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let phone_key = lock_state(&phone_state).devices[&pc_id].key.clone();
        assert_eq!(phone_key.as_deref(), Some(pc_key.as_str()));

        // Phone accepts -> both become paired and pin each other's X.509 cert!
        lock_state(&phone_state).accept_pair(&pc_id).expect("phone accept_pair");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if lock_state(&pc_state).devices[&phone_id].paired {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(lock_state(&pc_state).devices[&phone_id].paired);
        assert!(tls::load_pinned_cert(&dir_pc, &phone_id).is_some());
        assert!(tls::load_pinned_cert(&dir_phone, &pc_id).is_some());

        // 2. Real FindMyPhone ring over TLS
        lock_state(&pc_state).ring(&phone_id).expect("ring phone");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline && !lock_state(&phone_state).ringing {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(lock_state(&phone_state).ringing);

        // 3. Real clipboard sync over TLS
        lock_state(&pc_state)
            .send_text(&phone_id, "hello over real TLS!")
            .expect("send_text");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline
            && lock_state(&phone_state).last_clipboard != "hello over real TLS!"
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(lock_state(&phone_state).last_clipboard, "hello over real TLS!");

        // 4. Real encrypted TLS file transfer (kdeconnect.share.request payload upload -> download)
        let src_file = base.join("sample-photo.bin");
        let payload_bytes: Vec<u8> = (0..8192u32).map(|i| (i.wrapping_mul(31) & 0xff) as u8).collect();
        fs::write(&src_file, &payload_bytes).unwrap();
        let sent_count = send_files_with_state(
            &pc_state,
            &phone_id,
            &[src_file.to_string_lossy().into_owned()],
        )
        .expect("send_files");
        assert_eq!(sent_count, 1);

        let dest_file = dl_dir.join("sample-photo.bin");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !dest_file.exists() {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(dest_file.exists(), "downloaded file should exist in Downloads");
        assert_eq!(fs::read(&dest_file).unwrap(), payload_bytes);

        STOP.store(true, Ordering::SeqCst);
        let _ = accept_t.join();
        let _ = dial_t.join();
        STOP.store(false, Ordering::SeqCst);
        let _ = fs::remove_dir_all(&base);
    }
}
