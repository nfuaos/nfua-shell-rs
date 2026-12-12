//! NetworkManager state snapshot model (`model.py` 1:1 parity).

use crate::consts as K;
use crate::linkinfo::{self, LinkStats, UsbTetherInfo, UsbTetherKind};
use crate::nm::{
    self, val_bool, val_bytes_vec, val_dict_str, val_dict_vec, val_i32, val_i64, val_path,
    val_path_vec, val_str, val_str_vec, val_u32, val_u32_vec, val_u8_vec, NmClient, RawProfile,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RadioState {
    pub enabled: bool,
    pub hardware: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IpConfig {
    pub addresses: Vec<(String, u32)>,
    pub gateway: String,
    pub dns: Vec<String>,
    pub domains: Vec<String>,
    pub searches: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticRoute {
    pub dest: String,
    pub prefix: u32,
    pub next_hop: String,
    pub metric: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpSettings {
    pub method: String,
    pub addresses: Vec<(String, u32)>,
    pub gateway: String,
    pub dns: Vec<String>,
    pub search: Vec<String>,
    pub ignore_auto_dns: bool,
    pub metric: i64,
    #[serde(default)]
    pub routes: Vec<StaticRoute>,
}

impl Default for IpSettings {
    fn default() -> Self {
        Self {
            method: "auto".to_string(),
            addresses: Vec::new(),
            gateway: String::new(),
            dns: Vec::new(),
            search: Vec::new(),
            ignore_auto_dns: false,
            metric: -1,
            routes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WifiNetwork {
    pub path: String,
    pub ssid: String,
    pub bssid: String,
    pub strength: u32,
    pub bars: u32,
    pub frequency: u32,
    pub max_bitrate: u32,
    pub security: String,
    pub band: String,
    pub connected: bool,
    pub saved: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActiveConn {
    pub path: String,
    pub connection: String,
    pub id: String,
    pub uuid: String,
    pub conn_type: String,
    pub state: u32,
    pub default4: bool,
    pub default6: bool,
    pub vpn: bool,
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Device {
    pub path: String,
    pub iface: String,
    pub ip_iface: String,
    pub kind: String,
    pub dev_type: u32,
    pub driver: String,
    pub hw: String,
    pub perm_hw: String,
    pub state: u32,
    pub reason: u32,
    pub managed: bool,
    pub autoconnect: bool,
    pub real: bool,
    pub mtu: u32,
    pub metered: u32,
    pub ip4_connectivity: u32,
    pub ip6_connectivity: u32,
    pub available: Vec<String>,
    pub active: Option<String>,
    pub connection: Option<String>,
    pub connection_id: String,
    pub uuid: String,
    pub description: String,
    pub firmware_missing: bool,
    pub primary: bool,
    pub disabled: bool,
    pub speed: u32,
    pub carrier: bool,
    pub duplex: Option<String>,
    pub wifi_caps: u32,
    pub ap_capable: bool,
    pub wifi_mode: u32,
    pub active_ap: Option<String>,
    pub networks: Vec<WifiNetwork>,
    pub ip4: IpConfig,
    pub ip6: IpConfig,
    pub dhcp4: HashMap<String, String>,
    pub dhcp6: HashMap<String, String>,
    pub stats: LinkStats,
    pub age: Option<f64>,
    #[serde(default)]
    pub usb_tether: Option<UsbTetherInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub path: String,
    pub id: String,
    pub uuid: String,
    pub prof_type: String,
    pub kind: String,
    pub interface: String,
    pub autoconnect: bool,
    pub metered: u32,
    pub lldp: i32,
    pub mtu: u32,
    pub cloned_mac: String,
    pub auto_negotiate: bool,
    pub link_speed: u32,
    pub link_duplex: String,
    pub wake_on_lan: u32,
    pub ipv4: IpSettings,
    pub ipv6: IpSettings,
    pub needs_secret: bool,
    pub ssid: Option<String>,
    pub hidden: Option<bool>,
    pub security: Option<String>,
    pub hotspot: bool,
    pub band: String,
    pub powersave: u32,
    pub vpn_kind: Option<String>,
    pub server: String,
    pub full_tunnel: bool,
    pub dns_leak: bool,
    pub allow_lan: bool,
    pub active: Option<String>,
    pub active_state: Option<u32>,
    pub device_iface: String,
    pub stats: LinkStats,
    pub ip4_live: IpConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkSnapshot {
    pub running: bool,
    pub version: String,
    pub state: u32,
    pub connectivity: u32,
    pub primary: Option<String>,
    pub networking: bool,
    pub wireless: RadioState,
    pub wwan: RadioState,
    pub devices: Vec<Device>,
    pub profiles: Vec<ProfileSummary>,
    pub actives: Vec<ActiveConn>,
    pub checkpoints: Vec<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub usb_iphone_present: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalIpEntry {
    pub iface: String,
    pub kind: String,
    pub name: String,
    pub primary: bool,
    pub ip4: Vec<String>,
    pub ip6: Vec<String>,
}

pub fn bars(strength: u32) -> u32 {
    if strength >= 75 {
        4
    } else if strength >= 50 {
        3
    } else if strength >= 25 {
        2
    } else if strength > 5 {
        1
    } else {
        0
    }
}

pub fn security_of(flags: u32, wpa: u32, rsn: u32) -> &'static str {
    let km = wpa | rsn;
    if (km & (K::SEC_KEY_MGMT_8021X | K::SEC_KEY_MGMT_EAP_SUITE_B_192)) != 0 {
        return "wpa-eap";
    }
    if (rsn & K::SEC_KEY_MGMT_SAE) != 0 && (km & K::SEC_KEY_MGMT_PSK) == 0 {
        return "sae";
    }
    if (km & K::SEC_KEY_MGMT_PSK) != 0 {
        return "wpa-psk";
    }
    if (km & (K::SEC_KEY_MGMT_OWE | K::SEC_KEY_MGMT_OWE_TM)) != 0 {
        return "owe";
    }
    if (flags & K::AP_PRIVACY) != 0 {
        return "wep";
    }
    "open"
}

pub fn ssid_text(raw: &[u8]) -> String {
    if raw.is_empty() {
        return String::new();
    }
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => raw.iter().map(|&b| b as char).collect(),
    }
}

pub fn is_ipv6_link_local(addr: &str) -> bool {
    let clean = addr.split('%').next().unwrap_or(addr);
    Ipv6Addr::from_str(clean)
        .map(|a| (a.segments()[0] & 0xffc0) == 0xfe80)
        .unwrap_or(false)
}

pub fn is_ipv4_link_local(addr: &str) -> bool {
    Ipv4Addr::from_str(addr)
        .map(|a| a.octets()[0] == 169 && a.octets()[1] == 254)
        .unwrap_or(false)
}

pub fn prefix_to_mask(prefix: u32) -> String {
    let p = prefix.min(32);
    let mask = if p == 0 { 0u32 } else { !0u32 << (32 - p) };
    Ipv4Addr::from(mask).to_string()
}

pub fn speed_text(mbps: u32) -> String {
    if mbps == 0 {
        return String::new();
    }
    if mbps >= 1000 && mbps.is_multiple_of(1000) {
        return format!("{} Gbps", mbps / 1000);
    }
    if mbps >= 1000 {
        let g = (mbps as f64) / 1000.0;
        let s = format!("{g:.1} Gbps");
        return s.replace(".0 ", " ");
    }
    format!("{mbps} Mbps")
}

/// Format byte sizes identically to `nfua_common.fmt.size` (e.g. `5.52 GB`, `127 MB`, `0 B`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: &[(&str, f64)] = &[
        ("TB", 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("GB", 1024.0 * 1024.0 * 1024.0),
        ("MB", 1024.0 * 1024.0),
        ("KB", 1024.0),
    ];
    let b = bytes as f64;
    for &(unit, scale) in UNITS {
        if b >= scale {
            let v = b / scale;
            if v >= 100.0 {
                return format!("{v:.0} {unit}");
            } else if v >= 10.0 {
                return format!("{v:.1} {unit}");
            } else {
                return format!("{v:.2} {unit}");
            }
        }
    }
    format!("{bytes} B")
}

/// Format integer with thousands commas (e.g. `9,876,543`).
pub fn format_num(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &c) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c as char);
    }
    out
}

fn read_ip4_config(client: &mut NmClient, path: &str) -> IpConfig {
    if path.is_empty() || path == K::NO_PATH {
        return IpConfig::default();
    }
    let Ok(p) = client.props(path, K::I_IP4) else {
        return IpConfig::default();
    };
    let mut addrs = Vec::new();
    if let Some(v) = p.get("AddressData") {
        for item in val_dict_vec(v) {
            if let Some(a) = item.get("address").and_then(val_str) {
                let pfx = item.get("prefix").and_then(val_u32).unwrap_or(0);
                addrs.push((a, pfx));
            }
        }
    }
    let mut dns = Vec::new();
    if let Some(v) = p.get("NameserverData") {
        for item in val_dict_vec(v) {
            if let Some(a) = item.get("address").and_then(val_str) {
                dns.push(a);
            }
        }
    }
    if dns.is_empty() {
        if let Some(v) = p.get("Nameservers") {
            for n in val_u32_vec(v) {
                dns.push(nm::u32_to_ip4(n));
            }
        }
    }
    IpConfig {
        addresses: addrs,
        gateway: p.get("Gateway").and_then(val_str).unwrap_or_default(),
        dns,
        domains: p.get("Domains").map(val_str_vec).unwrap_or_default(),
        searches: p.get("Searches").map(val_str_vec).unwrap_or_default(),
    }
}

fn read_ip6_config(client: &mut NmClient, path: &str) -> IpConfig {
    if path.is_empty() || path == K::NO_PATH {
        return IpConfig::default();
    }
    let Ok(p) = client.props(path, K::I_IP6) else {
        return IpConfig::default();
    };
    let mut addrs = Vec::new();
    if let Some(v) = p.get("AddressData") {
        for item in val_dict_vec(v) {
            if let Some(a) = item.get("address").and_then(val_str) {
                let pfx = item.get("prefix").and_then(val_u32).unwrap_or(0);
                addrs.push((a, pfx));
            }
        }
    }
    let mut dns = Vec::new();
    if let Some(v) = p.get("Nameservers") {
        for raw in val_bytes_vec(v) {
            if let Some(ip) = nm::bytes_to_ip6(&raw) {
                dns.push(ip);
            }
        }
    }
    IpConfig {
        addresses: addrs,
        gateway: p.get("Gateway").and_then(val_str).unwrap_or_default(),
        dns,
        domains: p.get("Domains").map(val_str_vec).unwrap_or_default(),
        searches: p.get("Searches").map(val_str_vec).unwrap_or_default(),
    }
}

fn read_dhcp(client: &mut NmClient, path: &str, iface: &str) -> HashMap<String, String> {
    if path.is_empty() || path == K::NO_PATH {
        return HashMap::new();
    }
    let Ok(p) = client.props(path, iface) else {
        return HashMap::new();
    };
    p.get("Options").map(val_dict_str).unwrap_or_default()
}

pub fn ip_settings_from_raw(raw: &RawProfile, fam: &str) -> IpSettings {
    let Some(sec) = raw.get(fam) else {
        return IpSettings::default();
    };
    let mut addrs = Vec::new();
    if let Some(v) = sec.get("address-data") {
        for item in val_dict_vec(v) {
            if let Some(a) = item.get("address").and_then(val_str) {
                let default_pfx = if fam == "ipv4" { 32 } else { 64 };
                let pfx = item.get("prefix").and_then(val_u32).unwrap_or(default_pfx);
                addrs.push((a, pfx));
            }
        }
    }
    let mut dns = Vec::new();
    if let Some(v) = sec.get("dns-data") {
        dns = val_str_vec(v);
    } else if let Some(v) = sec.get("dns") {
        if fam == "ipv4" {
            for n in val_u32_vec(v) {
                dns.push(nm::u32_to_ip4(n));
            }
        } else {
            for b in val_bytes_vec(v) {
                if let Some(ip) = nm::bytes_to_ip6(&b) {
                    dns.push(ip);
                }
            }
        }
    }
    let mut routes = Vec::new();
    if let Some(v) = sec.get("route-data") {
        let default_pfx = if fam == "ipv4" { 32 } else { 128 };
        for item in val_dict_vec(v) {
            if let Some(dest) = item.get("dest").and_then(val_str) {
                let prefix = item.get("prefix").and_then(val_u32).unwrap_or(default_pfx);
                let next_hop = item.get("next-hop").and_then(val_str).unwrap_or_default();
                let metric = item.get("metric").and_then(val_i64).unwrap_or(-1);
                routes.push(StaticRoute {
                    dest,
                    prefix,
                    next_hop,
                    metric,
                });
            }
        }
    }
    IpSettings {
        method: sec
            .get("method")
            .and_then(val_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto".to_string()),
        addresses: addrs,
        gateway: sec.get("gateway").and_then(val_str).unwrap_or_default(),
        dns,
        search: sec.get("dns-search").map(val_str_vec).unwrap_or_default(),
        ignore_auto_dns: sec
            .get("ignore-auto-dns")
            .and_then(val_bool)
            .unwrap_or(false),
        metric: sec.get("route-metric").and_then(val_i64).unwrap_or(-1),
        routes,
    }
}

fn summarize_profile(path: &str, raw: &RawProfile) -> ProfileSummary {
    let conn = raw.get("connection");
    let id = conn
        .and_then(|c| c.get("id"))
        .and_then(val_str)
        .unwrap_or_default();
    let uuid = conn
        .and_then(|c| c.get("uuid"))
        .and_then(val_str)
        .unwrap_or_default();
    let prof_type = conn
        .and_then(|c| c.get("type"))
        .and_then(val_str)
        .unwrap_or_default();
    let kind = K::profile_kind(&prof_type).to_string();
    let interface = conn
        .and_then(|c| c.get("interface-name"))
        .and_then(val_str)
        .unwrap_or_default();
    let autoconnect = conn
        .and_then(|c| c.get("autoconnect"))
        .and_then(val_bool)
        .unwrap_or(true);
    let metered = conn
        .and_then(|c| c.get("metered"))
        .and_then(val_u32)
        .unwrap_or(0);
    let lldp = conn
        .and_then(|c| c.get("lldp"))
        .and_then(val_i32)
        .unwrap_or(-1);

    let link_sec = K::link_section(&prof_type).and_then(|s| raw.get(s));
    let mtu = link_sec
        .and_then(|m| m.get("mtu"))
        .and_then(val_u32)
        .unwrap_or(0);
    let cloned_mac = link_sec
        .and_then(|m| m.get("cloned-mac-address"))
        .and_then(val_str)
        .unwrap_or_default();
    let auto_negotiate = link_sec
        .and_then(|m| m.get("auto-negotiate"))
        .and_then(val_bool)
        .unwrap_or(false);
    let link_speed = link_sec
        .and_then(|m| m.get("speed"))
        .and_then(val_u32)
        .unwrap_or(0);
    let link_duplex = link_sec
        .and_then(|m| m.get("duplex"))
        .and_then(val_str)
        .unwrap_or_default();
    let wake_on_lan = link_sec
        .and_then(|m| m.get("wake-on-lan"))
        .and_then(val_u32)
        .unwrap_or(K::WOL_DEFAULT);

    let mut ssid = None;
    let mut hidden = None;
    let mut security = None;
    let mut hotspot = false;
    let mut band = String::new();
    let mut powersave = 0u32;

    if prof_type == "802-11-wireless" {
        if let Some(w) = raw.get("802-11-wireless") {
            let s = w
                .get("ssid")
                .map(|v| ssid_text(&val_u8_vec(v)))
                .unwrap_or_default();
            ssid = Some(s);
            hidden = Some(w.get("hidden").and_then(val_bool).unwrap_or(false));
            hotspot = w.get("mode").and_then(val_str).as_deref() == Some("ap");
            band = w.get("band").and_then(val_str).unwrap_or_default();
            powersave = w.get("powersave").and_then(val_u32).unwrap_or(0);
        }
        let km = raw
            .get("802-11-wireless-security")
            .and_then(|ws| ws.get("key-mgmt"))
            .and_then(val_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".to_string());
        security = Some(km);
    }

    let mut vpn_kind = None;
    let mut server = String::new();
    let mut full_tunnel = false;
    let mut dns_leak = false;
    let mut allow_lan = false;

    if prof_type == "wireguard" {
        vpn_kind = Some("wireguard".to_string());
        if let Some(wg) = raw.get("wireguard") {
            if let Some(peers) = wg.get("peers") {
                for peer in val_dict_vec(peers) {
                    if let Some(ep) = peer.get("endpoint").and_then(val_str) {
                        if server.is_empty() {
                            server = ep;
                        }
                    }
                    if let Some(allowed) = peer.get("allowed-ips") {
                        for cidr in val_str_vec(allowed) {
                            if cidr == "0.0.0.0/0" || cidr == "::/0" {
                                full_tunnel = true;
                            }
                        }
                    }
                }
            }
        }
    } else if prof_type == "vpn" {
        if let Some(v) = raw.get("vpn") {
            let stype = v
                .get("service-type")
                .and_then(val_str)
                .unwrap_or_default();
            let short = stype
                .rsplit('.')
                .next()
                .unwrap_or("vpn")
                .to_string();
            vpn_kind = Some(short);
            if let Some(data) = v.get("data") {
                let dmap = val_dict_str(data);
                if let Some(r) = dmap
                    .get("remote")
                    .or_else(|| dmap.get("gateway"))
                    .or_else(|| dmap.get("server"))
                {
                    server = r.clone();
                }
            }
        }
        full_tunnel = !raw
            .get("ipv4")
            .and_then(|m| m.get("never-default"))
            .and_then(val_bool)
            .unwrap_or(false);
    }

    if prof_type == "vpn" || prof_type == "wireguard" {
        let has_dns_leak = |fam: &str| -> bool {
            let Some(sec) = raw.get(fam) else {
                return false;
            };
            let prio = sec.get("dns-priority").and_then(val_i32).unwrap_or(0);
            let searches = sec.get("dns-search").map(val_str_vec).unwrap_or_default();
            prio < 0 && searches.iter().any(|s| s == "~.")
        };
        let ipv6_method = raw
            .get("ipv6")
            .and_then(|m| m.get("method"))
            .and_then(val_str)
            .unwrap_or_else(|| "auto".to_string());
        let ipv6_active = !matches!(ipv6_method.as_str(), "disabled" | "ignore");
        dns_leak = has_dns_leak("ipv4") && (!ipv6_active || has_dns_leak("ipv6"));

        let user_allow_lan = raw
            .get("user")
            .and_then(|u| u.get("data"))
            .map(val_dict_str)
            .and_then(|d| d.get("nfua.allow-lan").cloned());
        allow_lan = match user_allow_lan.as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => false,
        };
    }

    let needs_secret = raw.contains_key("802-1x")
        || matches!(
            prof_type.as_str(),
            "vpn" | "wireguard" | "gsm" | "cdma" | "pppoe"
        )
        || (prof_type == "802-11-wireless"
            && security
                .as_deref()
                .map(|k| !k.is_empty() && k != "none" && k != "owe")
                .unwrap_or(false));

    ProfileSummary {
        path: path.to_string(),
        id,
        uuid,
        prof_type,
        kind,
        interface,
        autoconnect,
        metered,
        lldp,
        mtu,
        cloned_mac,
        auto_negotiate,
        link_speed,
        link_duplex,
        wake_on_lan,
        ipv4: ip_settings_from_raw(raw, "ipv4"),
        ipv6: ip_settings_from_raw(raw, "ipv6"),
        needs_secret,
        ssid,
        hidden,
        security,
        hotspot,
        band,
        powersave,
        vpn_kind,
        server,
        full_tunnel,
        dns_leak,
        allow_lan,
        active: None,
        active_state: None,
        device_iface: String::new(),
        stats: LinkStats::default(),
        ip4_live: IpConfig::default(),
    }
}

fn group_wifi_networks(
    aps: &[WifiNetwork],
    active_ap: Option<&str>,
    profiles: &[ProfileSummary],
) -> Vec<WifiNetwork> {
    let mut saved: HashMap<&str, &str> = HashMap::new();
    for p in profiles {
        if p.kind == "wifi" {
            if let Some(ref s) = p.ssid {
                if !s.is_empty() {
                    saved.entry(s.as_str()).or_insert(p.path.as_str());
                }
            }
        }
    }
    let mut by: HashMap<String, WifiNetwork> = HashMap::new();
    for ap in aps {
        if ap.ssid.is_empty() {
            continue;
        }
        let is_active = active_ap.map(|a| a == ap.path).unwrap_or(false);
        let entry = by.entry(ap.ssid.clone());
        match entry {
            std::collections::hash_map::Entry::Vacant(v) => {
                let mut k = ap.clone();
                k.connected = is_active;
                v.insert(k);
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let was_conn = o.get().connected;
                if ap.strength > o.get().strength {
                    let mut k = ap.clone();
                    k.connected = was_conn || is_active;
                    o.insert(k);
                } else if is_active {
                    o.get_mut().connected = true;
                }
            }
        }
    }
    let mut out: Vec<WifiNetwork> = by
        .into_values()
        .map(|mut ap| {
            ap.saved = saved.get(ap.ssid.as_str()).map(|s| (*s).to_string());
            ap.band = if ap.frequency >= 5900 {
                "6 GHz".to_string()
            } else if ap.frequency >= 4900 {
                "5 GHz".to_string()
            } else if ap.frequency > 0 {
                "2.4 GHz".to_string()
            } else {
                String::new()
            };
            ap
        })
        .collect();
    out.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.strength.cmp(&a.strength))
            .then_with(|| a.ssid.to_lowercase().cmp(&b.ssid.to_lowercase()))
    });
    out
}

/// Read a full `NetworkSnapshot` (honoring `$NFUA_NETWORK_FIXTURE` JSON for hermetic GUI/CLI tests).
/// True if `iface` is a real VPN tunnel interface (`tun+`, `wg+`, `tap+`, `ppp+`, etc.)
/// rather than a physical Ethernet / Wi-Fi / loopback adapter (`enp5s0`, `wlan0`, `eth0`, ...).
pub fn is_valid_tunnel_iface(iface: &str) -> bool {
    let trimmed = iface.trim();
    if trimmed.is_empty() || trimmed.len() > 15 {
        return false;
    }
    let base = trimmed.strip_suffix('+').unwrap_or(trimmed);
    if base.is_empty() {
        return false;
    }
    let bytes = base.as_bytes();
    if !bytes[0].is_ascii_alphabetic()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
    {
        return false;
    }
    const TUNNEL_PREFIXES: &[&str] = &[
        "tun",
        "tap",
        "wg",
        "ppp",
        "ipsec",
        "xfrm",
        "utun",
        "tailscale",
        "nordlynx",
        "mullvad",
        "proton",
    ];
    let low = base.to_ascii_lowercase();
    TUNNEL_PREFIXES.iter().any(|&pfx| {
        if let Some(rest) = low.strip_prefix(pfx) {
            rest.is_empty()
                || matches!(rest.as_bytes()[0], b'0'..=b'9' | b'-' | b'_')
        } else {
            false
        }
    })
}

fn is_tunnel_device(dev: &Device) -> bool {
    let iface = if dev.ip_iface.is_empty() {
        dev.iface.as_str()
    } else {
        dev.ip_iface.as_str()
    };
    !matches!(dev.kind.as_str(), "ethernet" | "wifi" | "loopback" | "bridge")
        && is_valid_tunnel_iface(iface)
}

pub fn snapshot(client: &mut NmClient) -> NetworkSnapshot {
    if let Ok(fixture) = env::var("NFUA_NETWORK_FIXTURE") {
        if !fixture.is_empty() {
            if let Ok(txt) = fs::read_to_string(&fixture) {
                if let Ok(snap) = serde_json::from_str::<NetworkSnapshot>(&txt) {
                    return snap;
                }
            }
        }
    }

    let mut snap = NetworkSnapshot {
        networking: true,
        ..NetworkSnapshot::default()
    };

    match client.running() {
        Ok(true) => {}
        Ok(false) => {
            snap.error = Some("NetworkManager is not running".to_string());
            return snap;
        }
        Err(e) => {
            snap.error = Some(e.message);
            return snap;
        }
    }

    let root = match client.props(K::ROOT, K::IFACE) {
        Ok(r) => r,
        Err(e) => {
            snap.error = Some(e.message);
            return snap;
        }
    };

    snap.running = true;
    snap.version = root.get("Version").and_then(val_str).unwrap_or_default();
    snap.state = root.get("State").and_then(val_u32).unwrap_or(0);
    snap.connectivity = root.get("Connectivity").and_then(val_u32).unwrap_or(0);
    snap.networking = root
        .get("NetworkingEnabled")
        .and_then(val_bool)
        .unwrap_or(true);
    snap.wireless = RadioState {
        enabled: root
            .get("WirelessEnabled")
            .and_then(val_bool)
            .unwrap_or(false),
        hardware: root
            .get("WirelessHardwareEnabled")
            .and_then(val_bool)
            .unwrap_or(false),
    };
    snap.wwan = RadioState {
        enabled: root.get("WwanEnabled").and_then(val_bool).unwrap_or(false),
        hardware: root
            .get("WwanHardwareEnabled")
            .and_then(val_bool)
            .unwrap_or(false),
    };
    snap.checkpoints = root.get("Checkpoints").map(val_path_vec).unwrap_or_default();
    let prim = root.get("PrimaryConnection").and_then(val_path);
    snap.primary = prim.filter(|p| !p.is_empty() && p != K::NO_PATH);

    let mut actives_map: HashMap<String, ActiveConn> = HashMap::new();
    if let Some(ac_paths) = root.get("ActiveConnections").map(val_path_vec) {
        for ac in ac_paths {
            if let Ok(a) = client.props(&ac, K::I_ACTIVE) {
                let entry = ActiveConn {
                    path: ac.clone(),
                    connection: a.get("Connection").and_then(val_path).unwrap_or_default(),
                    id: a.get("Id").and_then(val_str).unwrap_or_default(),
                    uuid: a.get("Uuid").and_then(val_str).unwrap_or_default(),
                    conn_type: a.get("Type").and_then(val_str).unwrap_or_default(),
                    state: a.get("State").and_then(val_u32).unwrap_or(0),
                    default4: a.get("Default").and_then(val_bool).unwrap_or(false),
                    default6: a.get("Default6").and_then(val_bool).unwrap_or(false),
                    vpn: a.get("Vpn").and_then(val_bool).unwrap_or(false),
                    devices: a.get("Devices").map(val_path_vec).unwrap_or_default(),
                };
                actives_map.insert(ac, entry);
            }
        }
    }
    snap.actives = actives_map.values().cloned().collect();

    let ages = linkinfo::address_ages();
    let mut raw_aps_per_dev: HashMap<String, Vec<WifiNetwork>> = HashMap::new();

    if let Ok(dev_paths) = client.devices() {
        for dpath in dev_paths {
            let Ok(d) = client.props(&dpath, K::I_DEVICE) else {
                continue;
            };
            let dev_type = d.get("DeviceType").and_then(val_u32).unwrap_or(0);
            let kind = K::device_kind(dev_type).to_string();
            let iface = d.get("Interface").and_then(val_str).unwrap_or_default();
            let ip_iface = d
                .get("IpInterface")
                .and_then(val_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| iface.clone());
            let state = d.get("State").and_then(val_u32).unwrap_or(0);
            let reason = d
                .get("StateReason")
                .and_then(|v| <(u32, u32)>::try_from(v.clone()).ok())
                .map(|(_, r)| r)
                .unwrap_or(0);
            let managed = d.get("Managed").and_then(val_bool).unwrap_or(true);
            let autoconnect = d.get("Autoconnect").and_then(val_bool).unwrap_or(true);
            let real = d.get("Real").and_then(val_bool).unwrap_or(true);

            let ac_path = d
                .get("ActiveConnection")
                .and_then(val_path)
                .filter(|p| !p.is_empty() && p != K::NO_PATH);
            let ac_info = ac_path.as_deref().and_then(|p| actives_map.get(p));

            let on = (K::IP_CONFIG..=K::DEACTIVATING).contains(&state);
            let ip4 = if on {
                d.get("Ip4Config")
                    .and_then(val_path)
                    .map(|p| read_ip4_config(client, &p))
                    .unwrap_or_default()
            } else {
                IpConfig::default()
            };
            let ip6 = if on {
                d.get("Ip6Config")
                    .and_then(val_path)
                    .map(|p| read_ip6_config(client, &p))
                    .unwrap_or_default()
            } else {
                IpConfig::default()
            };
            let dhcp4 = if on {
                d.get("Dhcp4Config")
                    .and_then(val_path)
                    .map(|p| read_dhcp(client, &p, K::I_DHCP4))
                    .unwrap_or_default()
            } else {
                HashMap::new()
            };
            let dhcp6 = if on {
                d.get("Dhcp6Config")
                    .and_then(val_path)
                    .map(|p| read_dhcp(client, &p, K::I_DHCP6))
                    .unwrap_or_default()
            } else {
                HashMap::new()
            };

            let li = linkinfo::link(&iface);
            let mut speed = li.speed.unwrap_or(0);
            let mut carrier = li.carrier.unwrap_or(false);
            let mut duplex = li.duplex;
            let mut perm_hw = String::new();
            let mut wifi_caps = 0u32;
            let mut ap_capable = false;
            let mut wifi_mode = 2u32;
            let mut active_ap = None;

            if kind == "ethernet" {
                if let Ok(w) = client.props(&dpath, K::I_WIRED) {
                    let sp = w.get("Speed").and_then(val_u32).unwrap_or(0);
                    if sp > 0 {
                        speed = sp;
                    }
                    if let Some(c) = w.get("Carrier").and_then(val_bool) {
                        carrier = c;
                    }
                    perm_hw = w
                        .get("PermHwAddress")
                        .and_then(val_str)
                        .unwrap_or_default();
                }
            } else if kind == "wifi" {
                duplex = None;
                carrier = state == K::ACTIVATED;
                if let Ok(w) = client.props(&dpath, K::I_WIRELESS) {
                    wifi_caps = w.get("WirelessCapabilities").and_then(val_u32).unwrap_or(0);
                    ap_capable = (wifi_caps & K::WIFI_CAP_AP) != 0;
                    wifi_mode = w.get("Mode").and_then(val_u32).unwrap_or(2);
                    speed = w.get("Bitrate").and_then(val_u32).unwrap_or(0) / 1000;
                    active_ap = w
                        .get("ActiveAccessPoint")
                        .and_then(val_path)
                        .filter(|p| !p.is_empty() && p != K::NO_PATH);
                    let mut aps = Vec::new();
                    for ap_path in w.get("AccessPoints").map(val_path_vec).unwrap_or_default() {
                        if let Ok(ap) = client.props(&ap_path, K::I_AP) {
                            let strength = ap.get("Strength").and_then(val_u32).unwrap_or(0);
                            let ssid = ap
                                .get("Ssid")
                                .map(|v| ssid_text(&val_u8_vec(v)))
                                .unwrap_or_default();
                            let flags = ap.get("Flags").and_then(val_u32).unwrap_or(0);
                            let wpa = ap.get("WpaFlags").and_then(val_u32).unwrap_or(0);
                            let rsn = ap.get("RsnFlags").and_then(val_u32).unwrap_or(0);
                            aps.push(WifiNetwork {
                                path: ap_path,
                                ssid,
                                bssid: ap.get("HwAddress").and_then(val_str).unwrap_or_default(),
                                strength,
                                bars: bars(strength),
                                frequency: ap.get("Frequency").and_then(val_u32).unwrap_or(0),
                                max_bitrate: ap.get("MaxBitrate").and_then(val_u32).unwrap_or(0),
                                security: security_of(flags, wpa, rsn).to_string(),
                                band: String::new(),
                                connected: false,
                                saved: None,
                            });
                        }
                    }
                    raw_aps_per_dev.insert(dpath.clone(), aps);
                }
            }

            let stats = linkinfo::stats(&ip_iface);
            let age = ages.get(&ip_iface).copied();
            let disabled = managed
                && !autoconnect
                && matches!(state, K::DISCONNECTED | K::UNAVAILABLE)
                && ac_path.is_none();
            let primary = snap.primary.is_some() && snap.primary == ac_path;

            let driver = d.get("Driver").and_then(val_str).unwrap_or_default();
            let usb_tether = if kind == "ethernet" {
                linkinfo::detect_usb_tether(&iface)
                    .or_else(|| linkinfo::detect_usb_tether_from_driver(&driver))
            } else {
                None
            };

            snap.devices.push(Device {
                path: dpath,
                iface: iface.clone(),
                ip_iface,
                kind,
                dev_type,
                driver,
                hw: d.get("HwAddress").and_then(val_str).unwrap_or_default(),
                perm_hw,
                state,
                reason,
                managed,
                autoconnect,
                real,
                mtu: d.get("Mtu").and_then(val_u32).unwrap_or(0),
                metered: d.get("Metered").and_then(val_u32).unwrap_or(0),
                ip4_connectivity: d.get("Ip4Connectivity").and_then(val_u32).unwrap_or(0),
                ip6_connectivity: d.get("Ip6Connectivity").and_then(val_u32).unwrap_or(0),
                available: d
                    .get("AvailableConnections")
                    .map(val_path_vec)
                    .unwrap_or_default(),
                active: ac_path,
                connection: ac_info.map(|a| a.connection.clone()),
                connection_id: ac_info.map(|a| a.id.clone()).unwrap_or_default(),
                uuid: ac_info.map(|a| a.uuid.clone()).unwrap_or_default(),
                description: linkinfo::description(&iface),
                firmware_missing: d
                    .get("FirmwareMissing")
                    .and_then(val_bool)
                    .unwrap_or(false),
                primary,
                disabled,
                speed,
                carrier,
                duplex,
                wifi_caps,
                ap_capable,
                wifi_mode,
                active_ap,
                networks: Vec::new(),
                ip4,
                ip6,
                dhcp4,
                dhcp6,
                stats,
                age,
                usb_tether,
            });
        }
    }

    if let Ok(prof_paths) = client.profiles() {
        for ppath in prof_paths {
            if let Ok(raw) = client.get_settings(&ppath) {
                snap.profiles.push(summarize_profile(&ppath, &raw));
            }
        }
    }

    // Link active connections to profiles
    let by_conn: HashMap<String, ActiveConn> = snap
        .actives
        .iter()
        .map(|a| (a.connection.clone(), a.clone()))
        .collect();
    for p in &mut snap.profiles {
        if let Some(a) = by_conn.get(&p.path) {
            p.active = Some(a.path.clone());
            p.active_state = Some(a.state);
            if p.kind == "vpn" || p.kind == "wireguard" {
                if let Some(dev) = snap
                    .devices
                    .iter()
                    .find(|d| d.active.as_deref() == Some(a.path.as_str()) && is_tunnel_device(d))
                    .or_else(|| {
                        snap.devices
                            .iter()
                            .find(|d| a.devices.iter().any(|dp| dp == &d.path) && is_tunnel_device(d))
                    })
                {
                    p.device_iface = if dev.ip_iface.is_empty() {
                        dev.iface.clone()
                    } else {
                        dev.ip_iface.clone()
                    };
                    p.stats = dev.stats.clone();
                    p.ip4_live = dev.ip4.clone();
                }
            }
        }
    }

    // Populate Wi-Fi grouped networks
    for dev in &mut snap.devices {
        if dev.kind == "wifi" {
            if let Some(aps) = raw_aps_per_dev.get(&dev.path) {
                dev.networks = group_wifi_networks(aps, dev.active_ap.as_deref(), &snap.profiles);
            }
        }
    }

    snap.devices.sort_by(|a, b| {
        let ha = K::is_hidden_kind(&a.kind);
        let hb = K::is_hidden_kind(&b.kind);
        let ka = match a.kind.as_str() {
            "ethernet" => 0,
            "wifi" => 1,
            _ => 2,
        };
        let kb = match b.kind.as_str() {
            "ethernet" => 0,
            "wifi" => 1,
            _ => 2,
        };
        ha.cmp(&hb)
            .then_with(|| ka.cmp(&kb))
            .then_with(|| a.iface.cmp(&b.iface))
    });

    snap.usb_iphone_present = linkinfo::detect_unpaired_usb_iphone();

    snap
}

pub fn visible_devices(snap: &NetworkSnapshot, show_hidden: bool) -> Vec<&Device> {
    snap.devices
        .iter()
        .filter(|d| show_hidden || (!K::is_hidden_kind(&d.kind) && d.real))
        .collect()
}

pub fn primary_device(snap: &NetworkSnapshot) -> Option<&Device> {
    snap.devices
        .iter()
        .find(|d| d.primary)
        .or_else(|| {
            visible_devices(snap, false)
                .into_iter()
                .find(|d| d.state == K::ACTIVATED)
        })
}

pub fn device_ip(dev: &Device) -> String {
    if let Some((ip, _)) = dev.ip4.addresses.iter().find(|(a, _)| !a.is_empty()) {
        return ip.clone();
    }
    if let Some((ip, _)) = dev
        .ip6
        .addresses
        .iter()
        .find(|(a, _)| !a.is_empty() && !is_ipv6_link_local(a))
    {
        return ip.clone();
    }
    String::new()
}

pub fn local_ips(snap: &NetworkSnapshot) -> Vec<LocalIpEntry> {
    let mut devs: Vec<&Device> = visible_devices(snap, false)
        .into_iter()
        .filter(|d| d.state == K::ACTIVATED)
        .collect();
    devs.sort_by(|a, b| {
        b.primary
            .cmp(&a.primary)
            .then_with(|| {
                let pa = !matches!(a.kind.as_str(), "ethernet" | "wifi");
                let pb = !matches!(b.kind.as_str(), "ethernet" | "wifi");
                pa.cmp(&pb)
            })
            .then_with(|| a.iface.cmp(&b.iface))
    });
    let mut out = Vec::new();
    for d in devs {
        let ip4: Vec<String> = d
            .ip4
            .addresses
            .iter()
            .filter(|(a, _)| !a.is_empty())
            .map(|(a, _)| a.clone())
            .collect();
        let ip6: Vec<String> = d
            .ip6
            .addresses
            .iter()
            .filter(|(a, _)| !a.is_empty() && !is_ipv6_link_local(a))
            .map(|(a, _)| a.clone())
            .collect();
        if !ip4.is_empty() || !ip6.is_empty() {
            out.push(LocalIpEntry {
                iface: d.iface.clone(),
                kind: d.kind.clone(),
                name: if d.connection_id.is_empty() {
                    d.iface.clone()
                } else {
                    d.connection_id.clone()
                },
                primary: d.primary,
                ip4,
                ip6,
            });
        }
    }
    out
}

pub fn local_ip(snap: &NetworkSnapshot) -> String {
    let rows = local_ips(snap);
    for r in &rows {
        if let Some(ip) = r.ip4.first() {
            return ip.clone();
        }
    }
    for r in &rows {
        if let Some(ip) = r.ip6.first() {
            return ip.clone();
        }
    }
    String::new()
}

pub fn find_device<'a>(snap: &'a NetworkSnapshot, key: &str) -> Option<&'a Device> {
    snap.devices
        .iter()
        .find(|d| d.path == key || d.iface == key || d.ip_iface == key)
}

pub fn find_profile<'a>(snap: &'a NetworkSnapshot, key: &str) -> Option<&'a ProfileSummary> {
    if let Some(p) = snap
        .profiles
        .iter()
        .find(|p| p.path == key || p.uuid == key)
    {
        return Some(p);
    }
    if let Some(p) = snap.profiles.iter().find(|p| p.id == key) {
        return Some(p);
    }
    if let Some(d) = find_device(snap, key) {
        if let Some(ref cp) = d.connection {
            if let Some(p) = snap.profiles.iter().find(|p| p.path == *cp) {
                return Some(p);
            }
        }
    }
    snap.profiles.iter().find(|p| p.interface == key)
}

