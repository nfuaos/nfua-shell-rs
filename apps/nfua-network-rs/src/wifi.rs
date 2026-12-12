//! Wi-Fi key validation, power saving configuration, and hotspot helpers (`wifi.py` parity).

use crate::nm::RawProfile;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use zbus::zvariant::{OwnedValue, Value};

pub const BANDS: &[(&str, &str)] = &[("", "Any available"), ("bg", "2.4 GHz"), ("a", "5 GHz")];
pub const HIDDEN_SECURITY: &[(&str, &str)] = &[
    ("wpa-psk", "WPA2-Personal"),
    ("sae", "WPA3-Personal"),
    ("open", "Open"),
    ("wep", "WEP (outdated)"),
];

pub const PS_DEFAULT: u32 = 0;
pub const PS_IGNORE: u32 = 1;
pub const PS_DISABLE: u32 = 2;
pub const PS_ENABLE: u32 = 3;

pub const POWERSAVE_CHOICES: &[u32] = &[PS_DEFAULT, PS_ENABLE, PS_DISABLE, PS_IGNORE];

pub const POWERSAVE_WHY: &str = "Power saving lets the Wi-Fi adapter doze between packets: the battery lasts longer. The cost is slower replies (games, calls, remote desktop feel laggy) and, with some adapters and routers, dropped connections. Turn it off if Wi-Fi lags or drops out; leave it on for the longest battery life.";
pub const POWERSAVE_WHEN: &str =
    "Takes effect the next time this computer connects to the network.";

pub fn needs_key(security: &str) -> bool {
    matches!(security, "wpa-psk" | "sae" | "wep")
}

pub fn check_ssid(ssid: &str) -> Option<String> {
    if ssid.is_empty() {
        return Some("Enter the network name (SSID).".to_string());
    }
    if ssid.len() > 32 {
        return Some("A network name (SSID) is at most 32 bytes long.".to_string());
    }
    None
}

pub fn check_key(security: &str, key: &str) -> Option<String> {
    match security {
        "wpa-psk" => {
            if key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            if !(8..=63).contains(&key.len()) {
                return Some(
                    "The network security key is 8 to 63 characters long (or 64 hexadecimal digits)."
                        .to_string(),
                );
            }
            if key.bytes().any(|b| !(32..=126).contains(&b)) {
                return Some(
                    "The network security key can only use plain letters, digits, spaces and punctuation."
                        .to_string(),
                );
            }
            None
        }
        "sae" => {
            if key.is_empty() {
                return Some("Enter the network security key.".to_string());
            }
            if key.len() > 128 {
                return Some("The network security key is too long.".to_string());
            }
            None
        }
        "wep" => {
            if matches!(key.len(), 5 | 13)
                || (matches!(key.len(), 10 | 26) && key.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                None
            } else {
                Some("A WEP key is 5 or 13 characters, or 10 or 26 hexadecimal digits.".to_string())
            }
        }
        "wpa-eap" => Some("Enterprise Wi-Fi (802.1X sign-in) is not supported here yet.".to_string()),
        _ => None,
    }
}

pub fn check_hotspot(
    name: &str,
    password: &str,
    band: &str,
    allow_empty_password: bool,
) -> Option<(&'static str, String)> {
    if let Some(bad) = check_ssid(name) {
        return Some(("name", bad));
    }
    if !(allow_empty_password && password.is_empty()) {
        if let Some(bad) = check_key("wpa-psk", password) {
            return Some(("password", bad));
        }
    }
    if !BANDS.iter().any(|(b, _)| *b == band) {
        return Some(("band", "Choose a band: any, 2.4 GHz or 5 GHz.".to_string()));
    }
    None
}

