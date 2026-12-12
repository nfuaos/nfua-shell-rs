//! Quick Action tile states, real system backends (`wpctl`/`pactl`, `nmcli`, `xfconf-query`,
//! `nfua-osd`, `brightness-toggle`, `powerprofilesctl`, `systemd-inhibit`, `/proc/stat`,
//! `/proc/meminfo`, sysfs GPU), and `NFUA_AC_STUB` test stub compatibility.

use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::Value;
use zbus::blocking::Connection as ZbusConnection;
use zbus::zvariant::{OwnedValue, Value as ZValue};

pub const TILE_IDS: &[&str] = &[
    "settings",
    "network",
    "wifi",
    "airplane",
    "battery_saver",
    "dnd",
    "snip",
    "ventilation",
    "mic",
    "screen_off",
    "clipboard",
    "bluetooth",
    "connect",
    "nightlight",
    "brightness",
    "taskmgr",
    "search",
];

pub const DEFAULT_TILES: &[&str] = &[
    "settings",
    "network",
    "wifi",
    "airplane",
    "battery_saver",
    "dnd",
    "snip",
    "mic",
    "clipboard",
    "bluetooth",
    "connect",
    "nightlight",
    "screen_off",
];

#[derive(Debug, Clone, PartialEq)]
pub struct TileState {
    pub id: String,
    pub title: String,
    pub label: String,
    pub icon: String,
    pub on: Option<bool>,
    pub available: bool,
    pub sub: Option<String>,
    pub warn: bool,
    pub toggle: bool,
    pub opens: bool,
    pub close_first: bool,
    pub present: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MixerApp {
    pub id: i32,
    pub name: String,
    pub volume: f32,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MixerSink {
    pub name: String,
    pub label: String,
    pub default: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MixerSnapshot {
    pub apps: Vec<MixerApp>,
    pub sinks: Vec<MixerSink>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlayer {
    pub bus: String,
    pub name: String,
    pub status: String,
    pub title: String,
    pub artist: String,
    pub art: String,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_play: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SystemLoad {
    pub cpu: Option<i32>,
    pub ram: Option<i32>,
    pub gpu: Option<i32>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoomGlance {
    pub temp: Option<f32>,
    pub hum: Option<f32>,
    pub co2: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiAp {
    pub ssid: String,
    pub signal: u8,
    pub secure: bool,
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiSnapshot {
    pub powered: bool,
    pub aps: Vec<WifiAp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtDevice {
    pub address: String,
    pub name: String,
    pub connected: bool,
    pub battery: Option<u8>,
    pub kind: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BtSnapshot {
    pub present: bool,
    pub powered: bool,
    pub devices: Vec<BtDevice>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HaConfig {
    pub urls: Vec<String>,
    pub token_file: PathBuf,
    pub switch: String,
    pub title: String,
    pub co2: String,
    pub temperature: String,
    pub humidity: String,
    pub sensor_file: Option<PathBuf>,
}

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
pub const MPRIS_METHOD_TIMEOUT: Duration = Duration::from_millis(500);
pub const MAX_MPRIS_PLAYERS: usize = 16;

static MPRIS_SESSION_CONN: Mutex<Option<ZbusConnection>> = Mutex::new(None);

pub fn stub_dir() -> Option<PathBuf> {
    env::var("NFUA_AC_STUB")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn sysfs_root() -> PathBuf {
    env::var("NFUA_AC_SYSFS")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys"))
}

fn stub_read(name: &str, default: &str) -> String {
    let Some(dir) = stub_dir() else {
        return default.to_string();
    };
    fs::read_to_string(dir.join(name))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| default.to_string())
}

fn stub_write(name: &str, value: &str) {
    if let Some(dir) = stub_dir() {
        let _ = fs::write(dir.join(name), value);
    }
}

pub fn stub_log(line: &str) {
    if let Some(dir) = stub_dir() {
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("actions.log"))
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn which_exe(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Ok(path_env) = env::var("PATH") {
        for dir in path_env.split(':') {
            let cand = Path::new(dir).join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(home) = env::var("HOME") {
        let cand = PathBuf::from(home).join(".local/bin").join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Upper bound for one status / toggle helper (`bluetoothctl show` blocks forever while
/// `bluetooth.service` is disabled).
const RUN_CMD_TIMEOUT: Duration = Duration::from_secs(2);

fn run_cmd(prog: &str, args: &[&str]) -> Option<(i32, String)> {
    run_cmd_bounded(prog, args, RUN_CMD_TIMEOUT).0
}

/// Run `prog` with a hard `timeout`: stdout is drained on a reader thread (no 64 KiB pipe
/// deadlock), and on timeout the child is killed by PID and reaped, so it never outlives us.
/// Returns `(Some((exit_code, stdout)) | None on spawn failure / timeout, child pid)`.
fn run_cmd_bounded(prog: &str, args: &[&str], timeout: Duration) -> (Option<(i32, String)>, u32) {
    run_cmd_bounded_with_stdin(prog, args, None, timeout)
}

fn run_cmd_bounded_with_stdin(
    prog: &str,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> (Option<(i32, String)>, u32) {
    let deadline = Instant::now() + timeout;
    let stdin_cfg = if stdin_data.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let Ok(mut child) = Command::new(prog)
        .args(args)
        .stdin(stdin_cfg)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return (None, 0);
    };
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    if let Some(mut stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    } else {
        drop(tx);
    }
    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(data);
        }
    }
    // Stdout EOF normally means the process is exiting; sleep on the channel, not a busy loop.
    let output = rx.recv_timeout(timeout).ok();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => break None,
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return (None, pid);
    };
    let out = output.unwrap_or_default();
    (
        Some((status.code().unwrap_or(-1), String::from_utf8_lossy(&out).into_owned())),
        pid,
    )
}

pub fn spawn_detached(prog: &str, args: &[&str]) {
    if stub_dir().is_some() {
        let mut s = format!("spawn {prog}");
        for a in args {
            s.push(' ');
            s.push_str(a);
        }
        stub_log(&s);
        return;
    }
    let exe = which_exe(prog)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| prog.to_string());
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Strip automation markers before launching user desktop apps
    nfua_common_rs::agent_gate::scrub_command(&mut cmd);
    for (k, _) in env::vars_os() {
        if k.to_string_lossy().starts_with("NFUA_HARNESS") {
            cmd.env_remove(k);
        }
    }
    let _ = paths::spawn_reaped(&mut cmd);
}

pub fn tile_meta(id: &str) -> (&'static str, &'static str, &'static str, bool, bool, bool) {
    // (title, icon, icon_off, toggle, opens, close_first)
    match id {
        "settings" => (i18n::tr("All settings"), "settings", "", false, false, false),
        "network" => (i18n::tr("Network"), "network", "network_off", true, true, true),
        "wifi" => (i18n::tr("Wi-Fi"), "wifi", "wifi_off", true, false, false),
        "airplane" => (i18n::tr("Airplane mode"), "airplane", "", true, false, false),
        "battery_saver" => (i18n::tr("Battery saver"), "battery_saver", "", true, false, false),
        "dnd" => (i18n::tr("Focus assist"), "dnd", "", true, false, false),
        "snip" => (i18n::tr("Screen snip"), "snip", "", false, false, true),
        "ventilation" => (i18n::tr("Ventilation"), "fan", "", true, false, false),
        "mic" => (i18n::tr("Microphone"), "mic", "mic_off", true, false, false),
        "screen_off" => (i18n::tr("Screen off"), "screen_off", "", false, false, true),
        "clipboard" => (i18n::tr("Clipboard"), "clipboard", "", false, false, true),
        "bluetooth" => (i18n::tr("Bluetooth"), "bluetooth", "bluetooth_off", true, false, false),
        "connect" => (i18n::tr("Connect"), "connect", "", false, false, false),
        "nightlight" => (i18n::tr("Night light"), "night", "", true, false, false),
        "brightness" => (i18n::tr("Brightness"), "sun", "", true, false, false),
        "taskmgr" => (i18n::tr("Task Manager"), "pulse", "", false, false, false),
        "search" => (i18n::tr("Search"), "search", "", false, false, true),
        _ => (i18n::tr("Tile"), "settings", "", false, false, false),
    }
}

pub fn tile_settings_cmd(id: &str) -> Option<(&'static str, &'static [&'static str])> {
    match id {
        "mic" => Some(("nfua-sound", &["--tab", "recording"])),
        "dnd" => Some(("nfua-settings", &["--page", "notifications"])),
        "network" | "wifi" | "airplane" => Some(("nfua-settings", &["--page", "network"])),
        "battery_saver" => Some(("nfua-power", &[])),
        "nightlight" => Some(("nfua-settings", &["--page", "nightlight"])),
        "bluetooth" | "connect" => Some(("nfua-devices", &[])),
        _ => None,
    }
}

pub fn tile_present(id: &str) -> bool {
    if stub_dir().is_some() {
        return match id {
            "wifi" | "airplane" | "battery_saver" | "bluetooth" | "connect" | "nightlight" => {
                stub_read(&format!("{id}.present"), "0") == "1"
            }
            _ => true,
        };
    }
    let sys = sysfs_root();
    match id {
        "wifi" => {
            if which_exe("nmcli").is_none() {
                return false;
            }
            if let Ok(rd) = fs::read_dir(sys.join("class/net")) {
                return rd.flatten().any(|e| e.path().join("wireless").exists());
            }
            false
        }
        "airplane" => {
            if let Ok(rd) = fs::read_dir(sys.join("class/rfkill")) {
                return rd.flatten().next().is_some();
            }
            false
        }
        "battery_saver" => {
            if which_exe("powerprofilesctl").is_none() {
                return false;
            }
            if let Ok(rd) = fs::read_dir(sys.join("class/power_supply")) {
                for ent in rd.flatten() {
                    let typ = fs::read_to_string(ent.path().join("type")).unwrap_or_default();
                    let scope = fs::read_to_string(ent.path().join("scope")).unwrap_or_default();
                    if typ.trim() == "Battery" && scope.trim() != "Device" {
                        return true;
                    }
                }
            }
            false
        }
        "bluetooth" | "connect" => {
            if let Ok(rd) = fs::read_dir(sys.join("class/bluetooth")) {
                return rd.flatten().next().is_some();
            }
            false
        }
        "nightlight" => osd_command().is_some(),
        "ventilation" => load_ha_config().is_some_and(|c| !c.switch.is_empty()),
        _ => true,
    }
}

fn osd_command() -> Option<String> {
    if let Ok(p) = env::var("NFUA_AC_OSD") {
        if !p.is_empty() && Path::new(&p).is_file() {
            return Some(p);
        }
    }
    which_exe("nfua-osd").map(|p| p.to_string_lossy().into_owned())
}

pub fn make_initial_tile(id: &str, dnd_active: bool, dnd_sub: Option<String>) -> TileState {
    let (title, icon, _icon_off, toggle, opens, close_first) = tile_meta(id);
    let present = tile_present(id);
    let (on, label, sub, ic) = if id == "dnd" {
        (Some(dnd_active), title.to_string(), dnd_sub, icon.to_string())
    } else {
        (None, title.to_string(), None, icon.to_string())
    };
    TileState {
        id: id.to_string(),
        title: title.to_string(),
        label,
        icon: ic,
        on,
        available: true,
        sub,
        warn: false,
        toggle,
        opens,
        close_first,
        present,
    }
}

pub fn read_tile(id: &str, dnd_active: bool, dnd_sub: Option<String>) -> TileState {
    let mut st = make_initial_tile(id, dnd_active, dnd_sub.clone());
    if id == "dnd" {
        st.on = Some(dnd_active);
        st.sub = dnd_sub;
        return st;
    }
    if stub_dir().is_some() {
        match id {
            "network" => {
                let name = stub_read("network", "");
                let on = !name.is_empty();
                st.on = Some(on);
                st.label = if on { name } else { i18n::tr("Not connected").into() };
                st.icon = if on { "network".into() } else { "network_off".into() };
            }
            "mic" => {
                let on = stub_read("mic", "1") == "1";
                st.on = Some(on);
                st.label = if on {
                    i18n::tr("Microphone").into()
                } else {
                    i18n::tr("Mic muted").into()
                };
                st.icon = if on { "mic".into() } else { "mic_off".into() };
            }
            _ => {
                let v = stub_read(id, "0");
                let (_, icon, icon_off, toggle, _, _) = tile_meta(id);
                if toggle {
                    let on = v == "1";
                    st.on = Some(on);
                    st.icon = if on || icon_off.is_empty() {
                        icon.into()
                    } else {
                        icon_off.into()
                    };
                }
                let sub = stub_read(&format!("{id}.sub"), "");
                if !sub.is_empty() {
                    st.sub = Some(sub);
                    st.warn = stub_read(&format!("{id}.warn"), "") == "1";
                }
            }
        }
        return st;
    }

    match id {
        "mic" => {
            let mut on = None;
            if which_exe("wpctl").is_some() {
                if let Some((0, out)) = run_cmd("wpctl", &["get-volume", "@DEFAULT_AUDIO_SOURCE@"])
                {
                    if out.contains("Volume") {
                        on = Some(!out.contains("MUTED"));
                    }
                }
            }
            if on.is_none() && which_exe("pactl").is_some() {
                if let Some((0, out)) = run_cmd("pactl", &["get-source-mute", "@DEFAULT_SOURCE@"]) {
                    if let Some(rest) = out.split("Mute:").nth(1) {
                        on = Some(!rest.trim().starts_with("yes"));
                    }
                }
            }
            match on {
                Some(v) => {
                    st.on = Some(v);
                    st.label = if v {
                        i18n::tr("Microphone").into()
                    } else {
                        i18n::tr("Mic muted").into()
                    };
                    st.icon = if v { "mic".into() } else { "mic_off".into() };
                }
                None => {
                    st.on = None;
                    st.available = false;
                    st.label = i18n::tr("No microphone").into();
                    st.icon = "mic_off".into();
                }
            }
        }
        "network" => {
            if let Some((0, out)) = run_cmd(
                "nmcli",
                &["-t", "-f", "NAME,TYPE,DEVICE", "connection", "show", "--active"],
            ) {
                let mut active_name = String::new();
                for ln in out.lines() {
                    if !ln.is_empty() && !ln.contains(":loopback:") && !ln.ends_with(":lo") {
                        active_name = ln
                            .split(':')
                            .next()
                            .unwrap_or("")
                            .replace("\\:", ":");
                        break;
                    }
                }
                let on = !active_name.is_empty();
                st.on = Some(on);
                st.label = if on {
                    active_name
                } else {
                    i18n::tr("Not connected").into()
                };
                st.icon = if on { "network".into() } else { "network_off".into() };
            } else {
                st.available = false;
            }
        }
        "wifi" => {
            if let Some((0, out)) = run_cmd("nmcli", &["-t", "radio", "wifi"]) {
                let on = out.trim() == "enabled";
                st.on = Some(on);
                st.icon = if on { "wifi".into() } else { "wifi_off".into() };
                st.label = i18n::tr("Wi-Fi").into();
            } else {
                st.available = false;
            }
        }
        "airplane" => {
            let nmcli_out = run_cmd("nmcli", &["-t", "radio", "all"])
                .filter(|(rc, _)| *rc == 0)
                .map(|(_, s)| s);
            let rfkill_out = run_cmd("rfkill", &["-no", "TYPE,SOFT"])
                .filter(|(rc, _)| *rc == 0)
                .map(|(_, s)| s)
                .or_else(|| read_sysfs_rfkill_summary(&sysfs_root()));
            if let Some(on) = airplane_state_from(nmcli_out.as_deref(), rfkill_out.as_deref()) {
                st.on = Some(on);
            } else {
                st.available = false;
            }
        }
        "bluetooth" => {
            if let Some((0, out)) = run_cmd("bluetoothctl", &["show"]) {
                let powered = out
                    .lines()
                    .any(|l| l.trim().eq_ignore_ascii_case("Powered: yes"));
                st.on = Some(powered);
            } else if let Some((0, out)) = run_cmd("rfkill", &["-no", "TYPE,SOFT"]) {
                let bt = out
                    .lines()
                    .find(|l| l.split_whitespace().next() == Some("bluetooth"));
                if let Some(line) = bt {
                    st.on = Some(line.contains("unblocked"));
                } else {
                    st.available = false;
                }
            } else {
                st.available = false;
            }
        }
        "battery_saver" => {
            if let Some((0, out)) = run_cmd("powerprofilesctl", &["get"]) {
                st.on = Some(out.trim() == "power-saver");
            } else {
                st.available = false;
            }
        }
        "nightlight" => {
            if let Some(osd) = osd_command() {
                if let Some((0, out)) = run_cmd(&osd, &["nightlight", "status", "--json"]) {
                    if let Ok(v) = serde_json::from_str::<Value>(&out) {
                        st.on = Some(v.get("on").and_then(|x| x.as_bool()).unwrap_or(false));
                    }
                } else {
                    st.available = false;
                }
            } else {
                st.available = false;
            }
        }
        "brightness" => {
            if let Some(pct) = read_brightness() {
                st.on = Some(pct > 80);
                st.label = format!("{pct} %");
                st.available = true;
            } else {
                st.on = None;
                st.label = i18n::tr("Brightness").into();
                st.available = false;
            }
        }
        "ventilation" => {
            if let Some(cfg) = load_ha_config().filter(|c| !c.switch.is_empty()) {
                let title = if cfg.title.is_empty() {
                    i18n::tr("Ventilation").to_string()
                } else {
                    cfg.title.clone()
                };
                if let Some(v) = ha_request(&cfg, "GET", &format!("/api/states/{}", cfg.switch), None) {
                    if let Some(state_s) = v.get("state").and_then(|x| x.as_str()) {
                        if state_s == "on" || state_s == "off" {
                            st.on = Some(state_s == "on");
                            st.label = title;
                            st.available = true;
                            if !cfg.co2.is_empty() {
                                if let Some(cv) = ha_request(&cfg, "GET", &format!("/api/states/{}", cfg.co2), None) {
                                    if let Some(ppm) = cv
                                        .get("state")
                                        .and_then(|x| x.as_str())
                                        .and_then(|s| s.parse::<f32>().ok())
                                    {
                                        let ppm_i = ppm.round() as i32;
                                        st.sub = Some(format!("{ppm_i} ppm"));
                                        st.warn = ppm_i >= 1000;
                                    }
                                }
                            }
                        } else {
                            st.on = None;
                            st.label = title;
                            st.available = false;
                        }
                    } else {
                        st.on = None;
                        st.label = title;
                        st.available = false;
                    }
                } else {
                    st.on = None;
                    st.label = title;
                    st.available = false;
                }
            } else {
                st.on = None;
                st.available = false;
                st.present = false;
            }
        }
        _ => {}
    }
    st
}

pub fn activate_tile(id: &str, current: Option<bool>) -> Option<TileState> {
    let cur = current.unwrap_or(false);
    if stub_dir().is_some() {
        stub_log(&format!("activate {id} {cur}"));
        let (_, _, _, toggle, opens, _) = tile_meta(id);
        if toggle && !opens && id != "dnd" {
            stub_write(id, if cur { "0" } else { "1" });
            return Some(read_tile(id, false, None));
        }
        return None;
    }

    match id {
        "settings" => {
            spawn_detached("nfua-settings", &[]);
            None
        }
        "network" => {
            spawn_detached("nfua-settings", &["--page", "network"]);
            None
        }
        "snip" => {
            if which_exe("nfua-snip").is_some() {
                spawn_detached("nfua-snip", &[]);
            } else {
                spawn_detached("snip", &[]);
            }
            None
        }
        "clipboard" => {
            spawn_detached("nfua-clipboard", &["--show"]);
            None
        }
        "screen_off" => {
            if let Some(own) = which_exe("screen-off-keyonly") {
                spawn_detached(&own.to_string_lossy(), &[]);
            } else {
                spawn_detached("xset", &["dpms", "force", "off"]);
            }
            None
        }
        "taskmgr" => {
            spawn_detached("nfua-taskmgr", &["--show"]);
            None
        }
        "search" => {
            spawn_detached("nfua-search", &["--show"]);
            None
        }
        "mic" => {
            let mute_arg = if cur { "1" } else { "0" };
            let ok = which_exe("wpctl")
                .and_then(|_| run_cmd("wpctl", &["set-mute", "@DEFAULT_AUDIO_SOURCE@", mute_arg]))
                .is_some_and(|(rc, _)| rc == 0);
            if !ok && which_exe("pactl").is_some() {
                let _ = run_cmd("pactl", &["set-source-mute", "@DEFAULT_SOURCE@", mute_arg]);
            }
            Some(read_tile(id, false, None))
        }
        "wifi" => {
            let _ = run_cmd("nmcli", &["radio", "wifi", if cur { "off" } else { "on" }]);
            Some(read_tile(id, false, None))
        }
        "airplane" => {
            // cur == true means airplane mode is currently ON -> turn radios back ON
            let radio_arg = if cur { "on" } else { "off" };
            let rfkill_arg = if cur { "unblock" } else { "block" };
            if which_exe("nmcli").is_some() {
                let _ = run_cmd("nmcli", &["radio", "all", radio_arg]);
            }
            if which_exe("rfkill").is_some() {
                let _ = run_cmd("rfkill", &[rfkill_arg, "all"]);
            }
            if which_exe("bluetoothctl").is_some() {
                let _ = run_cmd("bluetoothctl", &["power", radio_arg]);
            }
            Some(read_tile(id, false, None))
        }
        "bluetooth" => {
            let bt_arg = if cur { "off" } else { "on" };
            let rf_arg = if cur { "block" } else { "unblock" };
            let ok = which_exe("bluetoothctl")
                .and_then(|_| run_cmd("bluetoothctl", &["power", bt_arg]))
                .is_some_and(|(rc, _)| rc == 0);
            if !ok && which_exe("rfkill").is_some() {
                let _ = run_cmd("rfkill", &[rf_arg, "bluetooth"]);
            }
            Some(read_tile(id, false, None))
        }
        "battery_saver" => {
            let _ = run_cmd(
                "powerprofilesctl",
                &["set", if cur { "balanced" } else { "power-saver" }],
            );
            Some(read_tile(id, false, None))
        }
        "nightlight" => {
            if let Some(osd) = osd_command() {
                let _ = run_cmd(&osd, &["nightlight", "toggle"]);
            }
            Some(read_tile(id, false, None))
        }
        "brightness" => {
            let target = if cur { 60 } else { 100 };
            if set_brightness(target).is_none() {
                if let Some(bt) = which_exe("brightness-toggle") {
                    let _ = run_cmd(&bt.to_string_lossy(), &[]);
                }
            }
            Some(read_tile(id, false, None))
        }
        "ventilation" => {
            if let Some(cfg) = load_ha_config().filter(|c| !c.switch.is_empty()) {
                let domain = cfg.switch.split('.').next().unwrap_or("switch");
                let svc = if cur { "turn_off" } else { "turn_on" };
                let body = serde_json::json!({ "entity_id": cfg.switch }).to_string();
                let _ = ha_request(&cfg, "POST", &format!("/api/services/{domain}/{svc}"), Some(&body));
            }
            Some(read_tile(id, false, None))
        }
        "connect" => {
            spawn_detached("nfua-devices", &[]);
            None
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Volume, Mixer, Brightness, Load, Glance, Caffeine
// ---------------------------------------------------------------------------

pub fn read_volume() -> Option<(f32, bool)> {
    if stub_dir().is_some() {
        let raw = stub_read("volume", "0.30 0");
        let mut it = raw.split_whitespace();
        let v = it.next().and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.3);
        let m = it.next().unwrap_or("0") == "1";
        return Some((v.clamp(0.0, 1.5), m));
    }
    if which_exe("wpctl").is_some() {
        if let Some((0, out)) = run_cmd("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"]) {
            if let Some(rest) = out.split("Volume:").nth(1) {
                if let Some(v) = rest.split_whitespace().next().and_then(|s| s.parse::<f32>().ok())
                {
                    return Some((v.clamp(0.0, 1.5), out.contains("MUTED")));
                }
            }
        }
    }
    if which_exe("pactl").is_some() {
        if let Some((0, out)) = run_cmd("pactl", &["get-sink-volume", "@DEFAULT_SINK@"]) {
            for tok in out.split_whitespace() {
                if let Some(pct) = tok.strip_suffix('%').and_then(|s| s.parse::<f32>().ok()) {
                    let muted = run_cmd("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])
                        .is_some_and(|(rc, m)| rc == 0 && m.contains("yes"));
                    return Some(((pct / 100.0).clamp(0.0, 1.5), muted));
                }
            }
        }
    }
    None
}

pub fn set_volume(v: f32) {
    let v = v.clamp(0.0, 1.0);
    if stub_dir().is_some() {
        let old = read_volume().unwrap_or((0.3, false));
        stub_write("volume", &format!("{v:.2} {}", if old.1 { 1 } else { 0 }));
        return;
    }
    let ok = which_exe("wpctl")
        .and_then(|_| {
            run_cmd(
                "wpctl",
                &["set-volume", "@DEFAULT_AUDIO_SINK@", &format!("{v:.2}")],
            )
        })
        .is_some_and(|(rc, _)| rc == 0);
    if !ok && which_exe("pactl").is_some() {
        let _ = run_cmd(
            "pactl",
            &[
                "set-sink-volume",
                "@DEFAULT_SINK@",
                &format!("{}%", (v * 100.0).round() as i32),
            ],
        );
    }
}

pub fn set_mute(on: bool) {
    if stub_dir().is_some() {
        let old = read_volume().unwrap_or((0.3, false));
        stub_write("volume", &format!("{:.2} {}", old.0, if on { 1 } else { 0 }));
        stub_log(&format!("mute {on}"));
        return;
    }
    let arg = if on { "1" } else { "0" };
    let ok = which_exe("wpctl")
        .and_then(|_| run_cmd("wpctl", &["set-mute", "@DEFAULT_AUDIO_SINK@", arg]))
        .is_some_and(|(rc, _)| rc == 0);
    if !ok && which_exe("pactl").is_some() {
        let _ = run_cmd("pactl", &["set-sink-mute", "@DEFAULT_SINK@", arg]);
    }
}

pub fn read_sysfs_backlight(sysfs: &Path) -> Option<i32> {
    let base = sysfs.join("class/backlight");
    let rd = fs::read_dir(base).ok()?;
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for dev in entries {
        let cur = fs::read_to_string(dev.join("actual_brightness"))
            .or_else(|_| fs::read_to_string(dev.join("brightness")))
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok());
        let max = fs::read_to_string(dev.join("max_brightness"))
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok());
        if let (Some(c), Some(m)) = (cur, max) {
            if m > 0.0 {
                return Some(((c / m) * 100.0).round().clamp(0.0, 100.0) as i32);
            }
        }
    }
    None
}

pub fn read_brightness() -> Option<i32> {
    if stub_dir().is_some() {
        return stub_read("brightness.value", "60")
            .parse::<i32>()
            .ok()
            .map(|v| v.clamp(0, 100));
    }
    if let Some(osd) = osd_command() {
        if let Some((0, out)) = run_cmd(&osd, &["--get-brightness", "--json"]) {
            if let Ok(v) = serde_json::from_str::<Value>(&out) {
                if let Some(lvl) = v.get("level").and_then(|x| x.as_i64()) {
                    return Some((lvl as i32).clamp(0, 100));
                }
            }
        }
    }
    read_sysfs_backlight(&sysfs_root())
}

pub fn set_brightness(pct: i32) -> Option<i32> {
    let pct = pct.clamp(0, 100);
    if stub_dir().is_some() {
        stub_write("brightness.value", &pct.to_string());
        return Some(pct);
    }
    if let Some(osd) = osd_command() {
        if let Some((0, _)) = run_cmd(&osd, &["brightness", &pct.to_string(), "--no-show"]) {
            return Some(pct);
        }
    }
    if let Some(bt) = which_exe("brightness-toggle") {
        let _ = run_cmd(&bt.to_string_lossy(), &[&pct.to_string()]);
        return Some(pct);
    }
    None
}

pub fn read_mixer() -> MixerSnapshot {
    if let Some(dir) = stub_dir() {
        let txt = fs::read_to_string(dir.join("mixer.json")).unwrap_or_default();
        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
            let apps = v
                .get("apps")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| {
                            Some(MixerApp {
                                id: a.get("id")?.as_i64()? as i32,
                                name: a.get("name")?.as_str()?.to_string(),
                                volume: a.get("volume").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
                                muted: a.get("muted").and_then(|x| x.as_bool()).unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let sinks = v
                .get("sinks")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| {
                            Some(MixerSink {
                                name: s.get("name")?.as_str()?.to_string(),
                                label: s.get("label")?.as_str()?.to_string(),
                                default: s.get("default").and_then(|x| x.as_bool()).unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            return MixerSnapshot { apps, sinks };
        }
        return MixerSnapshot::default();
    }

    let mut snap = MixerSnapshot::default();
    if which_exe("pactl").is_none() {
        return snap;
    }
    if let Some((0, txt)) = run_cmd("pactl", &["-f", "json", "list", "sink-inputs"]) {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&txt) {
            for s in arr {
                let Some(idx) = s.get("index").and_then(|x| x.as_i64()) else {
                    continue;
                };
                let pr = s.get("properties").and_then(|x| x.as_object());
                let name = pr
                    .and_then(|o| {
                        o.get("application.name")
                            .or_else(|| o.get("media.name"))
                            .or_else(|| o.get("node.name"))
                            .and_then(|v| v.as_str())
                    })
                    .unwrap_or("App")
                    .to_string();
                let vol = parse_pactl_vol(s.get("volume"));
                let muted = s.get("mute").and_then(|x| x.as_bool()).unwrap_or(false);
                snap.apps.push(MixerApp {
                    id: idx as i32,
                    name,
                    volume: vol,
                    muted,
                });
            }
        }
    }
    let default_sink = run_cmd("pactl", &["get-default-sink"])
        .map(|(_, s)| s.trim().to_string())
        .unwrap_or_default();
    if let Some((0, txt)) = run_cmd("pactl", &["-f", "json", "list", "sinks"]) {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&txt) {
            for s in arr {
                let Some(name) = s.get("name").and_then(|x| x.as_str()) else {
                    continue;
                };
                let desc = s
                    .get("description")
                    .and_then(|x| x.as_str())
                    .unwrap_or(name);
                let mut label = desc.to_string();
                for cut in [
                    " Analog Stereo",
                    " Digital Stereo",
                    " High Definition Audio Controller",
                    " HD Audio Controller",
                ] {
                    label = label.replace(cut, "");
                }
                snap.sinks.push(MixerSink {
                    name: name.to_string(),
                    label: label.trim().to_string(),
                    default: name == default_sink,
                });
            }
        }
    }
    snap
}

fn parse_pactl_vol(v: Option<&Value>) -> f32 {
    let Some(obj) = v.and_then(|x| x.as_object()) else {
        return 0.0;
    };
    let mut sum = 0.0f32;
    let mut n = 0usize;
    for ch in obj.values() {
        if let Some(s) = ch.get("value_percent").and_then(|x| x.as_str()) {
            if let Ok(pct) = s.trim_end_matches('%').parse::<f32>() {
                sum += pct / 100.0;
                n += 1;
            }
        }
    }
    if n > 0 { sum / n as f32 } else { 0.0 }
}

pub fn set_app_volume(idx: i32, v: f32) {
    let v = v.clamp(0.0, 1.5);
    if stub_dir().is_some() {
        stub_log(&format!("app-volume {idx} {v:.2}"));
        return;
    }
    let _ = run_cmd(
        "pactl",
        &[
            "set-sink-input-volume",
            &idx.to_string(),
            &format!("{}%", (v * 100.0).round() as i32),
        ],
    );
}

pub fn set_app_mute(idx: i32, on: bool) {
    if stub_dir().is_some() {
        stub_log(&format!("app-mute {idx} {on}"));
        return;
    }
    let _ = run_cmd(
        "pactl",
        &[
            "set-sink-input-mute",
            &idx.to_string(),
            if on { "1" } else { "0" },
        ],
    );
}

pub fn set_default_sink(name: &str) {
    if stub_dir().is_some() {
        stub_log(&format!("default-sink {name}"));
        return;
    }
    let _ = run_cmd("pactl", &["set-default-sink", name]);
}

// ---------------------------------------------------------------------------
// MPRIS Media Players (real zbus session D-Bus + NFUA_AC_STUB parity)
// ---------------------------------------------------------------------------

fn open_mpris_session_conn() -> Option<ZbusConnection> {
    zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(MPRIS_METHOD_TIMEOUT)
        .build()
        .ok()
}

fn with_conn_slot<C: Clone, T, E, F>(
    slot: &Mutex<Option<C>>,
    open: impl Fn() -> Option<C>,
    mut f: F,
) -> Option<T>
where
    F: FnMut(&C) -> Result<T, E>,
{
    let conn = {
        let mut guard = slot.lock().ok()?;
        if guard.is_none() {
            *guard = open();
        }
        guard.clone()?
    };
    match f(&conn) {
        Ok(v) => Some(v),
        Err(_) => {
            let conn2 = open()?;
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(conn2.clone());
            }
            f(&conn2).ok()
        }
    }
}

fn with_mpris_conn<T, F>(f: F) -> Option<T>
where
    F: FnMut(&ZbusConnection) -> zbus::Result<T>,
{
    with_conn_slot(&MPRIS_SESSION_CONN, open_mpris_session_conn, f)
}

pub fn select_mpris_bus_names(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|bus| bus.starts_with(MPRIS_PREFIX))
        .take(MAX_MPRIS_PLAYERS)
        .collect()
}

pub fn rfkill_bluetooth_unblocked(rfkill_type_soft: &str) -> bool {
    rfkill_type_soft.lines().any(|line| {
        let mut it = line.split_whitespace();
        it.next()
            .is_some_and(|t| t.eq_ignore_ascii_case("bluetooth"))
            && it.next().is_some_and(|s| s == "unblocked")
    })
}

pub fn rfkill_any_unblocked(rfkill_type_soft: &str) -> Option<bool> {
    let mut any_present = false;
    let mut any_unblocked = false;
    for line in rfkill_type_soft.lines() {
        let mut it = line.split_whitespace();
        let Some(_kind) = it.next() else {
            continue;
        };
        let Some(soft) = it.next() else {
            continue;
        };
        any_present = true;
        if soft == "unblocked" {
            any_unblocked = true;
        }
    }
    any_present.then_some(any_unblocked)
}

pub fn read_sysfs_rfkill_summary(sysfs: &Path) -> Option<String> {
    let base = sysfs.join("class/rfkill");
    let rd = fs::read_dir(base).ok()?;
    let mut out = String::new();
    for ent in rd.flatten() {
        let p = ent.path();
        let Ok(kind) = fs::read_to_string(p.join("type")) else {
            continue;
        };
        let Ok(soft) = fs::read_to_string(p.join("soft")) else {
            continue;
        };
        let kind = kind.trim();
        if kind.is_empty() {
            continue;
        }
        let state = if soft.trim() == "0" {
            "unblocked"
        } else {
            "blocked"
        };
        out.push_str(kind);
        out.push(' ');
        out.push_str(state);
        out.push('\n');
    }
    (!out.is_empty()).then_some(out)
}

pub fn airplane_state_from(nmcli_out: Option<&str>, rfkill_out: Option<&str>) -> Option<bool> {
    if let Some(nm) = nmcli_out {
        // nmcli -t radio all -> "WIFI-HW:WIFI:WWAN-HW:WWAN" e.g. "enabled:disabled:enabled:disabled"
        let parts: Vec<&str> = nm.trim().split(':').collect();
        let wifi_on = parts.get(1).is_some_and(|v| *v == "enabled");
        let wwan_on = parts.get(3).is_some_and(|v| *v == "enabled");
        if wifi_on || wwan_on {
            return Some(false);
        }
        let bt_on = rfkill_out.is_some_and(rfkill_bluetooth_unblocked);
        return Some(!bt_on);
    }
    rfkill_out
        .and_then(rfkill_any_unblocked)
        .map(|any_unblocked| !any_unblocked)
}

fn zval_string(v: &ZValue<'_>) -> Option<String> {
    match v {
        ZValue::Str(s) => Some(s.to_string()),
        ZValue::Value(inner) => zval_string(inner),
        ZValue::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(zval_string)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(", "))
            }
        }
        _ => None,
    }
}

fn zval_bool(v: &ZValue<'_>) -> Option<bool> {
    match v {
        ZValue::Bool(b) => Some(*b),
        ZValue::Value(inner) => zval_bool(inner),
        _ => None,
    }
}

pub fn fallback_mpris_name(bus: &str) -> String {
    let tail = bus.strip_prefix(MPRIS_PREFIX).unwrap_or(bus);
    let first = tail.split('.').next().unwrap_or(tail);
    let mut chars = first.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

pub fn parse_mpris_metadata_value(v: &ZValue<'_>) -> (String, String, String) {
    let dict = match v {
        ZValue::Dict(d) => d,
        ZValue::Value(inner) => match inner.as_ref() {
            ZValue::Dict(d) => d,
            _ => return (String::new(), String::new(), String::new()),
        },
        _ => return (String::new(), String::new(), String::new()),
    };
    let mut title = String::new();
    let mut artist = String::new();
    let mut art = String::new();
    for (k, val) in dict.iter() {
        let Some(key) = zval_string(k) else {
            continue;
        };
        match key.as_str() {
            "xesam:title" => title = zval_string(val).unwrap_or_default(),
            "xesam:artist" => artist = zval_string(val).unwrap_or_default(),
            "mpris:artUrl" => art = zval_string(val).unwrap_or_default(),
            _ => {}
        }
    }
    (title, artist, art)
}

/// Parse MPRIS Player `GetAll` properties into a `MediaPlayer` (matching `media.py` filtering).
pub fn parse_mpris_player_props(
    bus: &str,
    identity: Option<&str>,
    props: &HashMap<String, OwnedValue>,
) -> Option<MediaPlayer> {
    let status = props
        .get("PlaybackStatus")
        .and_then(|v| zval_string(v))
        .unwrap_or_else(|| "Stopped".into());
    let (title, artist, art) = props
        .get("Metadata")
        .map(|v| parse_mpris_metadata_value(v))
        .unwrap_or_default();

    // Idle player with no title & Stopped -> skip
    if title.is_empty() && status == "Stopped" {
        return None;
    }
    // Paused web clip without artist on Chromium/Chrome -> skip (matches media.py)
    if status != "Playing" && artist.is_empty() && bus.contains(".chrom") {
        return None;
    }

    let name = identity
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| fallback_mpris_name(bus));
    let display_title = if title.is_empty() { name.clone() } else { title };

    let can_prev = props
        .get("CanGoPrevious")
        .and_then(|v| zval_bool(v))
        .unwrap_or(false);
    let can_next = props
        .get("CanGoNext")
        .and_then(|v| zval_bool(v))
        .unwrap_or(false);
    let can_play = props
        .get("CanPlay")
        .and_then(|v| zval_bool(v))
        .unwrap_or(false)
        || props
            .get("CanPause")
            .and_then(|v| zval_bool(v))
            .unwrap_or(false);

    Some(MediaPlayer {
        bus: bus.to_string(),
        name,
        status,
        title: display_title,
        artist,
        art,
        can_next,
        can_prev,
        can_play,
    })
}

/// Sort players matching `media.py`: Playing first, then Paused, then alphabetically by name.
pub fn select_best_media_player(mut players: Vec<MediaPlayer>) -> Option<MediaPlayer> {
    players.sort_by(|a, b| {
        (a.status != "Playing", a.status != "Paused", a.name.as_str()).cmp(&(
            b.status != "Playing",
            b.status != "Paused",
            b.name.as_str(),
        ))
    });
    players.into_iter().next()
}

pub fn read_media_players() -> Vec<MediaPlayer> {
    if let Some(dir) = stub_dir() {
        let Ok(txt) = fs::read_to_string(dir.join("media.json")) else {
            return Vec::new();
        };
        let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&txt) else {
            return Vec::new();
        };
        return arr
            .into_iter()
            .map(|first| MediaPlayer {
                bus: first.get("bus").and_then(|x| x.as_str()).unwrap_or("").into(),
                name: first.get("name").and_then(|x| x.as_str()).unwrap_or("").into(),
                status: first
                    .get("status")
                    .and_then(|x| x.as_str())
                    .unwrap_or("Paused")
                    .into(),
                title: first.get("title").and_then(|x| x.as_str()).unwrap_or("").into(),
                artist: first.get("artist").and_then(|x| x.as_str()).unwrap_or("").into(),
                art: first.get("art").and_then(|x| x.as_str()).unwrap_or("").into(),
                can_next: first.get("can_next").and_then(|x| x.as_bool()).unwrap_or(true),
                can_prev: first.get("can_prev").and_then(|x| x.as_bool()).unwrap_or(true),
                can_play: first.get("can_play").and_then(|x| x.as_bool()).unwrap_or(true),
            })
            .collect();
    }

    let mut out = with_mpris_conn(|conn| {
        let reply = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )?;
        let names: Vec<String> = reply.body().deserialize()?;
        let mut found = Vec::new();
        for bus in select_mpris_bus_names(names) {
            let Ok(props_msg) = conn.call_method(
                Some(bus.as_str()),
                MPRIS_PATH,
                Some(DBUS_PROPS_IFACE),
                "GetAll",
                &(MPRIS_PLAYER_IFACE,),
            ) else {
                continue;
            };
            let Ok(props) = props_msg
                .body()
                .deserialize::<HashMap<String, OwnedValue>>()
            else {
                continue;
            };
            let ident = conn
                .call_method(
                    Some(bus.as_str()),
                    MPRIS_PATH,
                    Some(DBUS_PROPS_IFACE),
                    "Get",
                    &(MPRIS_ROOT_IFACE, "Identity"),
                )
                .ok()
                .and_then(|m| m.body().deserialize::<OwnedValue>().ok())
                .and_then(|v| zval_string(&v));
            if let Some(p) = parse_mpris_player_props(&bus, ident.as_deref(), &props) {
                found.push(p);
            }
        }
        Ok(found)
    })
    .unwrap_or_default();

    out.sort_by(|a, b| {
        (a.status != "Playing", a.status != "Paused", a.name.as_str()).cmp(&(
            b.status != "Playing",
            b.status != "Paused",
            b.name.as_str(),
        ))
    });
    out
}

pub fn read_media() -> Option<MediaPlayer> {
    select_best_media_player(read_media_players())
}

pub fn media_command(bus: &str, what: &str) -> bool {
    if !matches!(what, "PlayPause" | "Next" | "Previous" | "Raise") {
        return false;
    }
    if stub_dir().is_some() {
        stub_log(&format!("media {what} {bus}"));
        return true;
    }
    if !bus.starts_with(MPRIS_PREFIX) {
        return false;
    }
    let iface = if what == "Raise" {
        MPRIS_ROOT_IFACE
    } else {
        MPRIS_PLAYER_IFACE
    };
    with_mpris_conn(|conn| {
        conn.call_method(Some(bus), MPRIS_PATH, Some(iface), what, &())?;
        Ok(())
    })
    .is_some()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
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

pub fn media_art_path(url: &str) -> Option<PathBuf> {
    if url.is_empty() {
        return None;
    }
    let path_str = if let Some(rest) = url.strip_prefix("file://") {
        percent_decode(rest)
    } else if url.starts_with('/') {
        url.to_string()
    } else {
        return None;
    };
    let p = PathBuf::from(path_str);
    p.is_file().then_some(p)
}

// ---------------------------------------------------------------------------
// Home Assistant / Local Sensor Configuration & RoomGlance
// ---------------------------------------------------------------------------

pub fn ha_config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_AC_HA") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let cfg_dir = env::var("NFUA_AC_CONFIG")
        .ok()
        .filter(|s| !s.is_empty())
        .and_then(|p| PathBuf::from(p).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| {
            paths::app_dir(XdgKind::Config, "actioncenter")
                .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua/actioncenter"))
        });
    cfg_dir.join("home-assistant.json")
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(p)
}

pub fn parse_ha_config(txt: &str) -> Option<HaConfig> {
    let v: Value = serde_json::from_str(txt).ok()?;
    let obj = v.as_object()?;
    let mut urls: Vec<String> = Vec::new();
    if let Some(arr) = obj.get("urls").and_then(|x| x.as_array()) {
        for u in arr {
            if let Some(s) = u.as_str().map(|s| s.trim().trim_end_matches('/')) {
                if !s.is_empty() {
                    urls.push(s.to_string());
                }
            }
        }
    } else if let Some(s) = obj
        .get("url")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().trim_end_matches('/'))
    {
        if !s.is_empty() {
            urls.push(s.to_string());
        }
    }
    let sensor_file = obj
        .get("sensor_file")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(expand_tilde);
    if urls.is_empty() && sensor_file.is_none() {
        return None;
    }
    let default_token = env::var("HOME")
        .map(|h| PathBuf::from(h).join(".config/homeassistant/token"))
        .unwrap_or_else(|_| PathBuf::from(".config/homeassistant/token"));
    let token_file = obj
        .get("token_file")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(expand_tilde)
        .unwrap_or(default_token);
    let get_s = |k: &str| {
        obj.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    Some(HaConfig {
        urls,
        token_file,
        switch: get_s("switch"),
        title: get_s("title"),
        co2: get_s("co2"),
        temperature: get_s("temperature"),
        humidity: get_s("humidity"),
        sensor_file,
    })
}

pub fn load_ha_config() -> Option<HaConfig> {
    let txt = fs::read_to_string(ha_config_path()).ok()?;
    parse_ha_config(&txt)
}

const HTTP_MAX_RESPONSE: u64 = 1 << 20;

fn http_plain_request(
    base_url: &str,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&str>,
) -> Option<Value> {
    // Config / entity ids / token end up in the request head: refuse anything that
    // could inject an extra header line or request.
    let has_ctl = |v: &str| v.chars().any(|c| c.is_control());
    if has_ctl(base_url) || has_ctl(method) || has_ctl(path) || has_ctl(token) || path.contains(' ') {
        return None;
    }
    let rest = base_url.strip_prefix("http://")?;
    let (host_port, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    let addr = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };
    let sock_addr = addr.to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&sock_addr, Duration::from_millis(600)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(2000)));
    let full_path = format!("{base_path}{path}");
    let payload = body.unwrap_or("");
    let req = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    // Cap the reply: a misbehaving endpoint must not grow the daemon's memory.
    let mut raw = Vec::new();
    let _ = (&mut stream).take(HTTP_MAX_RESPONSE).read_to_end(&mut raw);
    let resp = String::from_utf8_lossy(&raw);
    let (headers, body_str) = resp.split_once("\r\n\r\n")?;
    let status_ok = headers
        .lines()
        .next()
        .is_some_and(|l| l.contains(" 200 ") || l.contains(" 201 "));
    if !status_ok {
        return None;
    }
    serde_json::from_str::<Value>(body_str.trim()).ok()
}

/// Format a `curl -K -` stdin config line carrying the Bearer token so the
/// secret never appears in `/proc/<pid>/cmdline`. Strips control characters
/// (`\r`, `\n`, `\0`, etc.), quotes, and backslashes to prevent config/header injection.
fn build_curl_auth_config(token: &str) -> String {
    let clean: String = token
        .chars()
        .filter(|&c| !c.is_control() && c != '"' && c != '\\')
        .collect();
    format!("header = \"Authorization: Bearer {clean}\"\n")
}

fn build_ha_curl_args<'a>(method: &'a str, full_url: &'a str, body: Option<&'a str>) -> Vec<&'a str> {
    let mut args: Vec<&str> = vec![
        "-sS",
        "-f",
        "--max-time",
        "2",
        "-X",
        method,
        "-K",
        "-",
        "-H",
        "Content-Type: application/json",
    ];
    if let Some(b) = body {
        args.push("-d");
        args.push(b);
    }
    args.push(full_url);
    args
}

fn ha_request(cfg: &HaConfig, method: &str, path: &str, body: Option<&str>) -> Option<Value> {
    if cfg.urls.is_empty() {
        return None;
    }
    let token = fs::read_to_string(&cfg.token_file)
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    for base in &cfg.urls {
        if base.starts_with("http://") {
            if let Some(v) = http_plain_request(base, method, path, &token, body) {
                return Some(v);
            }
        } else if base.starts_with("https://") && which_exe("curl").is_some() {
            let full = format!("{base}{path}");
            let args = build_ha_curl_args(method, &full, body);
            let cfg_stdin = build_curl_auth_config(&token);
            if let Some((0, out)) = run_cmd_bounded_with_stdin(
                "curl",
                &args,
                Some(cfg_stdin.as_bytes()),
                RUN_CMD_TIMEOUT,
            )
            .0
            {
                if let Ok(v) = serde_json::from_str::<Value>(out.trim()) {
                    return Some(v);
                }
            }
        }
    }
    None
}

pub fn read_glance() -> RoomGlance {
    if stub_dir().is_some() {
        let raw = stub_read("glance", "{}");
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            return RoomGlance {
                temp: v.get("temp").and_then(|x| x.as_f64()).map(|n| n as f32),
                hum: v.get("hum").and_then(|x| x.as_f64()).map(|n| n as f32),
                co2: v.get("co2").and_then(|x| x.as_f64()).map(|n| n as f32),
            };
        }
        return RoomGlance::default();
    }
    let Some(cfg) = load_ha_config() else {
        return RoomGlance::default();
    };
    if let Some(ref sf) = cfg.sensor_file {
        if let Ok(raw) = fs::read_to_string(sf) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                return RoomGlance {
                    temp: v.get("temp").or_else(|| v.get("temperature")).and_then(|x| x.as_f64()).map(|n| n as f32),
                    hum: v.get("hum").or_else(|| v.get("humidity")).and_then(|x| x.as_f64()).map(|n| n as f32),
                    co2: v.get("co2").and_then(|x| x.as_f64()).map(|n| n as f32),
                };
            }
        }
    }
    let mut out = RoomGlance::default();
    let fetch_f32 = |ent: &str| -> Option<f32> {
        if ent.is_empty() {
            return None;
        }
        let v = ha_request(&cfg, "GET", &format!("/api/states/{ent}"), None)?;
        v.get("state")
            .and_then(|x| x.as_str())
            .and_then(|s| s.parse::<f32>().ok())
    };
    out.temp = fetch_f32(&cfg.temperature);
    out.hum = fetch_f32(&cfg.humidity);
    out.co2 = fetch_f32(&cfg.co2);
    out
}

// ---------------------------------------------------------------------------
// Inline Wi-Fi AP Picker & Bluetooth Device Picker Backends
// ---------------------------------------------------------------------------

fn split_nmcli_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for ch in line.chars() {
        if esc {
            cur.push(ch);
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == ':' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    out.push(cur);
    out
}

/// Parse `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY dev wifi list` output.
pub fn parse_nmcli_wifi_list(out: &str) -> Vec<WifiAp> {
    let mut by_ssid: HashMap<String, WifiAp> = HashMap::new();
    for line in out.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fields = split_nmcli_line(line);
        if fields.len() < 4 {
            continue;
        }
        let ssid = fields[1].trim();
        if ssid.is_empty() {
            continue;
        }
        let active = fields[0].trim() == "*";
        let signal = fields[2].trim().parse::<u8>().unwrap_or(0).min(100);
        let sec = fields[3].trim();
        let secure = !sec.is_empty() && sec != "--";
        let ap = WifiAp {
            ssid: ssid.chars().take(64).collect(),
            signal,
            secure,
            active,
        };
        match by_ssid.get(&ap.ssid) {
            Some(prev) if (prev.active && !ap.active) || (prev.active == ap.active && prev.signal >= ap.signal) => {}
            _ => {
                by_ssid.insert(ap.ssid.clone(), ap);
            }
        }
    }
    let mut aps: Vec<WifiAp> = by_ssid.into_values().collect();
    aps.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| b.signal.cmp(&a.signal))
            .then_with(|| a.ssid.to_lowercase().cmp(&b.ssid.to_lowercase()))
    });
    aps
}

