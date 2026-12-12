//! Core data models, settings, persistent store, safety gate, and protocol helpers
//! for NFUA Phone Link (`nfua-phonelink-rs`).

use std::collections::HashMap;
use std::env;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

pub const APP: &str = "phonelink";
pub const COMMAND: &str = "nfua-phonelink";
pub const DISPLAY_NAME: &str = "Phone Link";
pub const VERSION: &str = "0.1.0";

pub const BUS_NAME: &str = "io.github.nfuaos.PhoneLink1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/PhoneLink1";
pub const LEGACY_BUS_NAME: &str = "io.github.nfuaos.PhoneLink";
pub const LEGACY_OBJ_PATH: &str = "/io/github/nfuaos/PhoneLink";

// Interop identifiers for the open-source mobile companion protocol (protocol v8).
pub const PHONE_APP_NAME: &str = "KDE Connect";
pub const PHONE_APP_STORES: &[&str] = &["F-Droid", "Google Play", "App Store"];
pub const SECRET_CLIPBOARD_TARGET: &str = "x-kde-passwordManagerHint";

pub const PROTOCOL_VERSION: i64 = 8;
pub const T_IDENTITY: &str = "kdeconnect.identity";
pub const T_PAIR: &str = "kdeconnect.pair";
pub const T_PING: &str = "kdeconnect.ping";
pub const T_BATTERY: &str = "kdeconnect.battery";
pub const T_CLIPBOARD: &str = "kdeconnect.clipboard";
pub const T_CLIPBOARD_CONNECT: &str = "kdeconnect.clipboard.connect";
pub const T_FINDMYPHONE: &str = "kdeconnect.findmyphone.request";
pub const T_NOTIFICATION: &str = "kdeconnect.notification";
pub const T_NOTIFICATION_REPLY: &str = "kdeconnect.notification.reply";
pub const T_SHARE: &str = "kdeconnect.share.request";

pub const DEFAULT_TCP_PORT: u16 = 1716;
pub const UDP_DISCOVERY_PORT: u16 = 1716;
pub const MAX_ADDRESSES: usize = 16;
pub const MAX_NAME_CHARS: usize = 32;
pub const MAX_CLIPBOARD_CHARS: usize = 4096;
pub const MAX_REPLY_CHARS: usize = 4096;

pub const AGENT_GATE_MSG: &str =
    "Started from an automation session: Phone Link only looks here. To pair or send, open it yourself.";

/// Option metadata matching `window.py::OPTION_TEXTS` 1:1.
pub const OPTION_ITEMS: &[(&str, &str)] = &[
    ("notifications", "Show the phone's notifications on this PC"),
    ("dismiss_on_phone", "Dismissing a notification here dismisses it on the phone too"),
    ("files", "Receive files from the phone"),
    ("open_links", "Open links from the phone at once"),
    ("clipboard_from_phone", "Copy text from the phone's clipboard to this PC"),
    ("clipboard_to_phone", "Send text copied on this PC to the phone (never a password manager's secrets)"),
    ("battery_low", "Tell me when the phone's battery runs low"),
];

pub fn config_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("nfua").join(APP)
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn config_path() -> PathBuf {
    // Keep config.json compat for CLI --get/--set while syncing with settings.json.
    settings_path()
}

pub fn daemon_socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_PHONELINK_SERVER") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}.sock"))
            };
        }
    }
    ipc::socket_path(COMMAND, false)
}

pub fn ui_socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_PHONELINK_UI_SERVER") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}.sock"))
            };
        }
    }
    ipc::socket_path("nfua-phonelink-ui", false)
}

/// Environment keys that carry the notification into the `--reply` window (kept off argv).
pub const REPLY_ENV_APP: &str = "NFUA_PHONELINK_REPLY_APP";
pub const REPLY_ENV_TITLE: &str = "NFUA_PHONELINK_REPLY_TITLE";
pub const REPLY_ENV_TEXT: &str = "NFUA_PHONELINK_REPLY_TEXT";

static REPLY_ENV_CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();

fn reply_cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    REPLY_ENV_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Inject a reply value into the thread-safe side-channel without touching process `environ`.
#[allow(dead_code)]
pub fn set_reply_value(key: &str, value: String) {
    let mut g = reply_cache().lock().unwrap_or_else(|e| e.into_inner());
    g.insert(key.to_string(), Some(value));
}

/// Read and consume one reply value via a thread-safe side-channel (never calls `env::remove_var`).
pub fn take_reply_env(key: &str) -> Option<String> {
    let mut g = reply_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = g.get_mut(key) {
        return slot.take();
    }
    let v = env::var(key).ok();
    g.insert(key.to_string(), None);
    v
}

