//! Tab 1 (part A): Invisible/stuck GPU processes, orphaned Wine/Proton leftovers, laptop high-wakeup drain,
//! and strictly gated Close Cleanly (`SIGTERM` only).

use crate::{safety, settings, sysroot};
use nfua_common_rs::protected;
use serde::Serialize;
use serde_json::{json, Map};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
use x11rb::rust_connection::RustConnection;

pub const WINE_HELPERS: &[&str] = &[
    "wineserver",
    "explorer.exe",
    "xalia.exe",
    "tabtip.exe",
    "services.exe",
    "plugplay.exe",
    "svchost.exe",
    "rpcss.exe",
    "wineboot.exe",
    "wine64",
    "wine",
];

const ENCODER_COMMS: &[&str] = &[
    "ffmpeg",
    "obs",
    "obs-ffmpeg-mux",
    "gpu-screen-reco",
    "gsr-kms-server",
    "handbrake",
    "ghb",
    "blender",
    "kdenlive",
    "shotcut",
    "davinci",
    "resolve",
];

const SYSTEM_ALLOW_COMMS: &[&str] = &[
    "xorg",
    "x",
    "xfwm4",
    "xfce4-session",
    "xfsettingsd",
    "xfdesktop",
    "xfconfd",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "dbus-daemon",
    "dbus-broker",
    "systemd",
    "gnome-keyring-d",
    "xsecurelock",
    "steam",
    "steamwebhelper",
];

const GPU_WORKER_FLAGS: &[&str] = &[
    "--type=gpu-process",
    "--type=renderer",
    "--type=utility",
    "--type=zygote",
    "--type=broker",
];

const GPU_WORKER_COMMS: &[&str] = &[
    "webkitgpuprocess",
    "webkitwebprocess",
    "webkitnetworkprocess",
];

const LAPTOP_CHASSIS: &[u32] = &[8, 9, 10, 11, 14, 30, 31, 32];

#[derive(Debug, Clone, Serialize)]
pub struct ProcFinding {
    pub pid: i32,
    pub name: String,
    pub key: String,
    pub idle_min: i64,
    pub cpu_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wineprefix: Option<bool>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WakeupFinding {
    pub pid: i32,
    pub name: String,
    pub key: String,
    pub wakeups_per_s: f64,
    pub cpu_pct: f64,
    pub mapped: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessScan {
    pub stuck_gpu: Vec<ProcFinding>,
    pub orphans: Vec<ProcFinding>,
    pub high_wakeup: Vec<WakeupFinding>,
    pub is_laptop: bool,
    pub ignore_list: Vec<String>,
    pub active_wineprefixes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActionResult {
    pub ok: bool,
    pub refused: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
struct ProcEntry {
    pid: i32,
    ppid: i32,
    pgid: i32,
    sid: i32,
    comm: String,
    argv: Vec<String>,
    exe: String,
    age_s: f64,
    cpu_pct: f64,
    vol_switches: u64,
    gpu_fd: bool,
    wineprefix: String,
    has_wine_env: bool,
    steam_game_id: String,
}

pub fn is_wine_helper(comm_lower: &str) -> bool {
    WINE_HELPERS.contains(&comm_lower)
}

fn read_cardinal_list(conn: &RustConnection, win: u32, atom: u32) -> Vec<u32> {
    let Ok(cookie) = conn.get_property(false, win, atom, AtomEnum::ANY, 0, 8192) else {
        return Vec::new();
    };
    let Ok(rep) = cookie.reply() else {
        return Vec::new();
    };
    if rep.format != 32 {
        return Vec::new();
    }
    rep.value32().map(|it| it.collect()).unwrap_or_default()
}

/// Return set of PIDs owning at least one mapped/client X11 window (`_NET_CLIENT_LIST`).
pub fn mapped_window_pids() -> HashSet<i32> {
    let mut pids = HashSet::new();
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return pids;
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return pids;
    };
    let root = conn.setup().roots[screen_num].root;
    let Some(client_list) = conn
        .intern_atom(false, b"_NET_CLIENT_LIST")
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return pids;
    };
    let Some(wm_pid) = conn
        .intern_atom(false, b"_NET_WM_PID")
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return pids;
    };
    for wid in read_cardinal_list(&conn, root, client_list.atom) {
        if let Some(&p) = read_cardinal_list(&conn, wid, wm_pid.atom).first() {
            if p > 0 {
                pids.insert(p as i32);
            }
        }
    }
    pids
}

/// Return PIDs owning XEmbed system tray icons (`_NET_SYSTEM_TRAY_S0` children).
fn xembed_tray_pids() -> HashSet<i32> {
    let mut pids = HashSet::new();
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return pids;
    }
    let Ok((conn, _screen_num)) = RustConnection::connect(None) else {
        return pids;
    };
    let Some(tray_atom) = conn
        .intern_atom(false, b"_NET_SYSTEM_TRAY_S0")
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return pids;
    };
    let Some(wm_pid) = conn
        .intern_atom(false, b"_NET_WM_PID")
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return pids;
    };
    let Some(owner) = conn
        .get_selection_owner(tray_atom.atom)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return pids;
    };
    if owner.owner == 0 {
        return pids;
    }
    let mut stack = vec![owner.owner];
    let mut seen = HashSet::new();
    while let Some(w) = stack.pop() {
        if seen.len() >= 256 || !seen.insert(w) {
            continue;
        }
        if let Some(&p) = read_cardinal_list(&conn, w, wm_pid.atom).first() {
            if p > 0 {
                pids.insert(p as i32);
            }
        }
        if let Some(tree) = conn.query_tree(w).ok().and_then(|c| c.reply().ok()) {
            for kid in tree.children {
                stack.push(kid);
            }
        }
    }
    pids
}

