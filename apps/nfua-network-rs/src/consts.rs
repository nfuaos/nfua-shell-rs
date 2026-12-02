//! NetworkManager D-Bus constants, enum mappings, and display text matching `nfua-network`.

pub const APP: &str = "nfua-network";
pub const ID: &str = "network";
pub const NAME: &str = "Network Settings";
pub const ADAPTERS_NAME: &str = "Network Connections";
pub const VERSION: &str = "0.1.0";

pub const BUS: &str = "org.freedesktop.NetworkManager";
pub const ROOT: &str = "/org/freedesktop/NetworkManager";
pub const SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
pub const IFACE: &str = "org.freedesktop.NetworkManager";
pub const I_SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
pub const I_CONN: &str = "org.freedesktop.NetworkManager.Settings.Connection";
pub const I_DEVICE: &str = "org.freedesktop.NetworkManager.Device";
pub const I_WIRED: &str = "org.freedesktop.NetworkManager.Device.Wired";
pub const I_WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
pub const I_AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
pub const I_ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
pub const I_IP4: &str = "org.freedesktop.NetworkManager.IP4Config";
pub const I_IP6: &str = "org.freedesktop.NetworkManager.IP6Config";
pub const I_DHCP4: &str = "org.freedesktop.NetworkManager.DHCP4Config";
pub const I_DHCP6: &str = "org.freedesktop.NetworkManager.DHCP6Config";
pub const NO_PATH: &str = "/";

pub const PAGES: &[&str] = &[
    "status",
    "ethernet",
    "wifi",
    "airplane",
    "hotspot",
    "vpn",
    "proxy",
    "adapters",
    "reset",
];

pub const NAV_PAGES: &[(&str, &str, &str)] = &[
    ("status", "Status", "network.nav-status"),
    ("ethernet", "Ethernet", "network.nav-ethernet"),
    ("wifi", "Wi-Fi", "network.nav-wifi"),
    ("airplane", "Airplane mode", "network.nav-airplane"),
    ("hotspot", "Mobile hotspot", "network.nav-hotspot"),
    ("vpn", "VPN", "network.nav-vpn"),
    ("proxy", "Proxy", "network.nav-proxy"),
];

// NMDeviceState
pub const UNMANAGED: u32 = 10;
pub const UNAVAILABLE: u32 = 20;
pub const DISCONNECTED: u32 = 30;
pub const PREPARE: u32 = 40;
pub const CONFIG: u32 = 50;
pub const NEED_AUTH: u32 = 60;
pub const IP_CONFIG: u32 = 70;
pub const IP_CHECK: u32 = 80;
pub const SECONDARIES: u32 = 90;
pub const ACTIVATED: u32 = 100;
pub const DEACTIVATING: u32 = 110;
pub const FAILED: u32 = 120;

pub fn is_activating(state: u32) -> bool {
    matches!(
        state,
        PREPARE | CONFIG | NEED_AUTH | IP_CONFIG | IP_CHECK | SECONDARIES
    )
}

// NMDeviceStateReason
pub const R_NO_SECRETS: u32 = 7;
pub const R_SUPPLICANT_DISCONNECT: u32 = 8;
pub const R_SUPPLICANT_TIMEOUT: u32 = 11;

pub fn is_wrong_key_reason(reason: u32) -> bool {
    matches!(
        reason,
        R_NO_SECRETS | R_SUPPLICANT_DISCONNECT | R_SUPPLICANT_TIMEOUT
    )
}

pub fn reason_word(reason: u32) -> &'static str {
    match reason {
        4 => "the settings could not be applied",
        5 => "no IP address was offered",
        6 => "the IP address expired",
        7 => "the network asked for a key that was not given or not accepted",
        8 => "the Wi-Fi network ended the connection",
        9 => "the Wi-Fi settings were not accepted",
        10 => "the Wi-Fi connection failed",
        11 => "the Wi-Fi network did not answer in time",
        15 => "the address service could not start",
        16 => "the address service failed",
        17 => "no IP address was offered",
        35 => "the adapter's firmware is missing",
        36 => "the adapter was removed",
        38 => "the connection profile was removed",
        39 => "you disconnected it",
        40 => "the cable was unplugged",
        53 => "the network was not found",
        _ => "",
    }
}

// NMActiveConnectionState
pub const AC_ACTIVATING: u32 = 1;
pub const AC_ACTIVATED: u32 = 2;
pub const AC_DEACTIVATING: u32 = 3;

// NMConnectivityState
pub const CONN_UNKNOWN: u32 = 0;
pub const CONN_NONE: u32 = 1;
pub const CONN_PORTAL: u32 = 2;
pub const CONN_LIMITED: u32 = 3;
pub const CONN_FULL: u32 = 4;

pub fn connectivity_word(n: u32) -> &'static str {
    match n {
        0 => "Unknown",
        1 => "No network access",
        2 => "Sign-in page (portal)",
        3 => "No Internet access",
        4 => "Internet",
        _ => "Unknown",
    }
}

// NMMetered
pub const METERED_YES: u32 = 1;
pub const METERED_NO: u32 = 2;
pub const METERED_GUESS_YES: u32 = 3;

// NM80211ApFlags / SecurityFlags
pub const AP_PRIVACY: u32 = 0x1;
pub const SEC_KEY_MGMT_PSK: u32 = 0x100;
pub const SEC_KEY_MGMT_8021X: u32 = 0x200;
pub const SEC_KEY_MGMT_SAE: u32 = 0x400;
pub const SEC_KEY_MGMT_OWE: u32 = 0x800;
pub const SEC_KEY_MGMT_OWE_TM: u32 = 0x1000;
pub const SEC_KEY_MGMT_EAP_SUITE_B_192: u32 = 0x2000;

