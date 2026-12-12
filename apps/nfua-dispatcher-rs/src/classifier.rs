//! Per-process classification: games, game helpers, background clutter, protected
//! session processes. Reads only `/proc` (and optionally the active X11 window);
//! never injects anything into other processes.

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use crate::config::{exe_key, Config, Rule};
use nfua_common_rs::protected::{classify_by_names, Protection};

// ------------------------------------------------------------------ process info

#[derive(Debug, Clone, Default)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub euid: u32,
    pub comm: String,
    pub cmdline: Vec<String>,
    pub exe: String,
    pub start: u64,
    pub cpu_ticks: u64,
    pub threads: usize,
    pub kthread: bool,
    /// Engine / GPU markers found in `/proc/<pid>/maps` (read lazily, cached).
    pub maps: Option<MapsHint>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MapsHint {
    pub engine: bool,
    pub gpu: bool,
}

impl ProcInfo {
    /// Display / lookup names: comm, exe basename, argv[0] basename.
    pub fn names(&self) -> Vec<&str> {
        let mut v = vec![self.comm.as_str()];
        if !self.exe.is_empty() {
            v.push(basename(&self.exe));
        }
        if let Some(a) = self.cmdline.first() {
            v.push(basename(a));
        }
        v
    }
    pub fn display_name(&self) -> String {
        if let Some(a) = self.cmdline.first() {
            let b = basename(a);
            if b.to_ascii_lowercase().ends_with(".exe") {
                return b.to_string();
            }
        }
        if !self.comm.is_empty() {
            self.comm.clone()
        } else {
            basename(&self.exe).to_string()
        }
    }
    pub fn key(&self) -> String {
        exe_key(&self.display_name())
    }
}

pub fn basename(s: &str) -> &str {
    s.rsplit(['/', '\\']).next().unwrap_or(s)
}

/// Parse `/proc/<pid>/stat`: (comm, ppid, utime+stime, threads, starttime, flags).
pub fn parse_stat(text: &str) -> Option<(String, u32, u64, usize, u64, u64)> {
    let lp = text.find('(')?;
    let rp = text.rfind(')')?;
    let comm = text[lp + 1..rp].to_string();
    let f: Vec<&str> = text[rp + 1..].split_whitespace().collect();
    // f[0]=state f[1]=ppid ... f[6]=flags f[11]=utime f[12]=stime f[17]=num_threads f[19]=starttime
    let ppid = f.get(1)?.parse().ok()?;
    let flags = f.get(6)?.parse().ok()?;
    let ut: u64 = f.get(11)?.parse().ok()?;
    let st: u64 = f.get(12)?.parse().ok()?;
    let threads = f.get(17)?.parse().ok()?;
    let start = f.get(19)?.parse().ok()?;
    Some((comm, ppid, ut + st, threads, start, flags))
}

