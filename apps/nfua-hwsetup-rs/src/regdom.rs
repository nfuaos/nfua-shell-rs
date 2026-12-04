//! Wi-Fi country regulatory domain derivation and root D-Bus helper
//! `io.github.nfuaos.HwSetup1` (1:1 with `nfua_hwsetup/helper.py`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zbus::blocking::Connection;
use zbus::interface;

use crate::automation::{self, MAX_DEPTH};
use crate::sha256;

pub const VERSION: &str = "1.1";
pub const BUS_NAME: &str = "io.github.nfuaos.HwSetup1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/HwSetup1";
pub const ACTION: &str = "io.github.nfuaos.hwsetup.regdomain";
pub const MODPROBE: &str = "/etc/modprobe.d/nfua-regdom.conf";
pub const WORLD: &str = "00";
pub const STATE_DIR: &str = "/var/lib/nfua-hwsetup";
pub const LOG_FILE: &str = "regdomain-changes.log";
pub const IDLE_SECONDS: u64 = 60;
pub const SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
pub const MAX_REQUESTS: usize = 4;

const REGIONAL: &[&str] = &[
    "LC_ALL",
    "LC_ADDRESS",
    "LC_TELEPHONE",
    "LC_MEASUREMENT",
    "LC_PAPER",
    "LC_MONETARY",
    "LC_NAME",
    "LC_TIME",
    "LC_NUMERIC",
];
const LANGUAGE: &[&str] = &["LANG"];
const REGDB: &[&str] = &["lib/firmware/regulatory.db", "usr/lib/firmware/regulatory.db"];
const ZONEINFO: &str = "usr/share/zoneinfo";

pub fn at(root: &str, rel: &str) -> PathBuf {
    let base = if root.is_empty() { "/" } else { root };
    Path::new(base).join(rel.trim_start_matches('/'))
}

fn read_utf8(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Validate a two-letter uppercase ASCII country code (`^[A-Z]{2}$`).
pub fn is_alpha2(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_uppercase() && b[1].is_ascii_uppercase()
}

/// Strictly match `^[a-z]{2,3}_([A-Z]{2})(?:\.[A-Za-z0-9_-]+)?(?:@[A-Za-z0-9_-]+)?$`
/// on the trimmed locale string, rejecting internal newlines/control chars/trailing tokens.
pub fn territory(locale: Option<&str>) -> Option<String> {
    let raw = locale?.trim();
    if raw.is_empty() || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let (lang, rest) = raw.split_once('_')?;
    if !(2..=3).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    if rest.len() < 2 {
        return None;
    }
    let cc = &rest[..2];
    if !is_alpha2(cc) {
        return None;
    }
    let mut tail = &rest[2..];
    if let Some(after_dot) = tail.strip_prefix('.') {
        let (codeset, rem) = match after_dot.find('@') {
            Some(pos) => (&after_dot[..pos], &after_dot[pos..]),
            None => (after_dot, ""),
        };
        if codeset.is_empty()
            || !codeset
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return None;
        }
        tail = rem;
    }
    if let Some(modifier) = tail.strip_prefix('@') {
        if modifier.is_empty()
            || !modifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return None;
        }
        tail = "";
    }
    if !tail.is_empty() {
        return None;
    }
    Some(cc.to_string())
}

pub fn read_locale(root: &str) -> BTreeMap<String, String> {
    for rel in ["etc/default/locale", "etc/locale.conf"] {
        if let Some(text) = read_utf8(&at(root, rel)) {
            let mut out = BTreeMap::new();
            for line in text.lines() {
                let s = line.trim();
                if s.is_empty() || s.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = s.split_once('=') {
                    let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    out.insert(k.trim().to_string(), v.to_string());
                }
            }
            return out;
        }
    }
    BTreeMap::new()
}

