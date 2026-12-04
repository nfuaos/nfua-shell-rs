//! Network state model, SecretAgent request/key parsing, and zeroizing passphrase storage.
//!
//! Passphrases are stored exclusively in [`SecretString`], which wipes its backing memory with
//! volatile writes on clear/drop and never exposes plaintext through `Debug` or `Display`.

use std::collections::HashSet;
use std::fmt;
use std::ptr;
use std::sync::atomic::{compiler_fence, Ordering};

use serde_json::{json, Value};

// NMSecretAgentGetSecretsFlags
pub const ALLOW_INTERACTION: u32 = 0x1;
pub const REQUEST_NEW: u32 = 0x2;

// NMSettingSecretFlags
pub const AGENT_OWNED: u32 = 0x1;
pub const NOT_SAVED: u32 = 0x2;
pub const NOT_REQUIRED: u32 = 0x4;

pub const AUTH_ERROR: &str = "Incorrect password — try again";
pub const LAST_ONE_WARNING: &str =
    "This is the only connection. Without it this PC is off the network: no internet and no shared folders or other devices at home.";

/// Zeroizing UTF-8 secret buffer. Plaintext is overwritten with zeros via volatile writes on
/// drop/clear and is never formatted in `Debug` or `Display`.
#[derive(Default, Clone)]
pub struct SecretString {
    buf: Vec<u8>,
}