pub fn profile_for_device(snap: &NetworkSnapshot, dev: &Device) -> Option<String> {
    if let Some(ref c) = dev.connection {
        if !c.is_empty() {
            return Some(c.clone());
        }
    }
    if dev.kind == "wifi" {
        return None;
    }
    let want = if dev.kind == "ethernet" {
        Some("802-3-ethernet")
    } else {
        None
    };
    let bound: Vec<&ProfileSummary> = snap
        .profiles
        .iter()
        .filter(|p| p.interface == dev.iface && want.map(|w| p.prof_type == w).unwrap_or(true))
        .collect();
    if !bound.is_empty() {
        if let Some(auto) = bound.iter().find(|p| p.autoconnect) {
            return Some(auto.path.clone());
        }
        return Some(bound[0].path.clone());
    }
    dev.available.first().cloned()
}

pub fn device_of_profile<'a>(snap: &'a NetworkSnapshot, profile_path: &str) -> Option<&'a Device> {
    snap.devices
        .iter()
        .find(|d| d.connection.as_deref() == Some(profile_path))
        .or_else(|| {
            snap.devices
                .iter()
                .find(|d| d.available.iter().any(|p| p == profile_path))
        })
}

pub fn device_state_text(dev: &Device) -> String {
    let s = dev.state;
    if !dev.managed || s == K::UNMANAGED {
        return "Not managed".to_string();
    }
    if dev.disabled {
        return "Disabled".to_string();
    }
    if s == K::ACTIVATED {
        return if dev.connection_id.is_empty() {
            "Connected".to_string()
        } else {
            dev.connection_id.clone()
        };
    }
    if K::is_activating(s) {
        return if s >= K::IP_CONFIG {
            "Identifying…".to_string()
        } else {
            "Connecting…".to_string()
        };
    }
    if s == K::DEACTIVATING {
        return "Disconnecting…".to_string();
    }
    if s == K::UNAVAILABLE {
        if dev.kind == "ethernet" && !dev.carrier {
            return "Network cable unplugged".to_string();
        }
        if dev.kind == "wifi" {
            return "Wi-Fi is turned off".to_string();
        }
        if dev.firmware_missing {
            return "Driver firmware missing".to_string();
        }
        return "Not available".to_string();
    }
    if s == K::FAILED {
        return "Connection failed".to_string();
    }
    if dev.kind == "wifi" {
        return "Not connected".to_string();
    }
    "Disconnected".to_string()
}

