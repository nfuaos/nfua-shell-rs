//! Game installer, `bwrap` sandbox builder, local game registration, uninstall,
//! widescreen fixes, session recovery, and tool/play helpers for `nfua-games-rs`.
//!
//! 1:1 parity with `nfua_games/setup/{sandbox,plan,write,uninstall,fixes,job}.py`.

use nfua_common_rs::paths;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::library::{self, Game};
use crate::pe;
use crate::recipes;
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
    /// Overwatch: the prebake steps run right after the prefix is made (GE-Proton + DirectX 12).
    pub prebake: Vec<String>,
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
            "prebake": self.prebake,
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

    let overwatch = !is_linux_native && recipes::is_overwatch(None, &[name.as_str(), &facts.path, &facts.file]);
    let tool = if is_linux_native {
        None
    } else {
        // Overwatch runs on GE-Proton: the newest one is picked unless a tool was asked for
        // (discover_tools already ranks GE-Proton first, newest first).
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

    let mut prebake = Vec::new();
    if overwatch {
        match tool.as_ref() {
            Some(t) if recipes::is_ge_name(&t.name) => prebake.push(format!("Compatibility tool: {} (GE-Proton)", t.name)),
            Some(t) if discover_tools().iter().any(|g| recipes::is_ge_name(&g.name)) => prebake.push(format!(
                "{} was chosen: Overwatch is most stable on GE-Proton (leave the tool empty to pick it)",
                t.name
            )),
            _ => prebake.push(recipes::GE_MISSING.to_string()),
        }
        prebake.push(format!(
            "Create {} with [Render.13] GraphicsAPI = \"Dx12\"",
            recipes::settings_ini_path(&prefix, None).display()
        ));
    }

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
        prebake,
    }
}

/// True when a setup plan is for Overwatch (it has prebake steps).
fn plan_is_overwatch(plan: &SetupPlan) -> bool {
    !plan.prebake.is_empty()
}

/// Writes `[Render.13] GraphicsAPI = "Dx12"` into a freshly made prefix. Never fatal.
fn prebake_prefix_ini(prefix: &Path) -> Result<String, String> {
    let ini = recipes::settings_ini_path(prefix, env::var("USER").ok().as_deref());
    recipes::ensure_dx12_settings_ini(&ini).map(|changed| {
        format!(
            "DirectX 12 {} in {}",
            if changed { "set" } else { "already set" },
            ini.display()
        )
    })
}

pub struct LauncherSpec<'a> {
    pub name: &'a str,
    pub exe: &'a Path,
    pub folder: &'a Path,
    pub tool_path: Option<&'a Path>,
    pub steam_root: Option<&'a Path>,
    pub is_linux_native: bool,
    pub sandbox_on: bool,
    pub network: bool,
    pub writable: &'a [PathBuf],
    pub dlls: &'a [String],
}