pub fn in_test_harness() -> bool {
    for k in [
        "NFUA_HIDDEN_DISPLAY",
        "NFUA_HARNESS",
        "NFUA_COMMON_RESTART_TEST",
        "NFUA_PHONELINK_TEST",
    ] {
        if env::var(k).map(|v| !v.is_empty()).unwrap_or(false) {
            return true;
        }
    }
    false
}

/// Automation / read-only safety gate mirroring `nfua_phonelink/safety.py`.
///
/// Returns `None` when mutations are permitted, or `Some(reason)` when read-only.
pub fn safety_gate() -> Option<String> {
    if env::var("NFUA_PHONELINK_ALLOW_WRITE").as_deref() == Ok("1") && in_test_harness() {
        // Explicit test override for interactive XTest suites running under an agent parent.
        if env::var("NFUA_PHONELINK_READONLY")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        {
            return Some(
                i18n::tr("Read-only mode ($NFUA_PHONELINK_READONLY): nothing is changed.")
                    .into(),
            );
        }
        return None;
    }
    for (k, v) in env::vars() {
        if v.is_empty() {
            continue;
        }
        if nfua_common_rs::agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes()) {
            return Some(i18n::tr(AGENT_GATE_MSG).into());
        }
    }
    if env::var("NFUA_PHONELINK_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some(
            i18n::tr("Read-only mode ($NFUA_PHONELINK_READONLY): nothing is changed.").into(),
        );
    }
    None
}

pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "enabled",
        KeySpec::bool(true, i18n::tr("Enable local Phone Link daemon")),
    );
    t.insert(
        "notifications",
        KeySpec::bool(true, i18n::tr("Show the phone's notifications on this PC")),
    );
    t.insert(
        "dismiss_on_phone",
        KeySpec::bool(
            true,
            i18n::tr("Dismissing a notification here dismisses it on the phone too"),
        ),
    );
    t.insert("files", KeySpec::bool(true, i18n::tr("Receive files from the phone")));
    t.insert(
        "open_links",
        KeySpec::bool(true, i18n::tr("Open links from the phone at once")),
    );
    t.insert(
        "clipboard_from_phone",
        KeySpec::bool(
            true,
            i18n::tr("Copy text from the phone's clipboard to this PC"),
        ),
    );
    t.insert(
        "clipboard_to_phone",
        KeySpec::bool(true, i18n::tr("Send text copied on this PC to the phone")),
    );
    t.insert(
        "clipboard_sync",
        KeySpec::bool(true, i18n::tr("Sync clipboard text with paired devices")),
    );
    t.insert(
        "notifications_sync",
        KeySpec::bool(true, i18n::tr("Relay phone notifications to desktop")),
    );
    t.insert(
        "battery_low",
        KeySpec::bool(true, i18n::tr("Tell me when the phone's battery runs low")),
    );
    t.insert(
        "ring_seconds",
        KeySpec::int(
            60,
            5,
            600,
            i18n::tr("How long this PC rings when the phone looks for it"),
        ),
    );
    t.insert(
        "downloads",
        KeySpec::text(
            "",
            512,
            true,
            i18n::tr("Folder for received files (empty = Downloads)"),
        ),
    );
    t.insert(
        "port",
        KeySpec::int(1716, 1024, 65535, i18n::tr("Local pairing/sync TCP port")),
    );
    t
}

/// Filter a device name according to protocol rules (max 32 chars, no punctuation/control/bidi).
pub fn filter_name(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let forbidden = matches!(
            ch,
            '"' | '\'' | ',' | ';' | ':' | '.' | '!' | '?' | '(' | ')' | '[' | ']' | '<' | '>'
        ) || ch.is_control()
            || ('\u{200B}'..='\u{200F}').contains(&ch)
            || ('\u{2028}'..='\u{202E}').contains(&ch)
            || ('\u{2066}'..='\u{2069}').contains(&ch);
        if !forbidden {
            cleaned.push(ch);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_NAME_CHARS).collect::<String>().trim().to_string()
}

pub fn normalize_device_type(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "smartphone" | "phone" => "phone".into(),
        "tablet" => "tablet".into(),
        "laptop" => "laptop".into(),
        "tv" => "tv".into(),
        _ => "desktop".into(),
    }
}

/// Check whether an IP address is on a local network (RFC 1918, link-local, ULA).
pub fn address_allowed(addr: &str, allow_loopback: bool) -> bool {
    let bare = addr.split('%').next().unwrap_or("").trim();
    let Ok(ip) = bare.parse::<IpAddr>() else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                return allow_loopback;
            }
            let o = v4.octets();
            o[0] == 10
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 169 && o[1] == 254)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return address_allowed(&v4.to_string(), allow_loopback);
            }
            if v6.is_loopback() {
                return allow_loopback;
            }
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