pub fn read_timezone(root: &str) -> Option<String> {
    if let Some(text) = read_utf8(&at(root, "etc/timezone")) {
        if let Some(first) = text.trim().lines().next() {
            let s = first.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    let link = fs::read_link(at(root, "etc/localtime")).ok()?;
    let link_s = link.to_string_lossy();
    link_s.split_once("zoneinfo/").map(|(_, r)| r.to_string())
}

fn zone_roots(root: &str, fallback: &str) -> Vec<String> {
    let mut out = Vec::new();
    for r in [root, fallback] {
        let r = if r.is_empty() { "/" } else { r };
        if !out.iter().any(|x| x == r) && at(r, ZONEINFO).is_dir() {
            out.push(r.to_string());
        }
    }
    out
}

pub fn zone_country(root: &str, zone: Option<&str>, fallback: &str) -> Option<String> {
    let zone = zone?;
    if zone.is_empty()
        || zone.starts_with("Etc/")
        || zone.starts_with("UTC")
        || zone.starts_with("GMT")
        || matches!(zone, "UTC" | "Universal" | "Zulu")
    {
        return None;
    }
    for r in zone_roots(root, fallback) {
        let base = at(&r, ZONEINFO);
        let mut names = vec![zone.to_string()];
        if let Some(zi) = read_utf8(&base.join("tzdata.zi")) {
            for line in zi.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() == 3 && parts[0] == "L" && parts[2] == zone {
                    names.push(parts[1].to_string());
                }
            }
        }
        for tab in ["zone.tab", "zone1970.tab"] {
            if let Some(text) = read_utf8(&base.join(tab)) {
                for line in text.lines() {
                    if line.starts_with('#') {
                        continue;
                    }
                    let parts: Vec<&str> = line.split('\t').collect();
                    if parts.len() >= 3 && names.iter().any(|n| n == parts[2]) {
                        let code = parts[0].split(',').next().unwrap_or("").trim();
                        if is_alpha2(code) {
                            return Some(code.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Parse wireless regulatory database (`regulatory.db`, magic `RGDB`).
pub fn regdb_countries(root: &str, fallback: &str) -> Option<BTreeSet<String>> {
    let mut roots = Vec::new();
    for r in [root, fallback] {
        let r = if r.is_empty() { "/" } else { r };
        if !roots.iter().any(|x| x == r) {
            roots.push(r.to_string());
        }
    }
    for r in roots {
        for rel in REGDB {
            let Ok(mut f) = fs::File::open(at(&r, rel)) else {
                continue;
            };
            use std::io::Read;
            let mut data = vec![0u8; 65536];
            let Ok(n) = f.read(&mut data) else {
                continue;
            };
            data.truncate(n);
            if data.len() < 8 || u32::from_be_bytes([data[0], data[1], data[2], data[3]]) != 0x52474442 {
                continue;
            }
            let mut out = BTreeSet::new();
            let mut o = 8usize;
            while o + 4 <= data.len() {
                let ptr = u16::from_be_bytes([data[o + 2], data[o + 3]]);
                if ptr == 0 {
                    break;
                }
                if let Ok(code) = std::str::from_utf8(&data[o..o + 2]) {
                    if code.is_ascii() {
                        out.insert(code.to_string());
                    }
                }
                o += 4;
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    None
}

pub fn iso_countries(root: &str, fallback: &str) -> Option<BTreeSet<String>> {
    for r in zone_roots(root, fallback) {
        if let Some(text) = read_utf8(&at(&r, ZONEINFO).join("iso3166.tab")) {
            let mut out = BTreeSet::new();
            for line in text.lines() {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let code = line.split('\t').next().unwrap_or("");
                if is_alpha2(code) {
                    out.insert(code.to_string());
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    None
}

pub fn countries(root: &str, fallback: &str) -> (BTreeSet<String>, &'static str) {
    if let Some(db) = regdb_countries(root, fallback) {
        let filtered: BTreeSet<String> = db.into_iter().filter(|c| is_alpha2(c)).collect();
        return (filtered, "the wireless regulatory database");
    }
    if let Some(iso) = iso_countries(root, fallback) {
        return (iso, "the ISO 3166 table of the time zone files");
    }
    (
        BTreeSet::new(),
        "nothing (no regulatory database and no time zone tables)",
    )
}

pub fn check_code(code: &str, valid: &BTreeSet<String>) -> Result<String, String> {
    let c = code.trim().to_ascii_uppercase();
    if c == WORLD {
        return Ok(c);
    }
    if !is_alpha2(&c) {
        let preview: String = code.chars().take(20).collect();
        return Err(format!(
            "\"{preview}\" is not a two-letter country code (ISO 3166 alpha-2)"
        ));
    }
    if !valid.contains(&c) {
        return Err(format!(
            "{c} is not a country this computer's Wi-Fi rules know"
        ));
    }
    Ok(c)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeriveResult {
    pub country: Option<String>,
    pub source: String,
    pub timezone: Option<String>,
    pub locale: BTreeMap<String, String>,
}

pub fn derive(
    root: &str,
    locale: Option<&str>,
    timezone: Option<&str>,
    fallback: &str,
) -> DeriveResult {
    let mut loc = read_locale(root);
    if let Some(l) = locale {
        loc.insert("LANG".to_string(), l.to_string());
    }
    let tz = timezone.map(str::to_string).or_else(|| read_timezone(root));
    let (valid, src_name) = countries(root, fallback);
    let mut tried: Vec<(String, String)> = Vec::new();
    for key in REGIONAL {
        if let Some(val) = loc.get(*key) {
            if let Some(c) = territory(Some(val.as_str())) {
                tried.push((format!("locale {key}={val}"), c));
                break;
            }
        }
    }
    if let Some(c) = zone_country(root, tz.as_deref(), fallback) {
        tried.push((
            format!("time zone {}", tz.as_deref().unwrap_or("")),
            c,
        ));
    }
    for key in LANGUAGE {
        if let Some(val) = loc.get(*key) {
            if let Some(c) = territory(Some(val.as_str())) {
                tried.push((format!("locale {key}={val}"), c));
            }
        }
    }
    for (source, c) in &tried {
        if valid.contains(c) {
            return DeriveResult {
                country: Some(c.clone()),
                source: source.clone(),
                timezone: tz,
                locale: loc,
            };
        }
    }
    let why = if tried.is_empty() {
        "no regional locale and no time zone with a country".to_string()
    } else {
        let joined = tried
            .iter()
            .map(|(s, c)| format!("{s} -> {c}"))
            .collect::<Vec<_>>()
            .join("; ");
        format!("{joined}: not in {src_name}")
    };
    DeriveResult {
        country: None,
        source: format!("none ({why}): the world rules stay"),
        timezone: tz,
        locale: loc,
    }
}

fn sanitize_source(source: &str) -> String {
    let mut out = String::with_capacity(source.len().min(200));
    let mut prev_ctrl = false;
    for ch in source.chars() {
        let cp = ch as u32;
        if cp <= 0x1f || cp == 0x7f {
            if !prev_ctrl {
                out.push(' ');
                prev_ctrl = true;
            }
        } else {
            out.push(ch);
            prev_ctrl = false;
        }
    }
    out.trim().chars().take(200).collect()
}

pub fn modprobe_text(code: &str, source: &str) -> Result<String, String> {
    if !is_alpha2(code) && code != WORLD {
        return Err(format!("modprobe_text: not a two-letter country code: {code:?}"));
    }
    let clean_source = sanitize_source(source);
    Ok(format!(
        "# NFUA OS hardware setup: the Wi-Fi country (regulatory domain) is {code}, from {clean_source}.\n\
         # The kernel's wireless core (cfg80211) starts with the world rules \"00\" (fewer channels, lower\n\
         # transmit power, slower 5 GHz scans) until it knows the country. This module option sets it whenever\n\
         # cfg80211 loads: it works with every driver that follows the kernel's rules, needs no extra daemon\n\
         # and stays when the network manager is replaced. Adapters that manage their own rules keep their\n\
         # firmware's country. Change: Network Settings > Wi-Fi > Country or region; remove this file for the\n\
         # world rules.\n\
         options cfg80211 ieee80211_regdom={code}\n"
    ))
}

fn parse_regdom_option(text: &str) -> Option<String> {
    for line in text.lines() {
        let s = line.trim_start();
        if s.starts_with('#') {
            continue;
        }
        let tokens: Vec<&str> = s.split_whitespace().collect();
        if tokens.len() >= 3 && tokens[0] == "options" && tokens[1] == "cfg80211" {
            for tok in &tokens[2..] {
                if let Some(val) = tok.strip_prefix("ieee80211_regdom=") {
                    if val.len() == 2 && val.bytes().all(|b| b.is_ascii_alphanumeric()) {
                        return Some(val.to_ascii_uppercase());
                    }
                }
            }
        }
    }
    None
}

pub fn configured(root: &str) -> (Option<String>, Option<String>) {
    if let Some(ours) = read_utf8(&at(root, MODPROBE)) {
        if let Some(code) = parse_regdom_option(&ours) {
            return (Some(code), Some(MODPROBE.to_string()));
        }
    }
    let dir = at(root, "/etc/modprobe.d");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for n in names {
        if n.ends_with(".conf") && n != "nfua-regdom.conf" {
            if let Some(text) = read_utf8(&dir.join(&n)) {
                if let Some(code) = parse_regdom_option(&text) {
                    return (Some(code), Some(format!("/etc/modprobe.d/{n}")));
                }
            }
        }
    }
    (None, None)
}

#[derive(Debug, Clone)]
pub struct HelperCtx {
    pub root: String,
    pub iw_override: Option<String>,
}

impl HelperCtx {
    pub fn new(root: &str, iw_override: Option<String>) -> Self {
        Self {
            root: root.to_string(),
            iw_override,
        }
    }

    pub fn at(&self, rel: &str) -> PathBuf {
        at(&self.root, rel)
    }

    pub fn iw(&self) -> Option<String> {
        if let Some(ref ov) = self.iw_override {
            return if ov.is_empty() { None } else { Some(ov.clone()) };
        }
        for dir in SAFE_PATH.split(':') {
            let p = Path::new(dir).join("iw");
            if let Ok(meta) = fs::metadata(&p) {
                if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                    return Some(p.to_string_lossy().into_owned());
                }
            }
        }
        None
    }
}

fn atomic_write_0644(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.nfua-{}", path.display(), std::process::id()));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyResult {
    pub applied: String,
    pub previous: Option<String>,
    pub file: Option<String>,
    pub applied_now: bool,
    pub detail: String,
}

pub fn apply_regdom(
    ctx: &HelperCtx,
    code: &str,
    source: &str,
) -> Result<ApplyResult, String> {
    let (prev, _) = configured(&ctx.root);
    let path = ctx.at(MODPROBE);
    if code == WORLD {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not write {MODPROBE}: {e}")),
        }
    } else {
        let text = modprobe_text(code, source)?;
        atomic_write_0644(&path, &text).map_err(|e| format!("could not write {MODPROBE}: {e}"))?;
    }

    let (applied_now, detail) = match ctx.iw() {
        Some(exe) => {
            let out = Command::new(&exe)
                .args(["reg", "set", code])
                .env_clear()
                .env("PATH", SAFE_PATH)
                .env("LC_ALL", "C")
                .output();
            match out {
                Ok(r) if r.status.success() => (true, "applied now".to_string()),
                Ok(r) => {
                    let msg = String::from_utf8_lossy(if !r.stderr.is_empty() {
                        &r.stderr
                    } else {
                        &r.stdout
                    });
                    let first = msg
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect::<String>();
                    let summary = if first.is_empty() {
                        format!("exit {}", r.status.code().unwrap_or(1))
                    } else {
                        first
                    };
                    (
                        false,
                        format!("kept for the next start; iw reg set: {summary}"),
                    )
                }
                Err(e) => (
                    false,
                    format!("kept for the next start; iw could not be run ({e})"),
                ),
            }
        }
        None => (
            false,
            "kept for the next start (the iw tool is not installed)".to_string(),
        ),
    };

    Ok(ApplyResult {
        applied: code.to_string(),
        previous: prev,
        file: if code == WORLD {
            None
        } else {
            Some(MODPROBE.to_string())
        },
        applied_now,
        detail,
    })
}

/// Polkit verdict returned by an authorization authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthVerdict {
    Yes,
    Dismissed(String),
    No(String),
}

pub trait Authority: Send + Sync {
    fn check(&self, sender: &str, action: &str, interactive: bool) -> AuthVerdict;
}

/// Live Polkit D-Bus authority over `org.freedesktop.PolicyKit1.Authority`.
pub struct SystemPolkitAuthority {
    conn: Connection,
}

impl SystemPolkitAuthority {
    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }
}

impl Authority for SystemPolkitAuthority {
    fn check(&self, sender: &str, action: &str, interactive: bool) -> AuthVerdict {
        use std::collections::HashMap;
        use zbus::zvariant::Value;
        let mut subj_details: HashMap<&str, Value<'_>> = HashMap::new();
        subj_details.insert("name", Value::from(sender));
        let subject = ("system-bus-name", subj_details);
        let details: HashMap<&str, &str> = HashMap::new();
        let flags: u32 = if interactive { 1 } else { 0 };
        let res = self.conn.call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "CheckAuthorization",
            &(subject, action, details, flags, ""),
        );
        match res {
            Ok(msg) => {
                match msg.body().deserialize::<(bool, bool, HashMap<String, String>)>() {
                    Ok((is_auth, _is_challenge, out_details)) => {
                        if is_auth {
                            AuthVerdict::Yes
                        } else if out_details.contains_key("polkit.dismissed") {
                            AuthVerdict::Dismissed("the request was dismissed".to_string())
                        } else {
                            AuthVerdict::No("not authorized".to_string())
                        }
                    }
                    Err(e) => AuthVerdict::No(format!("polkit reply decode: {e}")),
                }
            }
            Err(e) => AuthVerdict::No(format!("polkit: {e}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperError {
    Busy(String),
    Invalid(String),
    AutomationSession(String),
    NotAuthorized(String),
    Dismissed(String),
    Failed(String),
}

impl HelperError {
    pub fn dbus_error_name(&self) -> &'static str {
        match self {
            Self::Busy(_) => "io.github.nfuaos.HwSetup1.Error.Busy",
            Self::Invalid(_) => "io.github.nfuaos.HwSetup1.Error.Invalid",
            Self::AutomationSession(_) => "io.github.nfuaos.HwSetup1.Error.AutomationSession",
            Self::NotAuthorized(_) => "io.github.nfuaos.HwSetup1.Error.NotAuthorized",
            Self::Dismissed(_) => "io.github.nfuaos.HwSetup1.Error.Dismissed",
            Self::Failed(_) => "io.github.nfuaos.HwSetup1.Error.Failed",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Busy(s)
            | Self::Invalid(s)
            | Self::AutomationSession(s)
            | Self::NotAuthorized(s)
            | Self::Dismissed(s)
            | Self::Failed(s) => s,
        }
    }

    pub fn into_zbus(self) -> zbus::fdo::Error {
        let name = self.dbus_error_name();
        let msg = self.message().to_string();
        zbus::fdo::Error::Failed(format!("{name}: {msg}"))
    }
}

pub struct HelperCore {
    pub ctx: HelperCtx,
    pub authority: Arc<dyn Authority>,
    pub stop_pid: i32,
    pub proc_dir: PathBuf,
    pub in_flight: AtomicUsize,
    pub write_lock: Mutex<()>,
    pub last_activity: Mutex<Instant>,
}

impl HelperCore {
    pub fn new(ctx: HelperCtx, authority: Arc<dyn Authority>, stop_pid: i32) -> Self {
        Self {
            ctx,
            authority,
            stop_pid,
            proc_dir: PathBuf::from("/proc"),
            in_flight: AtomicUsize::new(0),
            write_lock: Mutex::new(()),
            last_activity: Mutex::new(Instant::now()),
        }
    }

    fn touch(&self) {
        if let Ok(mut t) = self.last_activity.lock() {
            *t = Instant::now();
        }
    }

    fn acquire_slot(&self) -> Result<SlotGuard<'_>, HelperError> {
        loop {
            let cur = self.in_flight.load(Ordering::SeqCst);
            if cur >= MAX_REQUESTS {
                return Err(HelperError::Busy(format!(
                    "the helper is busy with {MAX_REQUESTS} requests; try again in a moment"
                )));
            }
            if self
                .in_flight
                .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                self.touch();
                return Ok(SlotGuard { core: self });
            }
        }
    }

    pub fn log_event(&self, uid: &str, pid: &str, method: &str, args: &str, result: &str) {
        let args_short: String = args.chars().take(200).collect();
        let line = format!(
            "{} uid={uid} pid={pid} {method} {args_short} -> {result}\n",
            sha256::now_iso()
        );
        let dir = self.ctx.at(STATE_DIR);
        let _ = fs::create_dir_all(&dir);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(LOG_FILE))
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    pub fn get_info(&self) -> Result<String, HelperError> {
        let _guard = self.acquire_slot()?;
        let (valid, src) = countries(&self.ctx.root, "/");
        let (code, where_in) = configured(&self.ctx.root);
        let d = derive(&self.ctx.root, None, None, "/");
        let payload = serde_json::json!({
            "version": VERSION,
            "configured": code,
            "configured_in": where_in,
            "derived": {
                "country": d.country,
                "source": d.source,
            },
            "countries": valid.into_iter().collect::<Vec<_>>(),
            "countries_from": src,
            "iw": self.ctx.iw().is_some(),
            "file": MODPROBE,
        });
        Ok(payload.to_string())
    }

    pub fn set_regdomain(
        &self,
        sender: &str,
        pid: i32,
        uid: u32,
        country: &str,
    ) -> Result<String, HelperError> {
        let _guard = self.acquire_slot()?;
        let uid_s = uid.to_string();
        let pid_s = pid.to_string();
        let args_s = serde_json::json!([country]).to_string();

        if let Some(who) = automation::in_tree(pid, self.stop_pid, &self.proc_dir, MAX_DEPTH) {
            self.log_event(
                &uid_s,
                &pid_s,
                "SetRegdomain",
                &args_s,
                &format!("refused (automation session, pid {who})"),
            );
            return Err(HelperError::AutomationSession(format!(
                "the Wi-Fi country is not changed for an automation session (process {who}); \
                 open Network Settings from the Start menu"
            )));
        }

        let (valid, _) = countries(&self.ctx.root, "/");
        let code = match check_code(country, &valid) {
            Ok(c) => c,
            Err(e) => {
                self.log_event(
                    &uid_s,
                    &pid_s,
                    "SetRegdomain",
                    &args_s,
                    &format!("invalid: {e}"),
                );
                return Err(HelperError::Invalid(e));
            }
        };

        match self.authority.check(sender, ACTION, true) {
            AuthVerdict::Yes => {}
            AuthVerdict::Dismissed(why) => {
                self.log_event(&uid_s, &pid_s, "SetRegdomain", &args_s, "dismissed");
                return Err(HelperError::Dismissed(why));
            }
            AuthVerdict::No(why) => {
                self.log_event(&uid_s, &pid_s, "SetRegdomain", &args_s, "no");
                return Err(HelperError::NotAuthorized(why));
            }
        }

        let res = {
            let _lock = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
            apply_regdom(&self.ctx, &code, "your choice in Network Settings")
        };
        match res {
            Ok(applied) => {
                self.log_event(
                    &uid_s,
                    &pid_s,
                    "SetRegdomain",
                    &args_s,
                    &format!(
                        "set {code} (was {}); {}",
                        applied.previous.as_deref().unwrap_or("None"),
                        applied.detail
                    ),
                );
                serde_json::to_string(&applied)
                    .map_err(|e| HelperError::Failed(format!("json encode: {e}")))
            }
            Err(e) => {
                self.log_event(
                    &uid_s,
                    &pid_s,
                    "SetRegdomain",
                    &args_s,
                    &format!("error: {e}"),
                );
                Err(HelperError::Failed(e))
            }
        }
    }
}

struct SlotGuard<'a> {
    core: &'a HelperCore,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.core.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.core.touch();
    }
}

struct HwSetupDbusIface {
    core: Arc<HelperCore>,
    conn: Connection,
}

impl HwSetupDbusIface {
    fn caller_pid_uid(&self, sender: &str) -> Result<(i32, u32), HelperError> {
        let pid_msg = self
            .conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(sender,),
            )
            .map_err(|e| HelperError::Failed(format!("caller pid: {e}")))?;
        let pid: u32 = pid_msg
            .body()
            .deserialize()
            .map_err(|e| HelperError::Failed(format!("caller pid decode: {e}")))?;

        let uid_msg = self
            .conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixUser",
                &(sender,),
            )
            .map_err(|e| HelperError::Failed(format!("caller uid: {e}")))?;
        let uid: u32 = uid_msg
            .body()
            .deserialize()
            .map_err(|e| HelperError::Failed(format!("caller uid decode: {e}")))?;
        Ok((pid as i32, uid))
    }
}

#[interface(name = "io.github.nfuaos.HwSetup1")]
impl HwSetupDbusIface {
    fn get_info(&self) -> zbus::fdo::Result<String> {
        self.core.get_info().map_err(HelperError::into_zbus)
    }

    fn set_regdomain(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        country: String,
    ) -> zbus::fdo::Result<String> {
        let sender = header
            .sender()
            .map(|s| s.as_str().to_string())
            .unwrap_or_default();
        let (pid, uid) = self.caller_pid_uid(&sender).map_err(HelperError::into_zbus)?;
        self.core
            .set_regdomain(&sender, pid, uid, &country)
            .map_err(HelperError::into_zbus)
    }
}

/// Entry point for the root bus-activated D-Bus helper (`--helper` / `nfua-hwsetup-helper`).
pub fn run_helper_daemon(args: &[String]) -> i32 {
    if !args.is_empty() {
        eprintln!("usage: nfua-hwsetup-helper   (started by the system bus)");
        return 2;
    }
    if nfua_common_rs::paths::effective_uid() != 0 {
        eprintln!("nfua-hwsetup-helper: runs as root, started by the system bus");
        return 2;
    }
    // SAFETY: `umask` is always safe.
    unsafe {
        libc::umask(0o022);
    }
    let conn = match Connection::system() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-hwsetup-helper: cannot connect to system bus: {e}");
            return 1;
        }
    };
    let auth = Arc::new(SystemPolkitAuthority::new(conn.clone()));
    let core = Arc::new(HelperCore::new(HelperCtx::new("/", None), auth, 1));
    let iface = HwSetupDbusIface {
        core: Arc::clone(&core),
        conn: conn.clone(),
    };
    let _server = match zbus::blocking::connection::Builder::system()
        .and_then(|b| b.name(BUS_NAME))
        .map(|b| b.allow_name_replacements(false).replace_existing_names(false))
        .and_then(|b| b.serve_at(OBJ_PATH, iface))
        .and_then(|b| b.build())
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-hwsetup-helper: failed to own {BUS_NAME}: {e}");
            return 1;
        }
    };
    let idle_limit = Duration::from_secs(IDLE_SECONDS);
    loop {
        std::thread::sleep(Duration::from_secs(10));
        let busy = core.in_flight.load(Ordering::SeqCst);
        let elapsed = core
            .last_activity
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or_default();
        if busy == 0 && elapsed > idle_limit {
            return 0;
        }
    }
}