pub fn generate_uuid_v4() -> String {
    if let Ok(u) = fs::read_to_string("/proc/sys/kernel/random/uuid") {
        let s = u.trim();
        if s.len() == 36 {
            return s.to_string();
        }
    }
    let mut b = [0u8; 16];
    if csprng_fill(&mut b).is_err() {
        use std::io::Read;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let _ = f.read_exact(&mut b);
        }
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Build a NetworkManager `802-11-wireless-security` section for `security` and `key`.
pub fn wireless_security_section(security: &str, key: &str) -> Option<HashMap<String, OwnedValue>> {
    let mut sec: HashMap<String, OwnedValue> = HashMap::new();
    match security {
        "wpa-psk" | "sae" => {
            sec.insert("key-mgmt".into(), OwnedValue::try_from(Value::from(security)).unwrap());
            sec.insert("psk".into(), OwnedValue::try_from(Value::from(key)).unwrap());
            Some(sec)
        }
        "wep" => {
            sec.insert("key-mgmt".into(), OwnedValue::try_from(Value::from("none")).unwrap());
            sec.insert("wep-key0".into(), OwnedValue::try_from(Value::from(key)).unwrap());
            sec.insert("wep-key-type".into(), OwnedValue::try_from(Value::from(1u32)).unwrap());
            sec.insert("auth-alg".into(), OwnedValue::try_from(Value::from("open")).unwrap());
            Some(sec)
        }
        "owe" => {
            sec.insert("key-mgmt".into(), OwnedValue::try_from(Value::from("owe")).unwrap());
            Some(sec)
        }
        _ => None,
    }
}

/// Build a fresh NetworkManager Wi-Fi connection `RawProfile` (`wifi.py::new_profile` parity).
pub fn new_profile_raw(
    ssid: &str,
    security: &str,
    key: &str,
    autoconnect: bool,
    hidden: bool,
) -> RawProfile {
    let mut raw: RawProfile = HashMap::new();
    let mut conn: HashMap<String, OwnedValue> = HashMap::new();
    conn.insert("id".into(), OwnedValue::try_from(Value::from(ssid)).unwrap());
    conn.insert(
        "uuid".into(),
        OwnedValue::try_from(Value::from(generate_uuid_v4())).unwrap(),
    );
    conn.insert(
        "type".into(),
        OwnedValue::try_from(Value::from("802-11-wireless")).unwrap(),
    );
    conn.insert(
        "autoconnect".into(),
        OwnedValue::try_from(Value::from(autoconnect)).unwrap(),
    );
    raw.insert("connection".into(), conn);

    let mut wl: HashMap<String, OwnedValue> = HashMap::new();
    wl.insert(
        "ssid".into(),
        OwnedValue::try_from(Value::from(ssid.as_bytes().to_vec())).unwrap(),
    );
    wl.insert(
        "mode".into(),
        OwnedValue::try_from(Value::from("infrastructure")).unwrap(),
    );
    if hidden {
        wl.insert("hidden".into(), OwnedValue::try_from(Value::from(true)).unwrap());
    }
    raw.insert("802-11-wireless".into(), wl);

    if let Some(sec) = wireless_security_section(security, key) {
        raw.insert("802-11-wireless-security".into(), sec);
    }

    let mut ip4: HashMap<String, OwnedValue> = HashMap::new();
    ip4.insert("method".into(), OwnedValue::try_from(Value::from("auto")).unwrap());
    raw.insert("ipv4".into(), ip4);

    let mut ip6: HashMap<String, OwnedValue> = HashMap::new();
    ip6.insert("method".into(), OwnedValue::try_from(Value::from("auto")).unwrap());
    raw.insert("ipv6".into(), ip6);

    raw
}

/// Build a Mobile Hotspot AP + shared IPv4 `RawProfile` (`wifi.py::hotspot_profile` parity).
pub fn hotspot_profile_raw(name: &str, password: &str, band: &str, iface: &str) -> RawProfile {
    let mut raw: RawProfile = HashMap::new();
    let mut conn: HashMap<String, OwnedValue> = HashMap::new();
    conn.insert("id".into(), OwnedValue::try_from(Value::from("Hotspot")).unwrap());
    conn.insert(
        "uuid".into(),
        OwnedValue::try_from(Value::from(generate_uuid_v4())).unwrap(),
    );
    conn.insert(
        "type".into(),
        OwnedValue::try_from(Value::from("802-11-wireless")).unwrap(),
    );
    conn.insert(
        "autoconnect".into(),
        OwnedValue::try_from(Value::from(false)).unwrap(),
    );
    if !iface.is_empty() {
        conn.insert(
            "interface-name".into(),
            OwnedValue::try_from(Value::from(iface)).unwrap(),
        );
    }
    raw.insert("connection".into(), conn);

    let mut wl: HashMap<String, OwnedValue> = HashMap::new();
    wl.insert(
        "ssid".into(),
        OwnedValue::try_from(Value::from(name.as_bytes().to_vec())).unwrap(),
    );
    wl.insert("mode".into(), OwnedValue::try_from(Value::from("ap")).unwrap());
    if !band.is_empty() {
        wl.insert("band".into(), OwnedValue::try_from(Value::from(band)).unwrap());
    }
    raw.insert("802-11-wireless".into(), wl);

    let mut sec: HashMap<String, OwnedValue> = HashMap::new();
    sec.insert("key-mgmt".into(), OwnedValue::try_from(Value::from("wpa-psk")).unwrap());
    sec.insert("psk".into(), OwnedValue::try_from(Value::from(password)).unwrap());
    sec.insert(
        "proto".into(),
        OwnedValue::try_from(Value::from(vec!["rsn".to_string()])).unwrap(),
    );
    sec.insert(
        "pairwise".into(),
        OwnedValue::try_from(Value::from(vec!["ccmp".to_string()])).unwrap(),
    );
    sec.insert(
        "group".into(),
        OwnedValue::try_from(Value::from(vec!["ccmp".to_string()])).unwrap(),
    );
    sec.insert("psk-flags".into(), OwnedValue::try_from(Value::from(0u32)).unwrap());
    raw.insert("802-11-wireless-security".into(), sec);

    let mut ip4: HashMap<String, OwnedValue> = HashMap::new();
    ip4.insert("method".into(), OwnedValue::try_from(Value::from("shared")).unwrap());
    raw.insert("ipv4".into(), ip4);

    let mut ip6: HashMap<String, OwnedValue> = HashMap::new();
    ip6.insert("method".into(), OwnedValue::try_from(Value::from("ignore")).unwrap());
    raw.insert("ipv6".into(), ip6);

    raw
}

fn csprng_fill(buf: &mut [u8]) -> Result<(), ()> {
    let mut off = 0;
    while off < buf.len() {
        // SAFETY: `buf[off..]` is valid writable slice of `len - off` bytes.
        let n = unsafe {
            libc::getrandom(
                buf[off..].as_mut_ptr().cast(),
                buf.len() - off,
                0,
            )
        };
        if n > 0 {
            off += n as usize;
        } else if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(());
        } else {
            return Err(());
        }
    }
    Ok(())
}