pub fn read_wifi_picker() -> WifiSnapshot {
    if let Some(dir) = stub_dir() {
        let powered = stub_read("wifi", "1") == "1";
        let mut aps = Vec::new();
        if powered {
            if let Ok(txt) = fs::read_to_string(dir.join("wifi.aps.json")) {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&txt) {
                    for item in arr {
                        let ssid = item.get("ssid").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        if ssid.is_empty() {
                            continue;
                        }
                        aps.push(WifiAp {
                            ssid,
                            signal: item.get("signal").and_then(|x| x.as_u64()).unwrap_or(50).min(100) as u8,
                            secure: item.get("secure").and_then(|x| x.as_bool()).unwrap_or(true),
                            active: item.get("active").and_then(|x| x.as_bool()).unwrap_or(false),
                        });
                    }
                }
            } else if let Ok(raw) = fs::read_to_string(dir.join("wifi.nmcli")) {
                aps = parse_nmcli_wifi_list(&raw);
            }
        }
        return WifiSnapshot { powered, aps };
    }
    let powered = run_cmd("nmcli", &["-t", "radio", "wifi"])
        .is_some_and(|(rc, out)| rc == 0 && out.trim() == "enabled");
    if !powered {
        return WifiSnapshot {
            powered: false,
            aps: Vec::new(),
        };
    }
    let aps = run_cmd(
        "nmcli",
        &[
            "-t",
            "-f",
            "IN-USE,SSID,SIGNAL,SECURITY",
            "dev",
            "wifi",
            "list",
            "--rescan",
            "no",
        ],
    )
    .filter(|(rc, _)| *rc == 0)
    .map(|(_, out)| parse_nmcli_wifi_list(&out))
    .unwrap_or_default();
    WifiSnapshot { powered, aps }
}