fn parse_uids(status: &str) -> Option<(u32, u32)> {
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    let mut it = line[4..].split_whitespace();
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

const ENGINE_MAPS: &[&str] = &[
    "UnityPlayer.so",
    "GameAssembly.so",
    "libUE4",
    "libUnreal",
    "libsteam_api.so",
    "libgodot",
    "libfmod",
    "libengine.so",
];
const GPU_MAPS: &[&str] = &["libvulkan", "libGLX_", "libEGL", "libGL.so", "libdxvk", "vkd3d"];

/// Reads `/proc` with a per-(pid, start time) cache for the slow fields.
pub struct Scanner {
    pub proc_: PathBuf,
    cache: HashMap<u32, ProcInfo>,
}

impl Scanner {
    pub fn new(proc_: impl Into<PathBuf>) -> Self {
        Scanner { proc_: proc_.into(), cache: HashMap::new() }
    }

    /// One pass over every process. Slow fields (cmdline, exe, uid) are re-read only
    /// when a PID is new, reused, or its comm changed (exec).
    pub fn scan(&mut self) -> Vec<ProcInfo> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let Ok(rd) = fs::read_dir(&self.proc_) else { return out };
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            let dir = self.proc_.join(pid.to_string());
            let Ok(stat) = fs::read_to_string(dir.join("stat")) else { continue };
            let Some((comm, ppid, ticks, threads, start, flags)) = parse_stat(&stat) else { continue };
            seen.insert(pid);
            let fresh = match self.cache.get(&pid) {
                Some(c) => c.start != start || c.comm != comm,
                None => true,
            };
            if fresh {
                let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
                let (uid, euid) = parse_uids(&status).unwrap_or((u32::MAX, u32::MAX));
                let cmdline = fs::read(dir.join("cmdline"))
                    .map(|raw| {
                        raw.split(|b| *b == 0)
                            .filter(|s| !s.is_empty())
                            .map(|s| String::from_utf8_lossy(s).into_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                let exe = fs::read_link(dir.join("exe"))
                    .map(|p| p.to_string_lossy().trim_end_matches(" (deleted)").to_string())
                    .unwrap_or_default();
                self.cache.insert(
                    pid,
                    ProcInfo {
                        pid,
                        ppid,
                        uid,
                        euid,
                        comm: comm.clone(),
                        cmdline,
                        exe,
                        start,
                        cpu_ticks: ticks,
                        threads,
                        kthread: flags & 0x0020_0000 != 0,
                        maps: None,
                    },
                );
            }
            if let Some(c) = self.cache.get_mut(&pid) {
                c.ppid = ppid;
                c.cpu_ticks = ticks;
                c.threads = threads;
                out.push(c.clone());
            }
        }
        self.cache.retain(|pid, _| seen.contains(pid));
        out
    }

    /// Lazily read engine / GPU markers from `/proc/<pid>/maps` (cached).
    pub fn maps_hint(&mut self, pid: u32) -> MapsHint {
        if let Some(h) = self.cache.get(&pid).and_then(|c| c.maps) {
            return h;
        }
        let text = fs::read_to_string(self.proc_.join(pid.to_string()).join("maps")).unwrap_or_default();
        let h = MapsHint {
            engine: ENGINE_MAPS.iter().any(|m| text.contains(m)),
            gpu: GPU_MAPS.iter().any(|m| text.contains(m)),
        };
        if let Some(c) = self.cache.get_mut(&pid) {
            c.maps = Some(h);
        }
        h
    }
}

// ------------------------------------------------------------------ name lists

/// Never touched (audio, window manager, session, bus, the dispatcher itself).
const PROTECTED: &[&str] = &[
    "nfua-wm",
    "nfua-wm-rs",
    "nfua-sessiond",
    "nfua-session",
    "nfua-dispatcher",
    "Xorg",
    "Xwayland",
    "systemd",
    "dbus-daemon",
    "dbus-broker",
    "dbus-broker-lau",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "jackd",
    "xfwm4",
    "picom",
    "gnome-keyring-d",
    "at-spi-bus-laun",
    "at-spi2-registr",
    "xdg-desktop-por",
    "xdg-document-po",
    "xdg-permission-",
    "ibus-daemon",
    "fcitx5",
];

/// Launchers / runtimes: mark game ancestry, pinned with the game while one runs.
const LAUNCHERS: &[&str] = &[
    "reaper",
    "pressure-vessel",
    "pressure-vessel-wrap",
    "pv-bwrap",
    "pv-adverb",
    "srt-bwrap",
    "steam-launch-wr",
    "steam-launch-wrapper",
    "wineserver",
    "wine64-preloader",
    "wine-preloader",
    "gamescope",
    "gamescope-wl",
    "gamemoderun",
    "mangohud",
    "lutris",
    "lutris-wrapper",
    "heroic",
    "umu-run",
    "legendary",
    "bottles",
];

/// Wine / Proton system programs that are not the game itself.
const WINE_SYSTEM: &[&str] = &[
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "rpcss.exe",
    "explorer.exe",
    "conhost.exe",
    "start.exe",
    "steam.exe",
    "tabtip.exe",
    "rundll32.exe",
    "wineboot.exe",
    "winemenubuilder",
    "winemenubuilder.exe",
    "mscorsvw.exe",
    "ngen.exe",
    "crashpad_handler.exe",
];

/// Known native game binaries (exe key).
const KNOWN_GAMES: &[&str] = &[
    "cs2",
    "csgo_linux64",
    "hl2_linux",
    "hl2.sh",
    "dota2",
    "portal2_linux",
    "overwatch",
    "overwatch.exe",
    "factorio",
    "rimworldlinux",
    "rocketleague",
    "dontstarve_steam",
    "terraria.bin.x86_64",
    "stardew valley",
    "minecraft-launcher",
    "valheim.x86_64",
    "tf_linux64",
    "deadlock",
];

/// Background clutter evicted while gaming (exact comm / exe key).
const BACKGROUND: &[&str] = &[
    "chrome",
    "chromium",
    "chromium-browse",
    "chromium-browser",
    "google-chrome",
    "firefox",
    "firefox-bin",
    "brave",
    "brave-browser",
    "vivaldi",
    "vivaldi-bin",
    "librewolf",
    "opera",
    "zen-bin",
    "zen",
    "discord",
    "vesktop",
    "obs",
    "ffmpeg",
    "telegram",
    "telegram-deskto",
    "telegram-desktop",
    "slack",
    "spotify",
    "antigravity",
    "code",
    "electron",
    "node",
    "cargo",
    "rustc",
    "cc1",
    "cc1plus",
    "ld",
    "ld.lld",
    "ld.gold",
    "ld.bfd",
    "mold",
    "clang",
    "gcc",
    "g++",
    "make",
    "ninja",
    "cmake",
    "nfua-searchd",
    "nfua-searchd-rs",
    "apt",
    "dpkg",
    "steam",
    "steamwebhelper",
    "fossilize_repla",
    "fossilize_replay",
];

/// Never treated as a game even when fullscreen (players, viewers, desktop tools).
const NON_GAME_FULLSCREEN: &[&str] = &[
    "mpv",
    "vlc",
    "celluloid",
    "totem",
    "smplayer",
    "haruna",
    "xfce4-terminal",
    "alacritty",
    "kitty",
    "konsole",
    "xterm",
    "evince",
    "okular",
    "eog",
    "soffice.bin",
    "xfdesktop",
];

fn in_list(names: &[&str], list: &[&str]) -> Option<String> {
    for n in names {
        let k = exe_key(n);
        if k.is_empty() {
            continue;
        }
        if list.iter().any(|l| l.eq_ignore_ascii_case(&k)) {
            return Some(k);
        }
    }
    None
}

fn is_launcher(p: &ProcInfo) -> bool {
    // A .exe program run through the compatibility loader is the program, not the loader.
    if let Some(exe) = exe_arg(p) {
        return WINE_SYSTEM.contains(&exe.as_str());
    }
    let names = p.names();
    if in_list(&names, LAUNCHERS).is_some() || in_list(&names, WINE_SYSTEM).is_some() {
        return true;
    }
    // Proton / Steam runtime scripts run through python / sh.
    p.cmdline.iter().take(3).any(|a| {
        let b = basename(a);
        b == "proton" || b == "_v2-entry-point" || b.starts_with("steam-runtime")
    })
}

fn is_steam_path(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.contains("/steamapps/common/") || l.contains("/compatdata/") || l.contains("\\steamapps\\common\\")
}

fn exe_arg(p: &ProcInfo) -> Option<String> {
    p.cmdline
        .iter()
        .take(2)
        .chain(std::iter::once(&p.comm))
        .map(|a| basename(a).to_ascii_lowercase())
        .find(|b| b.ends_with(".exe"))
}

// ------------------------------------------------------------------ classification

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Game,
    GameSupport,
    Background,
    Launcher,
    Protected,
    Ignored,
    Neutral,
}

#[derive(Debug, Clone, Serialize)]
pub struct Classified {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub key: String,
    pub class: Class,
    pub reason: String,
    /// Game that always runs on all cores (manual `all` rule).
    pub all_cores: bool,
    pub threads: usize,
    pub start: u64,
    pub cpu_ticks: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Context {
    pub my_uid: u32,
    pub self_pid: u32,
    pub fullscreen_pid: Option<u32>,
    /// Treat processes with this name as a game (`--simulate-game`).
    pub simulate: Option<String>,
}

/// Engine / GPU markers for a PID (lets tests stub `/proc/<pid>/maps`).
pub trait MapsSource {
    fn hint(&mut self, pid: u32) -> MapsHint;
}

impl MapsSource for Scanner {
    fn hint(&mut self, pid: u32) -> MapsHint {
        self.maps_hint(pid)
    }
}

/// No maps information (cheap mode).
pub struct NoMaps;
impl MapsSource for NoMaps {
    fn hint(&mut self, _pid: u32) -> MapsHint {
        MapsHint::default()
    }
}

fn own_class(p: &ProcInfo, cfg: &Config, ctx: &Context, maps: &mut dyn MapsSource, launched: Option<&str>) -> (Class, String, bool) {
    let names = p.names();
    if p.pid == ctx.self_pid {
        return (Class::Protected, "dispatcher itself".into(), false);
    }
    if p.kthread || p.pid <= 1 {
        return (Class::Protected, "kernel / init".into(), false);
    }
    if let Some(sim) = &ctx.simulate {
        let s = exe_key(sim);
        let stem = s.trim_end_matches(".exe");
        if names.iter().any(|n| {
            let k = exe_key(n);
            k == s || k.trim_end_matches(".exe") == stem
        }) {
            return (Class::Game, "simulated game".into(), false);
        }
    }
    if let Some(rule) = cfg.rule_for(&names) {
        return match rule {
            Rule::Game => (Class::Game, "rule: game".into(), false),
            Rule::All => (Class::Game, "rule: all cores".into(), true),
            Rule::Background => (Class::Background, "rule: background".into(), false),
            Rule::Ignore => (Class::Ignored, "rule: ignore".into(), false),
        };
    }
    let cmd0 = p.cmdline.first().map(String::as_str).unwrap_or("");
    let prot = classify_by_names(p.pid, &p.comm, &p.cmdline);
    if prot != Protection::None || in_list(&names, PROTECTED).is_some() {
        return (Class::Protected, "session process".into(), false);
    }
    if p.comm.starts_with("nfua-") && in_list(&names, BACKGROUND).is_none() {
        return (Class::Protected, "shell process".into(), false);
    }
    if is_launcher(p) {
        return (Class::Launcher, "launcher / runtime".into(), false);
    }
    if let Some(k) = in_list(&names, KNOWN_GAMES) {
        return (Class::Game, format!("known game ({k})"), false);
    }
    if let Some(k) = in_list(&names, BACKGROUND) {
        return (Class::Background, format!("background ({k})"), false);
    }
    let fullscreen_ok = in_list(&names, NON_GAME_FULLSCREEN).is_none();
    if ctx.fullscreen_pid == Some(p.pid) && fullscreen_ok {
        return (Class::Game, "fullscreen window".into(), false);
    }
    if is_steam_path(&p.exe) || is_steam_path(cmd0) {
        return (Class::Game, "Steam library binary".into(), false);
    }
    if let Some(exe) = exe_arg(p) {
        if launched.is_some() {
            return (Class::Game, format!(".exe game ({exe})"), false);
        }
    }
    if let Some(l) = launched {
        if p.threads >= 2 && fullscreen_ok {
            return (Class::Game, format!("started by {l}"), false);
        }
    }
    if p.threads >= 4 && fullscreen_ok {
        let h = maps.hint(p.pid);
        if h.engine {
            return (Class::Game, "game engine libraries".into(), false);
        }
        let lower = exe_key(&p.exe);
        if h.gpu && (lower.ends_with(".x86_64") || lower.ends_with(".x86")) {
            return (Class::Game, "native game binary".into(), false);
        }
    }
    (Class::Neutral, String::new(), false)
}

/// Classify every process owned by `ctx.my_uid`. `all` must contain every process
/// (any owner) so ancestry can be walked.
pub fn classify(all: &[ProcInfo], cfg: &Config, ctx: &Context, maps: &mut dyn MapsSource) -> Vec<Classified> {
    let by_pid: HashMap<u32, &ProcInfo> = all.iter().map(|p| (p.pid, p)).collect();
    let ancestors = |pid: u32| -> Vec<u32> {
        let mut v = Vec::new();
        let mut cur = by_pid.get(&pid).map(|p| p.ppid).unwrap_or(0);
        while cur > 1 && v.len() < 64 && !v.contains(&cur) {
            v.push(cur);
            cur = by_pid.get(&cur).map(|p| p.ppid).unwrap_or(0);
        }
        v
    };
    let launcher_name = |pid: u32| -> Option<String> {
        ancestors(pid)
            .into_iter()
            .filter_map(|a| by_pid.get(&a))
            .find(|a| is_launcher(a))
            .map(|a| a.display_name())
    };

    // Pass 1: own class.
    let mut cls: HashMap<u32, (Class, String, bool)> = HashMap::new();
    for p in all {
        let owned = p.uid == ctx.my_uid && p.euid == ctx.my_uid;
        if !owned {
            continue;
        }
        let launched = launcher_name(p.pid);
        cls.insert(p.pid, own_class(p, cfg, ctx, maps, launched.as_deref()));
    }

    // Pass 2: inherit Game / Background from the nearest classified ancestor.
    let pids: Vec<u32> = cls.keys().copied().collect();
    for pid in &pids {
        if cls[pid].0 != Class::Neutral {
            continue;
        }
        for a in ancestors(*pid) {
            match cls.get(&a).map(|c| c.0) {
                Some(Class::Neutral) => continue,
                None => break, // not ours (or gone): stop
                Some(Class::Game) => {
                    let n = by_pid.get(&a).map(|p| p.display_name()).unwrap_or_default();
                    let all_cores = cls[&a].2;
                    cls.insert(*pid, (Class::Game, format!("child of {n}"), all_cores));
                    break;
                }
                Some(Class::Background) => {
                    let n = by_pid.get(&a).map(|p| p.display_name()).unwrap_or_default();
                    cls.insert(*pid, (Class::Background, format!("child of {n}"), false));
                    break;
                }
                Some(_) => break,
            }
        }
    }

    // Pass 3: launchers that host a game become game support.
    let games: Vec<u32> = cls.iter().filter(|(_, c)| c.0 == Class::Game).map(|(p, _)| *p).collect();
    let mut host: HashSet<u32> = HashSet::new();
    for g in &games {
        for a in ancestors(*g) {
            if cls.get(&a).map(|c| c.0) == Some(Class::Launcher) {
                host.insert(a);
            }
        }
    }
    let promote: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|pid| cls[pid].0 == Class::Launcher)
        .filter(|pid| {
            let nearest_launcher = ancestors(*pid)
                .into_iter()
                .find(|a| cls.get(a).map(|c| c.0) == Some(Class::Launcher));
            host.contains(pid) || nearest_launcher.is_some_and(|l| host.contains(&l))
        })
        .collect();
    for pid in promote {
        cls.insert(pid, (Class::GameSupport, "hosts the game".into(), false));
    }

    let mut out: Vec<Classified> = all
        .iter()
        .filter_map(|p| {
            let (class, reason, all_cores) = cls.get(&p.pid)?.clone();
            Some(Classified {
                pid: p.pid,
                ppid: p.ppid,
                name: p.display_name(),
                key: p.key(),
                class,
                reason,
                all_cores,
                threads: p.threads,
                start: p.start,
                cpu_ticks: p.cpu_ticks,
            })
        })
        .collect();
    out.sort_by_key(|c| c.pid);
    out
}

// ------------------------------------------------------------------ X11 fullscreen probe

/// Read-only probe of the active fullscreen window's PID. Connects lazily; any
/// failure (no `DISPLAY`, no window manager) simply yields `None`.
pub struct FullscreenProbe {
    conn: Option<X11State>,
    tried: bool,
}

struct X11State {
    conn: x11rb::rust_connection::RustConnection,
    root: u32,
    root_w: u16,
    root_h: u16,
    active: u32,
    state: u32,
    fullscreen: u32,
    pid: u32,
}

impl Default for FullscreenProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl FullscreenProbe {
    pub fn new() -> Self {
        FullscreenProbe { conn: None, tried: false }
    }

    fn connect() -> Option<X11State> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        if std::env::var("DISPLAY").map(|d| d.is_empty()).unwrap_or(true) {
            return None;
        }
        let (conn, screen) = x11rb::connect(None).ok()?;
        let s = conn.setup().roots.get(screen)?;
        let (root, root_w, root_h) = (s.root, s.width_in_pixels, s.height_in_pixels);
        let atom = |name: &str| -> Option<u32> {
            Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom)
        };
        let active = atom("_NET_ACTIVE_WINDOW")?;
        let state = atom("_NET_WM_STATE")?;
        let fullscreen = atom("_NET_WM_STATE_FULLSCREEN")?;
        let pid = atom("_NET_WM_PID")?;
        Some(X11State { conn, root, root_w, root_h, active, state, fullscreen, pid })
    }

    pub fn fullscreen_pid(&mut self) -> Option<u32> {
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
        if self.conn.is_none() && !self.tried {
            self.tried = true;
            self.conn = Self::connect();
        }
        let x = self.conn.as_ref()?;
        let res = (|| -> Option<u32> {
            let win = x
                .conn
                .get_property(false, x.root, x.active, AtomEnum::WINDOW, 0, 1)
                .ok()?
                .reply()
                .ok()?
                .value32()?
                .next()?;
            if win == 0 {
                return None;
            }
            let states: Vec<u32> = x
                .conn
                .get_property(false, win, x.state, AtomEnum::ATOM, 0, 64)
                .ok()?
                .reply()
                .ok()?
                .value32()
                .map(|v| v.collect())
                .unwrap_or_default();
            let mut full = states.contains(&x.fullscreen);
            if !full {
                if let Some(g) = x.conn.get_geometry(win).ok().and_then(|c| c.reply().ok()) {
                    full = g.width >= x.root_w && g.height >= x.root_h;
                }
            }
            if !full {
                return None;
            }
            x.conn
                .get_property(false, win, x.pid, AtomEnum::CARDINAL, 0, 1)
                .ok()?
                .reply()
                .ok()?
                .value32()?
                .next()
        })();
        if res.is_none() {
            // Connection may have dropped: retry the connection on the next call.
            use x11rb::connection::Connection;
            if x.conn.flush().is_err() {
                self.conn = None;
                self.tried = false;
            }
        }
        res
    }
}

