//! Shared validation, GRUB, `/etc/environment`, `/etc/hosts`, mitigations, and
//! SHA-256 rules matching `nfua-sysprop/service/spservice.py` 1:1.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const SERVICE_VERSION: &str = "1.2";
pub const OSPROBER_HELPER_MIN: &str = "1.1";

pub const BUS_NAME: &str = "io.github.nfuaos.SysProp1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/SysProp1";
pub const IFACE_NAME: &str = "io.github.nfuaos.SysProp1";
pub const ERR_PREFIX: &str = "io.github.nfuaos.SysProp1.Error.";

#[cfg(test)]
pub const SAFE_ENV_NAMES: &[&str] = &[
    "LANG",
    "TZ",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
];

pub const SESSION_NAMES: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PWD",
    "SESSION_MANAGER",
];
pub const SESSION_PREFIXES: &[&str] = &["DBUS_", "XDG_"];

pub const SCALE_NAMES: &[&str] = &[
    "QT_SCREEN_SCALE_FACTORS",
    "QT_QPA_PLATFORMTHEME",
    "XCURSOR_THEME",
    "XCURSOR_SIZE",
];

pub const LOADER_PREFIXES: &[&str] = &["LD_"];
pub const LOADER_NAMES: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "PYTHONUSERBASE",
    "BASH_ENV",
    "ENV",
    "GTK_MODULES",
    "GTK3_MODULES",
    "GTK_PATH",
    "GIO_EXTRA_MODULES",
    "QT_PLUGIN_PATH",
    "QT_QPA_PLATFORM_PLUGIN_PATH",
    "GCONV_PATH",
    "PERL5LIB",
    "PERLLIB",
    "PERL5OPT",
    "RUBYLIB",
    "RUBYOPT",
    "NODE_OPTIONS",
    "JAVA_TOOL_OPTIONS",
    "JAVA_HOME",
    "EDITOR",
    "VISUAL",
    "PAGER",
];

pub const ESSENTIAL_PATH: &[&str] = &["/usr/bin", "/bin"];
pub const SYSTEM_PATH_DIRS: &[&str] = &[
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

pub const MAX_VALUE: usize = 8192;

pub const GRUB_KEYS: &[&str] = &[
    "GRUB_DEFAULT",
    "GRUB_TIMEOUT_STYLE",
    "GRUB_TIMEOUT",
    "GRUB_RECORDFAIL_TIMEOUT",
    "GRUB_DISABLE_OS_PROBER",
];

pub const OSPROBER_ID: &str = "osprober-";
#[cfg(test)]
pub const NOT_OS_IDS: &[&str] = &["uefi-firmware"];
#[cfg(test)]
pub const NOT_OS_CLASSES: &[&str] = &["memtest"];
pub const MITIGATIONS_CFG_NAME: &str = "60-nfua-mitigations.cfg";

pub const REG_NAME: &str = "RealTimeIsUniversal.reg";
pub const REG_TEXT: &str = concat!(
    "REGEDIT4\r\n\r\n",
    "; Dual boot with Linux: keep the hardware clock in UTC, as Linux does.\r\n",
    "; Import this file on the other OS (double-click, Yes), then restart it.\r\n",
    "; To undo: delete the value RealTimeIsUniversal under the key below.\r\n",
    "[HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\TimeZoneInformation]\r\n",
    "\"RealTimeIsUniversal\"=dword:00000001\r\n"
);

/// Exact REGEDIT4 ASCII + CRLF bytes for `RealTimeIsUniversal.reg`.
pub fn reg_bytes() -> &'static [u8] {
    REG_TEXT.as_bytes()
}

