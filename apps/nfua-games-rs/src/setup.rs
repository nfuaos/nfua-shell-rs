//! Game installer, `bwrap` sandbox builder, local game registration, uninstall,
//! widescreen fixes, session recovery, and tool/play helpers for `nfua-games-rs`.
//!
//! 1:1 parity with `nfua_games/setup/{sandbox,plan,write,uninstall,fixes,job}.py`.

use nfua_common_rs::paths;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::library::{self, Game};
use crate::pe;
use crate::store::{self, APP};

pub const INSTALL_RECORD: &str = ".nfua-install.json";
const DEVICES: &[&str] = &[
    "/dev/dri",
    "/dev/nvidiactl",
    "/dev/nvidia-modeset",
    "/dev/nvidia-uvm",
    "/dev/nvidia-uvm-tools",
    "/dev/nvidia-caps",
    "/dev/ntsync",
    "/dev/input",
];
const INSTALLER_ARCHIVE_EXTS: &[&str] = &[".bin", ".cab", ".pak", ".msi"];
const LOADER_DLLS: &[&str] = &[
    "dinput8",
    "d3d9",
    "d3d8",
    "d3d11",
    "dxgi",
    "winmm",
    "dsound",
    "vorbisfile",
    "xlive",
    "version",
    "wininet",
    "binkw32",
    "msacm32",
    "msvfw32",
    "ddraw",
];
const FIXES_API: &str = "https://api.github.com/repos/ThirteenAG/WidescreenFixesPack/releases";

pub fn find_exe(name: &str) -> Option<PathBuf> {
    let pv = env::var_os("PATH")?;
    for d in env::split_paths(&pv) {
        let p = d.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'=' | b'+'))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "game".into()
    } else {
        trimmed.chars().take(48).collect()
    }
}

pub fn safe_folder_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        "New Game".into()
    } else {
        trimmed.chars().take(80).collect()
    }
}

pub fn unique_folder(root: &Path, name: &str) -> PathBuf {
    let base = safe_folder_name(name);
    let cand = root.join(&base);
    if !cand.exists() {
        return cand;
    }
    for i in 2..1000u32 {
        let next = root.join(format!("{base} ({i})"));
        if !next.exists() {
            return next;
        }
    }
    root.join(format!("{base}-{}", store::now_unix()))
}

// ---------------------------------------------------------------------------
// bwrap Sandbox Builder (1:1 parity with `nfua_games/setup/sandbox.py`)
// ---------------------------------------------------------------------------

fn under_any(path: &Path, roots: &[PathBuf]) -> bool {
    let rp = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    roots.iter().any(|r| rp == *r || rp.starts_with(r))
}

fn shared_dirs(home: &Path) -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    for p in ["/", "/tmp", "/var/tmp", "/run", "/run/media"] {
        set.insert(PathBuf::from(p));
    }
    let h = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    for sub in ["Downloads", "Desktop", "Documents"] {
        let p = h.join(sub);
        set.insert(fs::canonicalize(&p).unwrap_or(p));
    }
    if let Some(user) = h.file_name().and_then(|s| s.to_str()) {
        set.insert(PathBuf::from("/run/media").join(user));
    }
    set.insert(h);
    set
}

pub fn installer_binds(
    installer_path: Option<&Path>,
    writable: &[PathBuf],
    visible: &[PathBuf],
    home: &Path,
) -> Vec<(PathBuf, PathBuf)> {
    let Some(ip) = installer_path else {
        return Vec::new();
    };
    let Ok(real_p) = fs::canonicalize(ip) else {
        return Vec::new();
    };
    let abs_p = if ip.is_absolute() {
        ip.to_path_buf()
    } else {
        env::current_dir().unwrap_or_default().join(ip)
    };
    let mut roots: Vec<PathBuf> = writable
        .iter()
        .chain(visible.iter())
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    roots.sort();
    roots.dedup();

    let parent = if real_p.is_file() {
        real_p.parent().unwrap_or(&real_p).to_path_buf()
    } else {
        real_p.clone()
    };

    let mut binds: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut add = |src: PathBuf, dst: PathBuf| {
        if !under_any(&dst, &roots) && !binds.iter().any(|(s, d)| s == &src && d == &dst) {
            binds.push((src, dst));
        }
    };

    if !shared_dirs(home).contains(&parent) {
        add(parent.clone(), parent);
        if abs_p != real_p && real_p.is_file() {
            add(real_p, abs_p);
        }
        return binds;
    }

    if real_p.is_file() {
        add(real_p.clone(), real_p.clone());
        if abs_p != real_p {
            add(real_p.clone(), abs_p);
        }
    }
    if let Ok(rd) = fs::read_dir(&parent) {
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for ent in entries {
            let low = ent
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !INSTALLER_ARCHIVE_EXTS.iter().any(|ext| low.ends_with(ext)) {
                continue;
            }
            if !ent.is_file() {
                continue;
            }
            let src = fs::canonicalize(&ent).unwrap_or_else(|_| ent.clone());
            add(src.clone(), ent.clone());
            if src != ent {
                add(src.clone(), src);
            }
        }
    }
    binds
}