pub fn security_word(sec: &str) -> &'static str {
    match sec {
        "open" => "Open",
        "wep" => "Secured (WEP, outdated)",
        "wpa-psk" => "Secured",
        "sae" => "Secured (WPA3)",
        "owe" => "Open (encrypted)",
        "wpa-eap" => "Secured (enterprise)",
        _ => "Secured",
    }
}

// NMCheckpointCreateFlags & Update2Flags
pub const CP_DELETE_NEW_CONNECTIONS: u32 = 0x2;
pub const UPDATE2_TO_DISK: u32 = 0x1;

// Ethernet Wake-on-LAN
pub const WOL_DEFAULT: u32 = 0x1;
pub const WOL_MAGIC: u32 = 0x40;

// Wi-Fi capabilities
pub const WIFI_CAP_AP: u32 = 0x40;
pub const WIFI_MODE_AP: u32 = 3;
pub const HOTSPOT_NAME: &str = "Hotspot";
pub const HOTSPOT_MAX: usize = 8;

pub fn device_kind(dev_type: u32) -> &'static str {
    match dev_type {
        0 => "unknown",
        1 => "ethernet",
        2 => "wifi",
        5 => "bluetooth",
        6 => "olpc-mesh",
        7 => "wimax",
        8 => "modem",
        9 => "infiniband",
        10 => "bond",
        11 => "vlan",
        12 => "adsl",
        13 => "bridge",
        14 => "generic",
        15 => "team",
        16 => "tun",
        17 => "ip-tunnel",
        18 => "macvlan",
        19 => "vxlan",
        20 => "veth",
        21 => "macsec",
        22 => "dummy",
        23 => "ppp",
        24 => "ovs-interface",
        25 => "ovs-port",
        26 => "ovs-bridge",
        27 => "wpan",
        28 => "6lowpan",
        29 => "wireguard",
        30 => "wifi-p2p",
        31 => "vrf",
        32 => "loopback",
        33 => "hsr",
        34 => "ipvlan",
        _ => "other",
    }
}

pub fn profile_kind(prof_type: &str) -> &'static str {
    match prof_type {
        "802-3-ethernet" => "ethernet",
        "802-11-wireless" => "wifi",
        "bridge" => "bridge",
        "bond" => "bond",
        "vlan" => "vlan",
        "vpn" => "vpn",
        "wireguard" => "wireguard",
        "gsm" | "cdma" => "modem",
        "bluetooth" => "bluetooth",
        "loopback" => "loopback",
        "tun" => "tun",
        "team" => "team",
        "" => "other",
        _ => "other",
    }
}

pub fn kind_word(kind: &str) -> String {
    match kind {
        "ethernet" => "Ethernet".into(),
        "wifi" => "Wi-Fi".into(),
        "bluetooth" => "Bluetooth".into(),
        "modem" => "Mobile broadband".into(),
        "bridge" => "Bridge".into(),
        "bond" => "Bond".into(),
        "vlan" => "VLAN".into(),
        "team" => "Team".into(),
        "tun" => "VPN tunnel".into(),
        "wireguard" => "WireGuard VPN".into(),
        "ip-tunnel" => "IP tunnel".into(),
        "loopback" => "Loopback".into(),
        "veth" => "Virtual Ethernet".into(),
        "macvlan" | "dummy" => "Virtual adapter".into(),
        "generic" => "Network adapter".into(),
        "vpn" => "VPN".into(),
        "" => "Network adapter".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                None => "Network adapter".into(),
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
            }
        }
    }
}

pub fn is_hidden_kind(kind: &str) -> bool {
    matches!(kind, "loopback" | "wifi-p2p" | "ovs-port" | "ovs-bridge")
}

pub fn link_section(prof_type: &str) -> Option<&'static str> {
    match prof_type {
        "802-3-ethernet" => Some("802-3-ethernet"),
        "802-11-wireless" => Some("802-11-wireless"),
        _ => None,
    }
}

pub const LINK_CHOICES: &[(&str, &str)] = &[
    ("leave", "Leave as the driver sets it"),
    ("auto", "Auto negotiation"),
    ("10/half", "10 Mbps Half Duplex"),
    ("10/full", "10 Mbps Full Duplex"),
    ("100/half", "100 Mbps Half Duplex"),
    ("100/full", "100 Mbps Full Duplex"),
    ("1000/full", "1 Gbps Full Duplex"),
    ("2500/full", "2.5 Gbps Full Duplex"),
    ("5000/full", "5 Gbps Full Duplex"),
    ("10000/full", "10 Gbps Full Duplex"),
];

pub const PROP_ITEMS: &[(&str, &str, &str)] = &[
    (
        "ipv4",
        "Internet Protocol Version 4 (TCP/IPv4)",
        "The common Internet protocol: addresses like 192.0.2.10. Most networks need it.",
    ),
    (
        "ipv6",
        "Internet Protocol Version 6 (TCP/IPv6)",
        "The newer Internet protocol with longer addresses like 2001:db8::10. Leave it on unless it causes trouble.",
    ),
    (
        "lldp",
        "Link-Layer Topology Discovery (LLDP)",
        "Listens for what the switch or router at the other end of the cable says about itself (read-only).",
    ),
];