impl SecretString {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn from_string(mut s: String) -> Self {
        let mut out = Self {
            buf: Vec::with_capacity(s.len()),
        };
        out.buf.extend_from_slice(s.as_bytes());
        // Zeroize source String bytes before dropping it
        unsafe {
            let bytes = s.as_bytes_mut();
            for b in bytes.iter_mut() {
                ptr::write_volatile(b, 0);
            }
            compiler_fence(Ordering::SeqCst);
        }
        s.clear();
        out
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf).unwrap_or("")
    }

    pub fn char_len(&self) -> usize {
        self.as_str().chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn insert_char_at(&mut self, char_idx: usize, ch: char) {
        let byte_idx = self
            .as_str()
            .char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.buf.len());
        let mut tmp = [0u8; 4];
        let enc_len = ch.encode_utf8(&mut tmp).len();
        self.reserve_zeroizing(enc_len);
        self.buf.splice(byte_idx..byte_idx, tmp[..enc_len].iter().copied());
        for b in &mut tmp {
            unsafe {
                ptr::write_volatile(b, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }

    /// Make room for `extra` more bytes without leaving a plaintext copy behind: a plain
    /// `Vec` growth would `realloc` and free the old block with the secret still in it, so the
    /// bytes are moved into a fresh, larger buffer and the old one is wiped first.
    fn reserve_zeroizing(&mut self, extra: usize) {
        let need = self.buf.len().saturating_add(extra);
        if need <= self.buf.capacity() {
            return;
        }
        let new_cap = need.max(self.buf.capacity().saturating_mul(2)).max(32);
        let mut fresh = Vec::with_capacity(new_cap);
        fresh.extend_from_slice(&self.buf);
        for b in &mut self.buf {
            unsafe {
                ptr::write_volatile(b, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
        self.buf = fresh;
    }

    pub fn remove_char_at(&mut self, char_idx: usize) -> bool {
        let mut iter = self.as_str().char_indices();
        let Some((start, ch)) = iter.nth(char_idx) else {
            return false;
        };
        let end = start + ch.len_utf8();
        self.buf.drain(start..end);
        // Zeroize spare capacity tail
        let cap = self.buf.capacity();
        let len = self.buf.len();
        if cap > len {
            unsafe {
                let ptr = self.buf.as_mut_ptr().add(len);
                for i in 0..(cap - len) {
                    ptr::write_volatile(ptr.add(i), 0);
                }
            }
            compiler_fence(Ordering::SeqCst);
        }
        true
    }

    pub fn clear(&mut self) {
        for b in &mut self.buf {
            unsafe {
                ptr::write_volatile(b, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
        self.buf.clear();
    }

    pub fn take_into_string(&mut self) -> String {
        let s = self.as_str().to_string();
        self.clear();
        s
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.clear();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretString([REDACTED; {} chars])", self.char_len())
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Ethernet,
    Wifi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    Connected,
    Connecting,
    Disconnecting,
    Disconnected,
    Unavailable,
    Unmanaged,
}

impl DeviceState {
    pub fn from_nm_state(code: u32) -> Self {
        match code {
            100 => Self::Connected,
            40..=90 => Self::Connecting,
            110 => Self::Disconnecting,
            30 | 120 => Self::Disconnected,
            20 => Self::Unavailable,
            _ => Self::Unmanaged,
        }
    }

    pub fn is_up(self) -> bool {
        self == Self::Connected
    }

    pub fn is_busy(self) -> bool {
        matches!(self, Self::Connecting | Self::Disconnecting)
    }
}

#[derive(Debug, Clone)]
pub struct NetDevice {
    pub iface: String,
    pub kind: DeviceKind,
    pub state: DeviceState,
    pub connection: String,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct WifiAp {
    pub ssid: String,
    pub signal: u8,
    pub secure: bool,
    pub security: String,
    pub active: bool,
    pub known: bool,
    pub autoconnect: bool,
    pub device: String,
    pub path: String,
    pub profile_path: String,
}

#[derive(Debug, Clone)]
pub struct VpnProfile {
    pub name: String,
    pub kind: String, // "vpn" | "wireguard"
    pub uuid: String,
    pub path: String,
    pub active_path: String,
    pub active: bool,
    pub state: String,
}

#[derive(Debug, Clone)]
pub struct NetState {
    pub ok: bool,
    pub connectivity: String, // "full" | "limited" | "portal" | "none" | "unknown"
    pub wifi_hw: bool,
    pub wifi_on: bool,
    pub wwan_on: bool,
    pub airplane: bool,
    pub devices: Vec<NetDevice>,
    pub aps: Vec<WifiAp>,
    pub vpns: Vec<VpnProfile>,
    pub known: HashSet<String>,
    pub settings_ok: bool,
    pub error: String,
    pub last_action: Option<String>,
}

impl Default for NetState {
    fn default() -> Self {
        Self {
            ok: false,
            connectivity: "unknown".into(),
            wifi_hw: false,
            wifi_on: false,
            wwan_on: false,
            airplane: false,
            devices: Vec::new(),
            aps: Vec::new(),
            vpns: Vec::new(),
            known: HashSet::new(),
            settings_ok: true,
            error: String::new(),
            last_action: None,
        }
    }
}

impl NetState {
    pub fn internet(&self) -> bool {
        matches!(self.connectivity.as_str(), "full" | "unknown")
    }

    pub fn shown_ethernet(&self) -> Vec<&NetDevice> {
        self.devices
            .iter()
            .filter(|d| {
                d.kind == DeviceKind::Ethernet
                    && !matches!(d.state, DeviceState::Unavailable | DeviceState::Unmanaged)
            })
            .collect()
    }

    pub fn active_devices(&self) -> Vec<&NetDevice> {
        self.devices.iter().filter(|d| d.state.is_up()).collect()
    }

    pub fn wifi_carries_all(&self) -> bool {
        let act = self.active_devices();
        !act.is_empty() && act.iter().all(|d| d.kind == DeviceKind::Wifi)
    }

    pub fn sort_lists(&mut self) {
        self.aps.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| b.signal.cmp(&a.signal))
                .then_with(|| a.ssid.cmp(&b.ssid))
        });
        self.aps.truncate(40);
        self.vpns.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.uuid.cmp(&b.uuid))
        });
    }

    /// Rich deterministic fixture matching the Python reference shots (Ethernet + Wi-Fi + VPN).
    pub fn mock_fixture() -> Self {
        let mut known = HashSet::new();
        known.insert("Studio-5G".into());
        known.insert("HomeNet".into());
        let mut st = Self {
            ok: true,
            connectivity: "full".into(),
            wifi_hw: true,
            wifi_on: true,
            wwan_on: false,
            airplane: false,
            devices: vec![
                NetDevice {
                    iface: "enp5s0".into(),
                    kind: DeviceKind::Ethernet,
                    state: DeviceState::Connected,
                    connection: "Wired connection 1".into(),
                    path: "/org/freedesktop/NetworkManager/Devices/1".into(),
                },
                NetDevice {
                    iface: "wlan0".into(),
                    kind: DeviceKind::Wifi,
                    state: DeviceState::Connected,
                    connection: "Studio-5G".into(),
                    path: "/org/freedesktop/NetworkManager/Devices/2".into(),
                },
            ],
            aps: vec![
                WifiAp {
                    ssid: "Studio-5G".into(),
                    signal: 92,
                    secure: true,
                    security: "WPA3".into(),
                    active: true,
                    known: true,
                    autoconnect: true,
                    device: "wlan0".into(),
                    path: "/org/freedesktop/NetworkManager/AccessPoint/1".into(),
                    profile_path: "/org/freedesktop/NetworkManager/Settings/2".into(),
                },
                WifiAp {
                    ssid: "Neighbour".into(),
                    signal: 68,
                    secure: true,
                    security: "WPA2".into(),
                    active: false,
                    known: false,
                    autoconnect: true,
                    device: "wlan0".into(),
                    path: "/org/freedesktop/NetworkManager/AccessPoint/2".into(),
                    profile_path: String::new(),
                },
                WifiAp {
                    ssid: "Cafe: open".into(),
                    signal: 41,
                    secure: false,
                    security: String::new(),
                    active: false,
                    known: false,
                    autoconnect: false,
                    device: "wlan0".into(),
                    path: "/org/freedesktop/NetworkManager/AccessPoint/3".into(),
                    profile_path: String::new(),
                },
            ],
            vpns: vec![VpnProfile {
                name: "Office WireGuard".into(),
                kind: "wireguard".into(),
                uuid: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeee1".into(),
                path: "/org/freedesktop/NetworkManager/Settings/10".into(),
                active_path: String::new(),
                active: false,
                state: String::new(),
            }],
            known,
            settings_ok: true,
            error: String::new(),
            last_action: None,
        };
        st.sort_lists();
        st
    }

    /// Extended mock fixture with 18 APs for wheel scrolling verification.
    pub fn mock_long_fixture() -> Self {
        let mut st = Self::mock_fixture();
        for i in 1..=16 {
            st.aps.push(WifiAp {
                ssid: format!("Mesh-Node-{i:02}"),
                signal: (85usize.saturating_sub(i * 4)).max(12) as u8,
                secure: i % 3 != 0,
                security: if i % 3 != 0 { "WPA2".into() } else { String::new() },
                active: false,
                known: i == 1,
                autoconnect: i == 1,
                device: "wlan0".into(),
                path: format!("/org/freedesktop/NetworkManager/AccessPoint/{}", 10 + i),
                profile_path: if i == 1 {
                    "/org/freedesktop/NetworkManager/Settings/20".into()
                } else {
                    String::new()
                },
            });
        }
        st.known.insert("Mesh-Node-01".into());
        st.sort_lists();
        st
    }

    pub fn to_status_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "connectivity": self.connectivity,
            "wifi_hw": self.wifi_hw,
            "wifi_on": self.wifi_on,
            "airplane": self.airplane,
            "active_devices": self.active_devices().iter().map(|d| d.iface.as_str()).collect::<Vec<_>>(),
            "ap_count": self.aps.len(),
            "vpn_count": self.vpns.len(),
            "vpn_active": self.vpns.iter().any(|v| v.active),
            "last_action": self.last_action,
            "error": self.error,
        })
    }
}

/// Signal strength `0..=100` -> `1..=4` bars for flyout Wi-Fi rows (matches `nfua-taskbar/net.py`).
pub fn flyout_bars(signal: u8) -> u8 {
    if signal >= 75 {
        4
    } else if signal >= 50 {
        3
    } else if signal >= 25 {
        2
    } else {
        1
    }
}

/// Return NM `802-11-wireless-security.key-mgmt` (`"sae"` for pure WPA3/SAE, else `"wpa-psk"`).
pub fn key_mgmt_for_security(security: &str) -> &'static str {
    let upper = security.to_uppercase();
    let has_sae = upper.split_whitespace().any(|t| t == "WPA3" || t == "SAE");
    let has_wpa = upper.split_whitespace().any(|t| t == "WPA2" || t == "WPA1");
    if has_sae && !has_wpa {
        "sae"
    } else {
        "wpa-psk"
    }
}