pub fn default_pc_name() -> String {
    if let Ok(h) = fs::read_to_string("/etc/hostname") {
        let f = filter_name(h.trim());
        if !f.is_empty() {
            return f;
        }
    }
    if let Ok(h) = env::var("HOSTNAME") {
        let f = filter_name(&h);
        if !f.is_empty() {
            return f;
        }
    }
    "NFUA PC".into()
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Generate a DNS-safe 32-hex-digit device ID (no underscores, iOS SNI safe).
pub fn new_device_id() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let ok = fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !ok {
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id() as u128;
        let mix = t ^ (pid << 64) ^ 0x9e37_79b9_7f4a_7c15_u128;
        bytes.copy_from_slice(&mix.to_le_bytes());
    }
    // UUID v4 version & variant bits
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut hex = String::with_capacity(32);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

pub fn valid_device_id(s: &str) -> bool {
    let len = s.len();
    (32..=38).contains(&len)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Pure-Rust SHA-256 (FIPS 180-4) for fingerprints & 8-character pairing keys.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn format_fingerprint(digest: &[u8; 32]) -> String {
    digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Compute 8-character uppercase hex verification key matching protocol v8 ordering
/// (lexicographically larger key bytes first, followed by ASCII decimal timestamp).
pub fn pairing_verification_key(key_a: &[u8], key_b: &[u8], timestamp: u64) -> String {
    let mut buf = Vec::with_capacity(key_a.len() + key_b.len() + 24);
    if key_a >= key_b {
        buf.extend_from_slice(key_a);
        buf.extend_from_slice(key_b);
    } else {
        buf.extend_from_slice(key_b);
        buf.extend_from_slice(key_a);
    }
    buf.extend_from_slice(timestamp.to_string().as_bytes());
    let digest = sha256(&buf);
    format!(
        "{:02X}{:02X}{:02X}{:02X}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneSettings {
    pub notifications: bool,
    pub dismiss_on_phone: bool,
    pub files: bool,
    pub open_links: bool,
    pub clipboard_from_phone: bool,
    pub clipboard_to_phone: bool,
    pub battery_low: bool,
    pub ring_seconds: u32,
    pub downloads: String,
    pub addresses: Vec<String>,
    pub port: u16,
}

impl Default for PhoneSettings {
    fn default() -> Self {
        Self {
            notifications: true,
            dismiss_on_phone: true,
            files: true,
            open_links: true,
            clipboard_from_phone: true,
            clipboard_to_phone: true,
            battery_low: true,
            ring_seconds: 60,
            downloads: String::new(),
            addresses: Vec::new(),
            port: DEFAULT_TCP_PORT,
        }
    }
}

impl PhoneSettings {
    pub fn load_from(path: &Path) -> Self {
        let map = config::read(path);
        Self::from_json_map(&map)
    }

    pub fn from_json_map(map: &Map<String, Value>) -> Self {
        let mut s = Self::default();
        if let Some(b) = map.get("notifications").and_then(Value::as_bool) {
            s.notifications = b;
        } else if let Some(b) = map.get("notifications_sync").and_then(Value::as_bool) {
            s.notifications = b;
        }
        if let Some(b) = map.get("dismiss_on_phone").and_then(Value::as_bool) {
            s.dismiss_on_phone = b;
        }
        if let Some(b) = map.get("files").and_then(Value::as_bool) {
            s.files = b;
        }
        if let Some(b) = map.get("open_links").and_then(Value::as_bool) {
            s.open_links = b;
        }
        if let Some(b) = map.get("clipboard_from_phone").and_then(Value::as_bool) {
            s.clipboard_from_phone = b;
        } else if let Some(b) = map.get("clipboard_sync").and_then(Value::as_bool) {
            s.clipboard_from_phone = b;
        }
        if let Some(b) = map.get("clipboard_to_phone").and_then(Value::as_bool) {
            s.clipboard_to_phone = b;
        } else if let Some(b) = map.get("clipboard_sync").and_then(Value::as_bool) {
            s.clipboard_to_phone = b;
        }
        if let Some(b) = map.get("battery_low").and_then(Value::as_bool) {
            s.battery_low = b;
        }
        if let Some(n) = map.get("ring_seconds").and_then(Value::as_u64) {
            s.ring_seconds = (n as u32).clamp(5, 600);
        }
        if let Some(d) = map.get("downloads").and_then(Value::as_str) {
            s.downloads = d.to_string();
        }
        if let Some(arr) = map.get("addresses").and_then(Value::as_array) {
            let allow_lo = in_test_harness();
            let mut out = Vec::new();
            for item in arr {
                if let Some(addr) = item.as_str() {
                    let trimmed = addr.trim();
                    if !trimmed.is_empty()
                        && address_allowed(trimmed, allow_lo)
                        && !out.iter().any(|x: &String| x == trimmed)
                    {
                        out.push(trimmed.to_string());
                    }
                }
            }
            out.truncate(MAX_ADDRESSES);
            s.addresses = out;
        }
        if let Some(p) = map.get("port").and_then(Value::as_u64) {
            if (1024..=65535).contains(&p) {
                s.port = p as u16;
            }
        }
        s
    }

    pub fn to_json_value(&self) -> Value {
        json!({
            "notifications": self.notifications,
            "dismiss_on_phone": self.dismiss_on_phone,
            "files": self.files,
            "open_links": self.open_links,
            "clipboard_from_phone": self.clipboard_from_phone,
            "clipboard_to_phone": self.clipboard_to_phone,
            "battery_low": self.battery_low,
            "ring_seconds": self.ring_seconds,
            "downloads": self.downloads,
            "addresses": self.addresses,
        })
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match key {
            "notifications" | "notifications_sync" => Some(self.notifications),
            "dismiss_on_phone" => Some(self.dismiss_on_phone),
            "files" => Some(self.files),
            "open_links" => Some(self.open_links),
            "clipboard_from_phone" => Some(self.clipboard_from_phone),
            "clipboard_to_phone" => Some(self.clipboard_to_phone),
            "clipboard_sync" => Some(self.clipboard_from_phone && self.clipboard_to_phone),
            "battery_low" => Some(self.battery_low),
            _ => None,
        }
    }

    pub fn set_value(&mut self, key: &str, val: &Value) -> Result<(), String> {
        match key {
            "notifications" | "notifications_sync" => {
                self.notifications = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
            }
            "dismiss_on_phone" => {
                self.dismiss_on_phone = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
            }
            "files" => {
                self.files = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
            }
            "open_links" => {
                self.open_links = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
            }
            "clipboard_from_phone" => {
                self.clipboard_from_phone = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
            }
            "clipboard_to_phone" => {
                self.clipboard_to_phone = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
            }
            "clipboard_sync" => {
                let b = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
                self.clipboard_from_phone = b;
                self.clipboard_to_phone = b;
            }
            "battery_low" => {
                self.battery_low = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
            }
            "ring_seconds" => {
                let n = val.as_u64().ok_or_else(|| format!("invalid int for {key}"))?;
                self.ring_seconds = (n as u32).clamp(5, 600);
            }
            "downloads" => {
                self.downloads = val
                    .as_str()
                    .ok_or_else(|| format!("invalid string for {key}"))?
                    .to_string();
            }
            "addresses" => {
                let arr = val
                    .as_array()
                    .ok_or_else(|| format!("invalid array for {key}"))?;
                let allow_lo = in_test_harness();
                let mut out = Vec::new();
                for item in arr {
                    if let Some(s) = item.as_str() {
                        let trimmed = s.trim();
                        if !trimmed.is_empty()
                            && address_allowed(trimmed, allow_lo)
                            && !out.iter().any(|x: &String| x == trimmed)
                        {
                            out.push(trimmed.to_string());
                        }
                    }
                }
                out.truncate(MAX_ADDRESSES);
                self.addresses = out;
            }
            "port" => {
                let p = val.as_u64().ok_or_else(|| format!("invalid port for {key}"))?;
                if !(1024..=65535).contains(&p) {
                    return Err("port out of range".into());
                }
                self.port = p as u16;
            }
            "enabled" => {
                let _ = val.as_bool().ok_or_else(|| format!("invalid bool for {key}"))?;
            }
            _ => return Err(format!("unknown option: {key}")),
        }
        Ok(())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let def = Self::default();
        let mut obj = Map::new();
        if self.notifications != def.notifications {
            obj.insert("notifications".into(), Value::Bool(self.notifications));
        }
        if self.dismiss_on_phone != def.dismiss_on_phone {
            obj.insert("dismiss_on_phone".into(), Value::Bool(self.dismiss_on_phone));
        }
        if self.files != def.files {
            obj.insert("files".into(), Value::Bool(self.files));
        }
        if self.open_links != def.open_links {
            obj.insert("open_links".into(), Value::Bool(self.open_links));
        }
        if self.clipboard_from_phone != def.clipboard_from_phone {
            obj.insert(
                "clipboard_from_phone".into(),
                Value::Bool(self.clipboard_from_phone),
            );
        }
        if self.clipboard_to_phone != def.clipboard_to_phone {
            obj.insert(
                "clipboard_to_phone".into(),
                Value::Bool(self.clipboard_to_phone),
            );
        }
        if self.battery_low != def.battery_low {
            obj.insert("battery_low".into(), Value::Bool(self.battery_low));
        }
        if self.ring_seconds != def.ring_seconds {
            obj.insert("ring_seconds".into(), json!(self.ring_seconds));
        }
        if self.downloads != def.downloads {
            obj.insert("downloads".into(), Value::String(self.downloads.clone()));
        }
        if self.addresses != def.addresses {
            obj.insert("addresses".into(), json!(self.addresses));
        }
        if self.port != def.port {
            obj.insert("port".into(), json!(self.port));
        }
        config::atomic_write_json(path, &obj).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatteryState {
    pub charge: i32,
    pub charging: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub device_type: String,
    pub paired: bool,
    pub reachable: bool,
    /// `"unpaired"`, `"requested"`, `"requested-by-peer"`, `"paired"`
    pub state: String,
    pub key: Option<String>,
    pub battery: Option<BatteryState>,
    pub incoming: Vec<String>,
    pub address: Option<String>,
    pub protocol: i64,
    pub paired_since: u64,
}

impl DeviceInfo {
    pub fn default_capabilities() -> Vec<String> {
        vec![
            T_BATTERY.into(),
            T_CLIPBOARD.into(),
            T_FINDMYPHONE.into(),
            T_NOTIFICATION.into(),
            T_NOTIFICATION_REPLY.into(),
            T_PING.into(),
            T_SHARE.into(),
        ]
    }

    pub fn can_share(&self) -> bool {
        self.incoming.is_empty() || self.incoming.iter().any(|c| c == T_SHARE)
    }

    pub fn can_ring(&self) -> bool {
        self.incoming.is_empty() || self.incoming.iter().any(|c| c == T_FINDMYPHONE)
    }

    #[allow(dead_code)]
    pub fn state_text(&self) -> String {
        match self.state.as_str() {
            "requested" => return "Pairing...".into(),
            "requested-by-peer" => return "Wants to pair".into(),
            _ => {}
        }
        if !self.paired {
            return "Not paired".into();
        }
        if !self.reachable {
            return "Not connected".into();
        }
        let mut text = String::from("Connected");
        if let Some(ref b) = self.battery {
            if b.charge >= 0 {
                text.push_str(&format!(" · {}%", b.charge));
                if b.charging {
                    text.push_str(" (charging)");
                }
            }
        }
        text
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), Value::String(self.id.clone()));
        m.insert("name".into(), Value::String(self.name.clone()));
        m.insert("type".into(), Value::String(self.device_type.clone()));
        m.insert("paired".into(), Value::Bool(self.paired));
        m.insert("reachable".into(), Value::Bool(self.reachable));
        m.insert("state".into(), Value::String(self.state.clone()));
        if let Some(ref k) = self.key {
            m.insert("key".into(), Value::String(k.clone()));
        }
        if let Some(ref b) = self.battery {
            m.insert(
                "battery".into(),
                json!({
                    "charge": b.charge,
                    "charging": b.charging,
                }),
            );
        }
        m.insert("incoming".into(), json!(self.incoming));
        if let Some(ref a) = self.address {
            m.insert("address".into(), Value::String(a.clone()));
        } else {
            m.insert("address".into(), Value::Null);
        }
        m.insert("protocol".into(), json!(self.protocol));
        m.insert("paired_since".into(), json!(self.paired_since));
        Value::Object(m)
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let id = v.get("id").and_then(Value::as_str)?.trim().to_string();
        if id.is_empty() {
            return None;
        }
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.chars().take(8).collect());
        let device_type = normalize_device_type(
            v.get("type").and_then(Value::as_str).unwrap_or("phone"),
        );
        let paired = v.get("paired").and_then(Value::as_bool).unwrap_or(false);
        let reachable = v.get("reachable").and_then(Value::as_bool).unwrap_or(false);
        let state = v
            .get("state")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| if paired { "paired".into() } else { "unpaired".into() });
        let key = v
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let battery = v.get("battery").and_then(Value::as_object).and_then(|b| {
            let charge = b.get("charge").and_then(Value::as_i64)? as i32;
            let charging = b.get("charging").and_then(Value::as_bool).unwrap_or(false);
            Some(BatteryState { charge, charging })
        });
        let incoming = v
            .get("incoming")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(ToString::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(Self::default_capabilities);
        let address = v
            .get("address")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let protocol = v
            .get("protocol")
            .and_then(Value::as_i64)
            .unwrap_or(PROTOCOL_VERSION);
        let paired_since = v
            .get("paired_since")
            .or_else(|| v.get("paired"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Some(Self {
            id,
            name,
            device_type,
            paired,
            reachable,
            state,
            key,
            battery,
            incoming,
            address,
            protocol,
            paired_since,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferInfo {
    pub tag: String,
    pub device_id: String,
    pub direction: String, // "out" or "in"
    pub name: String,
    pub total: u64,
    pub done: u64,
    pub ok: Option<bool>,
    pub why: String,
}

impl TransferInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "tag": self.tag,
            "device": self.device_id,
            "direction": self.direction,
            "name": self.name,
            "total": self.total,
            "done": self.done,
            "ok": self.ok,
            "why": self.why,
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let tag = v.get("tag").and_then(Value::as_str)?.to_string();
        if tag.is_empty() {
            return None;
        }
        Some(Self {
            tag,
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
            name: v
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            total: v.get("total").and_then(Value::as_u64).unwrap_or(1).max(1),
            done: v.get("done").and_then(Value::as_u64).unwrap_or(0),
            ok: v.get("ok").and_then(Value::as_bool),
            why: v
                .get("why")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }

    #[allow(dead_code)]
    pub fn label_text(&self) -> String {
        let arrow = if self.direction == "out" { "→" } else { "←" };
        match self.ok {
            Some(true) => {
                let verb = if self.direction == "out" {
                    "sent"
                } else {
                    "received"
                };
                format!("{arrow} {} — {verb}", self.name)
            }
            Some(false) => {
                let why = if self.why.is_empty() {
                    "failed"
                } else {
                    &self.why
                };
                format!("{arrow} {} — {why}", self.name)
            }
            None => format!("{arrow} {} — {}", self.name, fmt_size(self.total)),
        }
    }

    pub fn progress_fraction(&self) -> f32 {
        if self.ok == Some(true) {
            return 1.0;
        }
        let tot = self.total.max(1) as f32;
        (self.done as f32 / tot).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationItem {
    pub id: String,
    pub device_id: String,
    pub app: String,
    pub title: String,
    pub text: String,
    pub reply_id: Option<String>,
    pub timestamp: u64,
}

impl NotificationItem {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "device": self.device_id,
            "app": self.app,
            "title": self.title,
            "text": self.text,
            "reply_id": self.reply_id,
            "timestamp": self.timestamp,
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let id = v.get("id").and_then(Value::as_str)?.to_string();
        if id.is_empty() {
            return None;
        }
        Some(Self {
            id,
            device_id: v
                .get("device")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            app: v
                .get("app")
                .and_then(Value::as_str)
                .unwrap_or("Phone")
                .to_string(),
            title: v
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            text: v
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            reply_id: v
                .get("reply_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            timestamp: v.get("timestamp").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct StatusSnapshot {
    pub running: bool,
    pub device_id: String,
    pub pc_name: String,
    pub fingerprint: String,
    pub devices: Vec<DeviceInfo>,
    pub transfers: Vec<TransferInfo>,
    pub notifications: Vec<NotificationItem>,
    pub settings: PhoneSettings,
    pub ringing: bool,
    pub listen_port: u16,
    pub notifications_relayed: u64,
    pub clipboard_synced: u64,
}

impl StatusSnapshot {
    pub fn from_json(v: &Value) -> Self {
        let mut pc_name = v
            .get("name")
            .or_else(|| v.get("identity").and_then(|i| i.get("name")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if pc_name == DISPLAY_NAME {
            if let Some(n) = v
                .get("identity")
                .and_then(|i| i.get("name"))
                .and_then(Value::as_str)
            {
                pc_name = n.to_string();
            }
        }
        let devices = v
            .get("devices")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(DeviceInfo::from_json).collect())
            .unwrap_or_default();
        let transfers = v
            .get("transfers")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(TransferInfo::from_json).collect())
            .unwrap_or_default();
        let notifications = v
            .get("notifications")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(NotificationItem::from_json).collect())
            .unwrap_or_default();
        let settings = v
            .get("settings")
            .and_then(Value::as_object)
            .map(PhoneSettings::from_json_map)
            .unwrap_or_default();
        Self {
            running: v.get("running").and_then(Value::as_bool).unwrap_or(true),
            device_id: v
                .get("id")
                .or_else(|| v.get("identity").and_then(|i| i.get("id")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            pc_name,
            fingerprint: v
                .get("fingerprint")
                .or_else(|| v.get("identity").and_then(|i| i.get("fingerprint")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            devices,
            transfers,
            notifications,
            settings,
            ringing: v.get("ringing").and_then(Value::as_bool).unwrap_or(false),
            listen_port: v.get("listen_port").and_then(Value::as_u64).unwrap_or(0) as u16,
            notifications_relayed: v
                .get("notifications_relayed")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            clipboard_synced: v
                .get("clipboard_synced")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        }
    }

    pub fn sorted_devices(&self) -> Vec<DeviceInfo> {
        let mut devs = self.devices.clone();
        devs.sort_by(|a, b| {
            (!a.paired)
                .cmp(&(!b.paired))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        devs
    }

    pub fn device(&self, id: &str) -> Option<&DeviceInfo> {
        self.devices.iter().find(|d| d.id == id)
    }
}

/// Persistent identity + paired devices store mirroring `~/.config/nfua/phonelink/`.
#[derive(Debug, Clone)]
pub struct IdentityStore {
    pub folder: PathBuf,
    pub device_id: String,
    pub name: String,
    pub fingerprint: String,
    pub paired_devices: HashMap<String, DeviceInfo>,
}

impl IdentityStore {
    pub fn load(folder: PathBuf, create: bool) -> Option<Self> {
        if !create && !folder.is_dir() {
            return None;
        }
        if create {
            let _ = fs::create_dir_all(&folder);
        }
        let ident_path = folder.join("identity.json");
        let ident = config::read(&ident_path);
        let mut dev_id = ident
            .get("deviceId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut name = ident
            .get("name")
            .and_then(Value::as_str)
            .map(filter_name)
            .unwrap_or_default();
        let mut changed = false;

        if !valid_device_id(&dev_id) {
            if !create {
                return None;
            }
            dev_id = new_device_id();
            changed = true;
        }
        if name.is_empty() {
            name = default_pc_name();
            changed = true;
        }
        if changed && create {
            let mut obj = Map::new();
            obj.insert("deviceId".into(), Value::String(dev_id.clone()));
            obj.insert("name".into(), Value::String(name.clone()));
            let _ = config::atomic_write_json(&ident_path, &obj);
        }

        // Compute deterministic SHA-256 fingerprint from certificate.pem if present, else device_id.
        let cert_path = folder.join("certificate.pem");
        let fp_bytes = fs::read(&cert_path).unwrap_or_else(|_| dev_id.as_bytes().to_vec());
        let fingerprint = format_fingerprint(&sha256(&fp_bytes));

        let mut paired_devices = HashMap::new();
        let devs_raw = config::read(&folder.join("devices.json"));
        if let Some(devs_obj) = devs_raw.get("devices").and_then(Value::as_object) {
            for (id, entry) in devs_obj {
                if entry.get("paired").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                let dname = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(filter_name)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| id.chars().take(8).collect());
                let dtype = normalize_device_type(
                    entry.get("type").and_then(Value::as_str).unwrap_or("phone"),
                );
                let protocol = entry
                    .get("protocol")
                    .and_then(Value::as_i64)
                    .unwrap_or(PROTOCOL_VERSION);
                let address = entry
                    .get("address")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let paired_since = entry
                    .get("paired")
                    .or_else(|| entry.get("paired_since"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                paired_devices.insert(
                    id.clone(),
                    DeviceInfo {
                        id: id.clone(),
                        name: dname,
                        device_type: dtype,
                        paired: true,
                        reachable: false,
                        state: "paired".into(),
                        key: None,
                        battery: None,
                        incoming: DeviceInfo::default_capabilities(),
                        address,
                        protocol,
                        paired_since,
                    },
                );
            }
        } else if let Some(devs_arr) = devs_raw.get("devices").and_then(Value::as_array) {
            for entry in devs_arr {
                if let Some(mut dev) = DeviceInfo::from_json(entry) {
                    if dev.paired {
                        dev.state = "paired".into();
                        dev.reachable = false;
                        paired_devices.insert(dev.id.clone(), dev);
                    }
                }
            }
        }

        Some(Self {
            folder,
            device_id: dev_id,
            name,
            fingerprint,
            paired_devices,
        })
    }

    pub fn save_identity(&self) -> Result<(), String> {
        let mut obj = Map::new();
        obj.insert("deviceId".into(), Value::String(self.device_id.clone()));
        obj.insert("name".into(), Value::String(self.name.clone()));
        config::atomic_write_json(&self.folder.join("identity.json"), &obj)
            .map_err(|e| e.to_string())
    }

    pub fn save_devices(&self) -> Result<(), String> {
        let mut devs_map = Map::new();
        for (id, d) in &self.paired_devices {
            if !d.paired {
                continue;
            }
            devs_map.insert(
                id.clone(),
                json!({
                    "name": d.name,
                    "type": d.device_type,
                    "protocol": d.protocol,
                    "address": d.address,
                    "paired": d.paired_since,
                }),
            );
        }
        let mut root = Map::new();
        root.insert("version".into(), json!(1));
        root.insert("devices".into(), Value::Object(devs_map));
        config::atomic_write_json(&self.folder.join("devices.json"), &root)
            .map_err(|e| e.to_string())
    }

    pub fn set_name(&mut self, new_name: &str) -> Result<String, String> {
        let clean = filter_name(new_name);
        if clean.is_empty() {
            return Err("empty name".into());
        }
        self.name = clean.clone();
        self.save_identity()?;
        Ok(clean)
    }
}

pub fn fmt_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn paired_count_on_disk(folder: &Path) -> Option<usize> {
    let path = folder.join("devices.json");
    if !path.exists() {
        return Some(0);
    }
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    if let Some(obj) = val.get("devices").and_then(Value::as_object) {
        return Some(obj.values().filter(|v| v.is_object()).count());
    }
    if let Some(arr) = val.get("devices").and_then(Value::as_array) {
        return Some(
            arr.iter()
                .filter(|v| v.get("paired").and_then(Value::as_bool).unwrap_or(true))
                .count(),
        );
    }
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filter_name_and_device_type() {
        assert_eq!(filter_name("  My \"Phone\"!  "), "My Phone");
        assert_eq!(filter_name(&"A".repeat(50)).len(), 32);
        assert_eq!(normalize_device_type("smartphone"), "phone");
        assert_eq!(normalize_device_type("tablet"), "tablet");
        assert_eq!(normalize_device_type("unknown"), "desktop");
    }

    #[test]
    fn test_address_allowed_lan_only() {
        assert!(address_allowed("192.168.1.42", false));
        assert!(address_allowed("10.0.0.5", false));
        assert!(address_allowed("172.16.4.9", false));
        assert!(address_allowed("169.254.1.2", false));
        assert!(address_allowed("fe80::1%eth0", false));
        assert!(address_allowed("fd00::1234", false));
        assert!(!address_allowed("8.8.8.8", false));
        assert!(!address_allowed("127.0.0.1", false));
        assert!(address_allowed("127.0.0.1", true));
        assert!(!address_allowed("not-an-ip", true));
    }

    #[test]
    fn test_sha256_and_pairing_key_symmetric() {
        // FIPS 180-4 empty vector
        let empty = sha256(b"");
        assert_eq!(
            format!("{:02x}{:02x}{:02x}{:02x}", empty[0], empty[1], empty[2], empty[3]),
            "e3b0c442"
        );
        let k1 = pairing_verification_key(b"cert-alpha", b"cert-beta", 1700000000);
        let k2 = pairing_verification_key(b"cert-beta", b"cert-alpha", 1700000000);
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 8);
    }

    #[test]
    fn test_state_text_matches_python() {
        let mut d = DeviceInfo {
            id: "dev1".into(),
            name: "Pixel Test".into(),
            device_type: "phone".into(),
            paired: true,
            reachable: true,
            state: "paired".into(),
            key: None,
            battery: Some(BatteryState {
                charge: 76,
                charging: false,
            }),
            incoming: DeviceInfo::default_capabilities(),
            address: None,
            protocol: 8,
            paired_since: 0,
        };
        assert_eq!(d.state_text(), "Connected · 76%");
        d.battery = Some(BatteryState {
            charge: 88,
            charging: true,
        });
        assert_eq!(d.state_text(), "Connected · 88% (charging)");
        d.reachable = false;
        assert_eq!(d.state_text(), "Not connected");
        d.paired = false;
        d.state = "unpaired".into();
        assert_eq!(d.state_text(), "Not paired");
        d.state = "requested".into();
        assert_eq!(d.state_text(), "Pairing...");
        d.state = "requested-by-peer".into();
        assert_eq!(d.state_text(), "Wants to pair");
    }

    #[test]
    fn test_settings_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("nfua-pl-set-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        let p = tmp.join("settings.json");
        let s = PhoneSettings {
            open_links: false,
            downloads: "/tmp/rx".into(),
            ring_seconds: 30,
            ..PhoneSettings::default()
        };
        s.save_to(&p).expect("save");
        let loaded = PhoneSettings::load_from(&p);
        assert!(!loaded.open_links);
        assert_eq!(loaded.downloads, "/tmp/rx");
        assert_eq!(loaded.ring_seconds, 30);
        assert!(loaded.notifications);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_take_reply_env_thread_safe_side_channel() {
        let key = "NFUA_PHONELINK_TEST_REPLY_SIDE_CHANNEL";
        set_reply_value(key, "Secret code 9999".to_string());
        assert_eq!(take_reply_env(key).as_deref(), Some("Secret code 9999"));
        assert_eq!(take_reply_env(key), None, "second take must consume once");
    }
}