pub fn wifi_set_powered(on: bool) {
    if stub_dir().is_some() {
        stub_write("wifi", if on { "1" } else { "0" });
        stub_log(&format!("wifi power {}", if on { "on" } else { "off" }));
        return;
    }
    let _ = run_cmd("nmcli", &["radio", "wifi", if on { "on" } else { "off" }]);
}

pub fn wifi_connect(ssid: &str) {
    if stub_dir().is_some() {
        stub_log(&format!("wifi connect {ssid}"));
        return;
    }
    let _ = run_cmd("nmcli", &["dev", "wifi", "connect", ssid]);
}

pub fn wifi_disconnect(ssid: &str) {
    if stub_dir().is_some() {
        stub_log(&format!("wifi disconnect {ssid}"));
        return;
    }
    let _ = run_cmd("nmcli", &["con", "down", ssid]);
}

pub fn parse_bluetoothctl_devices(out: &str) -> Vec<(String, String)> {
    let mut res = Vec::new();
    for line in out.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("Device ") else {
            continue;
        };
        let mut parts = rest.splitn(2, ' ');
        let Some(addr) = parts.next().filter(|s| s.contains(':')) else {
            continue;
        };
        let name = parts.next().unwrap_or(addr).trim();
        res.push((addr.to_string(), name.to_string()));
    }
    res
}

