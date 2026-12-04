//! PipeWire / PulseAudio backend via `pactl -f json`, `parec`, and `paplay`
//! matching `nfua-sound/pa.py` 1:1.
//!
//! Safety guarantees:
//! - Mutations ONLY run on explicit user actions, and every mutation is logged to
//!   `~/.config/nfua/sound/changes.log` with both `do:` and `undo:` `pactl` commands.
//! - Supports `NFUA_SOUND_PACTL` (and `NFUA_SOUND_PAREC` / `NFUA_SOUND_PAPLAY`) overrides
//!   as well as the `NFUA_SOUND_SANDBOX` / `W` / `NFUA_HARNESS` sandbox gate so automated
//!   tests NEVER execute real system `pactl` / `parec` / `paplay` against live audio.
//! - `listen_off` ONLY unloads `module-loopback` instances tagged with `nfua-sound.listen=`
//!   (or legacy pre-rename tag). Foreign loopback modules are never touched.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

use crate::routing::{self, Routes};

pub const TAG: &str = "nfua-sound.listen";
pub const RATE: u32 = 8000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Playback,
    Recording,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playback => "playback",
            Self::Recording => "recording",
        }
    }

    pub fn singular(self) -> &'static str {
        match self {
            Self::Playback => "sink",
            Self::Recording => "source",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::Playback => Self::Recording,
            Self::Recording => Self::Playback,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PortInfo {
    pub name: String,
    pub description: String,
    pub port_type: String,
    pub availability: String,
    pub product_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProfileInfo {
    pub name: String,
    pub description: String,
    pub sinks: u32,
    pub sources: u32,
    pub priority: i64,
    pub available: bool,
}

#[derive(Debug, Clone)]
pub struct Card {
    pub index: Option<i64>,
    pub name: String,
    pub description: String,
    pub active_profile: String,
    pub profiles: Vec<ProfileInfo>,
    pub ports: HashMap<String, PortInfo>,
    pub vendor_name: Option<String>,
    pub alsa_card_name: Option<String>,
    pub sysfs_path: Option<String>,
}

impl Card {
    pub fn profile(&self, name: &str) -> Option<&ProfileInfo> {
        self.profiles.iter().find(|p| p.name == name)
    }

    pub fn has(&self, dir: Direction, profile_name: Option<&str>) -> bool {
        let pname = profile_name.unwrap_or(&self.active_profile);
        self.profile(pname)
            .map(|p| match dir {
                Direction::Playback => p.sinks > 0,
                Direction::Recording => p.sources > 0,
            })
            .unwrap_or(false)
    }

    pub fn can(&self, dir: Direction) -> bool {
        self.profiles.iter().any(|p| match dir {
            Direction::Playback => p.sinks > 0,
            Direction::Recording => p.sources > 0,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Device {
    pub index: Option<i64>,
    pub direction: Direction,
    pub name: String,
    pub description: String,
    pub node_nick: Option<String>,
    pub device_description: Option<String>,
    pub form_factor: Option<String>,
    pub mute: bool,
    pub channels: Vec<(String, i32)>,
    pub spec: String,
    pub state: String,
    pub ports: Vec<PortInfo>,
    pub active_port: String,
    pub monitor: String,
    pub card_name: Option<String>,
    pub disabled: bool,
    pub default: bool,
}

impl Device {
    pub fn key(&self) -> String {
        if self.disabled {
            if let Some(ref cn) = self.card_name {
                return format!("card:{}:{}", cn, self.direction.as_str());
            }
        }
        self.name.clone()
    }

    pub fn volume(&self) -> i32 {
        self.channels.iter().map(|(_, v)| *v).max().unwrap_or(0)
    }

    pub fn port(&self, name: Option<&str>) -> Option<&PortInfo> {
        let want = name.unwrap_or(&self.active_port);
        self.ports.iter().find(|p| p.name == want)
    }

    pub fn unplugged(&self) -> bool {
        if self.disabled || self.ports.is_empty() {
            return false;
        }
        self.ports.iter().all(|p| p.availability == "not available")
    }

    pub fn status(&self) -> &'static str {
        if self.disabled {
            "Disabled"
        } else if self.unplugged() {
            "Not plugged in"
        } else if self.default {
            "Default Device"
        } else {
            "Ready"
        }
    }

    pub fn title(&self, cards: &HashMap<String, Card>) -> String {
        // A disabled card has no sink / source: name it after the card's own jack for this
        // direction, so two disabled cards never both read "Speakers".
        let p = if self.disabled { self.ports.first() } else { self.port(None) };
        if self.disabled && p.is_none() {
            return match self.direction {
                Direction::Playback => "Speakers".to_string(),
                Direction::Recording => "Microphone".to_string(),
            };
        }
        if let (Some(cn), Some(_)) = (&self.card_name, p) {
            if let Some(card) = cards.get(cn) {
                if let Some(cp) = p.and_then(|p| card.ports.get(&p.name)) {
                    let pt = cp.port_type.to_ascii_lowercase();
                    if pt == "hdmi" || pt == "displayport" {
                        if let Some(ref prod) = cp.product_name {
                            if !prod.is_empty() {
                                return prod.clone();
                            }
                        }
                    }
                }
            }
        }
        if let Some(p) = p {
            if !p.description.is_empty() {
                return p.description.clone();
            }
        }
        if let Some(ref nick) = self.node_nick {
            if !nick.is_empty() {
                return nick.clone();
            }
        }
        self.description.clone()
    }

    pub fn controller(&self, cards: &HashMap<String, Card>) -> String {
        if let Some(ref cn) = self.card_name {
            if let Some(card) = cards.get(cn) {
                return card.description.clone();
            }
        }
        self.device_description
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.description.clone())
    }

    pub fn icon(&self) -> &'static str {
        let p = if self.disabled { self.ports.first() } else { self.port(None) };
        if self.disabled && p.is_none() {
            return match self.direction {
                Direction::Playback => "speakers",
                Direction::Recording => "mic",
            };
        }
        if let Some(p) = p {
            let t = p.port_type.to_ascii_lowercase();
            let mapped = match t.as_str() {
                "speaker" => Some("speakers"),
                "headphones" => Some("headphones"),
                "headset" | "earpiece" | "handset" => Some("headset"),
                "hdmi" | "displayport" => Some("hdmi"),
                "spdif" => Some("digital"),
                "line" => Some(if self.direction == Direction::Recording {
                    "linein"
                } else {
                    "line"
                }),
                "mic" => Some("mic"),
                _ => None,
            };
            if let Some(m) = mapped {
                return m;
            }
        }
        if let Some(ref ff) = self.form_factor {
            match ff.to_ascii_lowercase().as_str() {
                "headphone" => return "headphones",
                "headset" => return "headset",
                "speaker" => return "speakers",
                "microphone" | "webcam" => return "mic",
                _ => {}
            }
        }
        match self.direction {
            Direction::Playback => "speakers",
            Direction::Recording => "mic",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModuleInfo {
    pub index: i64,
    pub name: String,
    pub argument: String,
}

#[derive(Debug, Clone)]
pub struct SinkInput {
    pub index: i64,
    pub sink_index: Option<i64>,
    pub app_name: String,
    pub media_name: String,
    pub binary: String,
    /// Key of the app in the remembered output routes (`routing::stream_key`).
    pub route_key: String,
    pub mute: bool,
    pub corked: bool,
    pub channels: Vec<(String, i32)>,
}

impl SinkInput {
    pub fn volume(&self) -> i32 {
        self.channels.iter().map(|(_, v)| *v).max().unwrap_or(100)
    }

    pub fn display_title(&self) -> String {
        if !self.app_name.is_empty() {
            self.app_name.clone()
        } else if !self.media_name.is_empty() {
            self.media_name.clone()
        } else if !self.binary.is_empty() {
            self.binary.clone()
        } else {
            format!("Audio Stream #{}", self.index)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub server: String,
    pub default_playback: String,
    pub default_recording: String,
    pub spec: String,
    pub cards: HashMap<String, Card>,
    pub card_order: Vec<String>,
    pub modules: Vec<ModuleInfo>,
    pub playback: Vec<Device>,
    pub recording: Vec<Device>,
    pub sink_inputs: Vec<SinkInput>,
    pub routes: Routes,
}

impl Snapshot {
    pub fn devices(&self, dir: Direction) -> &[Device] {
        match dir {
            Direction::Playback => &self.playback,
            Direction::Recording => &self.recording,
        }
    }

    pub fn default_name(&self, dir: Direction) -> &str {
        match dir {
            Direction::Playback => &self.default_playback,
            Direction::Recording => &self.default_recording,
        }
    }

    pub fn device_by_key(&self, key: &str) -> Option<&Device> {
        self.playback
            .iter()
            .chain(self.recording.iter())
            .find(|d| d.key() == key)
    }

    pub fn sink_by_index(&self, idx: i64) -> Option<&Device> {
        self.playback.iter().find(|d| d.index == Some(idx))
    }

    /// Remembered output routes of apps that play nothing right now.
    pub fn idle_routes(&self) -> Vec<(&String, &String)> {
        self.routes
            .iter()
            .filter(|(key, _)| !self.sink_inputs.iter().any(|si| si.route_key == **key))
            .collect()
    }

    /// Title of the output called `name`, or `None` while it is disconnected or disabled.
    pub fn sink_title(&self, name: &str) -> Option<String> {
        self.playback
            .iter()
            .find(|d| !d.disabled && d.name == name)
            .map(|d| d.title(&self.cards))
    }

    pub fn sink_input_by_index(&self, idx: i64) -> Option<&SinkInput> {
        self.sink_inputs.iter().find(|si| si.index == idx)
    }

    pub fn find(&self, text: &str) -> Option<&Device> {
        let t = text.trim().to_ascii_lowercase();
        if t.is_empty() {
            return None;
        }
        let all: Vec<&Device> = self.playback.iter().chain(self.recording.iter()).collect();
        if let Some(d) = all
            .iter()
            .find(|d| d.name.to_ascii_lowercase() == t || d.key().to_ascii_lowercase() == t)
        {
            return Some(*d);
        }
        if let Some(d) = all
            .iter()
            .find(|d| d.title(&self.cards).to_ascii_lowercase() == t)
        {
            return Some(*d);
        }
        all.into_iter().find(|d| {
            d.name.to_ascii_lowercase().contains(&t)
                || d.title(&self.cards).to_ascii_lowercase().contains(&t)
                || d.controller(&self.cards).to_ascii_lowercase().contains(&t)
        })
    }

    pub fn loopback(&self, source: &str) -> Option<&ModuleInfo> {
        self.modules.iter().find(|m| {
            is_ours(m) && arg_value(&m.argument, "source").as_deref() == Some(source)
        })
    }

    pub fn counts_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        for dir in [Direction::Playback, Direction::Recording] {
            let ds = self.devices(dir);
            let live = ds.iter().filter(|d| !d.disabled).count();
            let dis = ds.iter().filter(|d| d.disabled).count();
            m.insert(dir.as_str().to_string(), json!(live));
            m.insert(format!("{}_disabled", dir.as_str()), json!(dis));
        }
        m.insert("cards".to_string(), json!(self.cards.len()));
        m
    }
}

// ---------------------------------------------------------------------------
// Sandbox & tool discovery
// ---------------------------------------------------------------------------

pub fn sandbox_dir() -> Option<PathBuf> {
    let explicit = env::var_os("NFUA_SOUND_SANDBOX").filter(|v| !v.is_empty());
    let in_harness = explicit.is_some()
        || ["NFUA_COMMON_RESTART_TEST", "NFUA_HARNESS", "NFUA_HIDDEN_DISPLAY"]
            .iter()
            .any(|k| env::var_os(k).is_some_and(|v| !v.is_empty()));
    if !in_harness {
        return None;
    }
    if let Some(w) = env::var_os("W").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(w));
    }
    if let Some(b) = explicit {
        return Some(PathBuf::from(b));
    }
    Some(PathBuf::from("/nonexistent-sandbox"))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

/// Resolve `pactl`, `parec`, or `paplay` respecting `NFUA_SOUND_PACTL` and sandbox rules.
pub fn tool(name: &str) -> Option<PathBuf> {
    // 1. Explicit env override (`NFUA_SOUND_PACTL` / `NFUA_SOUND_PAREC` / `NFUA_SOUND_PAPLAY`)
    let env_key = match name {
        "pactl" => "NFUA_SOUND_PACTL",
        "parec" => "NFUA_SOUND_PAREC",
        "paplay" => "NFUA_SOUND_PAPLAY",
        _ => "",
    };
    if !env_key.is_empty() {
        if let Some(val) = env::var_os(env_key).filter(|v| !v.is_empty()) {
            let p = PathBuf::from(val);
            if is_executable(&p) {
                return Some(p);
            }
            return None;
        }
    }
    // If NFUA_SOUND_PACTL is set and caller asked for sibling parec/paplay, check its directory first
    if name != "pactl" {
        if let Some(p_env) = env::var_os("NFUA_SOUND_PACTL").filter(|v| !v.is_empty()) {
            let parent = PathBuf::from(p_env).parent().map(Path::to_path_buf);
            if let Some(dir) = parent {
                let sib = dir.join(name);
                if is_executable(&sib) {
                    return Some(sib);
                }
            }
            // When NFUA_SOUND_PACTL is pinned for tests, do not accidentally fall through to real parec/paplay
            return None;
        }
    }

    // 2. PATH lookup with strict sandbox containment check
    let exe = find_in_path(name)?;
    if let Some(box_dir) = sandbox_dir() {
        let real_exe = fs::canonicalize(&exe).ok()?;
        let real_box = fs::canonicalize(&box_dir).ok()?;
        if !real_exe.starts_with(&real_box) {
            return None;
        }
    }
    Some(exe)
}

pub fn pactl(args: &[String]) -> Result<String, String> {
    let exe = tool("pactl").ok_or_else(|| "pactl is not installed".to_string())?;
    let out = Command::new(&exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("the sound server does not answer ({e})"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let msg = if !stderr.trim().is_empty() {
            stderr.trim().lines().last().unwrap_or("").to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().lines().last().unwrap_or("").to_string()
        } else {
            format!("exit code {}", out.status.code().unwrap_or(-1))
        };
        return Err(format!("the sound server does not answer ({msg})"));
    }
    Ok(stdout)
}

fn pactl_json(args: &[&str]) -> Result<Value, String> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.push("-f".to_string());
    full.push("json".to_string());
    for a in args {
        full.push((*a).to_string());
    }
    let out = pactl(&full)?;
    serde_json::from_str(&out)
        .map_err(|_| format!("pactl {} gave no JSON", args.join(" ")))
}

// ---------------------------------------------------------------------------
// Parsing helpers
// ---------------------------------------------------------------------------

pub fn percent(raw_val: i64) -> i32 {
    ((raw_val as f64) * 100.0 / 65536.0).round() as i32
}

pub fn channel_volumes(vol: Option<&Value>) -> Vec<(String, i32)> {
    let mut out = Vec::new();
    let Some(obj) = vol.and_then(Value::as_object) else {
        return out;
    };
    for (ch, v) in obj {
        let val = v
            .as_object()
            .and_then(|o| o.get("value"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        out.push((ch.clone(), percent(val)));
    }
    out
}

pub fn format_text(spec: &str) -> String {
    let mut bits: Option<u32> = None;
    let mut ch: Option<u32> = None;
    let mut rate: Option<u32> = None;
    for p in spec.split_whitespace() {
        if let Some(num) = p.strip_suffix("ch") {
            if let Ok(v) = num.parse::<u32>() {
                ch = Some(v);
                continue;
            }
        }
        if let Some(num) = p.strip_suffix("Hz") {
            if let Ok(v) = num.parse::<u32>() {
                rate = Some(v);
                continue;
            }
        }
        if p.starts_with('s') || p.starts_with('u') || p.starts_with('f') {
            let digits: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
            if p.starts_with("float") {
                bits = Some(32);
            } else if let Ok(v) = digits.parse::<u32>() {
                bits = Some(v);
            }
        }
    }
    let (Some(b), Some(r)) = (bits, rate) else {
        return if spec.is_empty() {
            "unknown".to_string()
        } else {
            spec.to_string()
        };
    };
    let q = match (b, r) {
        (16, 44100) => "CD Quality",
        (16, 48000) => "DVD Quality",
        _ if b >= 24 || r > 48000 => "Studio Quality",
        _ => "",
    };
    let head = ch.map(|c| format!("{c} channel, ")).unwrap_or_default();
    let tail = if q.is_empty() {
        String::new()
    } else {
        format!(" ({q})")
    };
    format!("{head}{b} bit, {r} Hz{tail}")
}

pub fn modules_short(text: &str) -> Vec<ModuleInfo> {
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() >= 2 {
            if let Ok(idx) = f[0].trim().parse::<i64>() {
                out.push(ModuleInfo {
                    index: idx,
                    name: f[1].trim().to_string(),
                    argument: f.get(2).map(|s| s.trim().to_string()).unwrap_or_default(),
                });
            }
        }
    }
    out
}

pub fn split_shell_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in input.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                escape = true;
            } else if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == '\\' {
            escape = true;
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn arg_value(argument: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    for part in split_shell_words(argument) {
        if let Some(rest) = part.strip_prefix(&prefix) {
            return Some(rest.to_string());
        }
    }
    None
}

pub fn is_ours(m: &ModuleInfo) -> bool {
    if m.name != "module-loopback" {
        return false;
    }
    m.argument.contains(&format!("{TAG}="))
        || m.argument.contains("sound.listen=")
}

/// The card's jack for `dir` (an available one first), named by the ALSA / UCM port naming
/// (`hdmi-output-0`, `analog-input-mic`, `[Out] Speaker`, `[In] Mic1`).
pub fn card_port_for(card: &Card, dir: Direction) -> Option<PortInfo> {
    let fits = |p: &PortInfo| {
        let n = p.name.to_ascii_lowercase();
        match dir {
            Direction::Playback => n.contains("output") || n.starts_with("[out]"),
            Direction::Recording => n.contains("input") || n.starts_with("[in]"),
        }
    };
    let rank = |p: &PortInfo| match p.availability.as_str() {
        "available" => 0,
        "not available" => 2,
        _ => 1,
    };
    let mut ports: Vec<&PortInfo> = card.ports.values().filter(|p| fits(p)).collect();
    ports.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)));
    ports.first().map(|p| (*p).clone())
}

fn parse_card(v: &Value) -> Option<Card> {
    let obj = v.as_object()?;
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let index = obj.get("index").and_then(Value::as_i64);
    let props = obj.get("properties").and_then(Value::as_object);
    let description = props
        .and_then(|p| p.get("device.description"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&name)
        .to_string();
    let active_profile = obj
        .get("active_profile")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let vendor_name = props
        .and_then(|p| p.get("device.vendor.name"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let alsa_card_name = props
        .and_then(|p| p.get("alsa.card_name"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let sysfs_path = props
        .and_then(|p| p.get("sysfs.path"))
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("/devices/"))
        .map(|s| format!("/sys{s}"));

    let mut profiles = Vec::new();
    if let Some(profs) = obj.get("profiles").and_then(Value::as_object) {
        for (pn, pv) in profs {
            if let Some(po) = pv.as_object() {
                profiles.push(ProfileInfo {
                    name: pn.clone(),
                    description: po
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or(pn)
                        .to_string(),
                    sinks: po.get("sinks").and_then(Value::as_u64).unwrap_or(0) as u32,
                    sources: po.get("sources").and_then(Value::as_u64).unwrap_or(0) as u32,
                    priority: po.get("priority").and_then(Value::as_i64).unwrap_or(0),
                    available: po.get("available").and_then(Value::as_bool).unwrap_or(true),
                });
            }
        }
    }
    profiles.sort_by(|a, b| {
        let ao = a.name == "off";
        let bo = b.name == "off";
        ao.cmp(&bo)
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut ports = HashMap::new();
    if let Some(ps) = obj.get("ports").and_then(Value::as_object) {
        for (pn, pv) in ps {
            if let Some(po) = pv.as_object() {
                let pprops = po.get("properties").and_then(Value::as_object);
                ports.insert(
                    pn.clone(),
                    PortInfo {
                        name: pn.clone(),
                        description: po
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or(pn)
                            .to_string(),
                        port_type: po
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        availability: po
                            .get("availability")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        product_name: pprops
                            .and_then(|pp| pp.get("device.product.name"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                    },
                );
            }
        }
    }

    Some(Card {
        index,
        name,
        description,
        active_profile,
        profiles,
        ports,
        vendor_name,
        alsa_card_name,
        sysfs_path,
    })
}

fn parse_device(
    dir: Direction,
    v: &Value,
    cards: &HashMap<String, Card>,
    by_index: &HashMap<i64, String>,
    default_name: &str,
) -> Option<Device> {
    let obj = v.as_object()?;
    let props = obj.get("properties").and_then(Value::as_object);
    if dir == Direction::Recording {
        let is_mon_class = props
            .and_then(|p| p.get("device.class"))
            .and_then(Value::as_str)
            == Some("monitor");
        let has_mon_src = obj
            .get("monitor_source")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if is_mon_class || has_mon_src {
            return None;
        }
    }
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&name)
        .to_string();
    let card_name = props
        .and_then(|p| p.get("device.id"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .and_then(|idx| by_index.get(&idx).cloned())
        .or_else(|| {
            props
                .and_then(|p| p.get("device.name"))
                .and_then(Value::as_str)
                .filter(|n| cards.contains_key(*n))
                .map(ToString::to_string)
        });

    let mut ports = Vec::new();
    if let Some(arr) = obj.get("ports").and_then(Value::as_array) {
        for pv in arr {
            if let Some(po) = pv.as_object() {
                let pname = po
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let product_name = card_name
                    .as_ref()
                    .and_then(|cn| cards.get(cn))
                    .and_then(|c| c.ports.get(&pname))
                    .and_then(|cp| cp.product_name.clone());
                ports.push(PortInfo {
                    name: pname.clone(),
                    description: po
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or(&pname)
                        .to_string(),
                    port_type: po
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    availability: po
                        .get("availability")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    product_name,
                });
            }
        }
    }

    let monitor = if dir == Direction::Playback {
        obj.get("monitor_source")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };

    Some(Device {
        index: obj.get("index").and_then(Value::as_i64),
        direction: dir,
        default: !name.is_empty() && name == default_name,
        name,
        description,
        node_nick: props
            .and_then(|p| p.get("node.nick"))
            .and_then(Value::as_str)
            .map(ToString::to_string),
        device_description: props
            .and_then(|p| p.get("device.description"))
            .and_then(Value::as_str)
            .map(ToString::to_string),
        form_factor: props
            .and_then(|p| p.get("device.form_factor"))
            .and_then(Value::as_str)
            .map(ToString::to_string),
        mute: obj.get("mute").and_then(Value::as_bool).unwrap_or(false),
        channels: channel_volumes(obj.get("volume")),
        spec: obj
            .get("sample_specification")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        state: obj
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        ports,
        active_port: obj
            .get("active_port")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        monitor,
        card_name,
        disabled: false,
    })
}

fn parse_sink_input(v: &Value) -> Option<SinkInput> {
    let obj = v.as_object()?;
    let index = obj.get("index").and_then(Value::as_i64)?;
    let sink_index = obj.get("sink").and_then(Value::as_i64);
    let props = obj.get("properties").and_then(Value::as_object);
    let app_name = props
        .and_then(|p| p.get("application.name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let media_name = props
        .and_then(|p| p.get("media.name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let binary = props
        .and_then(|p| p.get("application.process.binary"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // Skip our own peak meter or short event-sound test streams if visible
    if props
        .and_then(|p| p.get("media.role"))
        .and_then(Value::as_str)
        == Some("event")
        && app_name == "Sound"
    {
        return None;
    }
    Some(SinkInput {
        index,
        sink_index,
        app_name,
        media_name,
        binary,
        route_key: routing::stream_key(v),
        mute: obj.get("mute").and_then(Value::as_bool).unwrap_or(false),
        corked: obj.get("corked").and_then(Value::as_bool).unwrap_or(false),
        channels: channel_volumes(obj.get("volume")),
    })
}

pub fn read() -> Result<Snapshot, String> {
    let (info_res, cards_res, sinks_res, sources_res, mods_res, inputs_res) = std::thread::scope(|s| {
        let h_info = s.spawn(|| pactl_json(&["info"]));
        let h_cards = s.spawn(|| pactl_json(&["list", "cards"]));
        let h_sinks = s.spawn(|| pactl_json(&["list", "sinks"]));
        let h_sources = s.spawn(|| pactl_json(&["list", "sources"]));
        let h_mods = s.spawn(|| {
            pactl(&[
                "list".to_string(),
                "short".to_string(),
                "modules".to_string(),
            ])
        });
        let h_inputs = s.spawn(|| pactl_json(&["list", "sink-inputs"]));
        (
            h_info.join().unwrap_or_else(|_| Err("info thread failed".into())),
            h_cards.join().unwrap_or_else(|_| Err("cards thread failed".into())),
            h_sinks.join().unwrap_or_else(|_| Err("sinks thread failed".into())),
            h_sources.join().unwrap_or_else(|_| Err("sources thread failed".into())),
            h_mods.join().unwrap_or_else(|_| Err("modules thread failed".into())),
            h_inputs.join().unwrap_or_else(|_| Err("sink-inputs thread failed".into())),
        )
    });
    let mut sn = snapshot_from(info_res, cards_res, sinks_res, sources_res, mods_res, inputs_res)?;
    sn.routes = routing::load(&routing::routes_path());
    Ok(sn)
}

/// Build a [`Snapshot`] from the answers of `pactl -f json info / list cards / list sinks /
/// list sources / list sink-inputs` and `pactl list short modules` (no routes loaded).
pub fn snapshot_from(
    info_res: Result<Value, String>,
    cards_res: Result<Value, String>,
    sinks_res: Result<Value, String>,
    sources_res: Result<Value, String>,
    mods_res: Result<String, String>,
    inputs_res: Result<Value, String>,
) -> Result<Snapshot, String> {
    let info = info_res?;
    let info_obj = info
        .as_object()
        .ok_or_else(|| "pactl info gave no answer".to_string())?;
    let server = info_obj
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let default_playback = info_obj
        .get("default_sink_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let default_recording = info_obj
        .get("default_source_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let spec = info_obj
        .get("default_sample_specification")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let cards_val = cards_res?;
    let mut cards = HashMap::new();
    let mut card_order = Vec::new();
    let mut by_index = HashMap::new();
    if let Some(arr) = cards_val.as_array() {
        for cv in arr {
            if let Some(c) = parse_card(cv) {
                if let Some(idx) = c.index {
                    by_index.insert(idx, c.name.clone());
                }
                card_order.push(c.name.clone());
                cards.insert(c.name.clone(), c);
            }
        }
    }

    let sinks_val = sinks_res?;
    let sources_val = sources_res?;
    let modules = mods_res.map(|t| modules_short(&t)).unwrap_or_default();

    let mut playback = Vec::new();
    if let Some(arr) = sinks_val.as_array() {
        for sv in arr {
            if let Some(d) = parse_device(Direction::Playback, sv, &cards, &by_index, &default_playback) {
                playback.push(d);
            }
        }
    }
    let mut recording = Vec::new();
    if let Some(arr) = sources_val.as_array() {
        for sv in arr {
            if let Some(d) = parse_device(Direction::Recording, sv, &cards, &by_index, &default_recording) {
                recording.push(d);
            }
        }
    }

    // Add Disabled placeholder rows for cards whose active profile drops a direction they support
    for dir in [Direction::Playback, Direction::Recording] {
        for cname in &card_order {
            if let Some(c) = cards.get(cname) {
                if c.can(dir) && !c.has(dir, None) {
                    let ph = Device {
                        index: None,
                        direction: dir,
                        name: String::new(),
                        description: c.description.clone(),
                        node_nick: None,
                        device_description: Some(c.description.clone()),
                        form_factor: None,
                        mute: false,
                        channels: Vec::new(),
                        spec: String::new(),
                        state: String::new(),
                        ports: card_port_for(c, dir).into_iter().collect(),
                        active_port: String::new(),
                        monitor: String::new(),
                        card_name: Some(c.name.clone()),
                        disabled: true,
                        default: false,
                    };
                    match dir {
                        Direction::Playback => playback.push(ph),
                        Direction::Recording => recording.push(ph),
                    }
                }
            }
        }
    }

    let mut sink_inputs = Vec::new();
    if let Ok(val) = inputs_res {
        if let Some(arr) = val.as_array() {
            for iv in arr {
                if let Some(si) = parse_sink_input(iv) {
                    sink_inputs.push(si);
                }
            }
        }
    }

    Ok(Snapshot {
        server,
        default_playback,
        default_recording,
        spec,
        cards,
        card_order,
        modules,
        playback,
        recording,
        sink_inputs,
        routes: routing::Routes::new(),
    })
}

// ---------------------------------------------------------------------------
// Changes log & state.json
// ---------------------------------------------------------------------------

pub fn config_dir() -> PathBuf {
    if let Some(ov) = env::var_os("NFUA_SOUND_CONFIG").filter(|v| !v.is_empty()) {
        if let Some(parent) = PathBuf::from(ov).parent() {
            return parent.to_path_buf();
        }
    }
    paths::xdg_base(XdgKind::Config).join("nfua").join("sound")
}

pub fn log_path() -> PathBuf {
    config_dir().join("changes.log")
}

pub fn state_path() -> PathBuf {
    config_dir().join("state.json")
}

fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | '%' | '+'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

fn cmdline(args: &[String]) -> String {
    let quoted: Vec<String> = args.iter().map(|a| sh_quote(a)).collect();
    format!("pactl {}", quoted.join(" "))
}

fn timestamp_now() -> String {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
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

pub fn log_change(what: &str, do_cmd: &str, undo_cmd: &str) {
    let p = log_path();
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{}\t{}\tdo: {}\tundo: {}", timestamp_now(), what, do_cmd, undo_cmd);
    }
}

fn run_change(args: &[String], what: &str, undo_args: Option<&[String]>, log: bool) -> Result<String, String> {
    let out = pactl(args)?;
    if log {
        let undo_s = undo_args
            .map(cmdline)
            .unwrap_or_else(|| "(none)".to_string());
        log_change(what, &cmdline(args), &undo_s);
    }
    Ok(out)
}

pub fn remember_before_disable(card_name: &str, dir: Direction, active_profile: &str) {
    let p = state_path();
    let cur = config::read(&p);
    let mut bd = cur
        .get("before_disable")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    bd.insert(
        format!("{}:{}", card_name, dir.as_str()),
        Value::String(active_profile.to_string()),
    );
    let mut patch = Map::new();
    patch.insert("before_disable".to_string(), Value::Object(bd));
    let _ = config::merge_write(&p, &patch, &[], true);
}

pub fn remembered_profile(card_name: &str, dir: Direction) -> Option<String> {
    let cur = config::read(&state_path());
    cur.get("before_disable")
        .and_then(Value::as_object)
        .and_then(|o| o.get(&format!("{}:{}", card_name, dir.as_str())))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

// ---------------------------------------------------------------------------
// Mutations (invoked ONLY on explicit user clicks)
// ---------------------------------------------------------------------------

pub fn set_default(dev: &Device, old: &str) -> Result<(), String> {
    if dev.disabled || dev.name.is_empty() {
        return Err("a disabled device cannot be the default".to_string());
    }
    let k = dev.direction.singular();
    let args = vec![format!("set-default-{k}"), dev.name.clone()];
    let undo = if old.is_empty() {
        None
    } else {
        Some(vec![format!("set-default-{k}"), old.to_string()])
    };
    run_change(
        &args,
        &format!("default {} device", dev.direction.as_str()),
        undo.as_deref(),
        true,
    )?;
    Ok(())
}

pub fn set_volume(dev: &Device, values: &[i32]) -> Result<Vec<i32>, String> {
    let vals: Vec<i32> = values.iter().map(|v| (*v).clamp(0, 150)).collect();
    let old: Vec<i32> = if dev.channels.is_empty() {
        vec![dev.volume()]
    } else {
        dev.channels.iter().map(|(_, v)| *v).collect()
    };
    let k = dev.direction.singular();
    let mut args = vec![format!("set-{k}-volume"), dev.name.clone()];
    for v in &vals {
        args.push(format!("{v}%"));
    }
    let mut undo = vec![format!("set-{k}-volume"), dev.name.clone()];
    for v in &old {
        undo.push(format!("{v}%"));
    }
    run_change(
        &args,
        &format!("volume of {}", dev.name),
        Some(&undo),
        true,
    )?;
    Ok(vals)
}

pub fn set_mute(dev: &Device, on: bool) -> Result<(), String> {
    let k = dev.direction.singular();
    let args = vec![
        format!("set-{k}-mute"),
        dev.name.clone(),
        if on { "1" } else { "0" }.to_string(),
    ];
    let undo = vec![
        format!("set-{k}-mute"),
        dev.name.clone(),
        if dev.mute { "1" } else { "0" }.to_string(),
    ];
    run_change(&args, &format!("mute of {}", dev.name), Some(&undo), true)?;
    Ok(())
}

pub fn set_port(dev: &Device, port: &str) -> Result<(), String> {
    if dev.port(Some(port)).is_none() {
        return Err(format!("{} has no connector {}", dev.name, port));
    }
    let k = dev.direction.singular();
    let args = vec![format!("set-{k}-port"), dev.name.clone(), port.to_string()];
    let undo = if dev.active_port.is_empty() {
        None
    } else {
        Some(vec![
            format!("set-{k}-port"),
            dev.name.clone(),
            dev.active_port.clone(),
        ])
    };
    run_change(
        &args,
        &format!("connector of {}", dev.name),
        undo.as_deref(),
        true,
    )?;
    Ok(())
}

pub fn set_profile(card: &Card, profile: &str) -> Result<(), String> {
    if card.profile(profile).is_none() {
        return Err(format!("{} has no profile {}", card.name, profile));
    }
    let args = vec![
        "set-card-profile".to_string(),
        card.name.clone(),
        profile.to_string(),
    ];
    let undo = if card.active_profile.is_empty() {
        None
    } else {
        Some(vec![
            "set-card-profile".to_string(),
            card.name.clone(),
            card.active_profile.clone(),
        ])
    };
    run_change(
        &args,
        &format!("profile of {}", card.name),
        undo.as_deref(),
        true,
    )?;
    Ok(())
}

fn profile_parts(profile: &str) -> HashSet<String> {
    profile
        .split('+')
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub fn disable_profile(card: &Card, dir: Direction) -> String {
    let other = dir.other();
    if card.has(other, None) {
        let prefix = if other == Direction::Recording {
            "input:"
        } else {
            "output:"
        };
        let keep: HashSet<String> = profile_parts(&card.active_profile)
            .into_iter()
            .filter(|x| x.starts_with(prefix))
            .collect();
        let mut best: Option<String> = None;
        for p in &card.profiles {
            if p.name == "off" || !p.available {
                continue;
            }
            if card.has(other, Some(&p.name)) && !card.has(dir, Some(&p.name)) {
                if !keep.is_empty() && profile_parts(&p.name) == keep {
                    return p.name.clone();
                }
                if best.is_none() {
                    best = Some(p.name.clone());
                }
            }
        }
        if let Some(b) = best {
            return b;
        }
    }
    "off".to_string()
}

pub fn enable_profile(card: &Card, dir: Direction, remembered: Option<&str>) -> Option<String> {
    let other = dir.other();
    if let Some(rem) = remembered {
        if let Some(p) = card.profile(rem) {
            if p.available && card.has(dir, Some(rem)) {
                return Some(rem.to_string());
            }
        }
    }
    let want_other = card.has(other, None);
    let mut first: Option<String> = None;
    for p in &card.profiles {
        if p.name == "off" || p.name == "pro-audio" || !p.available || !card.has(dir, Some(&p.name)) {
            continue;
        }
        if !want_other || card.has(other, Some(&p.name)) {
            return Some(p.name.clone());
        }
        if first.is_none() {
            first = Some(p.name.clone());
        }
    }
    first
}

pub fn listen_on(dev: &Device, sink: Option<&str>) -> Result<i64, String> {
    if dev.direction != Direction::Recording || dev.disabled {
        return Err("only a recording device can be listened to".to_string());
    }
    let mut args = vec![
        "load-module".to_string(),
        "module-loopback".to_string(),
        format!("source={}", dev.name),
    ];
    if let Some(sk) = sink.filter(|s| !s.is_empty()) {
        args.push(format!("sink={sk}"));
    }
    args.push("source_dont_move=true".to_string());
    args.push("latency_msec=60".to_string());
    args.push(format!(
        "sink_input_properties={}={}",
        TAG,
        dev.name.replace(' ', "_")
    ));
    let out = run_change(&args, &format!("listen to {}", dev.name), None, false)?;
    let idx_s = out.trim().lines().last().unwrap_or("").trim().to_string();
    let idx: i64 = idx_s
        .parse()
        .map_err(|_| format!("the sound server gave no module number ({idx_s:?})"))?;
    log_change(
        &format!("listen to {}", dev.name),
        &cmdline(&args),
        &format!("pactl unload-module {idx}"),
    );
    Ok(idx)
}

pub fn listen_off(snap: &Snapshot, dev: &Device) -> Result<bool, String> {
    let Some(m) = snap.loopback(&dev.name) else {
        return Ok(false);
    };
    if !is_ours(m) {
        return Err(format!("module {} was not loaded by this dialog", m.index));
    }
    let idx = m.index.to_string();
    let args = vec!["unload-module".to_string(), idx];
    let mut undo = vec!["load-module".to_string(), "module-loopback".to_string()];
    undo.extend(split_shell_words(&m.argument));
    run_change(
        &args,
        &format!("stop listening to {}", dev.name),
        Some(&undo),
        true,
    )?;
    Ok(true)
}

pub fn set_sink_input_volume(si: &SinkInput, value: i32) -> Result<i32, String> {
    let val = value.clamp(0, 150);
    let old = si.volume();
    let idx = si.index.to_string();
    let args = vec![
        "set-sink-input-volume".to_string(),
        idx.clone(),
        format!("{val}%"),
    ];
    let undo = vec![
        "set-sink-input-volume".to_string(),
        idx,
        format!("{old}%"),
    ];
    run_change(
        &args,
        &format!("volume of stream #{}", si.index),
        Some(&undo),
        true,
    )?;
    Ok(val)
}

pub fn set_sink_input_mute(si: &SinkInput, on: bool) -> Result<(), String> {
    let idx = si.index.to_string();
    let args = vec![
        "set-sink-input-mute".to_string(),
        idx.clone(),
        if on { "1" } else { "0" }.to_string(),
    ];
    let undo = vec![
        "set-sink-input-mute".to_string(),
        idx,
        if si.mute { "1" } else { "0" }.to_string(),
    ];
    run_change(
        &args,
        &format!("mute of stream #{}", si.index),
        Some(&undo),
        true,
    )?;
    Ok(())
}

/// Remember `sink` as the output of app `key` (`None` = forget, back to the default output) and
/// move whatever the app plays right now.
pub fn route_app(key: &str, sink: Option<&str>) -> Result<(), String> {
    let path = routing::routes_path();
    let old = routing::load(&path).remove(key);
    routing::remember(&path, key, sink).map_err(|e| format!("the choice was not saved ({e})"))?;
    let exe = tool("pactl").ok_or_else(|| "pactl is not installed".to_string())?;
    let target = sink.unwrap_or(routing::DEFAULT_SINK);
    let describe = |s: Option<&str>| match s {
        Some(s) => format!("remember {} for {}", sh_quote(s), sh_quote(key)),
        None => format!("forget the output of {}", sh_quote(key)),
    };
    log_change(
        &format!("output of app {key}: {target}"),
        &describe(sink),
        &describe(old.as_deref()),
    );
    routing::move_app(&exe, key, target).map(|_| ())
}

/// Put running streams on their remembered outputs (`only` = one new stream). An automated session
/// changes nothing on the real sound server.
pub fn reapply_routes(routes: &Routes, only: Option<i64>) {
    let stand_in = env::var_os("NFUA_SOUND_PACTL").is_some_and(|v| !v.is_empty());
    if paths::in_automation() && !stand_in {
        return;
    }
    if let Some(exe) = tool("pactl") {
        routing::reapply(&exe, routes, only);
    }
}

// ---------------------------------------------------------------------------
// Sounds / meters / subscribe commands
// ---------------------------------------------------------------------------

pub fn play_cmd(path: &str, sink: Option<&str>, channel: Option<&str>) -> Option<(PathBuf, Vec<String>)> {
    let exe = tool("paplay")?;
    let mut args = vec![
        "--client-name=Sound".to_string(),
        "--property=media.role=event".to_string(),
    ];
    if let Some(s) = sink.filter(|s| !s.is_empty()) {
        args.push(format!("--device={s}"));
    }
    if let Some(c) = channel.filter(|c| !c.is_empty()) {
        args.push(format!("--channel-map={c}"));
    }
    args.push(path.to_string());
    Some((exe, args))
}

pub fn meter_cmd(dev: &Device) -> Option<(PathBuf, Vec<String>)> {
    let exe = tool("parec")?;
    if dev.disabled || dev.unplugged() {
        return None;
    }
    let src = match dev.direction {
        Direction::Playback => dev.monitor.as_str(),
        Direction::Recording => dev.name.as_str(),
    };
    if src.is_empty() {
        return None;
    }
    let mut args = vec![
        format!("--device={src}"),
        "--raw".to_string(),
        "--format=s16le".to_string(),
        "--channels=1".to_string(),
        format!("--rate={RATE}"),
        "--latency-msec=60".to_string(),
        "--client-name=Sound".to_string(),
        "--stream-name=Peak meter".to_string(),
        "--property=media.role=Production".to_string(),
    ];
    // Keep Playback monitor meters passive so idle speakers sleep,
    // but let Recording mic meters actively wake & measure the microphone while Recording tab is open!
    if dev.direction == Direction::Playback {
        args.push("--property=node.passive=true".to_string());
    }
    Some((exe, args))
}

pub fn peak_s16le(data: &[u8]) -> f32 {
    let mut max_abs = 0i32;
    for chunk in data.chunks_exact(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as i32;
        max_abs = max_abs.max(sample.abs());
    }
    (max_abs as f32 / 32767.0).clamp(0.0, 1.0)
}

pub fn subscribe_cmd() -> Option<(PathBuf, Vec<String>)> {
    let exe = tool("pactl")?;
    Some((exe, vec!["subscribe".to_string()]))
}

pub fn concerns(line: &str) -> bool {
    line.contains(" on sink #")
        || line.contains(" on source #")
        || line.contains(" on sink-input #")
        || line.contains(" on server")
        || line.contains(" on card #")
        || line.contains(" on module #")
}

pub fn channel_display_name(ch: &str) -> String {
    match ch {
        "front-left" => "L".to_string(),
        "front-right" => "R".to_string(),
        "mono" => "Mono".to_string(),
        "front-center" => "C".to_string(),
        "lfe" => "Sub".to_string(),
        "rear-left" => "Rear L".to_string(),
        "rear-right" => "Rear R".to_string(),
        "side-left" => "Side L".to_string(),
        "side-right" => "Side R".to_string(),
        "rear-center" => "Rear C".to_string(),
        _ => ch.to_string(),
    }
}

pub fn avail_label(avail: &str) -> &str {
    match avail {
        "available" => "plugged in",
        "not available" => "unplugged",
        "availability unknown" => "no jack detection",
        _ => avail,
    }
}
