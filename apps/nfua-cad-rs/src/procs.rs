//! Process inspection, protected-process classification, game group discovery
//! (Steam / Proton / Wine / gamescope), hidden-game scanning (`R25`), `/proc` hints,
//! and verified PID-starttime-checked termination.
//!
//! Pure `/proc` + `libc` (no X11): supports `NFUA_CAD_PROC` for fake-`/proc` tests.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::paths;
use nfua_common_rs::protected::{self, Protection};

/// Non-critical desktop session helpers (allowed only after explicit confirmation),
/// matching `nfua_cad/procs.py` `SESSION_PARTS`.
pub const SESSION_PARTS: &[&str] = &[
    "xfsettingsd",
    "xfconfd",
    "xfce4-panel",
    "wrapper-2.0",
    "xfdesktop",
    "xfce4-notifyd",
    "xfce4-power-man",
    "xfce4-screensav",
    "light-locker",
    "xiccd",
    "xfce-polkit",
    "polkit-gnome-au",
    "dbus-broker-lau",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "gvfsd",
    "gvfsd-fuse",
    "gvfsd-trash",
    "gvfsd-metadata",
    "at-spi-bus-laun",
    "at-spi2-registr",
    "xdg-desktop-por",
    "xdg-document-po",
    "xdg-permission-",
    "gnome-keyring-d",
    "ssh-agent",
    "gpg-agent",
    "dconf-service",
    "tumblerd",
    "ibus-daemon",
    "xsettingsd",
    "upowerd",
    "udisksd",
    "colord",
];

const STEAM_NAMES: &[&str] = &[
    "steam",
    "steam.sh",
    "steamwebhelper",
    "steam-runtime-l",
    "srt-logger",
    "steamerrorrepor",
];

const GAME_ROOT_NAMES: &[&str] = &[
    "reaper",
    "pressure-vessel",
    "pv-adverb",
    "pressure-vessel-",
    "gamescope",
    "gamescope-wl",
];

const GAME_WRAPPER_NAMES: &[&str] = &[
    "reaper",
    "pressure-vessel",
    "pv-adverb",
    "pressure-vessel-",
    "gamescope",
    "gamescope-wl",
    "proton",
    "wine",
    "wine64",
    "wine-preloader",
    "wine64-preloade",
    "wine64-preloader",
    "bwrap",
    "srt-bwrap",
    "steam-launch-wr",
    "steam-launch-wrapper",
    "bash",
    "sh",
    "python3",
    "python",
];

const APPID_ENV_KEYS: &[&str] = &[
    "STEAM_GAME",
    "SteamAppId",
    "SteamGameId",
    "STEAM_COMPAT_APP_ID",
];

const WINE_HELPERS: &[&str] = &[
    "wineserver",
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "explorer.exe",
    "rpcss.exe",
    "svchost.exe",
    "tabtip.exe",
    "conhost.exe",
    "start.exe",
    "steam.exe",
    "winedbg.exe",
    "wineboot.exe",
    "rundll32.exe",
    "mscorsvw.exe",
];

#[derive(Debug, Clone)]
pub struct ProcStat {
    pub comm: String,
    pub state: String,
    pub ppid: u32,
    pub cpu: u64,
    pub start: u64,
    pub flags: u64,
}

#[derive(Debug, Clone)]
pub struct ProcDesc {
    pub comm: String,
    pub state: String,
}

#[derive(Debug, Clone)]
pub struct HiddenGame {
    pub pid: u32,
    pub pid_start: u64,
    pub root: Option<u32>,
    pub members: Vec<u32>,
    pub starts: HashMap<u32, u64>,
    pub appid: String,
    pub app: String,
    pub title: String,
    pub comm: String,
    pub state: String,
    pub exe_name: String,
    pub hint: String,
    pub protection: Protection,
}

#[derive(Debug, Clone)]
pub struct TerminateResult {
    pub refused: bool,
}

pub fn proc_root() -> PathBuf {
    if let Ok(p) = env::var("NFUA_CAD_PROC") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("/proc")
}

pub fn protected_file_path() -> String {
    if env::var("NFUA_CAD_TEST").as_deref() == Ok("1") {
        if let Ok(p) = env::var("NFUA_CAD_PROTECTED_FILE") {
            if !p.is_empty() {
                return p;
            }
        }
    }
    "/usr/share/nfua/protected.txt".to_string()
}

fn read_proc_string(root: &Path, pid: u32, rel: &str) -> Option<String> {
    fs::read_to_string(root.join(pid.to_string()).join(rel)).ok()
}

fn read_proc_bytes(root: &Path, pid: u32, rel: &str) -> Option<Vec<u8>> {
    fs::read(root.join(pid.to_string()).join(rel)).ok()
}

pub fn stat_in(root: &Path, pid: u32) -> Option<ProcStat> {
    let s = read_proc_string(root, pid, "stat")?;
    let l = s.find('(')?;
    let r = s.rfind(')')?;
    if r <= l || r + 2 > s.len() {
        return None;
    }
    let comm = s[l + 1..r].to_string();
    let rest: Vec<&str> = s[r + 2..].split_whitespace().collect();
    let state = (*rest.first()?).to_string();
    let ppid = rest.get(1)?.parse::<u32>().ok()?;
    let flags = rest.get(6)?.parse::<u64>().ok()?;
    let utime = rest.get(11)?.parse::<u64>().ok()?;
    let stime = rest.get(12)?.parse::<u64>().ok()?;
    let start = rest.get(19)?.parse::<u64>().ok()?;
    Some(ProcStat {
        comm,
        state,
        ppid,
        cpu: utime.saturating_add(stime),
        start,
        flags,
    })
}