pub fn parse_bluetoothctl_info(addr: &str, fallback_name: &str, info: &str) -> BtDevice {
    let mut name = fallback_name.to_string();
    let mut connected = false;
    let mut battery: Option<u8> = None;
    let mut icon = String::new();
    for line in info.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("Alias:") {
            let v = v.trim();
            if !v.is_empty() {
                name = v.to_string();
            }
        } else if let Some(v) = t.strip_prefix("Name:") {
            let v = v.trim();
            if name.is_empty() || name == addr {
                name = v.to_string();
            }
        } else if let Some(v) = t.strip_prefix("Connected:") {
            connected = v.trim().eq_ignore_ascii_case("yes");
        } else if let Some(v) = t.strip_prefix("Icon:") {
            icon = v.trim().to_string();
        } else if let Some(v) = t.strip_prefix("Battery Percentage:") {
            // Format: "0x50 (80)" or "80"
            let v = v.trim();
            if let Some(paren) = v.find('(') {
                if let Some(end) = v[paren + 1..].find(')') {
                    if let Ok(pct) = v[paren + 1..paren + 1 + end].trim().parse::<u8>() {
                        battery = Some(pct.min(100));
                    }
                }
            } else if let Ok(pct) = v.parse::<u8>() {
                battery = Some(pct.min(100));
            }
        }
    }
    let kind = match icon.as_str() {
        "audio-headset" | "audio-headphones" => "headset",
        "audio-card" | "audio-speakers" | "multimedia-player" => "speaker",
        "input-keyboard" => "keyboard",
        "input-mouse" | "input-tablet" => "mouse",
        _ => "bluetooth",
    }
    .to_string();
    BtDevice {
        address: addr.to_string(),
        name: if name.is_empty() { addr.to_string() } else { name },
        connected,
        battery,
        kind,
    }
}