pub fn launcher_text(spec: &LauncherSpec<'_>) -> Result<String, String> {
    let LauncherSpec {
        name,
        exe,
        folder,
        tool_path,
        steam_root,
        is_linux_native,
        sandbox_on,
        network,
        writable,
        dlls,
    } = *spec;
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

/// Strip all ASCII/Unicode control characters (`\r`, `\n`, `\0`, `< 0x20`, `\x7f`) from desktop entry values.
pub fn sanitize_desktop_value(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Validate a widescreen-fix release tag against `^[A-Za-z0-9._-]{1,64}$` (rejecting leading `.` or `..`).
pub fn valid_fix_tag(tag: &str) -> bool {
    (1..=64).contains(&tag.len())
        && !tag.starts_with('.')
        && !tag.contains("..")
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Pure-Rust in-process SHA-256 (FIPS 180-4) so checksum verification never fails open if `sha256sum` is absent.
pub fn sha256_bytes(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut buf = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    buf.extend_from_slice(data);
    buf.push(0x80);
    while buf.len() % 64 != 56 {
        buf.push(0);
    }
    buf.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in buf.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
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
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(out, "{word:08x}");
    }
    out
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(sha256_bytes(&bytes))
}

/// Inspect a ZIP archive's Central Directory in-process and reject path traversal (`..`),
/// absolute paths, NUL/backslash tricks, and Unix symlink/special entries BEFORE extraction.
pub fn validate_zip_entries(zip_path: &Path) -> Result<Vec<String>, String> {
    let data = fs::read(zip_path).map_err(|e| format!("read zip: {e}"))?;
    if data.len() < 22 {
        return Err("invalid zip archive (too short)".into());
    }
    // Locate End of Central Directory (PK\x05\x06) searching backwards from end (up to 64 KiB comment).
    let search_start = data.len().saturating_sub(22 + 65535);
    let mut eocd_pos = None;
    for i in (search_start..=data.len() - 22).rev() {
        if data[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([data[i + 20], data[i + 21]]) as usize;
            if i + 22 + comment_len == data.len() {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| "invalid zip archive (missing EOCD)".to_string())?;
    let cd_entries = u16::from_le_bytes([data[eocd + 10], data[eocd + 11]]) as usize;
    let cd_size = u32::from_le_bytes([
        data[eocd + 12],
        data[eocd + 13],
        data[eocd + 14],
        data[eocd + 15],
    ]) as usize;
    let cd_offset = u32::from_le_bytes([
        data[eocd + 16],
        data[eocd + 17],
        data[eocd + 18],
        data[eocd + 19],
    ]) as usize;
    if cd_offset.saturating_add(cd_size) > data.len() {
        return Err("invalid zip archive (corrupt central directory)".into());
    }
    let mut pos = cd_offset;
    let cd_end = cd_offset + cd_size;
    let mut names = Vec::with_capacity(cd_entries);
    for _ in 0..cd_entries {
        if pos + 46 > cd_end || data[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err("invalid zip archive (bad central directory entry)".into());
        }
        let ver_made_by = u16::from_le_bytes([data[pos + 4], data[pos + 5]]);
        let name_len = u16::from_le_bytes([data[pos + 28], data[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([data[pos + 30], data[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([data[pos + 32], data[pos + 33]]) as usize;
        let ext_attr = u32::from_le_bytes([
            data[pos + 38],
            data[pos + 39],
            data[pos + 40],
            data[pos + 41],
        ]);
        if pos + 46 + name_len + extra_len + comment_len > cd_end {
            return Err("invalid zip archive (truncated entry)".into());
        }
        let raw_name = &data[pos + 46..pos + 46 + name_len];
        if raw_name.is_empty() || raw_name.contains(&0) {
            return Err("refused zip entry with empty or NUL name".into());
        }
        let name = std::str::from_utf8(raw_name)
            .map_err(|_| "refused zip entry with non-UTF-8 name".to_string())?;
        if name.starts_with('/') || name.starts_with('\\') || name.contains('\\') {
            return Err(format!("refused unsafe zip path: {name:?}"));
        }
        for comp in Path::new(name).components() {
            match comp {
                std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => {
                    return Err(format!("refused zip-slip path: {name:?}"));
                }
                _ => {}
            }
        }
        // Reject Unix symlinks and special device/FIFO/socket entries.
        if (ver_made_by >> 8) == 3 {
            let mode = (ext_attr >> 16) & 0o170000;
            if mode == 0o120000 {
                return Err(format!("refused symlink entry in zip: {name:?}"));
            }
            if mode != 0 && mode != 0o100000 && mode != 0o040000 {
                return Err(format!("refused special file entry in zip: {name:?}"));
            }
        }
        names.push(name.to_string());
        pos += 46 + name_len + extra_len + comment_len;
    }
    Ok(names)
}

/// Verify that `target` is a real absolute directory path (never a URI scheme or option flag) before `xdg-open`.
pub fn validate_open_dir(target: &str) -> Result<PathBuf, String> {
    let t = target.trim();
    if t.is_empty()
        || t.starts_with('-')
        || t.contains("://")
        || t.starts_with("file:")
        || t.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("refusing to open invalid directory path {t:?}"));
    }
    let p = Path::new(t);
    if !p.is_absolute() || !p.is_dir() {
        return Err(format!("directory does not exist: {}", p.display()));
    }
    Ok(p.to_path_buf())
}

/// Verify that a shortcut path belongs strictly to canonical `~/Desktop/nfua-game-*.desktop`
/// or `~/.local/share/applications/nfua-game-*.desktop` (never a symlink or arbitrary file).
pub fn is_fenced_game_shortcut(p: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(p) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !fname.starts_with("nfua-game-") || !fname.ends_with(".desktop") {
        return false;
    }
    let Ok(canon) = fs::canonicalize(p) else {
        return false;
    };
    let Some(parent) = canon.parent() else {
        return false;
    };
    let desktop = fs::canonicalize(paths::home_dir().join("Desktop"))
        .unwrap_or_else(|_| paths::home_dir().join("Desktop"));
    let apps = fs::canonicalize(paths::xdg_base(paths::XdgKind::Data).join("applications"))
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Data).join("applications"));
    parent == desktop || parent == apps
}

/// Wire `ask_password` setting to `pkcheck --action-id io.github.nfuaos.games.install --allow-user-interaction`.
pub fn verify_install_auth(ask_password: bool) -> Result<(), String> {
    if !ask_password {
        return Ok(());
    }
    if cfg!(test) || paths::in_test() {
        return Ok(());
    }
    let pkcheck = find_exe("pkcheck");
    verify_install_auth_with(ask_password, pkcheck.as_deref())
}

pub fn verify_install_auth_with(ask_password: bool, pkcheck_bin: Option<&Path>) -> Result<(), String> {
    if !ask_password {
        return Ok(());
    }
    let Some(bin) = pkcheck_bin else {
        return Err("pkcheck is not installed; cannot verify install password".into());
    };
    let pid = std::process::id().to_string();
    let status = Command::new(bin)
        .args([
            "--action-id",
            "io.github.nfuaos.games.install",
            "--process",
            &pid,
            "--allow-user-interaction",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("pkcheck failed to launch: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("Authentication cancelled or denied (polkit io.github.nfuaos.games.install)".into())
    }
}

fn write_shortcuts(
    name: &str,
    folder: &Path,
    icon_png: &Path,
    desktop: bool,
    menu: bool,
) -> Vec<String> {
    let mut created = Vec::new();
    let safe_name = sanitize_desktop_value(name);
    let gid = format!("local:{}", slug(&safe_name));
    let icon_s = if icon_png.is_file() {
        sanitize_desktop_value(&icon_png.to_string_lossy())
    } else {
        "applications-games".into()
    };
    let safe_folder = sanitize_desktop_value(&folder.to_string_lossy());
    let content = format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec=nfua-games --play {}\nIcon={}\nCategories=Game;\nTerminal=false\nX-NFUA-Game-Folder={}\n",
        safe_name,
        shell_quote(&gid),
        icon_s,
        safe_folder
    );
    let fname = format!("nfua-game-{}.desktop", slug(&safe_name));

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
    verify_install_auth(store::Settings::load().ask_password)?;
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
        // Overwatch: DirectX 12 is baked into the new prefix before anything runs in it.
        if plan_is_overwatch(&plan) && plan.mode != "run-once" {
            match prebake_prefix_ini(&plan.prefix) {
                Ok(msg) => emit("step", &msg),
                Err(e) => emit("warning", &format!("DirectX 12 could not be set: {e}")),
            }
            if let Some(note) = plan.prebake.first().filter(|_| plan.tool.as_ref().is_none_or(|t| !recipes::is_ge_name(&t.name))) {
                emit("warning", note);
            }
        }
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

    // Overwatch (named so, or its program chosen here after a launcher's setup): DirectX 12 is
    // baked into the prefix before the first start.
    let mut prebake: Vec<String> = Vec::new();
    if !is_linux && recipes::is_overwatch(None, &[name.as_str(), &exe.to_string_lossy()]) {
        match prebake_prefix_ini(&folder.join("prefix")) {
            Ok(msg) => prebake.push(msg),
            Err(e) => prebake.push(format!("DirectX 12 could not be set: {e}")),
        }
        let tool_name = rec.get("tool").and_then(|t| t.get("name")).and_then(Value::as_str).unwrap_or("");
        if tool_name.is_empty() {
            prebake.push(recipes::GE_MISSING.to_string());
        } else if !recipes::is_ge_name(tool_name) {
            prebake.push(format!("{tool_name} is used: Overwatch is most stable on GE-Proton"));
        }
    }

    let script = launcher_text(&LauncherSpec {
        name: &name,
        exe: &exe,
        folder,
        tool_path: tool_path.as_deref(),
        steam_root: steam_root.as_deref(),
        is_linux_native: is_linux,
        sandbox_on: sb_on,
        network: sb_net,
        writable: &writable,
        dlls: &dlls,
    })?;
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
        "prebake": prebake,
    }))
}

fn fix_dlls(rec: &Value) -> Vec<String> {
    let mut set = HashSet::new();
    if let Some(arr) = rec.get("fixes").and_then(Value::as_array) {
        for fx in arr {
            if fx.get("dll_overrides_enabled").and_then(Value::as_bool) != Some(true) {
                continue;
            }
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
                    if is_fenced_game_shortcut(&p) && !trash.contains(&p) {
                        trash.push(p);
                    }
                }
            }
        }
    }
    if !game.desktop.is_empty() {
        let p = PathBuf::from(&game.desktop);
        if is_fenced_game_shortcut(&p) && !trash.contains(&p) {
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

#[allow(dead_code)]
pub fn fix_add(game: &Game, tag: &str) -> Result<Value, String> {
    fix_add_with_opt_in(game, tag, false)
}

fn copy_staging_to_target(stage: &Path, target: &Path) -> Result<(), String> {
    let mut stack = vec![(stage.to_path_buf(), target.to_path_buf())];
    while let Some((src_dir, dst_dir)) = stack.pop() {
        fs::create_dir_all(&dst_dir).map_err(|e| format!("create {}: {e}", dst_dir.display()))?;
        let rd = fs::read_dir(&src_dir).map_err(|e| format!("read staging dir: {e}"))?;
        for ent in rd.flatten() {
            let src_p = ent.path();
            let dst_p = dst_dir.join(ent.file_name());
            let meta = fs::symlink_metadata(&src_p)
                .map_err(|e| format!("stat {}: {e}", src_p.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!("refused symlink produced during extraction: {}", src_p.display()));
            }
            if meta.is_dir() {
                stack.push((src_p, dst_p));
            } else if meta.is_file() {
                if fs::symlink_metadata(&dst_p).is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err(format!("refused overwriting symlink at {}", dst_p.display()));
                }
                fs::copy(&src_p, &dst_p)
                    .map_err(|e| format!("install {}: {e}", dst_p.display()))?;
            }
        }
    }
    Ok(())
}

pub fn fix_add_with_opt_in(
    game: &Game,
    tag: &str,
    allow_dll_overrides: bool,
) -> Result<Value, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    if !valid_fix_tag(tag) {
        return Err(format!(
            "invalid release tag {tag:?}: must match ^[A-Za-z0-9._-]{{1,64}}$ without '..'"
        ));
    }
    verify_install_auth(store::Settings::load().ask_password)?;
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
    let tmp_zip = folder.join(format!(".fix-{}-{tag}.zip", std::process::id()));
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

    // Always verify SHA-256 in-process in Rust (never fail open if `sha256sum` is absent).
    let got = match sha256_file(&tmp_zip) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(&tmp_zip);
            return Err(e);
        }
    };
    if got != expected_sha.to_ascii_lowercase() {
        let _ = fs::remove_file(&tmp_zip);
        return Err(format!("checksum mismatch: expected {expected_sha}, got {got}"));
    }

    // Validate all zip central-directory entries before extracting (no .., no absolute paths, no symlinks).
    if let Err(e) = validate_zip_entries(&tmp_zip) {
        let _ = fs::remove_file(&tmp_zip);
        return Err(e);
    }

    // Extract into a private 0700 staging directory first, verify no symlinks, then install.
    let stage_dir = folder.join(format!(".fix-stage-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&stage_dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&stage_dir)
        .map_err(|e| {
            let _ = fs::remove_file(&tmp_zip);
            format!("create staging dir: {e}")
        })?;
    let ok = Command::new(unzip)
        .args(["-o", "-q"])
        .arg(&tmp_zip)
        .arg("-d")
        .arg(&stage_dir)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = fs::remove_file(&tmp_zip);
    if !ok {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err("unzip failed".into());
    }
    let copy_res = copy_staging_to_target(&stage_dir, &target_dir);
    let _ = fs::remove_dir_all(&stage_dir);
    copy_res?;

    // Detect loader DLLs in target_dir, but require explicit opt-in before enabling WINEDLLOVERRIDES.
    let mut detected_dlls = Vec::new();
    if let Ok(rd) = fs::read_dir(&target_dir) {
        for ent in rd.flatten() {
            let n = ent.file_name().to_string_lossy().to_ascii_lowercase();
            if let Some(stem) = n.strip_suffix(".dll") {
                if LOADER_DLLS.contains(&stem) {
                    detected_dlls.push(stem.to_string());
                }
            }
        }
    }
    detected_dlls.sort();
    detected_dlls.dedup();
    let enabled_dlls = if allow_dll_overrides {
        detected_dlls.clone()
    } else {
        Vec::new()
    };

    let entry = json!({
        "name": chosen["release"],
        "tag": tag,
        "target": target_dir.to_string_lossy(),
        "dlls": enabled_dlls,
        "detected_dlls": detected_dlls,
        "dll_overrides_enabled": allow_dll_overrides,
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
            let tmp = p.with_extension("json.tmp");
            if fs::write(&tmp, &body).is_ok() {
                let _ = fs::rename(&tmp, &p);
            } else {
                let _ = fs::write(&p, body);
            }
        }
        if let Some(pre) = find_exe("nfua-presets") {
            let _ = Command::new(pre)
                .arg("--recover")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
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
            let dir = validate_open_dir(&game.folder)?;
            let dir_s = dir.to_string_lossy().into_owned();
            (
                vec!["xdg-open".into(), dir_s.clone()],
                format!("Open game folder {dir_s}"),
            )
        }
        "prefix" => {
            if game.prefix.is_empty() {
                return Err("this game has no compatibility prefix".into());
            }
            let c_drive = Path::new(&game.prefix).join("pfx/drive_c");
            let raw_target = if c_drive.is_dir() {
                c_drive.to_string_lossy().into_owned()
            } else {
                game.prefix.clone()
            };
            let dir = validate_open_dir(&raw_target)?;
            let target = dir.to_string_lossy().into_owned();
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
            let dir = validate_open_dir(&game.folder)?;
            let log_p = dir.join("install.log");
            let target = if log_p.is_file()
                && !fs::symlink_metadata(&log_p).is_ok_and(|m| m.file_type().is_symlink())
            {
                log_p.to_string_lossy().into_owned()
            } else {
                dir.to_string_lossy().into_owned()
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

/// The command PLAY runs. Steam's own games get their settings from Steam's launch option
/// (`nfua-games --run %command%`); every other game (other launchers, local, compatibility
/// layer, custom) is started through `nfua-games --run --game <id> -- ...` so its profile is applied
/// strictly before it starts and put back when it quits.
pub fn play_argv(game: &Game, self_argv: &[String]) -> Vec<String> {
    if game.source == "steam" || game.launch.is_empty() {
        return game.launch.clone();
    }
    let mut wrapped = self_argv.to_vec();
    wrapped.extend(["--run".into(), "--game".into(), game.id.clone(), "--".into()]);
    wrapped.extend(game.launch.iter().cloned());
    wrapped
}

pub fn play_game(game: &Game, wait: bool) -> Result<i32, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    if game.launch.is_empty() {
        return Err(format!("{} has no launch command", game.name));
    }
    let argv = play_argv(game, &paths::self_exec_argv(APP));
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
    fn test_play_argv_wraps_every_non_steam_source() {
        let me = vec!["/opt/nfua/nfua-shell".to_string(), "nfua-games".to_string()];
        for (source, launch) in [
            ("local", vec!["/games/x/start.sh".to_string()]),
            ("epic", vec!["epic-launcher".to_string(), "com.epicgames.launcher://apps/x?action=launch".to_string()]),
            ("heroic", vec!["heroic".to_string(), "heroic://launch/legendary/x".to_string()]),
            ("lutris", vec!["lutris".to_string(), "lutris:rungame/x".to_string()]),
            ("shortcut", vec!["steam".to_string(), "steam://rungameid/1".to_string()]),
        ] {
            let mut g = crate::library::Game::for_tests(source, launch.clone());
            g.id = format!("{source}:x");
            let argv = play_argv(&g, &me);
            assert_eq!(&argv[..2], &me[..], "{source}");
            assert_eq!(argv[2..6], ["--run", "--game", &g.id, "--"], "{source}");
            assert_eq!(&argv[6..], &launch[..], "{source}");
        }
        let steam = crate::library::Game::for_tests("steam", vec!["steam".into(), "steam://rungameid/10".into()]);
        assert_eq!(play_argv(&steam, &me), steam.launch);
        assert!(play_argv(&crate::library::Game::for_tests("local", vec![]), &me).is_empty());
    }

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
            let no_net = sandbox_base_argv(std::slice::from_ref(&prefix), false, None, None, Some(&setup_exe)).unwrap();
            assert!(no_net.iter().any(|w| w == "--unshare-net"));
            assert!(no_net.iter().any(|w| w == "--unshare-pid"));
            let with_net = sandbox_base_argv(&[prefix], true, None, None, Some(&setup_exe)).unwrap();
            assert!(!with_net.iter().any(|w| w == "--unshare-net"));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_overwatch_setup_plan_prebakes_dx12_into_the_new_prefix() {
        let dir = std::env::temp_dir().join(format!("nfua-games-setup-ow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("Overwatch.exe");
        fs::write(&exe, b"MZ\0\0").unwrap();
        let req = SetupRequest {
            path: exe.clone(),
            mode: Some("add".into()),
            name: Some("Overwatch 2".into()),
            folder: Some(dir.join("lib/Overwatch 2")),
            sandbox: Some(false),
            ..Default::default()
        };
        let plan = make_plan(&req);
        assert!(plan_is_overwatch(&plan));
        assert_eq!(plan.prebake.len(), 2, "{:?}", plan.prebake);
        let want = dir.join("lib/Overwatch 2/prefix/pfx/drive_c/users/steamuser/Documents/Overwatch/Settings/Settings_v0.ini");
        assert!(plan.prebake[1].contains(&want.to_string_lossy().into_owned()), "{}", plan.prebake[1]);
        assert!(plan.to_json()["prebake"].is_array());
        // Planning writes nothing.
        assert!(!dir.join("lib").exists());
        // The prefix step itself (what run_setup does right after making the prefix).
        let msg = prebake_prefix_ini(&plan.prefix).unwrap();
        assert!(msg.starts_with("DirectX 12 set"), "{msg}");
        assert_eq!(
            fs::read_to_string(&want).unwrap(),
            "[Render.13]\nGraphicsAPI = \"Dx12\"\nFullscreenWindow = \"1\"\nFullscreenWindowEnabled = \"0\"\nWindowedFullscreen = \"1\"\n"
        );
        assert!(prebake_prefix_ini(&plan.prefix).unwrap().starts_with("DirectX 12 already set"));

        // Another game gets no prebake.
        let other = dir.join("Other.exe");
        fs::write(&other, b"MZ\0\0").unwrap();
        let plan = make_plan(&SetupRequest {
            path: other,
            mode: Some("add".into()),
            name: Some("Other Game".into()),
            folder: Some(dir.join("lib/Other")),
            sandbox: Some(false),
            ..Default::default()
        });
        assert!(plan.prebake.is_empty());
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

        let txt = launcher_text(&LauncherSpec {
            name: "Alpha Game",
            exe: &exe,
            folder: &gdir,
            tool_path: Some(Path::new("/opt/GE-Proton")),
            steam_root: Some(Path::new("/opt/steam")),
            is_linux_native: false,
            sandbox_on: false,
            network: false,
            writable: &[gdir.join("prefix")],
            dlls: &["dinput8".into()],
        })
        .unwrap();
        assert!(txt.contains("WINEDLLOVERRIDES=\"${WINEDLLOVERRIDES:-dinput8=n,b}\""));
        assert!(txt.contains("GAME_EXE=\"$DIR\"/game/alpha.exe"));

        // Unsafe DLL name refused
        assert!(launcher_text(&LauncherSpec {
            name: "Alpha",
            exe: &exe,
            folder: &gdir,
            tool_path: None,
            steam_root: None,
            is_linux_native: false,
            sandbox_on: false,
            network: false,
            writable: &[],
            dlls: &["bad;rm -rf /".into()],
        })
        .is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_fix_security_tag_sha256_zip_slip_symlinks_and_dll_opt_in() {
        // 1. Tag validation
        assert!(valid_fix_tag("v1.2.3-rc_1"));
        assert!(!valid_fix_tag(""));
        assert!(!valid_fix_tag("../evil"));
        assert!(!valid_fix_tag(".hidden"));
        assert!(!valid_fix_tag("a/b"));
        assert!(!valid_fix_tag("a;rm -rf /"));
        assert!(!valid_fix_tag(&"a".repeat(65)));

        // 2. Pure-Rust SHA-256 NIST test vectors
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // 3. Minimal ZIP builder to verify zip-slip, absolute path, and symlink rejection
        let build_zip = |name: &str, ver_made_by: u16, ext_attr: u32| -> Vec<u8> {
            let nb = name.as_bytes();
            let mut z = Vec::new();
            // Local file header
            z.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            z.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            z.extend_from_slice(&[0; 12]);
            z.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(nb);
            let cd_off = z.len() as u32;
            // Central directory header
            z.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            z.extend_from_slice(&ver_made_by.to_le_bytes());
            z.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            z.extend_from_slice(&[0; 12]);
            z.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(&ext_attr.to_le_bytes());
            z.extend_from_slice(&0u32.to_le_bytes());
            z.extend_from_slice(nb);
            let cd_sz = (z.len() as u32) - cd_off;
            // EOCD
            z.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(&1u16.to_le_bytes());
            z.extend_from_slice(&1u16.to_le_bytes());
            z.extend_from_slice(&cd_sz.to_le_bytes());
            z.extend_from_slice(&cd_off.to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z
        };
        let dir = env::temp_dir().join(format!("nfua-games-zip-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let safe_z = dir.join("safe.zip");
        fs::write(&safe_z, build_zip("scripts/fix.ini", (3 << 8) | 20, 0o100644 << 16)).unwrap();
        assert!(validate_zip_entries(&safe_z).is_ok());

        for (tag, name, ver, attr) in [
            ("slip", "../evil.dll", (3 << 8) | 20, 0o100644 << 16),
            ("abs", "/etc/evil", (3 << 8) | 20, 0o100644 << 16),
            ("sym", "link.dll", (3 << 8) | 20, 0o120777 << 16),
        ] {
            let p = dir.join(format!("{tag}.zip"));
            fs::write(&p, build_zip(name, ver, attr)).unwrap();
            assert!(validate_zip_entries(&p).is_err(), "must reject {tag}");
        }

        // 4. WINEDLLOVERRIDES requires explicit dll_overrides_enabled == true opt-in
        let rec_no_opt = json!({"fixes": [{"dlls": ["dinput8"], "dll_overrides_enabled": false}]});
        assert!(fix_dlls(&rec_no_opt).is_empty());
        let rec_opt = json!({"fixes": [{"dlls": ["dinput8"], "dll_overrides_enabled": true}]});
        assert_eq!(fix_dlls(&rec_opt), vec!["dinput8".to_string()]);

        // 5. Desktop value sanitization strips \r, \n, \0, C0 controls
        assert_eq!(
            sanitize_desktop_value("Game\r\nExec=evil\0\x1bName"),
            "GameExec=evilName"
        );

        // 6. validate_open_dir rejects URI schemes and non-directories
        assert!(validate_open_dir("https://example.com").is_err());
        assert!(validate_open_dir("file:///etc/passwd").is_err());
        assert!(validate_open_dir("-flag").is_err());
        assert!(validate_open_dir(&dir.to_string_lossy()).is_ok());

        // 7. is_fenced_game_shortcut refuses arbitrary paths
        let fake_secret = dir.join("nfua-game-evil.desktop");
        fs::write(&fake_secret, "[Desktop Entry]\n").unwrap();
        assert!(!is_fenced_game_shortcut(&fake_secret));

        // 8. verify_install_auth_with wires pkcheck when ask_password=true
        assert!(verify_install_auth_with(false, None).is_ok());
        assert!(verify_install_auth_with(true, None).is_err());
        assert!(verify_install_auth_with(true, Some(Path::new("/bin/true"))).is_ok());
        assert!(verify_install_auth_with(true, Some(Path::new("/bin/false"))).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