pub fn version_at_least(v: &str, want: &str) -> bool {
    let parse = |s: &str| -> Option<Vec<u32>> {
        s.trim().split('.').map(|p| p.parse::<u32>().ok()).collect()
    };
    match (parse(v), parse(want)) {
        (Some(a), Some(b)) => a >= b,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Variable name / value / hostname rules
// ---------------------------------------------------------------------------

pub fn name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn is_session_name(name: &str) -> bool {
    SESSION_NAMES.contains(&name) || SESSION_PREFIXES.iter().any(|p| name.starts_with(p))
}

pub fn is_loader_name(name: &str) -> bool {
    LOADER_NAMES.contains(&name) || LOADER_PREFIXES.iter().any(|p| name.starts_with(p))
}

#[cfg(test)]
pub fn is_safe_env_name(name: &str) -> bool {
    if SAFE_ENV_NAMES.contains(&name) {
        return true;
    }
    if let Some(rest) = name.strip_prefix("LC_") {
        return !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    }
    false
}

/// Folders in a system PATH that come before `/usr/bin` and `/bin` and are not in
/// `SYSTEM_PATH_DIRS`, plus any relative or empty entries anywhere.
pub fn path_prepends(value: &str) -> Vec<String> {
    let raw: Vec<&str> = value.split(':').collect();
    let parts: Vec<String> = raw
        .iter()
        .map(|p| {
            if p.is_empty() {
                String::new()
            } else {
                let t = p.trim_end_matches('/');
                if t.is_empty() {
                    "/".to_string()
                } else {
                    t.to_string()
                }
            }
        })
        .collect();
    let first = ESSENTIAL_PATH
        .iter()
        .filter_map(|e| parts.iter().position(|p| p == e))
        .min()
        .unwrap_or(parts.len());

    let mut out = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if i < first && !SYSTEM_PATH_DIRS.contains(&p.as_str()) {
            out.push(raw[i].to_string());
        }
    }
    for (i, p) in parts.iter().enumerate() {
        if i >= first && !p.starts_with('/') {
            out.push(raw[i].to_string());
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskKind {
    Session,
    Loader,
    Path,
}

impl RiskKind {
    pub fn words(self, name: &str) -> (String, &'static str) {
        match self {
            Self::Session => (
                format!("{name} is set by the sign-in itself (LightDM, systemd, your account)."),
                "If it is wrong, the next sign-in may show no windows at all or lose your files' places.",
            ),
            Self::Loader => (
                format!("{name} makes programs load or run extra code first (a library, module, plugin or start-up script)."),
                "Wrong code there can stop programs, sudo and the sign-in from starting, and it runs with the rights of every account that signs in.",
            ),
            Self::Path => (
                format!("{name} decides where every command is found."),
                "Without /usr/bin and /bin the sign-in, sudo and most commands are not found; a folder in front of the system's own (or a relative one) runs its programs instead of the real commands, also for root sign-ins.",
            ),
        }
    }
}

pub fn risk(name: &str, value: Option<&str>, system: bool) -> Option<RiskKind> {
    let Some(val) = value else {
        return if name == "PATH" {
            Some(RiskKind::Path)
        } else {
            None
        };
    };
    if is_session_name(name) {
        return Some(RiskKind::Session);
    }
    if is_loader_name(name) {
        return Some(RiskKind::Loader);
    }
    if name == "PATH" {
        let parts: Vec<String> = val
            .split(':')
            .map(|p| {
                let t = p.trim_end_matches('/');
                if t.is_empty() && !p.is_empty() {
                    "/".to_string()
                } else {
                    t.to_string()
                }
            })
            .collect();
        if !ESSENTIAL_PATH
            .iter()
            .all(|e| parts.iter().any(|p| p == e))
        {
            return Some(RiskKind::Path);
        }
        if system && !path_prepends(val).is_empty() {
            return Some(RiskKind::Path);
        }
    }
    None
}

pub fn check_system_value<'a>(name: &str, value: &'a str) -> Result<&'a str, String> {
    let shown_name: String = name.chars().take(40).collect();
    if value.len() > MAX_VALUE {
        return Err(format!(
            "the value of {shown_name} is longer than {MAX_VALUE} characters"
        ));
    }
    let mut bad: Vec<char> = value
        .chars()
        .filter(|&c| {
            matches!(c, '$' | '"' | '\'' | '\\' | '`') || (c as u32) < 32 || (c as u32) == 127
        })
        .collect();
    bad.sort_unstable();
    bad.dedup();
    if !bad.is_empty() {
        let shown: Vec<String> = bad
            .into_iter()
            .map(|c| match c {
                '\n' => "newline".to_string(),
                '\t' => "tab".to_string(),
                c if (c as u32) >= 32 => c.to_string(),
                c => format!("\\x{:02x}", c as u32),
            })
            .collect();
        return Err(format!(
            "the value of {shown_name} has characters a system variable cannot hold ({}): the sign-in (pam_env) and systemd would read them differently",
            shown.join(" ")
        ));
    }
    Ok(value)
}

/// Text shown instead of a value that looks like a secret (list views and `--list --values`).
pub const HIDDEN_VALUE: &str = "(hidden: looks like a secret)";

/// True when `hay` contains `needle` as a whole `_`-separated word (`DB_PASS`, `SSH_KEYS`).
fn has_word(hay: &str, needle: &str) -> bool {
    hay.split('_').any(|w| w == needle)
}

/// Variable names whose values are credentials (same word list as System Information).
/// Session paths that only share a word with them (`XAUTHORITY`, `SSH_AUTH_SOCK`,
/// `XDG_SESSION_ID`) stay visible.
pub fn is_secret_name(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    if up.is_empty()
        || matches!(up.as_str(), "XAUTHORITY" | "SSH_AUTH_SOCK" | "XDG_SESSION_ID" | "PWD" | "OLDPWD")
    {
        return false;
    }
    const SUBS: &[&str] = &[
        "TOKEN", "SECRET", "PASSW", "COOKIE", "CREDENTIAL", "AUTH", "PRIVATE", "SESSION_ID",
        "SESSIONID", "API_KEY", "APIKEY", "SIGNATURE", "BEARER", "EMAIL", "PASSPHRASE", "PASSCODE",
    ];
    SUBS.iter().any(|s| up.contains(s))
        || ["KEY", "KEYS", "PASS", "PAT", "PWD"].iter().any(|w| has_word(&up, w))
}

/// Values that are credentials whatever their name: well-known token prefixes and URLs
/// carrying a password (`scheme://user:pass@host`).
pub fn is_secret_value(value: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "glpat-",
        "sk-", "AKIA", "AIza", "hf_", "npm_", "pypi-",
    ];
    let v = value.trim().trim_matches(|c| c == '"' || c == '\'');
    let vb = v.as_bytes();
    let is_xox = vb.len() >= 13
        && vb.starts_with(b"xox")
        && matches!(vb[3], b'a' | b'b' | b'p' | b'r' | b's')
        && vb[4] == b'-';
    if is_xox || PREFIXES.iter().any(|p| v.starts_with(p) && v.len() >= p.len() + 8) {
        return true;
    }
    v.split(|c: char| c.is_whitespace() || c == ',' || c == ';').any(|part| {
        part.find("://").is_some_and(|i| {
            let rest = &part[i + 3..];
            let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
            auth.rfind('@').is_some_and(|at| auth[..at].contains(':'))
        })
    })
}

/// Value as a list shows it: secrets are replaced by [`HIDDEN_VALUE`] (Edit still shows it).
pub fn display_value(name: &str, value: &str) -> String {
    if !value.is_empty() && (is_secret_name(name) || is_secret_value(value)) {
        HIDDEN_VALUE.to_string()
    } else {
        value.to_string()
    }
}

/// Variables an automation / agent session adds to the environment it starts programs from
/// (same prefixes as the read-only gate). They are not part of the desktop session and carry
/// conversation ids and tokens, so the session list leaves them out.
pub fn is_agent_session_var(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    up == "AI_AGENT" || nfua_common_rs::agent_gate::is_secret_env_key(up.as_bytes())
}

/// Rows of "Variables of this session": (name, value as shown, where it comes from), sorted
/// by name, agent-session variables left out and secret-looking values hidden.
pub fn session_source_rows(
    session: &HashMap<String, String>,
    sources: &BTreeMap<String, Vec<String>>,
) -> Vec<(String, String, String)> {
    let mut rows: Vec<(String, String, String)> = session
        .iter()
        .filter(|(k, _)| !is_agent_session_var(k))
        .map(|(k, v)| {
            let from = sources.get(k).map(|v| v.join("; ")).unwrap_or_default();
            (k.clone(), display_value(k, v), from)
        })
        .collect();
    rows.sort_by_key(|a| a.0.to_uppercase());
    rows
}

pub fn check_hostname(name: &str) -> Result<&str, String> {
    let valid_len = !name.is_empty() && name.len() <= 63;
    let valid_chars = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let no_edge_hyphen = !name.starts_with('-') && !name.ends_with('-');
    let all_digits = !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
    if !valid_len || !valid_chars || !no_edge_hyphen || all_digits {
        let shown: String = name.chars().take(40).collect();
        return Err(format!(
            "the computer name {shown:?} is not allowed: 1 to 63 letters, digits and hyphens, not starting or ending with a hyphen, not only digits"
        ));
    }
    Ok(name)
}

// ---------------------------------------------------------------------------
// Compact pure-Rust SHA-256 (FIPS 180-4)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256_bytes(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in msg.as_chunks::<64>().0 {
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
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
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

    let mut hex = String::with_capacity(64);
    for word in h {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

pub fn sha256_file(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) => sha256_bytes(&bytes),
        Err(_) => String::new(),
    }
}