pub fn bt_device_line(dev: &BtDevice) -> String {
    let base = if dev.connected {
        i18n::tr("Connected")
    } else {
        i18n::tr("Paired")
    };
    match dev.battery {
        Some(pct) => format!("{base} · {pct} %"),
        None => base.to_string(),
    }
}

pub fn read_bt_picker() -> BtSnapshot {
    if let Some(dir) = stub_dir() {
        if let Ok(txt) = fs::read_to_string(dir.join("bluetooth.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                let present = v.get("present").and_then(|x| x.as_bool()).unwrap_or(true);
                let powered = v.get("powered").and_then(|x| x.as_bool()).unwrap_or(true);
                let devices = v
                    .get("devices")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|d| {
                                Some(BtDevice {
                                    address: d.get("address")?.as_str()?.to_string(),
                                    name: d.get("name")?.as_str()?.to_string(),
                                    connected: d.get("connected").and_then(|x| x.as_bool()).unwrap_or(false),
                                    battery: d.get("battery").and_then(|x| x.as_u64()).map(|n| n.min(100) as u8),
                                    kind: d.get("kind").and_then(|x| x.as_str()).unwrap_or("bluetooth").to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                return BtSnapshot {
                    present,
                    powered,
                    devices,
                };
            }
        }
        let powered = stub_read("bluetooth", "1") == "1";
        return BtSnapshot {
            present: true,
            powered,
            devices: Vec::new(),
        };
    }

    let Some((0, show_out)) = run_cmd("bluetoothctl", &["show"]) else {
        return BtSnapshot::default();
    };
    if show_out.contains("No default controller available") || show_out.trim().is_empty() {
        return BtSnapshot::default();
    }
    let powered = show_out
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("Powered: yes"));
    let mut devices = Vec::new();
    if powered {
        let list_out = run_cmd("bluetoothctl", &["devices", "Paired"])
            .filter(|(rc, _)| *rc == 0)
            .or_else(|| run_cmd("bluetoothctl", &["devices"]).filter(|(rc, _)| *rc == 0))
            .map(|(_, s)| s)
            .unwrap_or_default();
        for (addr, name) in parse_bluetoothctl_devices(&list_out) {
            let info = run_cmd("bluetoothctl", &["info", &addr])
                .filter(|(rc, _)| *rc == 0)
                .map(|(_, s)| s)
                .unwrap_or_default();
            devices.push(parse_bluetoothctl_info(&addr, &name, &info));
        }
        devices.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
    }
    BtSnapshot {
        present: true,
        powered,
        devices,
    }
}

pub fn bt_set_powered(on: bool) {
    if stub_dir().is_some() {
        stub_write("bluetooth", if on { "1" } else { "0" });
        stub_log(&format!("bt power {}", if on { "on" } else { "off" }));
        return;
    }
    let _ = run_cmd("bluetoothctl", &["power", if on { "on" } else { "off" }]);
}

pub fn bt_connect(addr: &str) {
    if stub_dir().is_some() {
        stub_log(&format!("bt connect {addr}"));
        return;
    }
    let _ = run_cmd("bluetoothctl", &["connect", addr]);
}

pub fn bt_disconnect(addr: &str) {
    if stub_dir().is_some() {
        stub_log(&format!("bt disconnect {addr}"));
        return;
    }
    let _ = run_cmd("bluetoothctl", &["disconnect", addr]);
}

pub struct LoadSampler {
    prev_cpu: Option<(u64, u64)>,
}

impl LoadSampler {
    pub fn new() -> Self {
        Self { prev_cpu: None }
    }

    pub fn sample(&mut self) -> SystemLoad {
        if stub_dir().is_some() {
            let raw = stub_read("load", "{}");
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                return SystemLoad {
                    cpu: v.get("cpu").and_then(|x| x.as_f64()).map(|n| n.round() as i32),
                    ram: v.get("ram").and_then(|x| x.as_f64()).map(|n| n.round() as i32),
                    gpu: v.get("gpu").and_then(|x| x.as_f64()).map(|n| n.round() as i32),
                };
            }
            return SystemLoad::default();
        }
        let mut out = SystemLoad::default();
        if let Some(cur) = read_cpu_times() {
            if let Some(prev) = self.prev_cpu {
                let dt = cur.0.saturating_sub(prev.0);
                let di = cur.1.saturating_sub(prev.1);
                if dt > 0 {
                    out.cpu = Some(((1.0 - (di as f64 / dt as f64)) * 100.0).round() as i32);
                }
            }
            self.prev_cpu = Some(cur);
        }
        out.ram = read_ram_pct();
        out.gpu = read_sysfs_gpu_busy();
        out
    }
}

fn read_cpu_times() -> Option<(u64, u64)> {
    let txt = fs::read_to_string("/proc/stat").ok()?;
    let line = txt.lines().next()?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|s| s.parse().ok())
        .collect();
    if vals.len() >= 5 {
        Some((vals.iter().sum(), vals[3] + vals[4]))
    } else {
        None
    }
}