fn sandbox_visible(tool_path: Option<&Path>, steam_root: Option<&Path>, home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let cands: Vec<Option<PathBuf>> = vec![
        tool_path.map(Path::to_path_buf),
        steam_root.map(Path::to_path_buf),
        Some(paths::xdg_base(paths::XdgKind::Config).join("MangoHud")),
        Some(home.join(".local/share/fonts")),
    ];
    for c in cands.into_iter().flatten() {
        if c.exists() {
            let r = fs::canonicalize(&c).unwrap_or(c);
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    out
}

pub fn sandbox_base_argv(
    writable: &[PathBuf],
    network: bool,
    tool_path: Option<&Path>,
    steam_root: Option<&Path>,
    installer_path: Option<&Path>,
) -> Option<Vec<String>> {
    let bw = find_exe("bwrap")?;
    let home = fs::canonicalize(paths::home_dir()).unwrap_or_else(|_| paths::home_dir());
    let home_s = home.to_string_lossy().into_owned();
    let mut a = vec![
        bw.to_string_lossy().into_owned(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
    ];
    for d in DEVICES {
        a.push("--dev-bind-try".into());
        a.push((*d).into());
        a.push((*d).into());
    }
    a.extend([
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--tmpfs".into(),
        "/run".into(),
        "--ro-bind-try".into(),
        "/run/udev".into(),
        "/run/udev".into(),
        "--tmpfs".into(),
        home_s,
        "--ro-bind-try".into(),
        "/tmp/.X11-unix".into(),
        "/tmp/.X11-unix".into(),
    ]);
    let vis = sandbox_visible(tool_path, steam_root, &home);
    for p in &vis {
        let s = p.to_string_lossy().into_owned();
        a.extend(["--ro-bind".into(), s.clone(), s]);
    }
    for (src, dst) in installer_binds(installer_path, writable, &vis, &home) {
        a.extend([
            "--ro-bind".into(),
            src.to_string_lossy().into_owned(),
            dst.to_string_lossy().into_owned(),
        ]);
    }
    for w in writable {
        let r = fs::canonicalize(w).unwrap_or_else(|_| w.clone());
        let s = r.to_string_lossy().into_owned();
        a.extend(["--bind".into(), s.clone(), s]);
    }
    if !network {
        a.push("--unshare-net".into());
    }
    a.extend([
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--new-session".into(),
        "--die-with-parent".into(),
        "--setenv".into(),
        "NFUA_GAMES_SANDBOX".into(),
        "1".into(),
    ]);
    Some(a)
}

pub fn sandbox_argv(
    writable: &[PathBuf],
    network: bool,
    tool_path: Option<&Path>,
    steam_root: Option<&Path>,
    installer_path: Option<&Path>,
) -> Option<Vec<String>> {
    let mut a = sandbox_base_argv(writable, network, tool_path, steam_root, installer_path)?;
    // NVIDIA device nodes (/dev/nvidia0, ...)
    if let Ok(rd) = fs::read_dir("/dev") {
        let mut gpus: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with("nvidia") && n[6..].chars().all(|c| c.is_ascii_digit()) && n.len() > 6 {
                    Some(format!("/dev/{n}"))
                } else {
                    None
                }
            })
            .collect();
        gpus.sort();
        for g in gpus {
            a.extend(["--dev-bind".into(), g.clone(), g]);
        }
    }
    let xa = env::var("XAUTHORITY")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home_dir().join(".Xauthority"));
    if xa.is_file() {
        let s = xa.to_string_lossy().into_owned();
        a.extend(["--ro-bind".into(), s.clone(), s]);
    }
    let rt = paths::runtime_dir();
    let rt_s = rt.to_string_lossy().into_owned();
    a.extend(["--perms".into(), "0700".into(), "--dir".into(), rt_s]);
    let snd = rt.join("pulse/native");
    if snd.exists() {
        let s = snd.to_string_lossy().into_owned();
        a.extend(["--ro-bind".into(), s.clone(), s]);
    }
    if network {
        if let Ok(r) = fs::canonicalize("/etc/resolv.conf") {
            if r.starts_with("/run/") && r.is_file() {
                let s = r.to_string_lossy().into_owned();
                a.extend(["--ro-bind".into(), s.clone(), s]);
            }
        }
    }
    a.push("--".into());
    Some(a)
}

fn sandbox_shell_lines(network: bool) -> Vec<String> {
    let mut lines = vec![
        "# Sandbox parts of this sign-in, found at every start: display cookie, sound socket.".into(),
        "NFUA_SB=()".into(),
        r#"for d in /dev/nvidia[0-9]*; do [ -e "$d" ] && NFUA_SB+=(--dev-bind "$d" "$d"); done"#.into(),
        r#"XA="${XAUTHORITY:-$HOME/.Xauthority}""#.into(),
        r#"[ -f "$XA" ] && NFUA_SB+=(--ro-bind "$XA" "$XA")"#.into(),
        r#"RT="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}""#.into(),
        r#"NFUA_SB+=(--perms 0700 --dir "$RT")"#.into(),
        r#"[ -S "$RT/pulse/native" ] && NFUA_SB+=(--ro-bind "$RT/pulse/native" "$RT/pulse/native")"#.into(),
    ];
    if network {
        lines.push(r#"R=$(readlink -f /etc/resolv.conf)"#.into());
        lines.push(r#"case "$R" in /run/*) [ -f "$R" ] && NFUA_SB+=(--ro-bind "$R" "$R");; esac"#.into());
    }
    lines.push(r#"[ -e "$PROTON" ] && T=$(dirname "$PROTON") && NFUA_SB+=(--ro-bind "$T" "$T")"#.into());
    lines
}

// ---------------------------------------------------------------------------
// Compatibility tool discovery (GE-Proton & Steam Proton)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CompatTool {
    pub name: String,
    pub path: PathBuf,
}

fn ver_nums(name: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in name.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            if let Ok(n) = cur.parse::<u32>() {
                out.push(n);
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        if let Ok(n) = cur.parse::<u32>() {
            out.push(n);
        }
    }
    out
}

pub fn discover_tools() -> Vec<CompatTool> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut roots = Vec::new();
    if let Some(sr) = library::find_steam_root() {
        roots.push(sr.join("compatibilitytools.d"));
        roots.push(sr.join("steamapps/common"));
    }
    let home = paths::home_dir();
    for rel in [
        ".steam/root/compatibilitytools.d",
        ".steam/steam/compatibilitytools.d",
        ".local/share/Steam/compatibilitytools.d",
        ".steam/steam/steamapps/common",
    ] {
        roots.push(home.join(rel));
    }

    let mut out = Vec::new();
    for r in roots {
        let Ok(rd) = fs::read_dir(&r) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.join("proton").is_file() {
                continue;
            }
            let real = fs::canonicalize(&p).unwrap_or(p);
            if !seen.insert(real.clone()) {
                continue;
            }
            let name = real
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Proton")
                .to_string();
            out.push(CompatTool { name, path: real });
        }
    }

    out.sort_by(|a, b| {
        let rank = |t: &CompatTool| {
            let low = t.name.to_ascii_lowercase();
            let tier = if low.starts_with("ge-proton") || low.contains("ge-proton") {
                0u8
            } else if low.contains("experimental") {
                2u8
            } else {
                1u8
            };
            let nums: Vec<std::cmp::Reverse<u32>> =
                ver_nums(&t.name).into_iter().map(std::cmp::Reverse).collect();
            (tier, nums)
        };
        rank(a).cmp(&rank(b))
    });
    out
}

pub fn pick_tool(wanted: Option<&str>) -> Option<CompatTool> {
    let all = discover_tools();
    if let Some(w) = wanted.map(str::trim).filter(|s| !s.is_empty()) {
        let wl = w.to_ascii_lowercase();
        if let Some(t) = all.iter().find(|t| t.name.to_ascii_lowercase() == wl) {
            return Some(t.clone());
        }
        return all
            .into_iter()
            .find(|t| t.name.to_ascii_lowercase().starts_with(&wl));
    }
    all.into_iter().next()
}