pub fn read_text(path: &Path) -> String {
    fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// /etc/environment parsing
// ---------------------------------------------------------------------------

pub fn unquote_simple(v: &str) -> String {
    let t = v.trim();
    if t.len() >= 2 {
        let bytes = t.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            return t[1..t.len() - 1].to_string();
        }
    }
    t.to_string()
}

pub fn parse_environment(text: &str) -> Vec<(String, String, usize)> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        let rest = trimmed
            .strip_prefix("export")
            .and_then(|r| {
                if r.starts_with(char::is_whitespace) {
                    Some(r.trim_start())
                } else {
                    None
                }
            })
            .unwrap_or(trimmed);
        if let Some((k, v)) = rest.split_once('=') {
            let key = k.trim_end();
            if name_ok(key) {
                out.push((key.to_string(), unquote_simple(v), i));
            }
        }
    }
    out
}

pub fn environment_values(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (k, v, _) in parse_environment(text) {
        map.insert(k, v);
    }
    map
}

// ---------------------------------------------------------------------------
// /etc/hosts parsing
// ---------------------------------------------------------------------------

pub fn hosts_names(text: &str) -> Vec<String> {
    for line in text.lines() {
        let body = line.split('#').next().unwrap_or("");
        let mut parts = body.split_whitespace();
        if parts.next() == Some("127.0.1.1") {
            return parts.map(String::from).collect();
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// GRUB parsing & mitigations inspection
// ---------------------------------------------------------------------------

pub fn strip_sh_comment(line: &str) -> &str {
    let mut in_sq = false;
    let mut in_dq = false;
    let mut esc = false;
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if esc {
            esc = false;
            continue;
        }
        if !in_sq && b == b'\\' {
            esc = true;
            continue;
        }
        if !in_dq && b == b'\'' {
            in_sq = !in_sq;
            continue;
        }
        if !in_sq && b == b'"' {
            in_dq = !in_dq;
            continue;
        }
        if !in_sq && !in_dq && b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
    }
    line
}

pub fn shlex_split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut esc = false;
    for ch in s.chars() {
        if esc {
            cur.push(ch);
            in_token = true;
            esc = false;
            continue;
        }
        if in_sq {
            if ch == '\'' {
                in_sq = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_dq {
            if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '\\' {
            esc = true;
            in_token = true;
        } else if ch == '\'' {
            in_sq = true;
            in_token = true;
        } else if ch == '"' {
            in_dq = true;
            in_token = true;
        } else if ch.is_ascii_whitespace() {
            if in_token {
                out.push(std::mem::take(&mut cur));
                in_token = false;
            }
        } else {
            cur.push(ch);
            in_token = true;
        }
    }
    if in_token {
        out.push(cur);
    }
    out
}

pub fn grub_words(s: &str) -> Vec<String> {
    shlex_split(strip_sh_comment(s))
}

#[cfg(test)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrubEntry {
    pub title: String,
    pub id: String,
    pub classes: Vec<String>,
    pub parents: Vec<(String, String)>,
    pub top: Option<usize>,
    pub os: bool,
    pub value: String,
    pub path: String,
}

#[cfg(test)]
pub fn parse_grub_cfg(text: &str) -> Vec<GrubEntry> {
    let mut entries: Vec<GrubEntry> = Vec::new();
    let mut stack: Vec<(String, String, String)> = Vec::new();
    let mut top: isize = -1;

    for raw in text.lines() {
        let s = raw.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if s == "}" {
            stack.pop();
            continue;
        }
        let header_kind = if let Some(rest) = s.strip_prefix("menuentry") {
            if rest.starts_with(char::is_whitespace) && s.ends_with('{') {
                Some(("menuentry", &rest[..rest.len() - 1]))
            } else {
                None
            }
        } else if let Some(rest) = s.strip_prefix("submenu") {
            if rest.starts_with(char::is_whitespace) && s.ends_with('{') {
                Some(("submenu", &rest[..rest.len() - 1]))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((kind, body)) = header_kind {
            let words = grub_words(body);
            let title = words.first().cloned().unwrap_or_default();
            let mut ident = String::new();
            let mut classes = Vec::new();
            let mut i = 1;
            while i < words.len() {
                if (words[i] == "$menuentry_id_option" || words[i] == "--id")
                    && i + 1 < words.len()
                {
                    ident = words[i + 1].clone();
                } else if words[i] == "--class" && i + 1 < words.len() {
                    classes.push(words[i + 1].clone());
                }
                i += 1;
            }
            let inside = stack
                .iter()
                .any(|x| matches!(x.0.as_str(), "menuentry" | "function" | "block"));
            let parents: Vec<(String, String)> = stack
                .iter()
                .filter(|x| x.0 == "submenu")
                .map(|x| (x.1.clone(), x.2.clone()))
                .collect();
            if !inside && parents.is_empty() {
                top += 1;
            }
            if kind == "menuentry" && !inside {
                let os_entry = !NOT_OS_IDS.contains(&ident.as_str())
                    && !classes.iter().any(|c| NOT_OS_CLASSES.contains(&c.as_str()))
                    && title != "UEFI Firmware Settings"
                    && !title.starts_with("Memory test");
                entries.push(GrubEntry {
                    title: title.clone(),
                    id: ident.clone(),
                    classes,
                    parents: parents.clone(),
                    top: if parents.is_empty() {
                        Some(top as usize)
                    } else {
                        None
                    },
                    os: os_entry,
                    value: String::new(),
                    path: String::new(),
                });
            }
            stack.push((kind.to_string(), title, ident));
            continue;
        }
        if s.starts_with("function ") && s.ends_with('{') {
            stack.push(("function".into(), String::new(), String::new()));
            continue;
        }
        if s.ends_with('{') {
            stack.push(("block".into(), String::new(), String::new()));
        }
    }

    let first_is_top0 = entries
        .first()
        .map(|e| e.parents.is_empty() && e.top == Some(0))
        .unwrap_or(false);
    for (idx, e) in entries.iter_mut().enumerate() {
        e.value = if idx == 0 && first_is_top0 {
            "0".to_string()
        } else {
            let mut parts: Vec<String> = e
                .parents
                .iter()
                .map(|(pt, pid)| if pid.is_empty() { pt.clone() } else { pid.clone() })
                .collect();
            parts.push(if e.id.is_empty() {
                e.title.clone()
            } else {
                e.id.clone()
            });
            parts.join(">")
        };
        let mut path_parts: Vec<&str> = e.parents.iter().map(|(pt, _)| pt.as_str()).collect();
        path_parts.push(e.title.as_str());
        e.path = path_parts.join(" > ");
    }
    entries
}

pub fn os_prober_on(value: Option<&str>, cfg: Option<&str>) -> Option<bool> {
    let v = value.unwrap_or("auto").trim();
    let eff = if v.is_empty() { "auto" } else { v };
    if eff == "true" {
        return Some(false);
    }
    if eff == "auto" {
        return cfg.map(|c| c.contains(OSPROBER_ID));
    }
    Some(true)
}

pub fn parse_default_grub(text: &str) -> HashMap<String, String> {
    let mut vals = HashMap::new();
    for raw in text.lines() {
        let line = strip_sh_comment(raw).trim_start();
        if let Some((k, v)) = line.split_once('=') {
            if k.starts_with("GRUB_")
                && k.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                let w = grub_words(v);
                vals.insert(k.to_string(), w.into_iter().next().unwrap_or_default());
            }
        }
    }
    vals
}

pub fn effective_default_grub(default_grub_path: &Path, grub_d_dir: &Path) -> HashMap<String, String> {
    let mut vals = parse_default_grub(&read_text(default_grub_path));
    if grub_d_dir.is_dir() {
        let mut cfgs: Vec<PathBuf> = fs::read_dir(grub_d_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("cfg") && p.is_file())
            .collect();
        cfgs.sort();
        for f in cfgs {
            vals.extend(parse_default_grub(&read_text(&f)));
        }
    }
    vals
}

fn is_regular(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn parse_mitigations_cmdline(text: &str) -> (bool, Option<String>) {
    let mut tok: Option<String> = None;
    for part in shlex_split(text) {
        if part.starts_with("mitigations=") {
            tok = Some(part);
        }
    }
    let val = tok
        .as_deref()
        .and_then(|t| t.split_once('='))
        .map(|(_, v)| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    (val != "off", tok)
}

fn expand_grub_vars(val: &str, env: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(val.len());
    let chars: Vec<char> = val.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() {
            if chars[i + 1] == '{' {
                if let Some(end) = chars[i + 2..].iter().position(|&c| c == '}') {
                    let name: String = chars[i + 2..i + 2 + end].iter().collect();
                    if name.starts_with("GRUB_") {
                        out.push_str(env.get(&name).map(String::as_str).unwrap_or(""));
                        i = i + 2 + end + 1;
                        continue;
                    }
                }
            } else if chars[i + 1].is_ascii_uppercase() {
                let mut j = i + 1;
                while j < chars.len()
                    && (chars[j].is_ascii_uppercase()
                        || chars[j].is_ascii_digit()
                        || chars[j] == '_')
                {
                    j += 1;
                }
                let name: String = chars[i + 1..j].iter().collect();
                if name.starts_with("GRUB_") {
                    out.push_str(env.get(&name).map(String::as_str).unwrap_or(""));
                    i = j;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn source_grub_cmdlines(
    default_grub_path: &Path,
    grub_d_dir: &Path,
    exclude_path: Option<&Path>,
) -> (String, Vec<String>) {
    let mut env = HashMap::new();
    env.insert("GRUB_CMDLINE_LINUX".to_string(), String::new());
    env.insert("GRUB_CMDLINE_LINUX_DEFAULT".to_string(), String::new());

    let mut files = Vec::new();
    if is_regular(default_grub_path) {
        files.push(default_grub_path.to_path_buf());
    }
    if grub_d_dir.is_dir() {
        let mut cfgs: Vec<PathBuf> = fs::read_dir(grub_d_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("cfg"))
            .collect();
        cfgs.sort();
        for f in cfgs {
            if let Some(ex) = exclude_path {
                if f == ex {
                    continue;
                }
            }
            if is_regular(&f) {
                files.push(f);
            }
        }
    }

    let mut off_sources = Vec::new();
    let mut seen_off = HashSet::new();
    for fpath in files {
        let vals = parse_default_grub(&read_text(&fpath));
        for key in ["GRUB_CMDLINE_LINUX", "GRUB_CMDLINE_LINUX_DEFAULT"] {
            if let Some(v) = vals.get(key) {
                let expanded = expand_grub_vars(v, &env);
                env.insert(key.to_string(), expanded.clone());
                if !parse_mitigations_cmdline(&expanded).0 {
                    let s = fpath.to_string_lossy().into_owned();
                    if seen_off.insert(s.clone()) {
                        off_sources.push(s);
                    }
                }
            }
        }
    }

    let a = env["GRUB_CMDLINE_LINUX"].trim();
    let b = env["GRUB_CMDLINE_LINUX_DEFAULT"].trim();
    let combined = match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (false, true) => a.to_string(),
        (true, false) => b.to_string(),
        (false, false) => format!("{a} {b}"),
    };
    (combined, off_sources)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VulnRow {
    pub name: String,
    pub status: String,
    pub state: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VulnSummary {
    pub total: usize,
    pub mitigated: usize,
    pub vulnerable: usize,
    pub not_affected: usize,
    pub unknown: usize,
}

pub fn read_vulnerabilities(vuln_dir: &Path) -> (Vec<VulnRow>, VulnSummary) {
    let mut rows = Vec::new();
    let mut summary = VulnSummary::default();
    if !vuln_dir.is_dir() {
        return (rows, summary);
    }
    let mut names: Vec<String> = fs::read_dir(vuln_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let p = vuln_dir.join(&name);
        if !is_regular(&p) {
            continue;
        }
        let txt = read_text(&p).trim().to_string();
        let low = txt.to_ascii_lowercase();
        let st = if low.starts_with("vulnerable") {
            summary.vulnerable += 1;
            "vulnerable"
        } else if low.starts_with("not affected") {
            summary.not_affected += 1;
            "not_affected"
        } else if low.starts_with("mitigation:") {
            summary.mitigated += 1;
            "mitigated"
        } else {
            summary.unknown += 1;
            "unknown"
        };
        summary.total += 1;
        rows.push(VulnRow {
            name,
            status: txt,
            state: st.to_string(),
        });
    }
    (rows, summary)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MitigationsState {
    pub service: String,
    pub current_boot: bool,
    pub current_label: String,
    pub cmdline: String,
    pub cmdline_token: Option<String>,
    pub next_boot: bool,
    pub next_label: String,
    pub pending_reboot: bool,
    pub managed_file: String,
    pub managed_exists: bool,
    pub managed_is_link: bool,
    pub managed_off: bool,
    pub external_off: Vec<String>,
    pub vulnerabilities: Vec<VulnRow>,
    pub summary: VulnSummary,
    pub base: String,
    #[serde(default)]
    pub helper_installed: bool,
    #[serde(default)]
    pub helper_error: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub gate: Option<String>,
}

pub fn read_mitigations_state(
    default_grub: &Path,
    default_grub_d: &Path,
    proc_cmdline: &Path,
    cpu_vulns: &Path,
) -> MitigationsState {
    let cmdline = read_text(proc_cmdline).trim().to_string();
    let (current_on, current_tok) = parse_mitigations_cmdline(&cmdline);
    let (vulnerabilities, summary) = read_vulnerabilities(cpu_vulns);

    let managed = default_grub_d.join(MITIGATIONS_CFG_NAME);
    let managed_is_link = is_link(&managed);
    let managed_exists = is_regular(&managed);
    let (combined_all, _) = source_grub_cmdlines(default_grub, default_grub_d, None);
    let (next_on, _) = parse_mitigations_cmdline(&combined_all);
    let (combined_no_managed, ext_sources) =
        source_grub_cmdlines(default_grub, default_grub_d, Some(&managed));
    let (ext_on, _) = parse_mitigations_cmdline(&combined_no_managed);
    let external_off = if !ext_on { ext_sources } else { Vec::new() };

    let mut managed_off = false;
    if managed_exists {
        let mvals = parse_default_grub(&read_text(&managed));
        for k in ["GRUB_CMDLINE_LINUX", "GRUB_CMDLINE_LINUX_DEFAULT"] {
            if let Some(v) = mvals.get(k) {
                if !parse_mitigations_cmdline(v).0 {
                    managed_off = true;
                }
            }
        }
    }

    let base = if managed_is_link {
        "symlink".to_string()
    } else if managed_exists {
        sha256_file(&managed)
    } else {
        "absent".to_string()
    };

    MitigationsState {
        service: SERVICE_VERSION.to_string(),
        current_boot: current_on,
        current_label: if current_on {
            "On — Safe Default".to_string()
        } else {
            "Off — Max Performance".to_string()
        },
        cmdline,
        cmdline_token: current_tok,
        next_boot: next_on,
        next_label: if next_on {
            "On — Safe Default".to_string()
        } else {
            "Off — Max Performance".to_string()
        },
        pending_reboot: current_on != next_on,
        managed_file: managed.to_string_lossy().into_owned(),
        managed_exists,
        managed_is_link,
        managed_off,
        external_off,
        vulnerabilities,
        summary,
        base,
        helper_installed: false,
        helper_error: None,
        read_only: true,
        gate: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha256_known_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn test_hostname_validation() {
        assert!(check_hostname("nfua-host").is_ok());
        assert!(check_hostname("host123").is_ok());
        assert!(check_hostname("-bad").is_err());
        assert!(check_hostname("bad-").is_err());
        assert!(check_hostname("12345").is_err());
        assert!(check_hostname("bad name").is_err());
        assert!(check_hostname("").is_err());
    }

    #[test]
    fn test_risk_and_path_prepends() {
        assert_eq!(risk("DISPLAY", Some(":0"), false), Some(RiskKind::Session));
        assert_eq!(risk("LD_PRELOAD", Some("/tmp/x.so"), false), Some(RiskKind::Loader));
        assert_eq!(risk("PYTHONPATH", Some("/tmp"), false), Some(RiskKind::Loader));
        assert_eq!(risk("PATH", Some("/usr/local/bin"), false), Some(RiskKind::Path));
        assert_eq!(
            risk("PATH", Some("/tmp/evil:/usr/bin:/bin"), true),
            Some(RiskKind::Path)
        );
        assert_eq!(
            risk("PATH", Some("/usr/local/bin:/usr/bin:/bin:/opt/app"), true),
            None
        );
        assert_eq!(risk("PATH", None, true), Some(RiskKind::Path));
        for risky_var in ["EDITOR", "VISUAL", "PAGER", "JAVA_HOME"] {
            assert_eq!(risk(risky_var, Some("/tmp/x"), true), Some(RiskKind::Loader), "{risky_var}");
            assert!(!is_safe_env_name(risky_var), "{risky_var}");
        }
        assert_eq!(risk("TZ", Some("UTC"), true), None);
        assert!(is_safe_env_name("LANG"));
        assert!(is_safe_env_name("LC_ALL"));
        assert!(is_safe_env_name("TZ"));
        assert!(!is_safe_env_name("LD_PRELOAD"));
    }

    #[test]
    fn test_system_value_check() {
        assert!(check_system_value("FOO", "/usr/bin:/bin").is_ok());
        assert!(check_system_value("FOO", "$HOME").is_err());
        assert!(check_system_value("FOO", "a\"b").is_err());
        assert!(check_system_value("FOO", "a\nb").is_err());
    }

    #[test]
    fn test_parse_grub_cfg() {
        let cfg = r#"
menuentry 'NFUA OS' --class linux $menuentry_id_option 'gnulinux-simple' {
    linux /vmlinuz
}
submenu 'Advanced options' $menuentry_id_option 'gnulinux-advanced' {
    menuentry 'NFUA OS recovery' --class linux $menuentry_id_option 'gnulinux-rec' {
        linux /vmlinuz single
    }
}
menuentry 'UEFI Firmware Settings' $menuentry_id_option 'uefi-firmware' {
    fwsetup
}
"#;
        let entries = parse_grub_cfg(cfg);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].value, "0");
        assert!(entries[0].os);
        assert_eq!(entries[1].value, "gnulinux-advanced>gnulinux-rec");
        assert_eq!(entries[1].path, "Advanced options > NFUA OS recovery");
        assert!(!entries[2].os);
    }

    #[test]
    fn test_reg_bytes_crlf_ascii() {
        let b = reg_bytes();
        assert!(b.starts_with(b"REGEDIT4\r\n\r\n"));
        assert!(b.windows(2).any(|w| w == b"\r\n"));
        assert!(b.is_ascii());
    }

    #[test]
    fn secret_looking_values_are_hidden_in_lists() {
        for n in ["REPO_TOKEN", "API_TOKEN", "DB_PASSWORD", "MYSQL_PWD", "SMTP_PASS", "AWS_SECRET_ACCESS_KEY",
            "GIT_AUTHOR_EMAIL", "SSH_KEYS", "ci_pat", "ANTIGRAVITY_CSRF_TOKEN", "OPENAI_API_KEY"] {
            assert!(is_secret_name(n), "{n}");
        }
        // Ordinary names (and session paths that merely share a word) stay visible.
        for n in ["PATH", "EDITOR", "PWD", "OLDPWD", "XAUTHORITY", "SSH_AUTH_SOCK", "XDG_SESSION_ID",
            "KEYBOARD_LAYOUT", "PASSAGE", "PATHEXT", "MY_VAR", "XCURSOR_THEME"] {
            assert!(!is_secret_name(n), "{n}");
        }
        assert!(is_secret_value("ghp_abcdefgh12345678"));
        assert!(is_secret_value("\"sk-0123456789abcdef\""));
        assert!(is_secret_value("postgres://bob:pw123@db/x"));
        assert!(is_secret_value("a b https://u:p@host:8080/x"));
        assert!(!is_secret_value("https://debuginfod.ubuntu.com"));
        assert!(!is_secret_value("ssh://git@host/repo"));
        assert!(!is_secret_value("sk-short"));
        assert!(!is_secret_value("/usr/local/bin:/usr/bin"));

        assert_eq!(display_value("REPO_TOKEN", "x"), HIDDEN_VALUE);
        assert_eq!(display_value("DB_URL", "mysql://root:hunter2@localhost/db"), HIDDEN_VALUE);
        assert_eq!(display_value("EDITOR", "nano"), "nano");
        assert_eq!(display_value("API_TOKEN", ""), "", "an empty value has nothing to hide");
        assert_eq!(display_value("MY_VAR", "Привіт ґ"), "Привіт ґ");
    }

    #[test]
    fn session_list_drops_agent_variables_and_hides_secrets() {
        let session: HashMap<String, String> = [
            ("DISPLAY", ":0"),
            ("CLAUDECODE", "1"),
            ("CLAUDE_SESSION", "x"),
            ("ANTHROPIC_API_KEY", "sk-ant-0123456789"),
            ("ANTIGRAVITY_CONVERSATION_ID", "00000000-1111-2222-3333-444444444444"),
            ("AGY_REQUIRE_AUTH", "1"),
            ("AI_AGENT", "agent"),
            ("SECRET_SESSION_PASSWORD", "hunter2"),
            ("DB_URL", "postgres://bob:pw@db/x"),
            ("editor", "vi"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let mut sources = BTreeMap::new();
        sources.insert("DISPLAY".to_string(), vec!["LightDM".to_string(), "at sign-in".to_string()]);
        let rows = session_source_rows(&session, &sources);
        let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(names, ["DB_URL", "DISPLAY", "editor", "SECRET_SESSION_PASSWORD"]);
        assert_eq!(rows[0].1, HIDDEN_VALUE);
        assert_eq!(rows[1], ("DISPLAY".into(), ":0".into(), "LightDM; at sign-in".into()));
        assert_eq!(rows[2].1, "vi");
        assert_eq!(rows[3].1, HIDDEN_VALUE);
        assert!(rows.iter().all(|r| !r.1.contains("hunter2") && !r.1.contains("pw@")));
        for n in ["CLAUDECODE", "claude_x", "ANTHROPIC_BASE_URL", "ANTIGRAVITY_AGENT", "AGY_X", "AI_AGENT"] {
            assert!(is_agent_session_var(n), "{n}");
        }
        assert!(!is_agent_session_var("AGENT_SOCK") && !is_agent_session_var("DISPLAY"));
    }
}