pub fn random_password(n: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let limit = 256 - (256 % ALPHABET.len());
    let mut out = String::with_capacity(n);
    let mut buf = [0u8; 64];
    while out.len() < n {
        if csprng_fill(&mut buf).is_err() {
            // Fallback to /dev/urandom rather than predictable timestamp/PID PRNG.
            use std::io::Read;
            let Ok(mut f) = fs::File::open("/dev/urandom") else {
                break;
            };
            if f.read_exact(&mut buf).is_err() {
                break;
            }
        }
        for &b in &buf {
            if (b as usize) < limit {
                out.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
                if out.len() == n {
                    break;
                }
            }
        }
    }
    out
}

pub fn powersave_word(value: u32) -> String {
    match value {
        PS_DEFAULT => "default".to_string(),
        PS_IGNORE => "ignore".to_string(),
        PS_DISABLE => "off".to_string(),
        PS_ENABLE => "on".to_string(),
        other => other.to_string(),
    }
}

pub fn powersave_text(value: u32) -> &'static str {
    match value {
        PS_DEFAULT => "Use the system default",
        PS_ENABLE => "On: saves battery",
        PS_DISABLE => "Off: fastest replies, fewest drop-outs",
        PS_IGNORE => "Leave it to the adapter's driver",
        _ => "Unknown",
    }
}

pub fn powersave_of_word(word: &str) -> Option<u32> {
    match word.trim().to_ascii_lowercase().as_str() {
        "default" => Some(PS_DEFAULT),
        "ignore" => Some(PS_IGNORE),
        "off" | "disable" | "disabled" => Some(PS_DISABLE),
        "on" | "enable" | "enabled" => Some(PS_ENABLE),
        _ => None,
    }
}