pub fn ip_connectivity_text(dev: &Device, fam: u8) -> &'static str {
    let (n, addrs) = if fam == 4 {
        (dev.ip4_connectivity, &dev.ip4.addresses)
    } else {
        (dev.ip6_connectivity, &dev.ip6.addresses)
    };
    if addrs.is_empty() {
        return "No network access";
    }
    if fam == 6 && addrs.iter().all(|(a, _)| is_ipv6_link_local(a)) {
        return "No network access";
    }
    match n {
        4 => "Internet",
        3 => "No Internet access",
        2 => "Sign-in page (portal)",
        1 => "Local network",
        _ => "Connected",
    }
}

pub fn usb_tether_devices(snap: &NetworkSnapshot) -> Vec<&Device> {
    let mut devs: Vec<&Device> = snap
        .devices
        .iter()
        .filter(|d| d.usb_tether.is_some())
        .collect();
    devs.sort_by(|a, b| {
        let a_on = a.state == K::ACTIVATED;
        let b_on = b.state == K::ACTIVATED;
        let a_ip = a
            .usb_tether
            .as_ref()
            .is_some_and(|u| u.kind == UsbTetherKind::IPhone);
        let b_ip = b
            .usb_tether
            .as_ref()
            .is_some_and(|u| u.kind == UsbTetherKind::IPhone);
        b_on.cmp(&a_on)
            .then_with(|| b_ip.cmp(&a_ip))
            .then_with(|| a.iface.cmp(&b.iface))
    });
    devs
}