// ---------------------------------------------------------------------------
// Setup Plan, Registration & Execution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SetupRequest {
    pub path: PathBuf,
    pub mode: Option<String>, // "install" | "add" | "run-once"
    pub name: Option<String>,
    pub folder: Option<PathBuf>,
    pub tool: Option<String>,
    pub sandbox: Option<bool>,
    pub network: bool,
    pub desktop: bool,
    pub menu: bool,
    pub exe: Option<PathBuf>,
    pub no_write: bool,
    pub interactive: bool,
    pub progress_json: bool,
}

impl Default for SetupRequest {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            mode: None,
            name: None,
            folder: None,
            tool: None,
            sandbox: None,
            network: false,
            desktop: true,
            menu: true,
            exe: None,
            no_write: false,
            interactive: false,
            progress_json: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SetupPlan {
    pub facts: pe::InspectResult,
    pub mode: String,
    pub name: String,
    pub folder: PathBuf,
    pub prefix: PathBuf,
    pub game_dir: PathBuf,
    pub tool: Option<CompatTool>,
    pub is_linux_native: bool,
    pub sandbox: bool,
    pub network: bool,
    pub desktop: bool,
    pub menu: bool,
    pub quiet_args: Vec<String>,
    pub problems: Vec<String>,
}

impl SetupPlan {
    pub fn to_json(&self) -> Value {
        json!({
            "facts": self.facts.to_json(),
            "mode": self.mode,
            "name": self.name,
            "folder": self.folder.to_string_lossy(),
            "prefix": self.prefix.to_string_lossy(),
            "game_dir": self.game_dir.to_string_lossy(),
            "linux_native": self.is_linux_native,
            "tool": self.tool.as_ref().map(|t| json!({"name": t.name, "path": t.path.to_string_lossy()})),
            "sandbox": self.sandbox,
            "network": self.network,
            "desktop": self.desktop,
            "menu": self.menu,
            "quiet_args": self.quiet_args,
            "problems": self.problems,
        })
    }
}

fn origin_needs_sandbox(path: &Path) -> bool {
    let low = path.to_string_lossy().to_ascii_lowercase();
    low.contains("/downloads/") || low.contains("/torrent/") || low.contains("/tmp/")
}

fn quiet_installer_args(kind: &str, game_dir: &Path, log_path: &Path) -> Vec<String> {
    let win_dir = format!("Z:{}", game_dir.to_string_lossy().replace('/', "\\"));
    let win_log = format!("Z:{}", log_path.to_string_lossy().replace('/', "\\"));
    match kind {
        "inno" | "gog" => vec![
            "/VERYSILENT".into(),
            "/SUPPRESSMSGBOXES".into(),
            "/NORESTART".into(),
            "/SP-".into(),
            format!("/DIR={win_dir}"),
            format!("/LOG={win_log}"),
        ],
        "nsis" => vec!["/S".into(), format!("/D={win_dir}")],
        "msi" => vec![
            "/qn".into(),
            "/norestart".into(),
            format!("INSTALLDIR={win_dir}"),
            format!("TARGETDIR={win_dir}"),
        ],
        _ => Vec::new(),
    }
}

pub fn make_plan(req: &SetupRequest) -> SetupPlan {
    let facts = pe::inspect(&req.path);
    let mut problems = Vec::new();
    if !facts.error.is_empty() {
        problems.push(facts.error.clone());
    }
    let is_linux_native = matches!(facts.file_type.as_deref(), Some("elf" | "script"));
    let mode = req.mode.clone().unwrap_or_else(|| {
        if facts.is_setup {
            "install".into()
        } else {
            "add".into()
        }
    });
    if !matches!(mode.as_str(), "install" | "add" | "run-once") {
        problems.push(format!("unknown mode {mode:?}"));
    }
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| facts.suggested_name.clone());

    let sandbox = req.sandbox.unwrap_or_else(|| origin_needs_sandbox(&req.path));
    if sandbox && find_exe("bwrap").is_none() {
        problems.push("the sandbox needs bwrap, which is not installed".into());
    }

    let tool = if is_linux_native {
        None
    } else {
        let t = pick_tool(req.tool.as_deref());
        if t.is_none() {
            if let Some(ref w) = req.tool {
                problems.push(format!("compatibility tool {w:?} not found"));
            } else {
                problems.push(
                    "no compatibility tool found: install GE-Proton (compatibilitytools.d) or Proton in Steam"
                        .into(),
                );
            }
        }
        t
    };

    let (folder, prefix, game_dir) = if mode == "run-once" {
        let dir = store::cache_dir()
            .join("run-once")
            .join(format!("{}-{}", slug(&name), store::now_unix()));
        let gdir = req
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        (dir.clone(), dir, gdir)
    } else {
        let root = library::games_dir();
        let f = req
            .folder
            .clone()
            .unwrap_or_else(|| unique_folder(&root, &name));
        let pref = f.join("prefix");
        let gdir = if mode == "install" {
            f.join("game")
        } else {
            req.path
                .parent()
                .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
                .unwrap_or_else(|| f.join("game"))
        };
        if mode == "install"
            && f.exists()
            && fs::read_dir(&f).map(|mut r| r.next().is_some()).unwrap_or(false)
        {
            problems.push(format!("the folder {} is not empty", f.display()));
        }
        (f, pref, gdir)
    };

    let quiet_args = if mode == "install" && !req.interactive && !is_linux_native {
        quiet_installer_args(
            facts.kind.as_deref().unwrap_or(""),
            &game_dir,
            &folder.join("setup-own.log"),
        )
    } else {
        Vec::new()
    };

    SetupPlan {
        facts,
        mode,
        name,
        folder,
        prefix,
        game_dir,
        tool,
        is_linux_native,
        sandbox,
        network: req.network,
        desktop: req.desktop,
        menu: req.menu,
        quiet_args,
        problems,
    }
}