pub fn cmdline_in(root: &Path, pid: u32) -> Vec<String> {
    let Some(bytes) = read_proc_bytes(root, pid, "cmdline") else {
        return Vec::new();
    };
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

pub fn environ_in(root: &Path, pid: u32) -> HashMap<String, String> {
    let Some(bytes) = read_proc_bytes(root, pid, "environ") else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for item in bytes.split(|&b| b == 0) {
        if let Some(pos) = item.iter().position(|&b| b == b'=') {
            let k = String::from_utf8_lossy(&item[..pos]).into_owned();
            let v = String::from_utf8_lossy(&item[pos + 1..]).into_owned();
            out.insert(k, v);
        }
    }
    out
}

pub fn pids_in(root: &Path) -> Vec<u32> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        if let Some(name) = ent.file_name().to_str() {
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(p) = name.parse::<u32>() {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn basename_str(s: &str) -> &str {
    Path::new(s)
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or(s)
}

fn normalize_path_str(p: &str) -> String {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() && p.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn names_of(st: Option<&ProcStat>, argv: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Some(s) = st {
        if !s.comm.is_empty() {
            out.insert(s.comm.clone());
        }
    }
    if let Some(a0) = argv.first() {
        let base0 = basename_str(a0);
        if !base0.is_empty() {
            out.insert(base0.to_string());
        }
        if base0.starts_with("python") && argv.len() > 1 {
            if let Some(script) = argv.iter().skip(1).find(|a| !a.starts_with('-')) {
                let sbase = basename_str(script);
                if !sbase.is_empty() {
                    out.insert(sbase.to_string());
                }
                let p = Path::new(script);
                if let Some(parent_name) = p
                    .parent()
                    .and_then(|d| d.file_name())
                    .and_then(|n| n.to_str())
                {
                    out.insert(parent_name.to_string());
                }
            }
        }
    }
    out
}

fn read_extra_protected_names() -> Vec<String> {
    let mut names = Vec::new();
    let p = protected_file_path();
    if let Ok(txt) = fs::read_to_string(&p) {
        for line in txt.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            if !trimmed.is_empty() {
                names.push(trimmed.to_string());
            }
        }
    }
    names
}

pub fn is_kernel_stat(pid: u32, st: &ProcStat) -> bool {
    st.ppid == 2 || pid == 2 || (st.flags & 0x0020_0000) != 0
}

pub fn is_nfua_app(st: Option<&ProcStat>, argv: &[String]) -> bool {
    names_of(st, argv).iter().any(|n| n.starts_with("nfua-"))
}

pub fn is_steam_client(st: Option<&ProcStat>, argv: &[String]) -> bool {
    let Some(s) = st else {
        return false;
    };
    if STEAM_NAMES.contains(&s.comm.as_str()) {
        return true;
    }
    if let Some(a0) = argv.first() {
        let b0 = basename_str(a0);
        if STEAM_NAMES.contains(&b0) {
            return true;
        }
        if matches!(b0, "sh" | "bash") && argv.len() > 1 {
            if let Some(a) = argv.iter().skip(1).find(|a| !a.starts_with('-')) {
                if STEAM_NAMES.contains(&basename_str(a)) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn protection_in(root: &Path, pid: u32) -> Protection {
    if pid <= 1 || pid == std::process::id() {
        return Protection::Critical;
    }
    let Some(st) = stat_in(root, pid) else {
        return Protection::None;
    };
    if is_kernel_stat(pid, &st) {
        return Protection::Critical;
    }
    let argv = cmdline_in(root, pid);
    let base = protected::classify_by_names(pid, &st.comm, &argv);
    if base == Protection::Critical {
        return Protection::Critical;
    }
    let names = names_of(Some(&st), &argv);
    // Check optional protected.txt entries (including NFUA_CAD_PROTECTED_FILE in tests)
    for entry in read_extra_protected_names() {
        let short15: String = entry.chars().take(15).collect();
        if names.contains(&entry) || names.contains(&short15) {
            return Protection::Critical;
        }
    }
    if base == Protection::Session {
        return Protection::Session;
    }
    for &sp in SESSION_PARTS {
        if names.contains(sp) {
            return Protection::Session;
        }
    }
    Protection::None
}

pub fn protection(pid: u32) -> Protection {
    protection_in(&proc_root(), pid)
}

pub fn describe_in(root: &Path, pid: u32) -> ProcDesc {
    let st = stat_in(root, pid);
    let comm = st.as_ref().map(|s| s.comm.clone()).unwrap_or_default();
    let state = st.as_ref().map(|s| s.state.clone()).unwrap_or_default();
    ProcDesc { comm, state }
}

pub fn describe(pid: u32) -> ProcDesc {
    describe_in(&proc_root(), pid)
}

// ---------------------------------------------------------------------------
// Proton / Wine / gamescope groups
// ---------------------------------------------------------------------------

fn valid_appid(val: &str) -> Option<String> {
    let s = val.trim();
    if !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u64>().ok().is_some_and(|n| n > 0)
    {
        return Some(s.to_string());
    }
    None
}

fn appid_from_argv(argv: &[String]) -> Option<String> {
    for a in argv {
        // `get` instead of `[..6]`: argv of foreign processes may hold multibyte text, and
        // slicing inside a UTF-8 char would panic the whole emergency screen.
        if a.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("appid=")) {
            if let Some(v) = valid_appid(&a[6..]) {
                return Some(v);
            }
        }
    }
    None
}

fn is_game_reaper(st: &ProcStat, argv: &[String]) -> bool {
    let b0 = argv.first().map(|a| basename_str(a)).unwrap_or("");
    if st.comm != "reaper" && b0 != "reaper" {
        return false;
    }
    appid_from_argv(argv).is_some() || argv.iter().any(|a| a.contains("SteamLaunch"))
}

fn is_gamescope(st: &ProcStat, argv: &[String]) -> bool {
    let b0 = argv.first().map(|a| basename_str(a)).unwrap_or("");
    matches!(st.comm.as_str(), "gamescope" | "gamescope-wl")
        || matches!(b0, "gamescope" | "gamescope-wl")
}

pub fn appid_of_parts(argv: &[String], env: &HashMap<String, String>) -> String {
    if let Some(v) = appid_from_argv(argv) {
        return v;
    }
    for &k in APPID_ENV_KEYS {
        if let Some(raw) = env.get(k) {
            if let Some(v) = valid_appid(raw) {
                return v;
            }
        }
    }
    if let Some(cdp) = env.get("STEAM_COMPAT_DATA_PATH") {
        let norm = normalize_path_str(cdp);
        let base = basename_str(&norm);
        if let Some(v) = valid_appid(base) {
            return v;
        }
    }
    String::new()
}

pub fn appid_of_in(root: &Path, pid: u32) -> String {
    let argv = cmdline_in(root, pid);
    let env = environ_in(root, pid);
    appid_of_parts(&argv, &env)
}

pub fn appid_of(pid: u32) -> String {
    appid_of_in(&proc_root(), pid)
}

pub fn exe_name_parts(st: Option<&ProcStat>, argv: &[String]) -> String {
    if let Some(a0) = argv.first() {
        if a0.contains('\\') || a0.to_ascii_lowercase().ends_with(".exe") {
            let replaced = a0.replace('\\', "/");
            let trimmed = replaced.trim_end_matches('/');
            if let Some(last) = trimmed.rsplit('/').next() {
                if !last.is_empty() {
                    return last.to_string();
                }
            }
        }
    }
    if let Some(s) = st {
        if s.comm.to_ascii_lowercase().ends_with(".exe") {
            return s.comm.clone();
        }
    }
    String::new()
}

pub fn exe_name_in(root: &Path, pid: u32) -> String {
    let argv = cmdline_in(root, pid);
    let st = stat_in(root, pid);
    exe_name_parts(st.as_ref(), &argv)
}

pub fn exe_name(pid: u32) -> String {
    exe_name_in(&proc_root(), pid)
}

pub fn prefix_of_env(env: &HashMap<String, String>) -> String {
    if let Some(p) = env.get("WINEPREFIX") {
        if !p.is_empty() {
            return normalize_path_str(p);
        }
    }
    if let Some(cdp) = env.get("STEAM_COMPAT_DATA_PATH") {
        if !cdp.is_empty() {
            let norm = normalize_path_str(cdp);
            return format!("{norm}/pfx");
        }
    }
    String::new()
}

pub fn prefix_of_in(root: &Path, pid: u32) -> String {
    prefix_of_env(&environ_in(root, pid))
}

fn children_map_from(
    all_pids: &[u32],
    stats: &HashMap<u32, ProcStat>,
) -> HashMap<u32, Vec<u32>> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for &p in all_pids {
        if let Some(st) = stats.get(&p) {
            kids.entry(st.ppid).or_default().push(p);
        }
    }
    kids
}

fn children_map_in(root: &Path, all_pids: &[u32]) -> HashMap<u32, Vec<u32>> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for &p in all_pids {
        if let Some(st) = stat_in(root, p) {
            kids.entry(st.ppid).or_default().push(p);
        }
    }
    kids
}

fn descendants(pid: u32, kids: &HashMap<u32, Vec<u32>>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut todo = vec![pid];
    seen.insert(pid);
    while let Some(p) = todo.pop() {
        if let Some(ch) = kids.get(&p) {
            for &c in ch {
                if seen.insert(c) {
                    out.push(c);
                    todo.push(c);
                }
            }
        }
    }
    out
}

fn game_root_cached(
    pid: u32,
    stats: &HashMap<u32, ProcStat>,
    argvs: &HashMap<u32, Vec<String>>,
) -> Option<u32> {
    let mut p = pid;
    let mut best = None;
    for _ in 0..64 {
        if p <= 1 {
            break;
        }
        let Some(st) = stats.get(&p) else {
            break;
        };
        let empty = Vec::new();
        let argv = argvs.get(&p).unwrap_or(&empty);
        if is_steam_client(Some(st), argv) {
            break;
        }
        if is_game_reaper(st, argv)
            || is_gamescope(st, argv)
            || (GAME_ROOT_NAMES.contains(&st.comm.as_str()) && st.comm != "reaper")
        {
            best = Some(p);
        }
        p = st.ppid;
    }
    best
}

pub fn game_root_in(root: &Path, pid: u32) -> Option<u32> {
    let mut p = pid;
    let mut best = None;
    for _ in 0..64 {
        if p <= 1 {
            break;
        }
        let Some(st) = stat_in(root, p) else {
            break;
        };
        let argv = cmdline_in(root, p);
        if is_steam_client(Some(&st), &argv) {
            break;
        }
        if is_game_reaper(&st, &argv)
            || is_gamescope(&st, &argv)
            || (GAME_ROOT_NAMES.contains(&st.comm.as_str()) && st.comm != "reaper")
        {
            best = Some(p);
        }
        p = st.ppid;
    }
    best
}

fn group_display_matches(
    root_pid: Option<u32>,
    members: &[u32],
    envs: &HashMap<u32, HashMap<String, String>>,
    display: Option<&str>,
) -> bool {
    let Some(disp) = display else {
        return true;
    };
    if disp.is_empty() {
        return true;
    }
    let want = disp.split('.').next().unwrap_or(disp);
    if let Some(r) = root_pid {
        if let Some(env) = envs.get(&r) {
            if let Some(rd) = env.get("DISPLAY") {
                if !rd.is_empty() {
                    return rd.split('.').next().unwrap_or(rd) == want;
                }
            }
        }
    }
    let mut seen_disp = Vec::new();
    for &m in members {
        if let Some(env) = envs.get(&m) {
            if let Some(d) = env.get("DISPLAY") {
                if !d.is_empty() {
                    seen_disp.push(d.as_str());
                }
            }
        }
    }
    if seen_disp.is_empty() {
        return true;
    }
    seen_disp
        .iter()
        .any(|d| d.split('.').next().unwrap_or(d) == want)
}

pub fn game_group_in(root: &Path, pid: u32) -> (Option<u32>, Vec<u32>) {
    if pid == 0 {
        return (None, Vec::new());
    }
    let st0 = stat_in(root, pid);
    let argv0 = cmdline_in(root, pid);
    if is_steam_client(st0.as_ref(), &argv0)
        || is_nfua_app(st0.as_ref(), &argv0)
        || matches!(
            protection_in(root, pid),
            Protection::Critical | Protection::Session
        )
    {
        return (None, Vec::new());
    }
    let env0 = environ_in(root, pid);
    let prefix = prefix_of_env(&env0);
    let mut groot = game_root_in(root, pid);
    let mut appid = appid_of_parts(&argv0, &env0);
    if appid.is_empty() {
        if let Some(r) = groot {
            appid = appid_of_in(root, r);
        }
    }
    if groot.is_none() && prefix.is_empty() && appid.is_empty() {
        return (None, Vec::new());
    }

    let all_pids = pids_in(root);
    let kids = children_map_in(root, &all_pids);
    let mut group: BTreeSet<u32> = BTreeSet::new();
    if let Some(r) = groot {
        for c in descendants(r, &kids) {
            group.insert(c);
        }
        group.insert(r);
    }
    group.insert(pid);

    let mut prefixes: HashSet<String> = HashSet::new();
    let mut appids: HashSet<String> = HashSet::new();
    if !prefix.is_empty() {
        prefixes.insert(prefix);
    }
    if !appid.is_empty() {
        appids.insert(appid);
    }
    let snapshot_group: Vec<u32> = group.iter().copied().collect();
    for p in snapshot_group {
        let e = environ_in(root, p);
        let pp = prefix_of_env(&e);
        if !pp.is_empty() {
            prefixes.insert(pp);
        }
        let a = cmdline_in(root, p);
        let aid = appid_of_parts(&a, &e);
        if !aid.is_empty() {
            appids.insert(aid);
        }
    }

    if !prefixes.is_empty() || !appids.is_empty() {
        for &p in &all_pids {
            if group.contains(&p) {
                continue;
            }
            let Some(st) = stat_in(root, p) else {
                continue;
            };
            if matches!(st.state.as_str(), "Z" | "X") {
                continue;
            }
            let argv = cmdline_in(root, p);
            if is_steam_client(Some(&st), &argv)
                || is_nfua_app(Some(&st), &argv)
                || protection_in(root, p) == Protection::Session
            {
                continue;
            }
            let e = environ_in(root, p);
            let pp = prefix_of_env(&e);
            let aid = appid_of_parts(&argv, &e);
            if (!pp.is_empty() && prefixes.contains(&pp))
                || (!aid.is_empty() && appids.contains(&aid))
            {
                group.insert(p);
                if groot.is_none() {
                    if let Some(r2) = game_root_in(root, p) {
                        groot = Some(r2);
                        group.insert(r2);
                        for c in descendants(r2, &kids) {
                            group.insert(c);
                        }
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for p in group {
        let Some(st) = stat_in(root, p) else {
            continue;
        };
        if matches!(st.state.as_str(), "Z" | "X") {
            continue;
        }
        let argv = cmdline_in(root, p);
        if is_steam_client(Some(&st), &argv)
            || is_nfua_app(Some(&st), &argv)
            || protection_in(root, p) == Protection::Session
        {
            continue;
        }
        // Protected members stay in the list: shown in Confirm ("Not ended (protected)"), never signalled
        out.push(p);
    }
    (groot, out)
}

pub fn game_group(pid: u32) -> (Option<u32>, Vec<u32>) {
    game_group_in(&proc_root(), pid)
}

/// Beta 1.3 `R25`: Scan `/proc` for live game process groups (`reaper AppId=...`,
/// `STEAM_GAME` / `SteamAppId` env, Wine/Proton game `.exe` trees, `gamescope` sessions)
/// that have NO mapped/considered X11 window.
pub fn hidden_games_in(
    root: &Path,
    mapped_pids: &HashSet<u32>,
    display: Option<&str>,
) -> Vec<HiddenGame> {
    let own = std::process::id();
    let mut all_pids = pids_in(root);
    all_pids.sort_unstable();

    let mut stats: HashMap<u32, ProcStat> = HashMap::new();
    let mut argvs: HashMap<u32, Vec<String>> = HashMap::new();
    let mut envs: HashMap<u32, HashMap<String, String>> = HashMap::new();

    for &p in &all_pids {
        if p <= 1 || p == own {
            continue;
        }
        let Some(st) = stat_in(root, p) else {
            continue;
        };
        if matches!(st.state.as_str(), "Z" | "X") || is_kernel_stat(p, &st) {
            continue;
        }
        let argv = cmdline_in(root, p);
        let env = environ_in(root, p);
        stats.insert(p, st);
        argvs.insert(p, argv);
        envs.insert(p, env);
    }

    let mut live_pids: Vec<u32> = stats.keys().copied().collect();
    live_pids.sort_unstable();
    let kids = children_map_from(&live_pids, &stats);

    let mut prot_cache: HashMap<u32, Protection> = HashMap::new();
    let mut get_prot = |p: u32| -> Protection {
        *prot_cache
            .entry(p)
            .or_insert_with(|| protection_in(root, p))
    };

    let empty_vec = Vec::new();
    let empty_map = HashMap::new();

    // 1. Identify game seeds
    let mut seeds = Vec::new();
    for &p in &live_pids {
        let prot = get_prot(p);
        if matches!(prot, Protection::Critical | Protection::Session) {
            continue;
        }
        let Some(st) = stats.get(&p) else {
            continue;
        };
        let argv = argvs.get(&p).unwrap_or(&empty_vec);
        let env = envs.get(&p).unwrap_or(&empty_map);
        if is_steam_client(Some(st), argv) || is_nfua_app(Some(st), argv) {
            continue;
        }
        if is_game_reaper(st, argv) || is_gamescope(st, argv) {
            seeds.push(p);
            continue;
        }
        if !appid_of_parts(argv, env).is_empty() {
            seeds.push(p);
            continue;
        }
        if !prefix_of_env(env).is_empty() {
            let exe = exe_name_parts(Some(st), argv);
            if !exe.is_empty() && !WINE_HELPERS.contains(&exe.to_ascii_lowercase().as_str()) {
                seeds.push(p);
            }
        }
    }

    if seeds.is_empty() {
        return Vec::new();
    }

    // Precompute prefix and appid maps for fast grouping
    let mut by_prefix: HashMap<String, Vec<u32>> = HashMap::new();
    let mut by_appid: HashMap<String, Vec<u32>> = HashMap::new();
    for &p in &live_pids {
        let Some(st) = stats.get(&p) else {
            continue;
        };
        let argv = argvs.get(&p).unwrap_or(&empty_vec);
        let env = envs.get(&p).unwrap_or(&empty_map);
        if is_steam_client(Some(st), argv) || is_nfua_app(Some(st), argv) {
            continue;
        }
        let pp = prefix_of_env(env);
        if !pp.is_empty() {
            by_prefix.entry(pp).or_default().push(p);
        }
        let aid = appid_of_parts(argv, env);
        if !aid.is_empty() {
            by_appid.entry(aid).or_default().push(p);
        }
    }

    // 2. Merge connected seeds into distinct game groups
    let mut assigned: HashSet<u32> = HashSet::new();
    let mut results: Vec<HiddenGame> = Vec::new();

    for seed in seeds {
        if assigned.contains(&seed) {
            continue;
        }
        let mut group: BTreeSet<u32> = BTreeSet::new();
        let mut roots: BTreeSet<u32> = BTreeSet::new();
        let mut todo = vec![seed];
        let mut seen_prefixes: HashSet<String> = HashSet::new();
        let mut seen_appids: HashSet<String> = HashSet::new();

        while let Some(cur) = todo.pop() {
            if group.contains(&cur) || !stats.contains_key(&cur) {
                continue;
            }
            let Some(st) = stats.get(&cur) else {
                continue;
            };
            let argv = argvs.get(&cur).unwrap_or(&empty_vec);
            let env = envs.get(&cur).unwrap_or(&empty_map);
            if is_steam_client(Some(st), argv) || is_nfua_app(Some(st), argv) {
                continue;
            }
            group.insert(cur);

            if let Some(r) = game_root_cached(cur, &stats, &argvs) {
                if let Some(rst) = stats.get(&r) {
                    let rargv = argvs.get(&r).unwrap_or(&empty_vec);
                    let rprot = get_prot(r);
                    let excluded = matches!(rprot, Protection::Critical | Protection::Session)
                        || is_steam_client(Some(rst), rargv)
                        || is_nfua_app(Some(rst), rargv);
                    if !excluded {
                        roots.insert(r);
                        if !group.contains(&r) {
                            todo.push(r);
                        }
                        for c in descendants(r, &kids) {
                            if !group.contains(&c) && stats.contains_key(&c) {
                                todo.push(c);
                            }
                        }
                    }
                }
            }

            let pp = prefix_of_env(env);
            if !pp.is_empty() && seen_prefixes.insert(pp.clone()) {
                if let Some(peers) = by_prefix.get(&pp) {
                    for &q in peers {
                        if !group.contains(&q) {
                            todo.push(q);
                        }
                    }
                }
            }
            let aid = appid_of_parts(argv, env);
            if !aid.is_empty() && seen_appids.insert(aid.clone()) {
                if let Some(peers) = by_appid.get(&aid) {
                    for &q in peers {
                        if !group.contains(&q) {
                            todo.push(q);
                        }
                    }
                }
            }
        }

        let mut members: Vec<u32> = Vec::new();
        for &q in &group {
            assigned.insert(q);
            if stats.contains_key(&q)
                && !matches!(get_prot(q), Protection::Critical | Protection::Session)
            {
                members.push(q);
            }
        }
        if members.is_empty() {
            continue;
        }
        // If any member already has a mapped/considered X11 window, this game is NOT hidden
        if members.iter().any(|m| mapped_pids.contains(m)) {
            continue;
        }

        // Pick outermost game root (reaper preferred over gamescope/pv-adverb)
        let mut valid_roots: Vec<u32> = roots
            .into_iter()
            .filter(|r| members.contains(r))
            .collect();
        valid_roots.sort_by_key(|&r| {
            let tier = match stats.get(&r) {
                Some(st) => {
                    let argv = argvs.get(&r).unwrap_or(&empty_vec);
                    if is_game_reaper(st, argv) {
                        0
                    } else if is_gamescope(st, argv) {
                        1
                    } else {
                        2
                    }
                }
                None => 3,
            };
            (tier, r)
        });
        let chosen_root = valid_roots.first().copied();

        if !group_display_matches(chosen_root, &members, &envs, display) {
            continue;
        }

        let lead_rank = |q: u32| -> (u8, u32) {
            let Some(st) = stats.get(&q) else {
                return (5, q);
            };
            let argv = argvs.get(&q).unwrap_or(&empty_vec);
            let exe = exe_name_parts(Some(st), argv);
            if !exe.is_empty() && !WINE_HELPERS.contains(&exe.to_ascii_lowercase().as_str()) {
                return (0, q);
            }
            let comm = st.comm.as_str();
            let b0 = argv.first().map(|a| basename_str(a)).unwrap_or(comm);
            if exe.is_empty()
                && !GAME_WRAPPER_NAMES.contains(&comm)
                && !GAME_WRAPPER_NAMES.contains(&b0)
                && comm != "wineserver"
            {
                return (1, q);
            }
            if is_gamescope(st, argv) {
                return (2, q);
            }
            if is_game_reaper(st, argv) {
                return (3, q);
            }
            (4, q)
        };

        let Some(&lead) = members.iter().min_by_key(|&&q| lead_rank(q)) else {
            continue;
        };
        let tier = lead_rank(lead).0;

        // Find AppId (prefer root, then lead, then any member)
        let mut appid = String::new();
        let mut search_order = Vec::with_capacity(members.len() + 2);
        if let Some(r) = chosen_root {
            search_order.push(r);
        }
        search_order.push(lead);
        search_order.extend_from_slice(&members);
        for q in search_order {
            if stats.contains_key(&q) {
                let argv = argvs.get(&q).unwrap_or(&empty_vec);
                let env = envs.get(&q).unwrap_or(&empty_map);
                let aid = appid_of_parts(argv, env);
                if !aid.is_empty() {
                    appid = aid;
                    break;
                }
            }
        }

        let Some(lead_st) = stats.get(&lead) else {
            continue;
        };
        let lead_argv = argvs.get(&lead).unwrap_or(&empty_vec);
        let exe = exe_name_parts(Some(lead_st), lead_argv);
        let comm = lead_st.comm.clone();
        let app = if !exe.is_empty() {
            exe.clone()
        } else if is_gamescope(lead_st, lead_argv) {
            "gamescope".to_string()
        } else if is_game_reaper(lead_st, lead_argv) {
            "reaper".to_string()
        } else if !comm.is_empty() {
            comm.clone()
        } else {
            format!("process {lead}")
        };

        let title = if matches!(tier, 0..=2) {
            if !appid.is_empty() {
                format!("{app} (AppId {appid})")
            } else {
                app.clone()
            }
        } else if !appid.is_empty() {
            format!("Game (AppId {appid})")
        } else {
            app.clone()
        };

        let mut starts = HashMap::new();
        for &q in &members {
            if let Some(qst) = stats.get(&q) {
                starts.insert(q, qst.start);
            }
        }
        let prot_lead = get_prot(lead);

        results.push(HiddenGame {
            pid: lead,
            pid_start: lead_st.start,
            root: chosen_root,
            members,
            starts,
            appid,
            app,
            title,
            comm,
            state: lead_st.state.clone(),
            exe_name: exe,
            hint: hint_in(root, lead, None, 0.0),
            protection: prot_lead,
        });
    }

    results.sort_by_key(|g| (if g.appid.is_empty() { 1u8 } else { 0u8 }, g.pid));
    results
}

pub fn hidden_games(mapped_pids: &HashSet<u32>, display: Option<&str>) -> Vec<HiddenGame> {
    hidden_games_in(&proc_root(), mapped_pids, display)
}

pub fn is_ancestor_in(root: &Path, anc: u32, pid: u32) -> bool {
    let mut p = pid;
    for _ in 0..64 {
        if p <= 1 {
            return false;
        }
        let Some(st) = stat_in(root, p) else {
            return false;
        };
        if st.ppid == anc {
            return true;
        }
        p = st.ppid;
    }
    false
}

pub fn resolve_in(root: &Path, xres_pid: u32, claimed: u32) -> (u32, u32) {
    let claimed_ok = signal_pid(claimed).is_some();
    if xres_pid == 0 {
        let p = if claimed_ok && alive_in(root, claimed) {
            claimed
        } else {
            0
        };
        return (p, 0);
    }
    if claimed_ok
        && claimed != xres_pid
        && alive_in(root, claimed)
        && is_ancestor_in(root, xres_pid, claimed)
    {
        return (claimed, xres_pid);
    }
    (xres_pid, xres_pid)
}

pub fn resolve(xres_pid: u32, claimed: u32) -> (u32, u32) {
    resolve_in(&proc_root(), xres_pid, claimed)
}

pub fn wine_helpers_in(root: &Path, pid: u32, also_ending: &[u32]) -> Vec<u32> {
    let prefix = prefix_of_in(root, pid);
    if prefix.is_empty() {
        return Vec::new();
    }
    let mut ending: HashSet<u32> = also_ending.iter().copied().collect();
    ending.insert(pid);
    let mut helpers = Vec::new();
    for p in pids_in(root) {
        if ending.contains(&p) || !alive_in(root, p) || prefix_of_in(root, p) != prefix {
            continue;
        }
        let exe = exe_name_in(root, p).to_ascii_lowercase();
        let st = stat_in(root, p);
        let comm = st.as_ref().map(|s| s.comm.as_str()).unwrap_or("");
        if WINE_HELPERS.contains(&exe.as_str()) || comm == "wineserver" {
            if protection_in(root, p) != Protection::Critical {
                helpers.push(p);
            }
        } else if !exe.is_empty() {
            // Another Wine program still uses the prefix
            return Vec::new();
        }
    }
    helpers.sort_by_key(|&p| {
        let is_ws = stat_in(root, p)
            .map(|s| s.comm == "wineserver")
            .unwrap_or(false);
        (is_ws, p)
    });
    helpers
}

pub fn wine_helpers(pid: u32, also_ending: &[u32]) -> Vec<u32> {
    wine_helpers_in(&proc_root(), pid, also_ending)
}

// ---------------------------------------------------------------------------
// Hints (/proc/<pid>/task/*/stat)
// ---------------------------------------------------------------------------

pub fn cpu_ticks_in(root: &Path, pid: u32) -> Option<u64> {
    stat_in(root, pid).map(|s| s.cpu)
}

pub fn cpu_ticks(pid: u32) -> Option<u64> {
    cpu_ticks_in(&proc_root(), pid)
}

pub fn hint_in(root: &Path, pid: u32, before_cpu: Option<u64>, seconds: f64) -> String {
    let Some(st) = stat_in(root, pid) else {
        return "gone".to_string();
    };
    let mut states = HashSet::new();
    states.insert(st.state.clone());
    let task_dir = root.join(pid.to_string()).join("task");
    if let Ok(rd) = fs::read_dir(&task_dir) {
        for ent in rd.flatten() {
            if let Ok(s) = fs::read_to_string(ent.path().join("stat")) {
                if let Some(r) = s.rfind(')') {
                    if let Some(ch) = s[r + 1..].trim_start().chars().next() {
                        states.insert(ch.to_string());
                    }
                }
            }
        }
    }
    if states.contains("D") {
        return "waiting for the disk".to_string();
    }
    if matches!(st.state.as_str(), "T" | "t") {
        return "stopped".to_string();
    }
    if let Some(before) = before_cpu {
        if seconds > 0.0 && st.cpu >= before {
            let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            let tps = if ticks > 0 { ticks as f64 } else { 100.0 };
            if ((st.cpu - before) as f64) / tps / seconds >= 0.95 {
                return "busy".to_string();
            }
        }
    }
    String::new()
}

pub fn hint(pid: u32, before_cpu: Option<u64>, seconds: f64) -> String {
    hint_in(&proc_root(), pid, before_cpu, seconds)
}

// ---------------------------------------------------------------------------
// Safe verified process signaling & termination
// ---------------------------------------------------------------------------

pub fn pid_start_in(root: &Path, pid: u32) -> Option<u64> {
    let st = stat_in(root, pid)?;
    if matches!(st.state.as_str(), "Z" | "X") {
        None
    } else {
        Some(st.start)
    }
}

pub fn pid_start(pid: u32) -> Option<u64> {
    pid_start_in(&proc_root(), pid)
}

pub fn alive_in(root: &Path, pid: u32) -> bool {
    stat_in(root, pid).is_some_and(|st| !matches!(st.state.as_str(), "Z" | "X"))
}

pub fn same_process_in(root: &Path, pid: u32, expected_start: Option<u64>) -> bool {
    let Some(st) = stat_in(root, pid) else {
        return false;
    };
    if matches!(st.state.as_str(), "Z" | "X") {
        return false;
    }
    expected_start.is_none_or(|exp| st.start == exp)
}

pub fn same_process(pid: u32, expected_start: Option<u64>) -> bool {
    same_process_in(&proc_root(), pid, expected_start)
}

pub fn snapshot_identities_in(root: &Path, list: &[u32]) -> HashMap<u32, u64> {
    let mut out = HashMap::new();
    for &p in list {
        if let Some(s) = pid_start_in(root, p) {
            out.insert(p, s);
        }
    }
    out
}

pub fn snapshot_identities(list: &[u32]) -> HashMap<u32, u64> {
    snapshot_identities_in(&proc_root(), list)
}

/// True when running inside an automation session (`NFUA_AUTOMATION`, agent-session env prefixes,
/// see `agent_gate`).
/// Never signal processes or trigger destructive host actions when active.
pub fn automation_blocked() -> bool {
    if paths::in_automation() {
        return true;
    }
    nfua_common_rs::agent_gate::current_env_is_agent()
}

pub fn automation_label() -> &'static str {
    "an automation session"
}

pub const MAX_SIGNAL_PID: u32 = 4_194_304;

/// Validate a PID before casting to `libc::pid_t` for `kill(2)`.
/// Rejects `0`, `1`, values `> i32::MAX` (which wrap negative, e.g. `-1`),
/// and values exceeding Linux's `PID_MAX_LIMIT` (`4_194_304`).
pub fn signal_pid(pid: u32) -> Option<libc::pid_t> {
    if pid <= 1 || pid > (i32::MAX as u32) || pid > MAX_SIGNAL_PID {
        return None;
    }
    libc::pid_t::try_from(pid).ok().filter(|&p| p > 1)
}

pub fn send_signal(pid: u32, sig: libc::c_int, expected_start: Option<u64>) -> bool {
    let Some(kpid) = signal_pid(pid) else {
        return false;
    };
    let Some(exp_start) = expected_start.filter(|&s| s > 0) else {
        return false;
    };
    if pid == std::process::id()
        || protection(pid) == Protection::Critical
        || automation_blocked()
    {
        return false;
    }
    if !same_process(pid, Some(exp_start)) {
        return false;
    }
    // SAFETY: `kpid` is validated by `signal_pid` (`2..=MAX_SIGNAL_PID`), not self,
    // not critical, not in automation, and verified non-zero start time matches.
    unsafe { libc::kill(kpid, sig) == 0 }
}

/// Seconds to a `Duration` that never panics: NaN / negative give zero, huge / infinite
/// values are capped at one day (`Duration::from_secs_f64` panics on both).
pub fn secs_dur(secs: f64) -> Duration {
    if secs.is_nan() || secs <= 0.0 {
        Duration::ZERO
    } else {
        Duration::try_from_secs_f64(secs.min(86_400.0)).unwrap_or(Duration::ZERO)
    }
}

pub fn wait_gone(list: &[u32], seconds: f64, starts: Option<&HashMap<u32, u64>>) -> bool {
    let root = proc_root();
    let is_up = |p: u32| -> bool {
        if let Some(map) = starts {
            if let Some(&exp) = map.get(&p) {
                return same_process_in(&root, p, Some(exp));
            }
        }
        alive_in(&root, p)
    };
    let deadline = Instant::now() + secs_dur(seconds);
    while Instant::now() < deadline {
        if !list.iter().any(|&p| is_up(p)) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    !list.iter().any(|&p| is_up(p))
}

/// Cleanly terminate a game process tree / reaper group:
/// - Refuses all signaling in an automation session.
/// - Never signals pid <= 1, protected/session processes, Steam client, or `nfua-*` apps.
/// - Verifies PID start time before every signal.
/// - Re-scans live descendants of a still-verified `root_pid`.
/// - Sends SIGTERM first, waits `grace` s, then sends SIGKILL to verified survivors and waits `wait` s.
/// - Ends game/reaper processes first, `wineserver` last.
pub fn terminate_group(
    members: &[u32],
    initial_starts: &HashMap<u32, u64>,
    root_pid: Option<u32>,
    root_start: Option<u64>,
    grace: f64,
    wait: f64,
) -> TerminateResult {
    let mut starts = initial_starts.clone();
    if let (Some(r), Some(rs)) = (root_pid, root_start) {
        starts.entry(r).or_insert(rs);
    }
    if automation_blocked() {
        return TerminateResult { refused: true };
    }

    let root = proc_root();
    let eligible = |p: u32, starts_map: &HashMap<u32, u64>| -> bool {
        if signal_pid(p).is_none() || p == std::process::id() {
            return false;
        }
        if matches!(
            protection_in(&root, p),
            Protection::Critical | Protection::Session
        ) {
            return false;
        }
        let Some(st) = stat_in(&root, p) else {
            return false;
        };
        if matches!(st.state.as_str(), "Z" | "X") || st.start == 0 {
            return false;
        }
        let argv = cmdline_in(&root, p);
        if is_steam_client(Some(&st), &argv) || is_nfua_app(Some(&st), &argv) {
            return false;
        }
        if let Some(&exp) = starts_map.get(&p) {
            if exp == 0 || st.start != exp {
                return false;
            }
        }
        true
    };

    let collect = |starts_map: &mut HashMap<u32, u64>| -> Vec<u32> {
        let mut cand: Vec<u32> = Vec::new();
        let mut seen: HashSet<u32> = HashSet::new();
        for &m in members {
            if seen.insert(m) {
                cand.push(m);
            }
        }
        if let Some(r) = root_pid {
            if eligible(r, starts_map)
                && (root_start.is_none() || same_process_in(&root, r, root_start))
            {
                let all = pids_in(&root);
                let kids = children_map_in(&root, &all);
                for c in descendants(r, &kids) {
                    if let std::collections::hash_map::Entry::Vacant(e) = starts_map.entry(c) {
                        if let Some(s) = pid_start_in(&root, c) {
                            e.insert(s);
                        }
                    }
                    if seen.insert(c) {
                        cand.push(c);
                    }
                }
            }
        }
        let mut out: Vec<u32> = Vec::new();
        for p in cand {
            if eligible(p, starts_map) {
                if let std::collections::hash_map::Entry::Vacant(e) = starts_map.entry(p) {
                    if let Some(s) = pid_start_in(&root, p) {
                        e.insert(s);
                    }
                }
                out.push(p);
            }
        }
        out.sort_by_key(|&p| {
            let is_ws = stat_in(&root, p)
                .map(|s| s.comm == "wineserver")
                .unwrap_or(false);
            (is_ws, p)
        });
        out
    };

    let targets = collect(&mut starts);
    for &p in &targets {
        if eligible(p, &starts) {
            let _ = send_signal(p, libc::SIGTERM, starts.get(&p).copied());
        }
    }
    if !targets.is_empty() && grace > 0.0 {
        wait_gone(&targets, grace, Some(&starts));
    }

    let survivors: Vec<u32> = collect(&mut starts)
        .into_iter()
        .filter(|&p| same_process_in(&root, p, starts.get(&p).copied()))
        .collect();
    for &p in &survivors {
        if eligible(p, &starts) {
            let _ = send_signal(p, libc::SIGKILL, starts.get(&p).copied());
        }
    }
    if !survivors.is_empty() && wait > 0.0 {
        wait_gone(&survivors, wait, Some(&starts));
    }

    TerminateResult { refused: false }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_fake_proc(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-proc-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn test_appid_from_argv_multibyte_never_panics() {
        // Byte 6 falls inside a 2-byte Cyrillic char: `a[..6]` used to panic here.
        let argv: Vec<String> = ["a\u{43f}\u{440}\u{445}\u{456}\u{442}", "\u{457}\u{457}\u{457}", "\u{20ac}\u{20ac}", "AppId=730"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(appid_from_argv(&argv), Some("730".to_string()));
        let none: Vec<String> = vec!["\u{457}\u{457}\u{457}x".into(), String::new(), "appid=".into(), "appid=0".into(), "appid=12x".into()];
        assert_eq!(appid_from_argv(&none), None);
        assert_eq!(appid_from_argv(&["APPID=12210".to_string()]), Some("12210".to_string()));
    }

    #[test]
    fn test_secs_dur_never_panics() {
        assert_eq!(secs_dur(f64::NAN), Duration::ZERO);
        assert_eq!(secs_dur(-3.0), Duration::ZERO);
        assert_eq!(secs_dur(f64::NEG_INFINITY), Duration::ZERO);
        assert_eq!(secs_dur(f64::INFINITY), Duration::from_secs(86_400));
        assert_eq!(secs_dur(1e300), Duration::from_secs(86_400));
        assert_eq!(secs_dur(1.5), Duration::from_millis(1500));
        // wait_gone with absurd input must return, not panic (empty list = all gone).
        assert!(wait_gone(&[], f64::NAN, None));
        assert!(wait_gone(&[], f64::INFINITY, None));
    }

    fn write_proc(
        root: &Path,
        pid: u32,
        comm: &str,
        state: &str,
        ppid: u32,
        start: u64,
        proc_io: (&[&str], &[(&str, &str)]),
    ) {
        let (argv, env_kv) = proc_io;
        let pdir = root.join(pid.to_string());
        let _ = fs::create_dir_all(&pdir);
        // fields after (comm): state ppid pgrp session tty_nr tpgid flags minflt cminflt majflt cmajflt utime stime cutime cstime priority nice num_threads itrealvalue starttime
        let stat_line = format!(
            "{pid} ({comm}) {state} {ppid} 1 1 0 -1 0 0 0 0 0 10 5 0 0 20 0 1 0 {start} 0 0\n"
        );
        let _ = fs::write(pdir.join("stat"), stat_line);
        let mut cmd = Vec::new();
        for a in argv {
            cmd.extend_from_slice(a.as_bytes());
            cmd.push(0);
        }
        let _ = fs::write(pdir.join("cmdline"), cmd);
        let mut env_b = Vec::new();
        for (k, v) in env_kv {
            env_b.extend_from_slice(k.as_bytes());
            env_b.push(b'=');
            env_b.extend_from_slice(v.as_bytes());
            env_b.push(0);
        }
        let _ = fs::write(pdir.join("environ"), env_b);
    }

    #[test]
    fn test_hidden_games_r25_reaper_proton_excludes_steam_and_mapped() {
        let root = make_fake_proc("hidden");
        // Steam client (must NEVER be listed as a hidden game!)
        write_proc(&root, 100, "steam", "S", 1, 1000, (&["/usr/bin/steam"], &[]));
        write_proc(
            &root,
            101,
            "steamwebhelper",
            "S",
            100,
            1001,
            (&["steamwebhelper"], &[]),
        );
        // NFUA shell app (must NEVER be listed)
        write_proc(
            &root,
            102,
            "nfua-taskbar",
            "S",
            1,
            1002,
            (&["nfua-taskbar"], &[("STEAM_GAME", "99999")]),
        );
        // Hidden Proton game under reaper AppId=12210
        write_proc(
            &root,
            200,
            "reaper",
            "S",
            100,
            2000,
            (
                &["/opt/reaper", "SteamLaunch", "AppId=12210", "--"],
                &[
                    ("DISPLAY", ":260"),
                    ("STEAM_COMPAT_DATA_PATH", "/games/compatdata/12210"),
                ],
            ),
        );
        write_proc(
            &root,
            201,
            "GTAIV.exe",
            "S",
            200,
            2001,
            (
                &["Z:\\games\\GTAIV\\GTAIV.exe"],
                &[
                    ("DISPLAY", ":260"),
                    ("WINEPREFIX", "/games/compatdata/12210/pfx"),
                    ("SteamAppId", "12210"),
                ],
            ),
        );
        write_proc(
            &root,
            202,
            "wineserver",
            "S",
            1,
            2002,
            (&["wineserver"], &[("WINEPREFIX", "/games/compatdata/12210/pfx")]),
        );
        // Game on another display (:0) must be skipped when filtering for :260
        write_proc(
            &root,
            300,
            "reaper",
            "S",
            100,
            3000,
            (&["reaper", "AppId=570"], &[("DISPLAY", ":0")]),
        );

        let mapped = HashSet::new();
        let games = hidden_games_in(&root, &mapped, Some(":260"));
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].pid, 201);
        assert_eq!(games[0].root, Some(200));
        assert_eq!(games[0].appid, "12210");
        assert_eq!(games[0].app, "GTAIV.exe");
        assert_eq!(games[0].title, "GTAIV.exe (AppId 12210)");
        assert_eq!(games[0].members, vec![200, 201, 202]);

        // Once any member is mapped on X11, it is no longer a hidden game!
        let mut mapped2 = HashSet::new();
        mapped2.insert(201);
        let games2 = hidden_games_in(&root, &mapped2, Some(":260"));
        assert!(games2.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_protection_and_wine_helpers() {
        let root = make_fake_proc("prot");
        write_proc(&root, 10, "Xorg", "S", 1, 10, (&["/usr/lib/xorg/Xorg"], &[]));
        write_proc(
            &root,
            11,
            "xfsettingsd",
            "S",
            1,
            11,
            (&["xfsettingsd"], &[]),
        );
        write_proc(
            &root,
            12,
            "Game.exe",
            "S",
            1,
            12,
            (&["C:\\Game\\Game.exe"], &[("WINEPREFIX", "/tmp/pfx1")]),
        );
        write_proc(
            &root,
            13,
            "services.exe",
            "S",
            1,
            13,
            (&["C:\\sys\\services.exe"], &[("WINEPREFIX", "/tmp/pfx1")]),
        );
        write_proc(
            &root,
            14,
            "wineserver",
            "S",
            1,
            14,
            (&["wineserver"], &[("WINEPREFIX", "/tmp/pfx1")]),
        );

        assert_eq!(protection_in(&root, 1), Protection::Critical);
        assert_eq!(protection_in(&root, 10), Protection::Critical);
        assert_eq!(protection_in(&root, 11), Protection::Session);
        assert_eq!(protection_in(&root, 12), Protection::None);
        assert_eq!(exe_name_in(&root, 12), "Game.exe");
        // wineserver comes last
        assert_eq!(wine_helpers_in(&root, 12, &[]), vec![13, 14]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_signal_pid_validation_and_send_signal_requires_start_time() {
        assert_eq!(signal_pid(0), None);
        assert_eq!(signal_pid(1), None);
        assert_eq!(signal_pid(u32::MAX), None);
        assert_eq!(signal_pid((i32::MAX as u32) + 1), None);
        assert_eq!(signal_pid(MAX_SIGNAL_PID + 1), None);
        assert_eq!(signal_pid(2), Some(2));
        assert_eq!(signal_pid(MAX_SIGNAL_PID), Some(MAX_SIGNAL_PID as libc::pid_t));

        // Even for a valid PID > 1, missing or zero expected_start must be refused.
        let pid = std::process::id();
        assert!(!send_signal(u32::MAX, libc::SIGTERM, Some(1)));
        assert!(!send_signal(pid, libc::SIGTERM, None));
        assert!(!send_signal(pid, libc::SIGTERM, Some(0)));
        assert!(!send_signal(MAX_SIGNAL_PID + 1, libc::SIGTERM, Some(10)));
    }
}