/// Parse SNI items (both unique `:1.x` and well-known names) into D-Bus service bus names.
pub fn parse_sni_items(items: &[String]) -> Vec<String> {
    let mut buses = Vec::new();
    for raw in items {
        let bus = raw.split('/').next().unwrap_or("").trim();
        if !bus.is_empty() && (bus.starts_with(':') || bus.contains('.')) {
            buses.push(bus.to_string());
        }
    }
    buses
}

/// Return PIDs of both SNI (via native `zbus`) and XEmbed tray icon owners.
pub fn tray_pids() -> HashSet<i32> {
    let mut out = xembed_tray_pids();
    if sysroot::is_mocked() {
        return out;
    }
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return out;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(
        &conn,
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.freedesktop.DBus.Properties",
    ) else {
        return out;
    };
    let items: Vec<String> = proxy
        .call::<_, _, zbus::zvariant::OwnedValue>(
            "Get",
            &("org.kde.StatusNotifierWatcher", "RegisteredStatusNotifierItems"),
        )
        .ok()
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .unwrap_or_default();

    let dbus_proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .ok();

    for bus in parse_sni_items(&items) {
        let mut resolved = false;
        if let Some(ref dp) = dbus_proxy {
            if let Ok(pid) = dp.call::<_, _, u32>("GetConnectionUnixProcessID", &(bus.as_str(),)) {
                if pid > 0 {
                    out.insert(pid as i32);
                    resolved = true;
                }
            }
        }
        if !resolved {
            // Fallback for org.kde.StatusNotifierItem-<pid>-<n>
            let parts: Vec<&str> = bus.rsplitn(3, '-').collect();
            if parts.len() == 3
                && parts[0].chars().all(|c| c.is_ascii_digit())
                && parts[1].chars().all(|c| c.is_ascii_digit())
            {
                if let Ok(pid) = parts[1].parse::<i32>() {
                    if pid > 0 {
                        out.insert(pid);
                    }
                }
            }
        }
    }
    out
}

fn read_drm_busy_ns(pid: i32) -> u64 {
    let mut total = 0u64;
    for fn_name in sysroot::listdir(&format!("/proc/{pid}/fdinfo")) {
        let Some(txt) = sysroot::read_text(&format!("/proc/{pid}/fdinfo/{fn_name}")) else {
            continue;
        };
        for line in txt.lines() {
            let trimmed = line.trim_end();
            if trimmed.starts_with("drm-engine-") && trimmed.ends_with("ns") {
                if let Some((_, rhs)) = trimmed.split_once(':') {
                    if let Some(tok) = rhs.split_whitespace().next() {
                        if let Ok(ns) = tok.parse::<u64>() {
                            total = total.saturating_add(ns);
                        }
                    }
                }
            }
        }
    }
    total
}