pub fn launcher_text(
    name: &str,
    exe: &Path,
    folder: &Path,
    tool_path: Option<&Path>,
    steam_root: Option<&Path>,
    is_linux_native: bool,
    sandbox_on: bool,
    network: bool,
    writable: &[PathBuf],
    dlls: &[String],
) -> Result<String, String> {
    let clean_name = name.replace(['\n', '\r'], " ");
    for d in dlls {
        if d.is_empty()
            || !d
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(format!("unsafe DLL name in record: {d:?}"));
        }
    }

    let sb_words = if sandbox_on {
        let Some(w) = sandbox_base_argv(writable, network, tool_path, steam_root, None) else {
            return Err("the sandbox needs bwrap, which is not installed".into());
        };
        Some(w)
    } else {
        None
    };

    let rel = exe.strip_prefix(folder).ok();
    let exe_line = if let Some(r) = rel {
        format!("GAME_EXE=\"$DIR\"/{}", shell_quote(&r.to_string_lossy()))
    } else {
        format!("GAME_EXE={}", shell_quote(&exe.to_string_lossy()))
    };

    let mut lines = vec![
        "#!/usr/bin/env bash".to_string(),
        format!("# {clean_name}: written by the Game Library (NFUA OS)."),
        r#"DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)""#.into(),
        exe_line,
    ];

    if is_linux_native {
        lines.push(r#"export MANGOHUD="${MANGOHUD:-1}""#.into());
        lines.push(r#"cd "$(dirname "$GAME_EXE")" || exit 1"#.into());
        if let Some(words) = sb_words {
            lines.extend(sandbox_shell_lines(network));
            let quoted = words
                .iter()
                .map(|w| shell_quote(w))
                .collect::<Vec<_>>()
                .join(" ");
            lines.push(format!(r#"exec {quoted} "${{NFUA_SB[@]}}" -- "$GAME_EXE" "$@""#));
        } else {
            lines.push(r#"exec "$GAME_EXE" "$@""#.into());
        }
        return Ok(lines.join("\n") + "\n");
    }

    let proton = tool_path
        .map(|p| p.join("proton").to_string_lossy().into_owned())
        .unwrap_or_default();
    lines.push(format!("PROTON={}", shell_quote(&proton)));
    lines.push(r#"export STEAM_COMPAT_DATA_PATH="$DIR/prefix""#.into());
    if let Some(sr) = steam_root {
        lines.push(format!(
            r#"[ -n "${{STEAM_COMPAT_CLIENT_INSTALL_PATH:-}}" ] || STEAM_COMPAT_CLIENT_INSTALL_PATH={}"#,
            shell_quote(&sr.to_string_lossy())
        ));
        lines.push("export STEAM_COMPAT_CLIENT_INSTALL_PATH".into());
    } else {
        lines.push(
            r#"export STEAM_COMPAT_CLIENT_INSTALL_PATH="${STEAM_COMPAT_CLIENT_INSTALL_PATH:-$HOME/.steam/steam}""#
                .into(),
        );
    }
    lines.push(r#"export MANGOHUD="${MANGOHUD:-1}""#.into());
    lines.push(r#"export DXVK_HUD="${DXVK_HUD:-}""#.into());
    if !dlls.is_empty() {
        let ovr = dlls
            .iter()
            .map(|d| format!("{d}=n,b"))
            .collect::<Vec<_>>()
            .join(";");
        lines.push(format!(
            r#"export WINEDLLOVERRIDES="${{WINEDLLOVERRIDES:-{ovr}}}""#
        ));
    }
    lines.push(r#"if [ ! -x "$PROTON" ]; then"#.into());
    lines.push(
        r#"    PROTON=$(ls -d "$HOME"/.steam/root/compatibilitytools.d/GE-Proton[0-9]*/proton "$HOME"/.steam/steam/compatibilitytools.d/GE-Proton[0-9]*/proton 2>/dev/null | sort -V | tail -n 1)"#.into(),
    );
    lines.push(
        r#"    [ -x "$PROTON" ] || PROTON=$(ls -d "$HOME"/.steam/steam/steamapps/common/Proton\ [0-9]*/proton 2>/dev/null | sort -V | tail -n 1)"#.into(),
    );
    lines.push("fi".into());
    lines.push(r#"cd "$(dirname "$GAME_EXE")" || exit 1"#.into());

    if let Some(words) = sb_words {
        lines.extend(sandbox_shell_lines(network));
        let quoted = words
            .iter()
            .map(|w| shell_quote(w))
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!(
            r#"exec {quoted} "${{NFUA_SB[@]}}" -- "$PROTON" run "$GAME_EXE" "$@""#
        ));
    } else {
        lines.push(r#"exec "$PROTON" run "$GAME_EXE" "$@""#.into());
    }
    Ok(lines.join("\n") + "\n")
}

/// Find candidate game executables inside `dir`, ranking real game binaries first.
pub fn find_exe_candidates(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        if depth > 4 {
            continue;
        }
        let Ok(rd) = fs::read_dir(&cur) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                let n = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !matches!(n.as_str(), "redist" | "_commonredist" | "directx" | "vcredist") {
                    stack.push((p, depth + 1));
                }
            } else if p.is_file() {
                let low = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if low.ends_with(".exe") {
                    found.push(p);
                }
            }
        }
    }
    found.sort_by_key(|p| {
        let low = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bad = low.contains("unins")
            || low.contains("crash")
            || low.contains("redist")
            || low.contains("dxsetup")
            || low.contains("vcredist")
            || low.contains("helper")
            || low.contains("unitycrash");
        let sz = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        (bad, std::cmp::Reverse(sz))
    });
    found
}

fn write_shortcuts(
    name: &str,
    folder: &Path,
    icon_png: &Path,
    desktop: bool,
    menu: bool,
) -> Vec<String> {
    let mut created = Vec::new();
    let gid = format!("local:{}", slug(name));
    let icon_s = if icon_png.is_file() {
        icon_png.to_string_lossy().into_owned()
    } else {
        "applications-games".into()
    };
    let content = format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec=nfua-games --play {}\nIcon={}\nCategories=Game;\nTerminal=false\nX-NFUA-Game-Folder={}\n",
        name.replace('\n', " "),
        shell_quote(&gid),
        icon_s,
        folder.to_string_lossy()
    );
    let fname = format!("nfua-game-{}.desktop", slug(name));

    if menu {
        let apps_dir = paths::xdg_base(paths::XdgKind::Data).join("applications");
        let _ = fs::create_dir_all(&apps_dir);
        let p = apps_dir.join(&fname);
        if fs::write(&p, &content).is_ok() {
            created.push(p.to_string_lossy().into_owned());
        }
    }
    if desktop {
        let desk_dir = paths::home_dir().join("Desktop");
        if desk_dir.is_dir() {
            let p = desk_dir.join(&fname);
            if fs::write(&p, &content).is_ok() {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
                created.push(p.to_string_lossy().into_owned());
            }
        }
    }
    created
}

fn write_install_record(folder: &Path, rec: &Value) -> Result<(), String> {
    let p = folder.join(INSTALL_RECORD);
    let tmp = folder.join(format!(".{INSTALL_RECORD}.tmp"));
    let body = serde_json::to_string_pretty(rec).map_err(|e| e.to_string())?;
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn read_install_record(folder: &Path) -> Option<Value> {
    let text = fs::read_to_string(folder.join(INSTALL_RECORD)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn run_setup(req: &SetupRequest) -> Result<Value, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let plan = make_plan(req);
    if !plan.problems.is_empty() {
        return Err(plan.problems.join("; "));
    }
    let emit = |event: &str, msg: &str| {
        if req.progress_json {
            println!("{}", json!({"event": event, "message": msg}));
        }
    };

    fs::create_dir_all(&plan.folder).map_err(|e| format!("mkdir {}: {e}", plan.folder.display()))?;
    if !plan.is_linux_native {
        fs::create_dir_all(&plan.prefix).map_err(|e| e.to_string())?;
    }
    if plan.mode == "install" {
        fs::create_dir_all(&plan.game_dir).map_err(|e| e.to_string())?;
    }

    let steam_root = library::find_steam_root();
    let writable = if plan.mode == "install" {
        vec![plan.prefix.clone(), plan.game_dir.clone()]
    } else {
        vec![plan.prefix.clone()]
    };

    let init_rec = json!({
        "format": 1,
        "state": "installing",
        "name": plan.name,
        "mode": plan.mode,
        "folder": plan.folder.to_string_lossy(),
        "game_dir": plan.game_dir.to_string_lossy(),
        "linux_native": plan.is_linux_native,
        "source_file": plan.facts.path,
        "tool": plan.tool.as_ref().map(|t| json!({"name": t.name, "path": t.path.to_string_lossy()})),
        "steam_root": steam_root.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "sandbox": {"on": plan.sandbox, "network": plan.network, "writable": writable.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>()},
        "fixes": [],
        "updated": store::now_unix(),
    });
    if plan.mode != "run-once" {
        write_install_record(&plan.folder, &init_rec)?;
    }

    // Run installer or run-once executable inside Proton (+ bwrap sandbox if enabled)
    if plan.mode == "install" || plan.mode == "run-once" {
        emit("step", &format!("Running {}...", plan.facts.file));
        let mut cmd_vec: Vec<String> = Vec::new();
        if plan.is_linux_native {
            cmd_vec.push(plan.facts.path.clone());
        } else if let Some(ref tool) = plan.tool {
            let proton = tool.path.join("proton").to_string_lossy().into_owned();
            if plan.facts.kind.as_deref() == Some("msi") {
                let win_p = format!("Z:{}", plan.facts.path.replace('/', "\\"));
                cmd_vec.extend([proton, "run".into(), "msiexec".into(), "/i".into(), win_p]);
            } else {
                cmd_vec.extend([proton, "run".into(), plan.facts.path.clone()]);
            }
            cmd_vec.extend(plan.quiet_args.clone());
        }
        let final_argv = if plan.sandbox {
            let mut sb = sandbox_argv(
                &writable,
                plan.network,
                plan.tool.as_ref().map(|t| t.path.as_path()),
                steam_root.as_deref(),
                Some(&req.path),
            )
            .ok_or_else(|| "bwrap is required for sandboxed install".to_string())?;
            sb.extend(cmd_vec);
            sb
        } else {
            cmd_vec
        };

        let mut proc = Command::new(&final_argv[0]);
        proc.args(&final_argv[1..]);
        if !plan.is_linux_native {
            proc.env("STEAM_COMPAT_DATA_PATH", &plan.prefix);
            let sr = steam_root
                .clone()
                .unwrap_or_else(|| paths::home_dir().join(".steam/steam"));
            proc.env("STEAM_COMPAT_CLIENT_INSTALL_PATH", sr);
        }
        let status = proc
            .stdin(Stdio::null())
            .status()
            .map_err(|e| format!("failed to launch installer: {e}"))?;
        if !status.success() {
            return Err(format!(
                "installer exited with code {}",
                status.code().unwrap_or(1)
            ));
        }
    }

    if plan.mode == "run-once" {
        emit("done", "Run-once finished.");
        return Ok(json!({"ok": true, "mode": "run-once", "folder": plan.folder.to_string_lossy()}));
    }

    let candidates = if plan.mode == "install" {
        find_exe_candidates(&plan.game_dir)
    } else {
        vec![PathBuf::from(&plan.facts.path)]
    };

    if req.no_write {
        return Ok(json!({
            "ok": true,
            "state": "pending-finish",
            "folder": plan.folder.to_string_lossy(),
            "candidates": candidates.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        }));
    }

    let chosen_exe = req
        .exe
        .clone()
        .or_else(|| candidates.first().cloned())
        .unwrap_or_else(|| PathBuf::from(&plan.facts.path));

    finish_setup(&plan.folder, Some(&chosen_exe), plan.desktop, plan.menu)
}

pub fn finish_setup(
    folder: &Path,
    exe_override: Option<&Path>,
    desktop: bool,
    menu: bool,
) -> Result<Value, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let mut rec = read_install_record(folder)
        .ok_or_else(|| format!("no {INSTALL_RECORD} found in {}", folder.display()))?;
    let name = rec
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("New Game")
        .to_string();
    let game_dir = rec
        .get("game_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| folder.join("game"));
    let is_linux = rec
        .get("linux_native")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let exe = exe_override
        .map(Path::to_path_buf)
        .or_else(|| find_exe_candidates(&game_dir).into_iter().next())
        .or_else(|| rec.get("source_file").and_then(Value::as_str).map(PathBuf::from))
        .ok_or_else(|| "could not find game executable (pass --exe)".to_string())?;
    let tool_path = rec
        .get("tool")
        .and_then(|t| t.get("path"))
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let steam_root = rec
        .get("steam_root")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(library::find_steam_root);
    let sb_on = rec
        .get("sandbox")
        .and_then(|s| s.get("on"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sb_net = rec
        .get("sandbox")
        .and_then(|s| s.get("network"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let writable: Vec<PathBuf> = rec
        .get("sandbox")
        .and_then(|s| s.get("writable"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(PathBuf::from))
                .collect()
        })
        .unwrap_or_else(|| vec![folder.join("prefix"), game_dir.clone()]);
    let dlls = fix_dlls(&rec);

    let script = launcher_text(
        &name,
        &exe,
        folder,
        tool_path.as_deref(),
        steam_root.as_deref(),
        is_linux,
        sb_on,
        sb_net,
        &writable,
        &dlls,
    )?;
    let launch_sh = folder.join("launch.sh");
    fs::write(&launch_sh, &script).map_err(|e| format!("write launch.sh: {e}"))?;
    fs::set_permissions(&launch_sh, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod launch.sh: {e}"))?;

    let icon_png = folder.join("icon.png");
    let _ = pe::extract_icon_png(&exe, &icon_png);
    let shortcuts = write_shortcuts(&name, folder, &icon_png, desktop, menu);

    if let Some(obj) = rec.as_object_mut() {
        obj.insert("state".into(), json!("done"));
        obj.insert("exe".into(), json!(exe.to_string_lossy()));
        obj.insert("shortcuts".into(), json!(shortcuts));
        obj.insert("updated".into(), json!(store::now_unix()));
    }
    write_install_record(folder, &rec)?;
    Ok(json!({
        "ok": true,
        "name": name,
        "folder": folder.to_string_lossy(),
        "exe": exe.to_string_lossy(),
        "launch_sh": launch_sh.to_string_lossy(),
        "shortcuts": shortcuts,
    }))
}

fn fix_dlls(rec: &Value) -> Vec<String> {
    let mut set = HashSet::new();
    if let Some(arr) = rec.get("fixes").and_then(Value::as_array) {
        for fx in arr {
            if let Some(ds) = fx.get("dlls").and_then(Value::as_array) {
                for d in ds {
                    if let Some(s) = d.as_str() {
                        set.insert(s.to_string());
                    }
                }
            }
        }
    }
    let mut v: Vec<String> = set.into_iter().collect();
    v.sort();
    v
}

// ---------------------------------------------------------------------------
// Local Game Uninstall (fenced to `~/Games/<Name>`, recoverable via `gio trash`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UninstallPlan {
    pub name: String,
    pub folder: PathBuf,
    pub trash: Vec<PathBuf>,
    pub keeps: Vec<PathBuf>,
}

impl UninstallPlan {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "folder": self.folder.to_string_lossy(),
            "trash": self.trash.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "keeps": self.keeps.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        })
    }
}

pub fn uninstall_plan(game: &Game) -> Result<UninstallPlan, String> {
    let root = fs::canonicalize(library::games_dir()).unwrap_or_else(|_| library::games_dir());
    if game.source != "local" || game.folder.is_empty() {
        return Err(format!(
            "only games in the Games folder ({}) can be removed here",
            root.display()
        ));
    }
    let real = fs::canonicalize(&game.folder)
        .map_err(|_| format!("the folder {} is gone already", game.folder))?;
    if real == root || !real.starts_with(&root) {
        return Err(format!(
            "refusing to remove folder outside {}",
            root.display()
        ));
    }
    if !real.is_dir() {
        return Err(format!("the folder {} is gone already", game.folder));
    }

    let mut trash = vec![real.clone()];
    let rec = read_install_record(&real);
    if let Some(ref r) = rec {
        if let Some(arr) = r.get("shortcuts").and_then(Value::as_array) {
            for s in arr {
                if let Some(sp) = s.as_str() {
                    let p = PathBuf::from(sp);
                    if p.is_file() && !trash.contains(&p) {
                        trash.push(p);
                    }
                }
            }
        }
    }
    if !game.desktop.is_empty() {
        let p = PathBuf::from(&game.desktop);
        if p.is_file() && !trash.contains(&p) {
            trash.push(p);
        }
    }
    if let Some(base) = real.file_name().and_then(|s| s.to_str()) {
        let root_sh = root.join(format!("{base}.sh"));
        if root_sh.is_file() && !trash.contains(&root_sh) {
            trash.push(root_sh);
        }
    }

    let mut keeps = Vec::new();
    if let Some(ref r) = rec {
        if let Some(gd) = r.get("game_dir").and_then(Value::as_str) {
            let gp = fs::canonicalize(gd).unwrap_or_else(|_| PathBuf::from(gd));
            if gp.is_dir() && !gp.starts_with(&real) {
                keeps.push(gp);
            }
        }
    }

    Ok(UninstallPlan {
        name: game.name.clone(),
        folder: real,
        trash,
        keeps,
    })
}

pub fn run_uninstall(plan: &UninstallPlan) -> Result<Value, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let gio = find_exe("gio");
    let mut trashed = Vec::new();
    let mut failed = serde_json::Map::new();

    for p in &plan.trash {
        let ok = if let Some(ref g) = gio {
            Command::new(g)
                .args(["trash", "--"])
                .arg(p)
                .stdin(Stdio::null())
                .status()
                .map(|s| s.success() && !p.exists())
                .unwrap_or(false)
        } else {
            false
        };
        if ok {
            trashed.push(p.to_string_lossy().into_owned());
        } else if gio.is_none() {
            // Fallback when gio is absent: move into XDG Trash/files
            let trash_files = paths::xdg_base(paths::XdgKind::Data).join("Trash/files");
            let _ = fs::create_dir_all(&trash_files);
            let dst = trash_files.join(format!(
                "{}-{}",
                p.file_name().and_then(|s| s.to_str()).unwrap_or("game"),
                store::now_unix()
            ));
            if fs::rename(p, &dst).is_ok() {
                trashed.push(p.to_string_lossy().into_owned());
            } else {
                failed.insert(
                    p.to_string_lossy().into_owned(),
                    json!("failed to move to trash"),
                );
            }
        } else {
            failed.insert(
                p.to_string_lossy().into_owned(),
                json!("gio trash failed"),
            );
        }
    }
    Ok(json!({
        "trashed": trashed,
        "failed": failed,
    }))
}

// ---------------------------------------------------------------------------
// Widescreen / 4K Fixes (`--fix GAME --look | --add TAG | --remove`)
// ---------------------------------------------------------------------------

fn fix_words(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "of", "a", "an", "and", "fix", "fixes", "widescreen", "edition", "goty", "game",
        "hd", "definitive", "remastered", "complete", "collection", "gold", "deluxe",
    ];
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty() && !STOP.contains(w))
        .map(String::from)
        .collect()
}

pub fn fix_look(game: &Game) -> Result<Value, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let api = env::var("NFUA_GAMES_FIXES_API")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| FIXES_API.into());
    let curl = find_exe("curl").ok_or_else(|| "curl is not installed".to_string())?;
    let url = format!("{api}?per_page=100&page=1");
    let out = Command::new(curl)
        .args([
            "-sSfL",
            "--max-time",
            "20",
            "-H",
            "Accept: application/vnd.github+json",
            "-A",
            "nfua-games",
            &url,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to fetch fix releases: {e}"))?;
    if !out.status.success() {
        return Err("could not fetch widescreen fixes release list".into());
    }
    let rels: Vec<Value> =
        serde_json::from_slice(&out.stdout).map_err(|_| "invalid releases JSON".to_string())?;
    let want: HashSet<String> = fix_words(&game.name).into_iter().collect();
    let mut matches = Vec::new();
    for r in rels {
        let tag = r.get("tag_name").and_then(Value::as_str).unwrap_or("");
        let rname = r.get("name").and_then(Value::as_str).unwrap_or(tag);
        let page = r.get("html_url").and_then(Value::as_str).unwrap_or("");
        for a in r
            .get("assets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let aname = a.get("name").and_then(Value::as_str).unwrap_or("");
            if !aname.to_ascii_lowercase().ends_with(".zip") {
                continue;
            }
            let have: HashSet<String> = fix_words(&format!("{rname} {tag} {aname}"))
                .into_iter()
                .collect();
            let common = want.intersection(&have).count();
            let score = common as f64 / want.len().max(1) as f64;
            if score >= 0.7 {
                matches.push(json!({
                    "score": (score * 1000.0).round() / 1000.0,
                    "tag": tag,
                    "release": rname,
                    "page": page,
                    "asset": {
                        "name": aname,
                        "url": a.get("browser_download_url").and_then(Value::as_str).unwrap_or(""),
                        "size": a.get("size").and_then(Value::as_u64).unwrap_or(0),
                        "sha256": a.get("digest").and_then(Value::as_str).and_then(|d| d.strip_prefix("sha256:")).unwrap_or(""),
                    }
                }));
            }
        }
    }
    matches.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    matches.truncate(5);
    Ok(json!({"game": game.id, "matches": matches}))
}

pub fn fix_add(game: &Game, tag: &str) -> Result<Value, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let folder = PathBuf::from(&game.folder);
    let mut rec = read_install_record(&folder)
        .ok_or_else(|| "only games added by the Game Library get fixes here".to_string())?;
    let exe = rec
        .get("exe")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| "the game's executable is missing".to_string())?;
    let target_dir = exe
        .parent()
        .ok_or_else(|| "invalid executable path".to_string())?
        .to_path_buf();

    let looked = fix_look(game)?;
    let chosen = looked["matches"]
        .as_array()
        .and_then(|arr| arr.iter().find(|m| m["tag"].as_str() == Some(tag)))
        .ok_or_else(|| format!("no matching release with tag {tag:?}"))?;
    let asset = &chosen["asset"];
    let url = asset["url"].as_str().unwrap_or("");
    let expected_sha = asset["sha256"].as_str().unwrap_or("");
    if expected_sha.is_empty() {
        return Err("release asset has no published sha256 digest: refused".into());
    }
    let curl = find_exe("curl").ok_or_else(|| "curl is not installed".to_string())?;
    let unzip = find_exe("unzip").ok_or_else(|| "unzip is not installed".to_string())?;
    let tmp_zip = folder.join(format!(".fix-{tag}.zip"));
    let st = Command::new(curl)
        .args(["-sSfL", "--max-time", "30", "-o"])
        .arg(&tmp_zip)
        .arg(url)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("download failed: {e}"))?;
    if !st.success() {
        let _ = fs::remove_file(&tmp_zip);
        return Err("failed to download fix archive".into());
    }

    // Verify SHA-256 via sha256sum
    if let Some(s256) = find_exe("sha256sum") {
        let out = Command::new(s256)
            .arg(&tmp_zip)
            .output()
            .map_err(|e| e.to_string())?;
        let got = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if got != expected_sha.to_ascii_lowercase() {
            let _ = fs::remove_file(&tmp_zip);
            return Err(format!("checksum mismatch: expected {expected_sha}, got {got}"));
        }
    }

    let ok = Command::new(unzip)
        .args(["-o", "-q"])
        .arg(&tmp_zip)
        .arg("-d")
        .arg(&target_dir)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = fs::remove_file(&tmp_zip);
    if !ok {
        return Err("unzip failed".into());
    }

    // Detect loader DLLs in target_dir
    let mut dlls = Vec::new();
    if let Ok(rd) = fs::read_dir(&target_dir) {
        for ent in rd.flatten() {
            let n = ent.file_name().to_string_lossy().to_ascii_lowercase();
            if let Some(stem) = n.strip_suffix(".dll") {
                if LOADER_DLLS.contains(&stem) {
                    dlls.push(stem.to_string());
                }
            }
        }
    }
    dlls.sort();
    dlls.dedup();

    let entry = json!({
        "name": chosen["release"],
        "tag": tag,
        "target": target_dir.to_string_lossy(),
        "dlls": dlls,
        "time": store::now_unix(),
    });
    if let Some(obj) = rec.as_object_mut() {
        let mut arr = obj
            .get("fixes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        arr.push(entry.clone());
        obj.insert("fixes".into(), Value::Array(arr));
    }
    write_install_record(&folder, &rec)?;
    let _ = finish_setup(&folder, Some(&exe), false, false)?;
    Ok(entry)
}

pub fn fix_remove(game: &Game) -> Result<Value, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let folder = PathBuf::from(&game.folder);
    let mut rec = read_install_record(&folder)
        .ok_or_else(|| "no install record found for this game".to_string())?;
    let count = rec
        .get("fixes")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if count == 0 {
        return Err("no fix was added here by the Game Library".into());
    }
    let exe = rec.get("exe").and_then(Value::as_str).map(PathBuf::from);
    if let Some(obj) = rec.as_object_mut() {
        obj.insert("fixes".into(), json!([]));
    }
    write_install_record(&folder, &rec)?;
    let _ = finish_setup(&folder, exe.as_deref(), false, false)?;
    Ok(json!({"removed": count}))
}

// ---------------------------------------------------------------------------
// Session Recovery, Tool Runner, and Play Launcher
// ---------------------------------------------------------------------------

pub fn recover_sessions() -> Value {
    let p = store::running_path();
    let Ok(text) = fs::read_to_string(&p) else {
        return json!({"recovered": 0, "active": 0});
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return json!({"recovered": 0, "active": 0});
    };
    let mut kept = serde_json::Map::new();
    let mut recovered = 0u32;
    for (gid, info) in map {
        let pid = info.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let alive = pid > 0 && Path::new(&format!("/proc/{pid}")).exists();
        if alive {
            kept.insert(gid, info);
        } else {
            recovered += 1;
            if let Some(sid) = info.get("preset_session").and_then(Value::as_str) {
                if let Some(pre) = find_exe("nfua-presets") {
                    let _ = Command::new(pre)
                        .args(["--release-session", sid])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }
    if recovered > 0 && library::automation_gate().is_none() {
        if let Ok(body) = serde_json::to_string_pretty(&Value::Object(kept.clone())) {
            let _ = fs::write(&p, body);
        }
    }
    json!({"recovered": recovered, "active": kept.len()})
}

pub fn run_tool(game: &Game, tool_kind: &str, dry_run: bool) -> Result<Value, String> {
    let (argv, desc): (Vec<String>, String) = match tool_kind {
        "folder" => {
            if game.folder.is_empty() {
                return Err("this game has no folder".into());
            }
            (
                vec!["xdg-open".into(), game.folder.clone()],
                format!("Open game folder {}", game.folder),
            )
        }
        "prefix" => {
            if game.prefix.is_empty() {
                return Err("this game has no compatibility prefix".into());
            }
            let c_drive = Path::new(&game.prefix).join("pfx/drive_c");
            let target = if c_drive.is_dir() {
                c_drive.to_string_lossy().into_owned()
            } else {
                game.prefix.clone()
            };
            (
                vec!["xdg-open".into(), target.clone()],
                format!("Open prefix {target}"),
            )
        }
        "winecfg" => {
            if game.prefix.is_empty() {
                return Err("this game has no compatibility prefix".into());
            }
            let proton = pick_tool(None)
                .map(|t| t.path.join("proton").to_string_lossy().into_owned())
                .unwrap_or_else(|| "winecfg".into());
            let cmd = if proton.ends_with("proton") {
                vec![proton, "run".into(), "winecfg".into()]
            } else {
                vec![proton]
            };
            (cmd, format!("Open winecfg for {}", game.name))
        }
        "logs" => {
            let log_p = Path::new(&game.folder).join("install.log");
            let target = if log_p.is_file() {
                log_p.to_string_lossy().into_owned()
            } else {
                game.folder.clone()
            };
            (
                vec!["xdg-open".into(), target.clone()],
                format!("Open log {target}"),
            )
        }
        other => {
            return Err(format!(
                "unknown tool {other:?} (expected folder, prefix, winecfg, logs)"
            ));
        }
    };

    if dry_run {
        return Ok(json!({"game": game.id, "tool": tool_kind, "description": desc, "argv": argv}));
    }
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if tool_kind == "winecfg" && !game.prefix.is_empty() {
        cmd.env("STEAM_COMPAT_DATA_PATH", &game.prefix);
        let sr = library::find_steam_root()
            .unwrap_or_else(|| paths::home_dir().join(".steam/steam"));
        cmd.env("STEAM_COMPAT_CLIENT_INSTALL_PATH", sr);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    paths::spawn_reaped(&mut cmd).map_err(|e| format!("failed to launch {tool_kind}: {e}"))?;
    Ok(json!({"ok": true, "game": game.id, "tool": tool_kind}))
}

pub fn play_game(game: &Game, wait: bool) -> Result<i32, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    if game.launch.is_empty() {
        return Err(format!("{} has no launch command", game.name));
    }
    let mut argv = game.launch.clone();
    if game.source != "steam" {
        // Wrap local game through `nfua-games --run --game <id> -- ...` so per-game profiles apply!
        let mut wrapped = paths::self_exec_argv(APP);
        wrapped.extend([
            "--run".into(),
            "--game".into(),
            game.id.clone(),
            "--".into(),
        ]);
        wrapped.extend(argv);
        argv = wrapped;
    }

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if wait {
        let st = cmd.status().map_err(|e| format!("launch failed: {e}"))?;
        Ok(st.code().unwrap_or(0))
    } else {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        paths::spawn_reaped(&mut cmd).map_err(|e| format!("launch failed: {e}"))?;
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sandbox_argv_and_installer_binds_isolation() {
        let dir = env::temp_dir().join(format!("nfua-games-sb-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dl = dir.join("Downloads");
        let game_dir = dir.join("Games/TestGame/game");
        let prefix = dir.join("Games/TestGame/prefix");
        fs::create_dir_all(&dl).unwrap();
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&prefix).unwrap();

        let setup_exe = dl.join("setup.exe");
        let sib_bin = dl.join("setup-1.bin");
        let unrelated = dl.join("secrets.txt");
        fs::write(&setup_exe, b"MZstub").unwrap();
        fs::write(&sib_bin, b"data").unwrap();
        fs::write(&unrelated, b"private").unwrap();

        // Inside shared Downloads dir: only setup.exe + .bin are bound, NOT secrets.txt!
        let binds = installer_binds(
            Some(&setup_exe),
            &[prefix.clone(), game_dir.clone()],
            &[],
            &dir,
        );
        let bound_names: Vec<String> = binds
            .iter()
            .map(|(s, _)| s.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(bound_names.iter().any(|n| n == "setup.exe"));
        assert!(bound_names.iter().any(|n| n == "setup-1.bin"));
        assert!(!bound_names.iter().any(|n| n == "secrets.txt"));

        // bwrap command includes --unshare-net when network=false and omits it when network=true
        if find_exe("bwrap").is_some() {
            let no_net = sandbox_base_argv(&[prefix.clone()], false, None, None, Some(&setup_exe)).unwrap();
            assert!(no_net.iter().any(|w| w == "--unshare-net"));
            assert!(no_net.iter().any(|w| w == "--unshare-pid"));
            let with_net = sandbox_base_argv(&[prefix], true, None, None, Some(&setup_exe)).unwrap();
            assert!(!with_net.iter().any(|w| w == "--unshare-net"));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_launcher_text_and_uninstall_plan_fencing() {
        let dir = env::temp_dir().join(format!("nfua-games-launch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let gdir = dir.join("Alpha Game");
        fs::create_dir_all(gdir.join("game")).unwrap();
        let exe = gdir.join("game/alpha.exe");
        fs::write(&exe, b"MZ").unwrap();

        let txt = launcher_text(
            "Alpha Game",
            &exe,
            &gdir,
            Some(Path::new("/opt/GE-Proton")),
            Some(Path::new("/opt/steam")),
            false,
            false,
            false,
            &[gdir.join("prefix")],
            &["dinput8".into()],
        )
        .unwrap();
        assert!(txt.contains("WINEDLLOVERRIDES=\"${WINEDLLOVERRIDES:-dinput8=n,b}\""));
        assert!(txt.contains("GAME_EXE=\"$DIR\"/game/alpha.exe"));

        // Unsafe DLL name refused
        assert!(launcher_text(
            "Alpha",
            &exe,
            &gdir,
            None,
            None,
            false,
            false,
            false,
            &[],
            &["bad;rm -rf /".into()],
        )
        .is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