fn nm_conf_files(root: &str) -> Vec<PathBuf> {
    let base_root = if root.is_empty() {
        Path::new("/")
    } else {
        Path::new(root)
    };
    let mut files = vec![base_root.join("etc/NetworkManager/NetworkManager.conf")];
    let mut named: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in [
        "usr/lib/NetworkManager/conf.d",
        "run/NetworkManager/conf.d",
        "etc/NetworkManager/conf.d",
    ] {
        let p = base_root.join(dir);
        if let Ok(rd) = fs::read_dir(&p) {
            for ent in rd.flatten() {
                let path = ent.path();
                if path.extension().and_then(|s| s.to_str()) == Some("conf") {
                    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                        named.insert(name.to_string(), path);
                    }
                }
            }
        }
    }
    files.extend(named.into_values());
    files
}

/// Read NetworkManager's effective default `wifi.powersave` value from conf files (read-only).
pub fn powersave_default(root: &str) -> (u32, String) {
    let mut val = PS_IGNORE;
    let mut src = String::new();
    for path in nm_conf_files(root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let mut sections: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let mut cur_sec = String::new();
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
                continue;
            }
            if l.starts_with('[') && l.ends_with(']') {
                cur_sec = l[1..l.len() - 1].trim().to_string();
                sections.entry(cur_sec.clone()).or_default();
                continue;
            }
            if !cur_sec.is_empty() {
                if let Some((k, v)) = l.split_once('=') {
                    sections
                        .entry(cur_sec.clone())
                        .or_default()
                        .push((k.trim().to_string(), v.trim().to_string()));
                }
            }
        }
        let mut order: Vec<String> = sections
            .keys()
            .filter(|s| s.starts_with("connection-"))
            .cloned()
            .collect();
        if sections.contains_key("connection") {
            order.push("connection".to_string());
        }
        for sec in order {
            let entries = &sections[&sec];
            if entries.iter().any(|(k, _)| k == "match-device") {
                continue;
            }
            if let Some((_, raw_v)) = entries.iter().rev().find(|(k, _)| k == "wifi.powersave") {
                if let Ok(v) = raw_v.parse::<u32>() {
                    if matches!(v, PS_IGNORE | PS_DISABLE | PS_ENABLE) {
                        val = v;
                        src = path.to_string_lossy().to_string();
                        break;
                    }
                }
            }
        }
    }
    (val, src)
}

pub fn powersave_items(current: u32) -> Vec<(u32, String)> {
    let root = env::var("NFUA_NETWORK_NMCONF").unwrap_or_default();
    let (dflt, _) = powersave_default(&root);
    let dflt_word = powersave_text(dflt)
        .split(':')
        .next()
        .unwrap_or("ignore")
        .to_ascii_lowercase();
    let mut rows = Vec::new();
    for &v in POWERSAVE_CHOICES {
        let mut txt = powersave_text(v).to_string();
        if v == PS_DEFAULT {
            txt.push_str(&format!(" (here: {dflt_word})"));
        }
        rows.push((v, txt));
    }
    if current > 3 {
        rows.push((current, format!("Value {current} (set elsewhere)")));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check_key_rules() {
        assert!(check_key("wpa-psk", "1234567").is_some());
        assert!(check_key("wpa-psk", "12345678").is_none());
        assert!(check_key("wpa-psk", &"a".repeat(64)).is_none());
        assert!(check_key("wep", "12345").is_none());
        assert!(check_key("wep", "1234").is_some());
        assert!(check_key("wpa-eap", "secret").is_some());
    }

    #[test]
    fn test_powersave_words() {
        assert_eq!(powersave_of_word("off"), Some(PS_DISABLE));
        assert_eq!(powersave_of_word("enable"), Some(PS_ENABLE));
        assert_eq!(powersave_of_word("default"), Some(PS_DEFAULT));
        assert_eq!(powersave_word(PS_DISABLE), "off");
    }

    #[test]
    fn test_random_password_uses_csprng_and_valid_alphabet() {
        let p1 = random_password(16);
        let p2 = random_password(16);
        assert_eq!(p1.len(), 16);
        assert_eq!(p2.len(), 16);
        assert_ne!(p1, p2);
        assert!(p1.bytes().all(|b| b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&b)));
    }
}