pub fn display_conn_name(d: &Device) -> String {
    if let Some(ref ut) = d.usb_tether {
        return ut.display_title().to_string();
    }
    if !d.connection_id.is_empty() {
        return d.connection_id.clone();
    }
    d.iface.clone()
}

pub fn tile_name(snap: &NetworkSnapshot, d: &Device) -> String {
    if let Some(ref ut) = d.usb_tether {
        return ut.display_title().to_string();
    }
    if !d.connection_id.is_empty() {
        return d.connection_id.clone();
    }
    if d.kind == "wifi" {
        return "Wi-Fi".to_string();
    }
    if let Some(pp) = profile_for_device(snap, d) {
        if let Some(p) = find_profile(snap, &pp) {
            return p.id.clone();
        }
    }
    d.iface.clone()
}

/// Second line of an adapter in Network Connections (tile line 2 and the Details view's
/// Status column): the network for a connected adapter, otherwise its state.
pub fn adapter_status_line(d: &Device) -> String {
    if d.state == K::ACTIVATED {
        connected_line(d)
    } else {
        device_state_text(d)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterNav {
    Prev,
    Next,
    First,
    Last,
}

/// Keyboard selection in Network Connections: the adapter Up / Down / Home / End moves
/// to. With nothing (or a vanished adapter) selected, Up / Down pick the first one.
pub fn adapter_nav_step(ifaces: &[String], cur: Option<&str>, nav: AdapterNav) -> Option<String> {
    if ifaces.is_empty() {
        return None;
    }
    let last = ifaces.len() - 1;
    let pos = cur.and_then(|c| ifaces.iter().position(|i| i == c));
    let idx = match (nav, pos) {
        (AdapterNav::First, _) | (AdapterNav::Prev, None) | (AdapterNav::Next, None) => 0,
        (AdapterNav::Last, _) => last,
        (AdapterNav::Prev, Some(p)) => p.saturating_sub(1),
        (AdapterNav::Next, Some(p)) => (p + 1).min(last),
    };
    Some(ifaces[idx].clone())
}

pub fn connected_line(d: &Device) -> String {
    if d.kind == "wifi" {
        return if d.connection_id.is_empty() {
            "Connected".to_string()
        } else {
            d.connection_id.clone()
        };
    }
    match d.ip4_connectivity {
        K::CONN_FULL => "Network".to_string(),
        K::CONN_LIMITED => "No Internet access".to_string(),
        _ => "Connected".to_string(),
    }
}

pub fn adapter_properties(d: &Device) -> String {
    let mut rows: Vec<(String, String)> = Vec::new();
    let sp = speed_text(d.speed);
    if d.kind == "ethernet" {
        rows.push((
            "Link speed (Receive/Transmit)".into(),
            if sp.is_empty() {
                "Not connected".into()
            } else {
                format!("{sp}/{sp}")
            },
        ));
        if let Some(ref dup) = d.duplex {
            let mut c = dup.chars();
            let cap = match c.next() {
                None => String::new(),
                Some(ch) => ch.to_uppercase().collect::<String>() + c.as_str(),
            };
            rows.push(("Duplex".into(), cap));
        }
    } else if d.kind == "wifi" && !sp.is_empty() {
        rows.push(("Link speed".into(), sp));
    }
    for (a, p) in &d.ip6.addresses {
        let label = if is_ipv6_link_local(a) {
            "Link-local IPv6 address"
        } else {
            "IPv6 address"
        };
        rows.push((label.into(), format!("{a}/{p}")));
    }
    if !d.ip6.dns.is_empty() {
        rows.push(("IPv6 DNS servers".into(), d.ip6.dns.join(", ")));
    }
    for (a, p) in &d.ip4.addresses {
        rows.push((
            "IPv4 address".into(),
            format!("{a} ({})", prefix_to_mask(*p)),
        ));
    }
    if !d.ip4.gateway.is_empty() {
        rows.push(("IPv4 default gateway".into(), d.ip4.gateway.clone()));
    }
    if !d.ip4.dns.is_empty() {
        rows.push(("IPv4 DNS servers".into(), d.ip4.dns.join(", ")));
    }
    if !d.description.is_empty() {
        rows.push(("Description".into(), d.description.clone()));
    }
    if !d.driver.is_empty() {
        rows.push(("Driver".into(), d.driver.clone()));
    }
    rows.push(("Physical address (MAC)".into(), d.hw.clone()));
    rows.push(("Interface".into(), d.iface.clone()));
    rows.into_iter()
        .map(|(k, v)| format!("{k}:  {v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn detail_rows(d: &Device) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let mut suffix_parts = d.ip4.domains.clone();
    suffix_parts.extend(d.ip4.searches.clone());
    let dns_suffix = if !suffix_parts.is_empty() {
        suffix_parts.join(", ")
    } else {
        d.dhcp4.get("domain_name").cloned().unwrap_or_default()
    };
    rows.push(("Connection-specific DNS suffix".into(), dns_suffix));
    rows.push((
        "Description".into(),
        if d.description.is_empty() {
            K::kind_word(&d.kind)
        } else {
            d.description.clone()
        },
    ));
    rows.push(("Physical address".into(), d.hw.replace(':', "-")));
    rows.push((
        "DHCP enabled".into(),
        if d.dhcp4.is_empty() {
            "No".into()
        } else {
            "Yes".into()
        },
    ));
    for (a, p) in &d.ip4.addresses {
        rows.push(("IPv4 address".into(), a.clone()));
        rows.push(("IPv4 subnet mask".into(), prefix_to_mask(*p)));
    }
    if let (Some(exp_s), Some(lt_s)) = (d.dhcp4.get("expiry"), d.dhcp4.get("dhcp_lease_time")) {
        if let (Ok(exp), Ok(lt)) = (exp_s.parse::<i64>(), lt_s.parse::<i64>()) {
            rows.push(("Lease obtained".into(), format_unix_time(exp - lt)));
            rows.push(("Lease expires".into(), format_unix_time(exp)));
        }
    }
    rows.push(("IPv4 default gateway".into(), d.ip4.gateway.clone()));
    if let Some(srv) = d.dhcp4.get("dhcp_server_identifier") {
        rows.push(("IPv4 DHCP server".into(), srv.clone()));
    }
    for (i, s) in d.ip4.dns.iter().enumerate() {
        rows.push((
            if i == 0 {
                "IPv4 DNS server".into()
            } else {
                String::new()
            },
            s.clone(),
        ));
    }
    for (a, p) in &d.ip6.addresses {
        let lbl = if is_ipv6_link_local(a) {
            "Link-local IPv6 address"
        } else {
            "IPv6 address"
        };
        rows.push((lbl.into(), format!("{a}/{p}")));
    }
    rows.push(("IPv6 default gateway".into(), d.ip6.gateway.clone()));
    for (i, s) in d.ip6.dns.iter().enumerate() {
        rows.push((
            if i == 0 {
                "IPv6 DNS server".into()
            } else {
                String::new()
            },
            s.clone(),
        ));
    }
    rows.push(("Interface".into(), d.iface.clone()));
    rows.push(("Driver".into(), d.driver.clone()));
    rows.push((
        "MTU".into(),
        if d.mtu > 0 {
            d.mtu.to_string()
        } else {
            String::new()
        },
    ));
    rows
}

pub fn format_unix_time(ts: i64) -> String {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return ts.to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

pub fn overview_text(snap: &NetworkSnapshot) -> String {
    let mut out = Vec::new();
    for d in visible_devices(snap, false) {
        out.push(format!(
            "Name:  {}",
            if d.connection_id.is_empty() {
                &d.iface
            } else {
                &d.connection_id
            }
        ));
        out.push(format!("Kind:  {}", K::kind_word(&d.kind)));
        out.push(format!("State:  {}", device_state_text(d)));
        if d.age.is_some() && d.state == K::ACTIVATED {
            out.push(format!("Duration:  {}", linkinfo::duration_text(d.age)));
        }
        out.push(adapter_properties(d));
        out.push(String::new());
    }
    if out.is_empty() {
        "No network adapters.".to_string()
    } else {
        out.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_formatting_helpers() {
        assert_eq!(prefix_to_mask(24), "255.255.255.0");
        assert_eq!(prefix_to_mask(16), "255.255.0.0");
        assert_eq!(prefix_to_mask(32), "255.255.255.255");
        assert_eq!(speed_text(0), "");
        assert_eq!(speed_text(100), "100 Mbps");
        assert_eq!(speed_text(1000), "1 Gbps");
        assert_eq!(speed_text(2500), "2.5 Gbps");
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(127 * 1024 * 1024), "127 MB");
        assert_eq!(format_num(9876543), "9,876,543");
        assert_eq!(bars(80), 4);
        assert_eq!(bars(55), 3);
        assert_eq!(bars(30), 2);
        assert_eq!(bars(10), 1);
        assert_eq!(bars(0), 0);
    }

    fn eth(iface: &str, state: u32, conn_id: &str) -> Device {
        Device {
            iface: iface.to_string(),
            kind: "ethernet".to_string(),
            state,
            managed: true,
            real: true,
            connection_id: conn_id.to_string(),
            ip4_connectivity: K::CONN_FULL,
            ..Default::default()
        }
    }

    #[test]
    fn adapter_status_line_never_repeats_the_name() {
        // Details view's Status column used to show "Wired connection 1" again for a
        // connected adapter while the tile showed "Network".
        let d = eth("enp1s0", K::ACTIVATED, "Wired connection 1");
        assert_eq!(adapter_status_line(&d), "Network");
        assert_eq!(adapter_status_line(&d), connected_line(&d));
        let mut off = eth("enp2s0", K::UNAVAILABLE, "");
        off.carrier = false;
        assert_eq!(adapter_status_line(&off), "Network cable unplugged");
    }

    #[test]
    fn unplugged_adapter_named_after_its_profile() {
        // The Ethernet page and the Status title showed "enp2s0" while Network
        // Connections showed the profile name for the same adapter.
        let off = eth("enp2s0", K::UNAVAILABLE, "");
        let snap = NetworkSnapshot {
            devices: vec![off.clone()],
            profiles: vec![ProfileSummary {
                path: "/p/2".to_string(),
                id: "Wired connection 2".to_string(),
                prof_type: "802-3-ethernet".to_string(),
                interface: "enp2s0".to_string(),
                autoconnect: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(tile_name(&snap, &off), "Wired connection 2");
        let bare = NetworkSnapshot::default();
        assert_eq!(tile_name(&bare, &off), "enp2s0");
    }

    #[test]
    fn adapter_keyboard_navigation() {
        let l: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert_eq!(adapter_nav_step(&l, None, AdapterNav::Next).as_deref(), Some("a"));
        assert_eq!(adapter_nav_step(&l, None, AdapterNav::Prev).as_deref(), Some("a"));
        assert_eq!(adapter_nav_step(&l, Some("a"), AdapterNav::Next).as_deref(), Some("b"));
        assert_eq!(adapter_nav_step(&l, Some("c"), AdapterNav::Next).as_deref(), Some("c"));
        assert_eq!(adapter_nav_step(&l, Some("b"), AdapterNav::Prev).as_deref(), Some("a"));
        assert_eq!(adapter_nav_step(&l, Some("a"), AdapterNav::Prev).as_deref(), Some("a"));
        assert_eq!(adapter_nav_step(&l, Some("b"), AdapterNav::Last).as_deref(), Some("c"));
        assert_eq!(adapter_nav_step(&l, Some("c"), AdapterNav::First).as_deref(), Some("a"));
        assert_eq!(adapter_nav_step(&l, Some("gone"), AdapterNav::Next).as_deref(), Some("a"));
        assert_eq!(adapter_nav_step(&[], Some("a"), AdapterNav::Next), None);
    }

    #[test]
    fn test_security_detection() {
        assert_eq!(security_of(0, 0, 0), "open");
        assert_eq!(security_of(K::AP_PRIVACY, 0, 0), "wep");
        assert_eq!(security_of(0, K::SEC_KEY_MGMT_PSK, 0), "wpa-psk");
        assert_eq!(security_of(0, 0, K::SEC_KEY_MGMT_SAE), "sae");
        assert_eq!(security_of(0, 0, K::SEC_KEY_MGMT_8021X), "wpa-eap");
    }

    #[test]
    fn test_tunnel_iface_allowlist_rejects_physical_adapters() {
        assert!(is_valid_tunnel_iface("tun+"));
        assert!(is_valid_tunnel_iface("tun0"));
        assert!(is_valid_tunnel_iface("wg+"));
        assert!(is_valid_tunnel_iface("wg-office"));
        assert!(is_valid_tunnel_iface("tap0"));
        assert!(is_valid_tunnel_iface("ppp0"));
        assert!(!is_valid_tunnel_iface("enp5s0"));
        assert!(!is_valid_tunnel_iface("wlan0"));
        assert!(!is_valid_tunnel_iface("eth0"));
        assert!(!is_valid_tunnel_iface("lo"));
        assert!(!is_valid_tunnel_iface("+"));
        assert!(!is_valid_tunnel_iface("tun0;id"));
        assert!(!is_valid_tunnel_iface("tunnel_eth0"));

        assert!(!is_tunnel_device(&eth("enp5s0", K::ACTIVATED, "Wired")));
        let wg_dev = Device {
            iface: "wg0".into(),
            ip_iface: "wg0".into(),
            kind: "wireguard".into(),
            ..Default::default()
        };
        assert!(is_tunnel_device(&wg_dev));
    }

    #[test]
    fn test_vpn_allow_lan_safe_by_default_and_dns_leak_checks_v4_v6_and_search() {
        use std::collections::HashMap;
        use zbus::zvariant::{OwnedValue, Value};

        let mut raw: RawProfile = HashMap::new();
        let mut conn = HashMap::new();
        conn.insert("id".into(), OwnedValue::try_from(Value::from("Work VPN")).unwrap());
        conn.insert("uuid".into(), OwnedValue::try_from(Value::from("vpn-uuid-1")).unwrap());
        conn.insert("type".into(), OwnedValue::try_from(Value::from("wireguard")).unwrap());
        raw.insert("connection".into(), conn);

        // Safe-by-default: no user.data["nfua.allow-lan"] => allow_lan == false, dns_leak == false.
        let s0 = summarize_profile("/p/vpn", &raw);
        assert!(!s0.allow_lan, "allow_lan must default to false");
        assert!(!s0.dns_leak, "dns_leak must default to false");

        // Explicit user.data["nfua.allow-lan"] = "1" => true, "0" => false.
        crate::actions::apply_vpn_allow_lan_raw(&mut raw, true);
        assert!(summarize_profile("/p/vpn", &raw).allow_lan);
        crate::actions::apply_vpn_allow_lan_raw(&mut raw, false);
        assert!(!summarize_profile("/p/vpn", &raw).allow_lan);

        // IPv4 dns-priority < 0 alone WITHOUT "~." search or IPv6 must NOT claim dns_leak == true.
        let mut v4 = HashMap::new();
        v4.insert("dns-priority".into(), OwnedValue::try_from(Value::from(-50i32)).unwrap());
        raw.insert("ipv4".into(), v4);
        assert!(!summarize_profile("/p/vpn", &raw).dns_leak);

        // Full DNS leak protection via apply_vpn_dns_leak_raw sets both ipv4 & ipv6 + "~.".
        crate::actions::apply_vpn_dns_leak_raw(&mut raw, true);
        assert!(summarize_profile("/p/vpn", &raw).dns_leak);

        // Disabling IPv6 still counts as protected when IPv4 has prio < 0 and "~.".
        raw.remove("ipv6");
        let mut v6_off = HashMap::new();
        v6_off.insert("method".into(), OwnedValue::try_from(Value::from("disabled")).unwrap());
        raw.insert("ipv6".into(), v6_off);
        assert!(summarize_profile("/p/vpn", &raw).dns_leak);
    }
}