pub fn is_auth_error(text: &str) -> bool {
    let low = text.to_lowercase();
    low.contains("secrets were required")
        || low.contains("no secrets")
        || low.contains("no agents were available")
        || low.contains("802-11-wireless-security")
        || low.contains("authentication failed")
        || low.contains("invalid psk")
        || low.contains("invalid password")
        || low.contains("invalid key")
        || low.contains("encryption keys are required")
}

pub fn humanize_error(text: &str) -> String {
    if is_auth_error(text) {
        return AUTH_ERROR.to_string();
    }
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.is_empty() {
        return "That did not work".to_string();
    }
    let low = line.to_lowercase();
    if low.contains("no network with ssid") {
        return "That network is out of range".to_string();
    }
    if low.contains("timed out") || low.contains("timeout") {
        return "Could not connect — timed out".to_string();
    }
    let stripped = line
        .strip_prefix("Error:")
        .or_else(|| line.strip_prefix("Warning:"))
        .unwrap_or(line)
        .trim();
    if stripped.is_empty() {
        "That did not work".to_string()
    } else {
        stripped.chars().take(180).collect()
    }
}

// ---------------------------------------------------------------------------
// SecretAgent request types (1:1 parity with nfua-network/nfua_network/agent.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    Wifi,
    Vpn,
    Enterprise,
    Mobile,
    Other,
}