pub fn read_ram_pct() -> Option<i32> {
    let txt = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = 0u64;
    let mut avail = 0u64;
    for ln in txt.lines() {
        if let Some(rest) = ln.strip_prefix("MemTotal:") {
            total = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        } else if let Some(rest) = ln.strip_prefix("MemAvailable:") {
            avail = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
    }
    if total == 0 {
        None
    } else {
        Some(((1.0 - avail as f64 / total as f64) * 100.0).round() as i32)
    }
}

fn read_sysfs_gpu_busy() -> Option<i32> {
    let base = sysfs_root().join("class/drm");
    let rd = fs::read_dir(base).ok()?;
    let mut best: Option<i32> = None;
    for ent in rd.flatten() {
        let name = ent.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("card") || !s[4..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let dev = ent.path().join("device");
        let rs = fs::read_to_string(dev.join("power/runtime_status")).unwrap_or_default();
        if matches!(rs.trim(), "suspended" | "suspending") {
            best = Some(best.map_or(0, |b| b.max(0)));
            continue;
        }
        for fname in ["gpu_busy_percent", "gt_busy_percent"] {
            if let Ok(txt) = fs::read_to_string(dev.join(fname)) {
                if let Ok(v) = txt.trim().parse::<i32>() {
                    best = Some(best.map_or(v, |b| b.max(v)));
                }
            }
        }
    }
    best
}

// ---------------------------------------------------------------------------
// Temporary Keep Awake (Caffeine) Inhibitor
// ---------------------------------------------------------------------------

pub struct CaffeineInhibitor {
    pub active: bool,
    pub until: f64,
    child: Option<Child>,
}

impl CaffeineInhibitor {
    pub fn new() -> Self {
        Self {
            active: false,
            until: 0.0,
            child: None,
        }
    }

    pub fn start(&mut self, until: f64) {
        self.until = until.max(0.0);
        if self.active {
            stub_log(&format!("caffeine update {}", self.until));
            return;
        }
        self.active = true;
        if stub_dir().is_some() {
            stub_log(&format!("caffeine on {}", self.until));
            return;
        }
        if nfua_common_rs::agent_gate::current_env_is_agent()
            || !nfua_common_rs::agent_gate::agent_env_keys().is_empty()
        {
            return;
        }
        if let Some(exe) = which_exe("systemd-inhibit") {
            self.child = Command::new(exe)
                .args([
                    "--what=idle:sleep",
                    "--who=nfua-actioncenter",
                    "--why=Keep Awake",
                    "--mode=block",
                    "cat",
                ])
                .env_remove("NFUA_SHELL_APPLET")
                .env_remove("NFUA_SHELL_APPLET_PID")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
        }
    }

    pub fn stop(&mut self) {
        let was = self.active;
        self.active = false;
        self.until = 0.0;
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if was && stub_dir().is_some() {
            stub_log("caffeine off");
        }
    }
}

impl Drop for CaffeineInhibitor {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Snapshot bundle for refreshing on open
// ---------------------------------------------------------------------------

pub struct RefreshBundle {
    pub tiles: HashMap<String, TileState>,
    pub volume: Option<(f32, bool)>,
    pub brightness: Option<i32>,
    pub load: SystemLoad,
    pub glance: RoomGlance,
    pub media: Option<MediaPlayer>,
    pub mixer: Option<MixerSnapshot>,
}

pub fn refresh_all(
    tile_ids: &[String],
    dnd_active: bool,
    dnd_sub: Option<String>,
    sampler: &mut LoadSampler,
    want_mixer: bool,
) -> RefreshBundle {
    let mut tiles = HashMap::new();
    for id in tile_ids {
        tiles.insert(id.clone(), read_tile(id, dnd_active, dnd_sub.clone()));
    }
    RefreshBundle {
        tiles,
        volume: read_volume(),
        brightness: read_brightness(),
        load: sampler.sample(),
        glance: read_glance(),
        media: read_media(),
        mixer: if want_mixer { Some(read_mixer()) } else { None },
    }
}

/// Throttle helper for rapid slider drags.
pub struct DragThrottle {
    last: Instant,
    min_gap: Duration,
}

impl DragThrottle {
    pub fn new(ms: u64) -> Self {
        Self {
            last: Instant::now() - Duration::from_secs(1),
            min_gap: Duration::from_millis(ms),
        }
    }

    pub fn ready(&mut self) -> bool {
        if self.last.elapsed() >= self.min_gap {
            self.last = Instant::now();
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_cmd_bounded_kills_and_reaps_a_hung_child() {
        let t0 = Instant::now();
        let (res, pid) = run_cmd_bounded("sleep", &["30"], Duration::from_millis(200));
        assert!(res.is_none(), "hung command must time out");
        assert!(pid > 0);
        assert!(t0.elapsed() < Duration::from_secs(5), "timeout not enforced: {:?}", t0.elapsed());
        // Killed AND reaped: no process (not even a zombie) is left behind.
        assert!(!Path::new(&format!("/proc/{pid}")).exists(), "child {pid} leaked");
    }

    #[test]
    fn run_cmd_bounded_returns_output_and_drains_big_pipes() {
        let (res, _) = run_cmd_bounded("sh", &["-c", "echo hi; exit 3"], Duration::from_secs(5));
        assert_eq!(res, Some((3, "hi\n".to_string())));
        // > 64 KiB of stdout must not deadlock the pipe.
        let (res, _) =
            run_cmd_bounded("sh", &["-c", "yes x | head -c 200000"], Duration::from_secs(5));
        let (code, out) = res.expect("big output command finished");
        assert_eq!(code, 0);
        assert_eq!(out.len(), 200_000);
        assert_eq!(run_cmd_bounded("/nonexistent/nfua-no-such-cmd", &[], Duration::from_secs(1)).0, None);
    }

    #[test]
    fn http_request_refuses_header_injection_before_any_network_io() {
        // Unroutable/closed target: the guard must return before connecting.
        let base = "http://127.0.0.1:1";
        assert!(http_plain_request(base, "GET", "/api/states/x\r\nX-Evil: 1", "t", None).is_none());
        assert!(http_plain_request(base, "GET", "/api/states/a b", "t", None).is_none());
        assert!(http_plain_request(base, "GET", "/api/states/x", "tok\nX: y", None).is_none());
        assert!(http_plain_request("http://h\r\n:80", "GET", "/", "t", None).is_none());
        assert!(http_plain_request("https://example.invalid", "GET", "/", "t", None).is_none());
    }

    #[test]
    fn ha_curl_hides_token_from_argv_and_sanitizes_stdin_config() {
        let dirty = "sec\"ret\r\nheader = \"X-Evil: 1\"\0\\tail";
        let cfg = build_curl_auth_config(dirty);
        assert_eq!(
            cfg,
            "header = \"Authorization: Bearer secretheader = X-Evil: 1tail\"\n"
        );
        assert!(!cfg[..cfg.len() - 1].contains('\n'));
        assert!(!cfg.contains('\r'));
        assert!(!cfg.contains('\0'));

        let url = "https://ha.local:8123/api/states/sensor.temp";
        let args = build_ha_curl_args("GET", url, None);
        assert!(args.windows(2).any(|w| w == ["-K", "-"]));
        assert!(args.iter().all(|a| !a.contains("Authorization") && !a.contains("Bearer")));
        assert_eq!(args.last().copied(), Some(url));

        // Verify piped stdin delivery works cleanly through run_cmd_bounded_with_stdin
        let (res, _) = run_cmd_bounded_with_stdin("cat", &[], Some(cfg.as_bytes()), Duration::from_secs(2));
        assert_eq!(res, Some((0, cfg)));
    }

    #[test]
    fn airplane_state_includes_bluetooth_rfkill_and_mpris_cap_is_16() {
        // Wi-Fi & WWAN off in nmcli, but Bluetooth unblocked in rfkill -> NOT in airplane mode!
        assert_eq!(
            airplane_state_from(
                Some("enabled:disabled:enabled:disabled\n"),
                Some("wlan blocked\nbluetooth unblocked\n")
            ),
            Some(false)
        );
        // Wi-Fi, WWAN, and Bluetooth all blocked -> airplane mode ON!
        assert_eq!(
            airplane_state_from(
                Some("enabled:disabled:enabled:disabled\n"),
                Some("wlan blocked\nbluetooth blocked\n")
            ),
            Some(true)
        );
        // Wi-Fi on -> airplane mode OFF even if rfkill unavailable
        assert_eq!(
            airplane_state_from(Some("enabled:enabled:enabled:disabled\n"), None),
            Some(false)
        );
        // No nmcli -> rfkill fallback checks all radios including bluetooth
        assert_eq!(
            airplane_state_from(None, Some("wlan blocked\nbluetooth unblocked\n")),
            Some(false)
        );
        assert_eq!(
            airplane_state_from(None, Some("wlan blocked\nbluetooth blocked\n")),
            Some(true)
        );

        // sysfs class/rfkill helper
        let tmp = env::temp_dir().join(format!("nfua-ac-rfkill-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("class/rfkill/rfkill0")).unwrap();
        fs::write(tmp.join("class/rfkill/rfkill0/type"), "bluetooth\n").unwrap();
        fs::write(tmp.join("class/rfkill/rfkill0/soft"), "0\n").unwrap();
        let sum = read_sysfs_rfkill_summary(&tmp).unwrap();
        assert_eq!(
            airplane_state_from(Some("enabled:disabled:enabled:disabled\n"), Some(&sum)),
            Some(false)
        );
        let _ = fs::remove_dir_all(&tmp);

        // MPRIS player bus list capped at 16
        let mut names = vec!["org.freedesktop.DBus".to_string()];
        for i in 0..30 {
            names.push(format!("org.mpris.MediaPlayer2.player{i}"));
        }
        let picked = select_mpris_bus_names(names);
        assert_eq!(picked.len(), MAX_MPRIS_PLAYERS);
        assert_eq!(picked[0], "org.mpris.MediaPlayer2.player0");
        assert_eq!(picked[15], "org.mpris.MediaPlayer2.player15");

        // Mutex is released before invoking callback inside with_conn_slot
        let slot: Mutex<Option<u32>> = Mutex::new(None);
        let got = with_conn_slot(&slot, || Some(42u32), |c| -> Result<bool, ()> {
            assert_eq!(*c, 42);
            assert!(slot.try_lock().is_ok(), "mutex must NOT be held across D-Bus call");
            Ok(true)
        });
        assert_eq!(got, Some(true));
    }
}