/// Helper for tests and `--plan`: build a [`ProcInfo`] by hand.
pub fn synthetic(pid: u32, ppid: u32, uid: u32, comm: &str, cmdline: &[&str], exe: &str, threads: usize) -> ProcInfo {
    ProcInfo {
        pid,
        ppid,
        uid,
        euid: uid,
        comm: comm.into(),
        cmdline: cmdline.iter().map(|s| s.to_string()).collect(),
        exe: exe.into(),
        start: 1000 + pid as u64,
        cpu_ticks: 0,
        threads,
        kthread: false,
        maps: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::testfs::TempTree;

    const ME: u32 = 1000;

    struct StubMaps(HashMap<u32, MapsHint>);
    impl MapsSource for StubMaps {
        fn hint(&mut self, pid: u32) -> MapsHint {
            self.0.get(&pid).copied().unwrap_or_default()
        }
    }

    fn ctx() -> Context {
        Context { my_uid: ME, self_pid: 99, fullscreen_pid: None, simulate: None }
    }

    fn find(c: &[Classified], pid: u32) -> &Classified {
        c.iter().find(|x| x.pid == pid).unwrap_or_else(|| panic!("pid {pid} not classified"))
    }

    fn desktop() -> Vec<ProcInfo> {
        vec![
            synthetic(1, 0, 0, "systemd", &["/sbin/init"], "/usr/lib/systemd/systemd", 1),
            synthetic(10, 1, ME, "systemd", &["/usr/lib/systemd/systemd", "--user"], "/usr/lib/systemd/systemd", 1),
            synthetic(11, 10, ME, "pipewire", &["/usr/bin/pipewire"], "/usr/bin/pipewire", 3),
            synthetic(12, 10, ME, "wireplumber", &["/usr/bin/wireplumber"], "/usr/bin/wireplumber", 5),
            synthetic(13, 1, 0, "Xorg", &["/usr/lib/xorg/Xorg"], "/usr/lib/xorg/Xorg", 4),
            synthetic(14, 10, ME, "nfua-wm", &["nfua-wm"], "/usr/bin/nfua-wm", 2),
            synthetic(15, 10, ME, "nfua-sessiond", &["nfua-sessiond"], "/usr/bin/nfua-sessiond", 2),
            synthetic(16, 10, ME, "dbus-daemon", &["/usr/bin/dbus-daemon", "--session"], "/usr/bin/dbus-daemon", 1),
            synthetic(99, 15, ME, "nfua-dispatcher", &["nfua-dispatcher", "--daemon"], "/usr/bin/nfua-dispatcher", 1),
            // Browser with child processes.
            synthetic(20, 15, ME, "chrome", &["/opt/browser/chrome"], "/opt/browser/chrome", 30),
            synthetic(21, 20, ME, "chrome", &["/opt/browser/chrome", "--type=renderer"], "/opt/browser/chrome", 20),
            synthetic(22, 20, ME, "CrGpuMain", &["/opt/browser/chrome", "--type=gpu-process"], "/opt/browser/chrome", 10),
            synthetic(23, 15, ME, "Discord", &["/opt/chat/Discord"], "/opt/chat/Discord", 25),
            synthetic(24, 15, ME, "cargo", &["cargo", "build"], "/home/u/.cargo/bin/cargo", 4),
            synthetic(25, 24, ME, "rustc", &["rustc", "--crate-name", "x"], "/usr/bin/rustc", 8),
            synthetic(26, 15, ME, "mpv", &["mpv", "film.mkv"], "/usr/bin/mpv", 12),
            synthetic(27, 15, ME, "bash", &["bash"], "/usr/bin/bash", 1),
            // Somebody else's process.
            synthetic(30, 1, 1001, "chrome", &["chrome"], "/opt/browser/chrome", 20),
        ]
    }

    #[test]
    fn desktop_without_game() {
        let c = classify(&desktop(), &Config::default(), &ctx(), &mut NoMaps);
        for pid in [11, 12, 14, 15, 16, 99] {
            assert_eq!(find(&c, pid).class, Class::Protected, "pid {pid}");
        }
        assert_eq!(find(&c, 20).class, Class::Background);
        assert_eq!(find(&c, 22).class, Class::Background, "renamed child inherits");
        assert_eq!(find(&c, 23).class, Class::Background);
        assert_eq!(find(&c, 25).class, Class::Background);
        assert_eq!(find(&c, 26).class, Class::Neutral);
        assert_eq!(find(&c, 27).class, Class::Neutral);
        assert!(c.iter().all(|x| x.pid != 30 && x.pid != 13 && x.pid != 1), "foreign / root processes never listed");
        assert!(!c.iter().any(|x| x.class == Class::Game));
    }

    #[test]
    fn steam_proton_tree() {
        let mut p = desktop();
        p.extend([
            synthetic(40, 15, ME, "steam", &["/home/u/.steam/ubuntu12_32/steam"], "/home/u/.steam/ubuntu12_32/steam", 40),
            synthetic(41, 40, ME, "steamwebhelper", &["steamwebhelper"], "/home/u/.steam/steamwebhelper", 20),
            synthetic(42, 40, ME, "reaper", &["reaper", "SteamLaunch", "AppId=1"], "/home/u/.steam/reaper", 1),
            synthetic(43, 42, ME, "pv-adverb", &["pv-adverb"], "/run/pv-adverb", 1),
            synthetic(44, 43, ME, "python3", &["python3", "/steamapps/common/Proton/proton", "waitforexitandrun"], "/usr/bin/python3", 2),
            synthetic(45, 44, ME, "Overwatch.exe", &["C:\\Program Files\\Overwatch\\Overwatch.exe"], "/steamapps/common/Proton/files/bin/wine64-preloader", 90),
            synthetic(46, 45, ME, "CrashHelper", &["crash-helper"], "/usr/bin/x", 2),
            synthetic(47, 43, ME, "wineserver", &["wineserver"], "/steamapps/common/Proton/files/bin/wineserver", 1),
            synthetic(48, 43, ME, "services.exe", &["C:\\windows\\system32\\services.exe"], "/x/wine64-preloader", 6),
        ]);
        let c = classify(&p, &Config::default(), &ctx(), &mut NoMaps);
        assert_eq!(find(&c, 45).class, Class::Game);
        assert_eq!(find(&c, 45).name, "Overwatch.exe");
        assert_eq!(find(&c, 46).class, Class::Game, "game child");
        for pid in [42, 43, 44, 47, 48] {
            assert_eq!(find(&c, pid).class, Class::GameSupport, "pid {pid}");
        }
        assert_eq!(find(&c, 40).class, Class::Background, "Steam client is clutter");
        assert_eq!(find(&c, 41).class, Class::Background);
    }

    #[test]
    fn native_and_fullscreen_games() {
        let mut p = desktop();
        p.extend([
            synthetic(50, 15, ME, "cs2", &["/data/steamapps/common/CS2/game/bin/linuxsteamrt64/cs2"], "/data/steamapps/common/CS2/game/bin/linuxsteamrt64/cs2", 60),
            synthetic(51, 15, ME, "MyGame.x86_64", &["./MyGame.x86_64"], "/games/MyGame/MyGame.x86_64", 30),
            synthetic(52, 15, ME, "indiegame", &["./indiegame"], "/games/indie/indiegame", 12),
            synthetic(53, 15, ME, "editor", &["./editor"], "/opt/editor/editor", 12),
        ]);
        let mut maps = StubMaps(HashMap::from([
            (51, MapsHint { engine: false, gpu: true }),
            (53, MapsHint { engine: false, gpu: true }),
        ]));
        let mut cx = ctx();
        cx.fullscreen_pid = Some(52);
        let c = classify(&p, &Config::default(), &cx, &mut maps);
        assert_eq!(find(&c, 50).class, Class::Game);
        assert_eq!(find(&c, 51).class, Class::Game);
        assert_eq!(find(&c, 52).class, Class::Game);
        assert_eq!(find(&c, 52).reason, "fullscreen window");
        assert_eq!(find(&c, 53).class, Class::Neutral, "GPU use alone is not a game");
        // A fullscreen video player or browser is not a game.
        cx.fullscreen_pid = Some(26);
        assert_eq!(find(&classify(&p, &Config::default(), &cx, &mut NoMaps), 26).class, Class::Neutral);
        cx.fullscreen_pid = Some(20);
        assert_eq!(find(&classify(&p, &Config::default(), &cx, &mut NoMaps), 20).class, Class::Background);
        // Fullscreen never overrides protection.
        cx.fullscreen_pid = Some(14);
        assert_eq!(find(&classify(&p, &Config::default(), &cx, &mut NoMaps), 14).class, Class::Protected);
    }

    #[test]
    fn rules_win() {
        let mut p = desktop();
        p.push(synthetic(60, 15, ME, "emulator", &["emulator"], "/usr/bin/emulator", 8));
        let mut cfg = Config::default();
        cfg.rules.insert("emulator".into(), Rule::All);
        cfg.rules.insert("discord".into(), Rule::Ignore);
        cfg.rules.insert("mpv".into(), Rule::Background);
        let c = classify(&p, &cfg, &ctx(), &mut NoMaps);
        assert_eq!(find(&c, 60).class, Class::Game);
        assert!(find(&c, 60).all_cores);
        assert_eq!(find(&c, 23).class, Class::Ignored);
        assert_eq!(find(&c, 26).class, Class::Background);
        // A rule never un-protects the dispatcher itself.
        cfg.rules.insert("nfua-dispatcher".into(), Rule::Game);
        assert_eq!(find(&classify(&p, &cfg, &ctx(), &mut NoMaps), 99).class, Class::Protected);
    }

    #[test]
    fn simulate_game() {
        let mut p = desktop();
        p.push(synthetic(70, 15, ME, "Overwatch.exe", &["Overwatch.exe"], "/x/wine64-preloader", 50));
        let mut cx = ctx();
        cx.simulate = Some("overwatch".into());
        let c = classify(&p, &Config::default(), &cx, &mut NoMaps);
        assert_eq!(find(&c, 70).class, Class::Game);
        assert_eq!(find(&c, 70).reason, "simulated game");
    }

    #[test]
    fn scanner_reads_synthetic_proc() {
        let t = TempTree::new("proc");
        t.write("proc/500/stat", "500 (my game) S 1 500 500 0 -1 4194304 0 0 0 0 120 30 0 0 20 0 7 0 4242 0 0\n");
        t.write("proc/500/status", "Name:\tmy game\nUid:\t1000\t1000\t1000\t1000\n");
        t.write("proc/500/cmdline", "/games/my game\0--fullscreen\0");
        t.write("proc/500/maps", "7f00 r-xp 0 0 0 /games/UnityPlayer.so\n");
        t.write("proc/2/stat", "2 (kthreadd) S 0 0 0 0 -1 2129984 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0\n");
        t.write("proc/self/stat", "garbage");
        let mut s = Scanner::new(t.root.join("proc"));
        let procs = s.scan();
        assert_eq!(procs.len(), 2);
        let g = procs.iter().find(|p| p.pid == 500).unwrap();
        assert_eq!(g.comm, "my game");
        assert_eq!(g.cpu_ticks, 150);
        assert_eq!(g.threads, 7);
        assert_eq!(g.start, 4242);
        assert_eq!(g.uid, 1000);
        assert_eq!(g.cmdline, vec!["/games/my game", "--fullscreen"]);
        assert!(procs.iter().find(|p| p.pid == 2).unwrap().kthread);
        assert!(s.maps_hint(500).engine);
        let c = classify(&procs, &Config::default(), &Context { my_uid: 1000, ..ctx() }, &mut s);
        assert_eq!(find(&c, 500).class, Class::Game);
    }
}