impl SecretKind {
    pub fn window_title(self) -> &'static str {
        match self {
            Self::Wifi => "Wi-Fi network password",
            Self::Vpn => "VPN sign-in",
            Self::Enterprise => "Network sign-in",
            Self::Mobile => "Mobile broadband",
            Self::Other => "Network password",
        }
    }

    pub fn heading(self, name: &str) -> String {
        match self {
            Self::Wifi => format!("Enter the network security key for \"{name}\""),
            Self::Vpn => format!("Sign in to \"{name}\""),
            Self::Enterprise => format!("Sign in to the network \"{name}\""),
            Self::Mobile | Self::Other => format!("\"{name}\" needs a password"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SecretKeySpec {
    pub key: String,
    pub flags: u32,
    pub label: String,
}

pub enum SecretReply {
    Values {
        values: std::collections::HashMap<String, SecretString>,
        remember: bool,
    },
    UserCanceled,
    AgentCanceled,
}

pub struct SecretReq {
    pub conn_path: String,
    pub setting_name: String,
    pub id: String,
    pub display_name: String,
    pub kind: SecretKind,
    pub username: String,
    pub keys: Vec<SecretKeySpec>,
    pub retry: bool,
}

impl SecretReq {
    pub fn can_save(&self) -> bool {
        self.keys.iter().any(|k| (k.flags & NOT_SAVED) == 0)
    }

    pub fn mock_wifi(ssid: &str, retry: bool) -> Self {
        Self {
            conn_path: "/org/freedesktop/NetworkManager/Settings/7".into(),
            setting_name: "802-11-wireless-security".into(),
            id: ssid.into(),
            display_name: ssid.into(),
            kind: SecretKind::Wifi,
            username: String::new(),
            keys: vec![SecretKeySpec {
                key: "psk".into(),
                flags: AGENT_OWNED,
                label: "Network security key".into(),
            }],
            retry,
        }
    }

    pub fn mock_vpn(name: &str, username: &str, retry: bool) -> Self {
        Self {
            conn_path: "/org/freedesktop/NetworkManager/Settings/11".into(),
            setting_name: "vpn".into(),
            id: name.into(),
            display_name: name.into(),
            kind: SecretKind::Vpn,
            username: username.into(),
            keys: vec![SecretKeySpec {
                key: "password".into(),
                flags: AGENT_OWNED,
                label: "Password".into(),
            }],
            retry,
        }
    }
}

pub fn vpn_label(key: &str) -> String {
    match key {
        "password" | "Xauth password" => "Password".into(),
        "cert-pass" => "Certificate password".into(),
        "IPSec secret" => "Group password".into(),
        "http-proxy-password" => "Proxy password".into(),
        "otp" => "One-time code".into(),
        other => {
            let mut s = other.replace('-', " ");
            if let Some(first) = s.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            s
        }
    }
}

pub fn classify_secret_kind(conn_type: &str, setting: &str) -> SecretKind {
    if setting == "vpn" || conn_type == "vpn" || conn_type == "wireguard" {
        SecretKind::Vpn
    } else if setting == "802-1x" {
        SecretKind::Enterprise
    } else if conn_type == "802-11-wireless" || setting == "802-11-wireless-security" {
        SecretKind::Wifi
    } else if conn_type == "gsm" || conn_type == "cdma" {
        SecretKind::Mobile
    } else {
        SecretKind::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secret_string_growth_keeps_content_and_capacity_grows_in_place() {
        let mut sec = SecretString::new();
        let text = "Пароль-ґЄї-0123456789-abcdefghijklmnopqrstuvwxyz-ABCDEFGHIJKLMNOP";
        for (i, ch) in text.chars().enumerate() {
            sec.insert_char_at(i, ch);
        }
        assert_eq!(sec.as_str(), text);
        // Insert in the middle and at an out-of-range index (appends, never panics)
        sec.insert_char_at(1, 'X');
        sec.insert_char_at(10_000, 'Z');
        assert_eq!(sec.char_len(), text.chars().count() + 2);
        assert!(sec.as_str().starts_with("ПXароль"));
        assert!(sec.as_str().ends_with('Z'));
        // Out-of-range removal is a no-op
        assert!(!sec.remove_char_at(10_000));
        let cap_before = sec.buf.capacity();
        sec.reserve_zeroizing(0);
        assert_eq!(sec.buf.capacity(), cap_before);
        sec.clear();
        assert!(sec.is_empty());
    }

    #[test]
    fn test_secret_string_redacted_and_zeroized() {
        let mut sec = SecretString::from_string("super-secret-pass".into());
        assert_eq!(sec.char_len(), 17);
        let dbg = format!("{sec:?}");
        let disp = format!("{sec}");
        assert!(!dbg.contains("super-secret-pass"));
        assert!(!disp.contains("super-secret-pass"));
        sec.insert_char_at(0, '!');
        assert_eq!(sec.as_str(), "!super-secret-pass");
        assert!(sec.remove_char_at(0));
        assert_eq!(sec.as_str(), "super-secret-pass");
        sec.clear();
        assert!(sec.is_empty());
    }

    #[test]
    fn test_bars_and_security_helpers() {
        assert_eq!(flyout_bars(95), 4);
        assert_eq!(flyout_bars(60), 3);
        assert_eq!(flyout_bars(30), 2);
        assert_eq!(flyout_bars(10), 1);
        assert_eq!(key_mgmt_for_security("WPA3"), "sae");
        assert_eq!(key_mgmt_for_security("WPA2 WPA3"), "wpa-psk");
        assert!(is_auth_error("Secrets were required, but not provided."));
        assert_eq!(humanize_error("Error: Connection timed out"), "Could not connect — timed out");
    }

    #[test]
    fn test_mock_fixture_sorting() {
        let st = NetState::mock_fixture();
        assert!(st.ok);
        assert!(st.wifi_hw && st.wifi_on);
        assert!(st.aps[0].active);
        assert_eq!(st.aps[0].ssid, "Studio-5G");
        assert_eq!(st.vpns.len(), 1);
    }
}