fn sample_cpu_ticks(pids: &[i32]) -> HashMap<i32, (u64, u64)> {
    let mut snap = HashMap::new();
    for &pid in pids {
        let Some(stat) = sysroot::read_text(&format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(rp) = stat.rfind(')') else {
            continue;
        };
        let rest: Vec<&str> = stat[rp + 1..].split_whitespace().collect();
        if rest.len() <= 12 {
            continue;
        }
        let (Ok(utime), Ok(stime)) = (rest[11].parse::<u64>(), rest[12].parse::<u64>()) else {
            continue;
        };
        snap.insert(pid, (utime + stime, read_drm_busy_ns(pid)));
    }
    snap
}

fn default_wineprefix() -> String {
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let p = Path::new(&home).join(".wine");
    fs::canonicalize(&p)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

fn is_laptop_machine() -> bool {
    if sysroot::exists("/run/.containerenv") || sysroot::exists("/.dockerenv") {
        return false;
    }
    let ch = sysroot::read_text("/sys/class/dmi/id/chassis_type")
        .and_then(|s| s.parse::<u32>().ok());
    if let Some(c) = ch {
        if LAPTOP_CHASSIS.contains(&c) {
            return true;
        }
    }
    for name in sysroot::listdir("/sys/class/power_supply") {
        let base = format!("/sys/class/power_supply/{name}");
        let kind = sysroot::read_text(&format!("{base}/type"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let scope = sysroot::read_text(&format!("{base}/scope"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if kind == "battery" && scope != "device" {
            return true;
        }
    }
    if !sysroot::listdir("/proc/acpi/button/lid").is_empty() {
        return true;
    }
    false
}

fn read_proc_table(sample_interval_ms: u64) -> BTreeMap<i32, ProcEntry> {
    let uid = unsafe { libc::getuid() };
    let clk_raw = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let clk = if clk_raw > 0 { clk_raw as f64 } else { 100.0 };
    let uptime_s = sysroot::read_text("/proc/uptime")
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
        .unwrap_or(0.0);

    let mocked = sysroot::is_mocked();
    let mut procs = BTreeMap::new();

    for name in sysroot::listdir("/proc") {
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        let pdir = format!("/proc/{pid}");
        if !mocked {
            let Ok(meta) = fs::metadata(&pdir) else {
                continue;
            };
            if meta.uid() != uid {
                continue;
            }
        }
        let Some(stat) = sysroot::read_text(&format!("{pdir}/stat")) else {
            continue;
        };
        let Some(rp) = stat.rfind(')') else {
            continue;
        };
        let rest: Vec<&str> = stat[rp + 1..].split_whitespace().collect();
        if rest.len() <= 19 {
            continue;
        }
        let Ok(ppid) = rest[1].parse::<i32>() else {
            continue;
        };
        let Ok(pgid) = rest[2].parse::<i32>() else {
            continue;
        };
        let Ok(sid) = rest[3].parse::<i32>() else {
            continue;
        };
        let Ok(utime) = rest[11].parse::<u64>() else {
            continue;
        };
        let Ok(stime) = rest[12].parse::<u64>() else {
            continue;
        };
        let Ok(start_ticks) = rest[19].parse::<u64>() else {
            continue;
        };

        let comm = sysroot::read_text(&format!("{pdir}/comm")).unwrap_or_default();
        let raw_cmd = sysroot::read_bytes(&format!("{pdir}/cmdline")).unwrap_or_default();
        let argv: Vec<String> = raw_cmd
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let exe = sysroot::readlink(&format!("{pdir}/exe"));

        let raw_env = sysroot::read_bytes(&format!("{pdir}/environ")).unwrap_or_default();
        let mut raw_wp = String::new();
        let mut has_wine_env = false;
        let mut steam_game_id = String::new();
        for item in raw_env.split(|&b| b == 0) {
            if let Some(eq) = item.iter().position(|&b| b == b'=') {
                let k = String::from_utf8_lossy(&item[..eq]);
                let v = String::from_utf8_lossy(&item[eq + 1..]);
                match k.as_ref() {
                    "WINEPREFIX" => {
                        has_wine_env = true;
                        raw_wp = v.trim().to_string();
                    }
                    "SteamGameId" => {
                        steam_game_id = v.into_owned();
                    }
                    _ => {}
                }
            }
        }

        let mut gpu_fd = false;
        let fd_dir = sysroot::path(&format!("{pdir}/fd"));
        if let Ok(rd) = fs::read_dir(&fd_dir) {
            for ent in rd.flatten() {
                if let Ok(tgt) = fs::read_link(ent.path()) {
                    let ts = tgt.to_string_lossy();
                    if ts.starts_with("/dev/dri/") || ts.starts_with("/dev/nvidia") {
                        gpu_fd = true;
                        break;
                    }
                }
            }
        }

        let mut vol_switches = 0u64;
        if let Some(status_txt) = sysroot::read_text(&format!("{pdir}/status")) {
            for line in status_txt.lines() {
                if let Some(rhs) = line.strip_prefix("voluntary_ctxt_switches:") {
                    if let Ok(v) = rhs.trim().parse::<u64>() {
                        vol_switches = v;
                    }
                }
            }
        }

        let age_s = (uptime_s - (start_ticks as f64 / clk)).max(0.0);
        let cpu_ticks = utime + stime;
        let lifetime_cpu_pct = ((cpu_ticks as f64 / clk) / age_s.max(1.0)) * 100.0;
        let norm_wp = if raw_wp.is_empty() {
            String::new()
        } else {
            let expanded = if let Some(rest) = raw_wp.strip_prefix("~/") {
                Path::new(&env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join(rest)
            } else {
                Path::new(&raw_wp).to_path_buf()
            };
            fs::canonicalize(&expanded)
                .unwrap_or(expanded)
                .to_string_lossy()
                .into_owned()
        };

        procs.insert(
            pid,
            ProcEntry {
                pid,
                ppid,
                pgid,
                sid,
                comm,
                argv,
                exe,
                age_s,
                cpu_pct: (lifetime_cpu_pct * 100.0).round() / 100.0,
                vol_switches,
                gpu_fd,
                wineprefix: norm_wp,
                has_wine_env,
                steam_game_id,
            },
        );
    }

    if sample_interval_ms > 0 && !mocked {
        let cands: Vec<i32> = procs
            .iter()
            .filter(|(_, p)| {
                p.gpu_fd
                    || is_wine_helper(&p.comm.to_ascii_lowercase())
                    || !p.wineprefix.is_empty()
            })
            .map(|(&pid, _)| pid)
            .collect();
        if !cands.is_empty() {
            let s1 = sample_cpu_ticks(&cands);
            let t1 = Instant::now();
            std::thread::sleep(Duration::from_millis(sample_interval_ms));
            let s2 = sample_cpu_ticks(&cands);
            let dt = t1.elapsed().as_secs_f64().max(0.05);
            for pid in cands {
                if let (Some(&(c1, d1)), Some(&(c2, d2))) = (s1.get(&pid), s2.get(&pid)) {
                    let dticks = c2.saturating_sub(c1) as f64;
                    let dns = d2.saturating_sub(d1) as f64;
                    let recent_cpu = (dticks / clk) / dt * 100.0;
                    let drm_pct = (dns / 1e9) / dt * 100.0;
                    if let Some(entry) = procs.get_mut(&pid) {
                        entry.cpu_pct = (recent_cpu.max(drm_pct) * 100.0).round() / 100.0;
                    }
                }
            }
        }
    }

    procs
}

fn is_protected_proc(p: &ProcEntry) -> bool {
    let comm_l = p.comm.to_ascii_lowercase();
    if p.pid == std::process::id() as i32
        || SYSTEM_ALLOW_COMMS.contains(&comm_l.as_str())
        || comm_l.starts_with("nfua-")
        || ENCODER_COMMS.contains(&comm_l.as_str())
    {
        return true;
    }
    let exe_base = Path::new(&p.exe)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if exe_base.starts_with("nfua-") {
        return true;
    }
    for arg in &p.argv {
        if arg.is_empty() || arg.starts_with('-') {
            continue;
        }
        let path = Path::new(arg);
        let base = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let parent = path
            .parent()
            .and_then(|par| par.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if base.starts_with("nfua-")
            || base.starts_with("nfua_")
            || parent.starts_with("nfua-")
            || parent.starts_with("nfua_")
        {
            return true;
        }
        if arg.contains('/') && path.exists() {
            if let Ok(real) = fs::canonicalize(path) {
                let rbase = real
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let rpar = real
                    .parent()
                    .and_then(|par| par.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if rbase.starts_with("nfua-")
                    || rbase.starts_with("nfua_")
                    || rpar.starts_with("nfua-")
                    || rpar.starts_with("nfua_")
                {
                    return true;
                }
            }
        }
    }
    if protected::classify_by_names(p.pid as u32, &p.comm, &p.argv) != protected::Protection::None {
        return true;
    }
    false
}

fn has_window_family(
    pid: i32,
    procs: &BTreeMap<i32, ProcEntry>,
    mapped: &HashSet<i32>,
    trays: &HashSet<i32>,
    mapped_pgids: &HashSet<i32>,
    mapped_sids: &HashSet<i32>,
    mapped_exes: &HashSet<String>,
) -> bool {
    if mapped.contains(&pid) || trays.contains(&pid) {
        return true;
    }
    let mut cur = pid;
    let mut seen = HashSet::new();
    while let Some(pe) = procs.get(&cur) {
        if cur <= 1 || seen.len() >= 256 || !seen.insert(cur) {
            break;
        }
        if mapped.contains(&cur) || trays.contains(&cur) {
            return true;
        }
        cur = pe.ppid;
    }

    let Some(p) = procs.get(&pid) else {
        return false;
    };
    let cmd_str = p.argv.join(" ");
    let comm_l = p.comm.to_ascii_lowercase();
    let is_worker = GPU_WORKER_COMMS.contains(&comm_l.as_str())
        || GPU_WORKER_FLAGS.iter().any(|f| cmd_str.contains(f));
    if mapped_pgids.contains(&p.pgid) || mapped_sids.contains(&p.sid) {
        if is_worker || (!p.exe.is_empty() && mapped_exes.contains(&p.exe)) {
            return true;
        }
    }
    if is_worker && !p.exe.is_empty() && mapped_exes.contains(&p.exe) {
        return true;
    }
    if is_worker && p.ppid > 1 {
        if let Some(par) = procs.get(&p.ppid) {
            if !par.exe.is_empty() && par.exe == p.exe {
                return true;
            }
        }
    }
    false
}

pub fn scan_with(
    mapped_pids_opt: Option<&HashSet<i32>>,
    tray_pids_opt: Option<&HashSet<i32>>,
    idle_minutes_opt: Option<i64>,
    ignore_list_opt: Option<&[String]>,
    laptop_override: Option<bool>,
    sample_interval_ms: u64,
) -> ProcessScan {
    let cfg = settings::load();
    let idle_thresh_min = idle_minutes_opt.unwrap_or_else(|| {
        cfg.get("idle_minutes")
            .and_then(|v| v.as_i64())
            .unwrap_or(30)
    });
    let ignores: HashSet<String> = match ignore_list_opt {
        Some(list) => list.iter().cloned().collect(),
        None => settings::load_ignore().into_iter().collect(),
    };
    let mapped_owned;
    let mapped = match mapped_pids_opt {
        Some(m) => m,
        None => {
            mapped_owned = mapped_window_pids();
            &mapped_owned
        }
    };
    let trays_owned;
    let trays = match tray_pids_opt {
        Some(t) => t,
        None => {
            trays_owned = tray_pids();
            &trays_owned
        }
    };

    let procs = read_proc_table(sample_interval_ms);
    let mapped_pgids: HashSet<i32> = mapped
        .iter()
        .filter_map(|pid| procs.get(pid).map(|p| p.pgid))
        .collect();
    let mapped_sids: HashSet<i32> = mapped
        .iter()
        .filter_map(|pid| procs.get(pid).map(|p| p.sid))
        .collect();
    let mapped_exes: HashSet<String> = mapped
        .iter()
        .filter_map(|pid| {
            procs
                .get(pid)
                .filter(|p| !p.exe.is_empty())
                .map(|p| p.exe.clone())
        })
        .collect();

    let default_wp = default_wineprefix();
    let mut active_prefixes = HashSet::new();
    for (&pid, p) in &procs {
        let comm_l = p.comm.to_ascii_lowercase();
        if is_wine_helper(&comm_l) {
            continue;
        }
        let is_wine_proc = !p.wineprefix.is_empty()
            || p.has_wine_env
            || !p.steam_game_id.is_empty()
            || comm_l.ends_with(".exe");
        if !is_wine_proc {
            continue;
        }
        let wp = if p.wineprefix.is_empty() {
            default_wp.clone()
        } else {
            p.wineprefix.clone()
        };
        let has_win = mapped.contains(&pid);
        let is_game = (!p.steam_game_id.is_empty() && p.steam_game_id != "0")
            || has_win
            || p.cpu_pct > 2.0;
        if is_game {
            active_prefixes.insert(wp);
        }
    }

    let is_laptop = laptop_override.unwrap_or_else(is_laptop_machine);
    let mut stuck_gpu = Vec::new();
    let mut orphans = Vec::new();
    let mut high_wakeup = Vec::new();

    for (&pid, p) in &procs {
        let comm_l = p.comm.to_ascii_lowercase();
        if ignores.contains(&comm_l) || is_protected_proc(p) {
            continue;
        }

        // Wine/Proton helper orphan check
        if is_wine_helper(&comm_l) || (!p.wineprefix.is_empty() && comm_l.ends_with(".exe")) {
            let eff_wp = if p.wineprefix.is_empty() {
                default_wp.as_str()
            } else {
                p.wineprefix.as_str()
            };
            if active_prefixes.contains(eff_wp) {
                continue;
            }
            if !mapped.contains(&pid) && p.age_s >= 300.0 && p.cpu_pct <= 2.0 {
                orphans.push(ProcFinding {
                    pid,
                    name: p.comm.clone(),
                    key: comm_l,
                    idle_min: (p.age_s / 60.0) as i64,
                    cpu_pct: p.cpu_pct,
                    wineprefix: Some(!p.wineprefix.is_empty() || p.has_wine_env),
                    reasons: vec!["Orphaned Wine/Proton helper (no active game in prefix)".into()],
                });
                continue;
            }
        }

        // Stuck hidden GPU process
        if p.gpu_fd
            && !has_window_family(
                pid,
                &procs,
                mapped,
                trays,
                &mapped_pgids,
                &mapped_sids,
                &mapped_exes,
            )
        {
            let idle_min = (p.age_s / 60.0) as i64;
            if idle_min >= idle_thresh_min && p.cpu_pct <= 2.0 {
                stuck_gpu.push(ProcFinding {
                    pid,
                    name: p.comm.clone(),
                    key: comm_l.clone(),
                    idle_min,
                    cpu_pct: p.cpu_pct,
                    wineprefix: None,
                    reasons: vec![
                        "0 mapped windows".into(),
                        "not in tray".into(),
                        format!("idle {idle_min} min (<=2% CPU)"),
                        "holds GPU/VRAM device handle".into(),
                    ],
                });
            }
        }

        // Laptop high-wakeup battery-drain spotter
        if is_laptop && p.age_s >= 60.0 {
            let wakeups_per_s = p.vol_switches as f64 / p.age_s.max(1.0);
            if wakeups_per_s >= 150.0 || (p.cpu_pct >= 15.0 && !mapped.contains(&pid)) {
                high_wakeup.push(WakeupFinding {
                    pid,
                    name: p.comm.clone(),
                    key: comm_l,
                    wakeups_per_s: (wakeups_per_s * 10.0).round() / 10.0,
                    cpu_pct: p.cpu_pct,
                    mapped: mapped.contains(&pid),
                });
            }
        }
    }

    high_wakeup.truncate(20);
    let mut ignore_vec: Vec<String> = ignores.into_iter().collect();
    ignore_vec.sort();

    ProcessScan {
        stuck_gpu,
        orphans,
        high_wakeup,
        is_laptop,
        ignore_list: ignore_vec,
        active_wineprefixes: active_prefixes.len(),
    }
}

pub fn scan() -> ProcessScan {
    scan_with(None, None, None, None, None, 200)
}

/// Send `SIGTERM` ONLY to a strictly eligible stuck/orphan PID (never `SIGKILL`, never protected/tray/active).
pub fn close_cleanly(
    pid: i32,
    mapped_pids_opt: Option<&HashSet<i32>>,
    tray_pids_opt: Option<&HashSet<i32>>,
) -> ActionResult {
    if !safety::may_signal_pid(pid) {
        return ActionResult {
            ok: false,
            refused: true,
            message: safety::gate(false)
                .unwrap_or_else(|| "Refused in agent/test session.".into()),
        };
    }
    let res = scan_with(mapped_pids_opt, tray_pids_opt, None, None, None, 200);
    let item = res
        .stuck_gpu
        .into_iter()
        .chain(res.orphans.into_iter())
        .find(|x| x.pid == pid);
    let Some(item) = item else {
        return ActionResult {
            ok: false,
            refused: true,
            message: format!(
                "PID {pid} failed safety gates (mapped window, tray, active CPU, protected, or ignored)."
            ),
        };
    };
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return ActionResult {
            ok: false,
            refused: false,
            message: format!("Failed to send SIGTERM: {err}"),
        };
    }
    let mut rec = Map::new();
    rec.insert("action".into(), json!("close_cleanly"));
    rec.insert("signal".into(), json!("SIGTERM"));
    rec.insert("pid".into(), json!(pid));
    rec.insert("app".into(), json!(item.name));
    rec.insert("reasons".into(), json!(item.reasons));
    settings::append_history(rec);
    ActionResult {
        ok: true,
        refused: false,
        message: format!("Sent clean SIGTERM to {} (pid {pid}).", item.name),
    }
}
