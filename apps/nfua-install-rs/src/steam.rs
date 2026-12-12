//! One-click Steam set-up for the current user.
//!
//! The distribution's `steam-installer` package only holds a wrapper script: its first start asks
//! "Install?" again and then downloads the client. [`bootstrap`] does that step right after the
//! package is installed, with the address and SHA-256 the (apt-signed) wrapper itself pins, so the
//! first Launch opens the client. The second half merges GE-Proton into Steam's `config.vdf` as the
//! default compatibility tool, changing nothing else in that file, and turns shader pre-caching off
//! unless the user already chose otherwise.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nfua_common_rs::paths::{self, XdgKind};

use crate::deb;
use crate::dpkg;
use crate::geproton::{self, STEAM_SUBDIRS};

/// Everything the client needs: the wrapper, controller udev rules, and both library sets.
pub const PACKAGES: [&str; 4] = ["steam-installer", "steam-devices", "steam-libs:amd64", "steam-libs:i386"];

const WRAPPER: &str = "/usr/games/steam";
const BOOTSTRAP_HOST: &str = "repo.steampowered.com";
const BOOTSTRAP_MEMBER: &str = "steam-launcher/bootstraplinux_ubuntu12_32.tar.xz";
const MAX_BOOTSTRAP_BYTES: u64 = 256 * 1024 * 1024;
/// The wrapper treats a home without any of these as a new installation and asks its question.
const NEEDED: [&str; 4] = [
    "steam.sh",
    "ubuntu12_32/steam",
    "ubuntu12_32/steam-runtime/run.sh",
    "ubuntu12_32/steam-runtime/setup.sh",
];

/// True when apt may install 32-bit packages here.
pub fn i386_enabled() -> bool {
    fs::read_to_string(dpkg::root_path("/var/lib/dpkg/arch"))
        .is_ok_and(|t| t.lines().any(|l| l.trim() == "i386"))
}

// --------------------------------------------------------------------------- First-run bootstrap

/// The download the wrapper script pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bootstrap {
    pub version: String,
    pub url: String,
    pub sha256: String,
}

pub fn parse_wrapper(script: &str) -> Option<Bootstrap> {
    let var = |name: &str| {
        script
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix("=\"")?.strip_suffix('"'))
    };
    let version = var("version")?.to_string();
    let sha256 = var("sha256")?.to_ascii_lowercase();
    let url = var("url")?.replace("${version}", &version);
    let ok = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()) && !url.contains('$');
    ok.then_some(Bootstrap { version, url, sha256 })
}

/// Pick the installation folder exactly like the wrapper does and set up `~/.steam`'s two links.
fn ensure_steam_dir(home: &Path) -> std::io::Result<PathBuf> {
    let control = home.join(".steam");
    fs::create_dir_all(&control)?;
    let (steam, root) = (control.join("steam"), control.join("root"));
    for link in [&steam, &root] {
        if link.is_symlink() && !link.exists() {
            fs::remove_file(link)?;
        }
    }
    let dir = if steam.is_symlink() {
        fs::canonicalize(&steam)?
    } else if root.is_symlink() {
        fs::canonicalize(&root)?
    } else if steam.is_dir() {
        control.clone()
    } else {
        control.join("debian-installation")
    };
    fs::create_dir_all(&dir)?;
    for link in [&steam, &root] {
        if !link.is_dir() {
            symlink(&dir, link)?;
        }
    }
    Ok(dir)
}

fn is_bootstrapped(dir: &Path) -> bool {
    NEEDED
        .iter()
        .all(|n| fs::metadata(dir.join(n)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

fn untar(archive: &Path, dest: &Path, member: Option<&str>) -> Result<(), String> {
    let mut cmd = Command::new("tar");
    cmd.arg("-C").arg(dest).arg("--no-same-owner").arg("-xf").arg(archive);
    if let Some(m) = member {
        cmd.arg("--").arg(m);
    }
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Steam could not be unpacked: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("Steam could not be unpacked: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Check the downloaded archive and unpack the client into `dir`.
fn unpack_bootstrap(archive: &Path, sha256: &str, work: &Path, dir: &Path) -> Result<(), String> {
    let (_, got) = deb::sha256_file(archive)?;
    if !got.eq_ignore_ascii_case(sha256) {
        return Err("The Steam download does not match its checksum and was not used.".to_string());
    }
    untar(archive, work, Some(BOOTSTRAP_MEMBER))?;
    let inner = work.join(BOOTSTRAP_MEMBER);
    untar(&inner, dir, None)?;
    // The client's own start script restores itself from this copy.
    fs::copy(&inner, dir.join("bootstrap.tar.xz")).map_err(|e| format!("Steam could not be unpacked: {e}"))?;
    if is_bootstrapped(dir) {
        Ok(())
    } else {
        Err("The Steam download is incomplete.".to_string())
    }
}

/// Download and unpack the Steam client so the first Launch needs no second "Install" click.
/// Does nothing when the client is already there.
pub fn bootstrap(cancelled: &AtomicBool, mut on_progress: impl FnMut(String)) -> Result<(), String> {
    let script = fs::read_to_string(dpkg::root_path(WRAPPER))
        .map_err(|e| format!("The Steam start script could not be read: {e}"))?;
    let home = paths::home_dir();
    let dir = ensure_steam_dir(&home).map_err(|e| format!("The Steam folder could not be created: {e}"))?;
    if is_bootstrapped(&dir) {
        return Ok(());
    }
    let b = parse_wrapper(&script).ok_or("The Steam start script names no download.")?;
    deb::validate_https_url(&b.url, &[BOOTSTRAP_HOST.to_string()])?;

    let work = paths::xdg_base(XdgKind::Cache)
        .join("nfua/install/downloads")
        .join(format!("steam-{}", deb::new_token()));
    fs::create_dir_all(&work).map_err(|e| format!("could not create download dir: {e}"))?;
    let res = (|| {
        let _ = fs::set_permissions(&work, fs::Permissions::from_mode(0o700));
        let archive = work.join("steam.tar.gz");
        on_progress(format!("Downloading the Steam client {}...", b.version));
        let mut child = Command::new("curl")
            .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--max-redirs", "5"])
            .args(["--connect-timeout", "20", "--max-filesize", &MAX_BOOTSTRAP_BYTES.to_string()])
            .args(["--speed-limit", deb::STALL_BYTES_PER_SEC, "--speed-time", deb::STALL_SECS])
            .args(["-A", "nfua-install", "-o"])
            .arg(&archive)
            .args(["--", &b.url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("could not run curl: {e}"))?;
        let status = loop {
            if cancelled.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Download cancelled.".to_string());
            }
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => std::thread::sleep(Duration::from_millis(40)),
                Err(e) => return Err(format!("Download interrupted: {e}")),
            }
        };
        if !status.success() {
            return Err(deb::download_error_message("The Steam client", status.code(), ""));
        }
        on_progress("Checking and unpacking the Steam client...".to_string());
        unpack_bootstrap(&archive, &b.sha256, &work, &dir)
    })();
    let _ = fs::remove_dir_all(&work);
    res
}

// --------------------------------------------------------------------------- VDF (KeyValues text)

const DEFAULT_PATH: [&str; 6] = ["InstallConfigStore", "Software", "Valve", "Steam", "CompatToolMapping", "0"];
const SHADER_PATH: [&str; 5] = ["InstallConfigStore", "Software", "Valve", "Steam", "ShaderCacheManager"];
const SHADER_OFF: [(&str, &str); 2] = [("DisableShaderCache", "1"), ("EnableShaderBackgroundProcessing", "0")];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Text,
    Open,
    Close,
}

/// One token with its byte range in the source (quotes included).
#[derive(Debug, Clone, Copy)]
struct Token {
    tok: Tok,
    start: usize,
    end: usize,
}

struct Vdf<'a> {
    src: &'a str,
    toks: Vec<Token>,
}

/// A key's value: a block's inner token range plus its closing brace, or a plain text token.
#[derive(Debug, Clone, Copy)]
enum Val {
    Block { first: usize, close: usize },
    Text(usize),
}

impl<'a> Vdf<'a> {
    fn parse(src: &'a str) -> Result<Self, String> {
        let b = src.as_bytes();
        let mut toks = Vec::new();
        let mut depth = 0usize;
        // A byte-order mark (left by some text editors) is not part of the first name.
        let mut i = if src.starts_with('\u{feff}') { 3 } else { 0 };
        while i < b.len() {
            let start = i;
            let tok = match b[i] {
                c if c.is_ascii_whitespace() => {
                    i += 1;
                    continue;
                }
                b'/' if b.get(i + 1) == Some(&b'/') => {
                    while i < b.len() && b[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                // Platform condition such as [$LINUX]
                b'[' => {
                    while i < b.len() && b[i] != b']' {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                b'{' => {
                    depth += 1;
                    i += 1;
                    Tok::Open
                }
                b'}' => {
                    depth = depth.checked_sub(1).ok_or("unexpected } in the file")?;
                    i += 1;
                    Tok::Close
                }
                b'"' => {
                    i += 1;
                    while i < b.len() && b[i] != b'"' {
                        i += if b[i] == b'\\' { 2 } else { 1 };
                    }
                    if i >= b.len() {
                        return Err("a text in the file is not closed".to_string());
                    }
                    i += 1;
                    Tok::Text
                }
                _ => {
                    while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'{' | b'}' | b'"') {
                        i += 1;
                    }
                    Tok::Text
                }
            };
            toks.push(Token { tok, start, end: i });
        }
        if depth != 0 {
            return Err("a block in the file is not closed".to_string());
        }
        Ok(Self { src, toks })
    }

    fn text(&self, i: usize) -> &'a str {
        let t = self.toks[i];
        self.src[t.start..t.end].trim_matches('"')
    }

    /// `(key token, value)` pairs of the block that starts at token `first`.
    fn entries(&self, first: usize) -> Result<Vec<(usize, Val)>, String> {
        let mut out = Vec::new();
        let mut i = first;
        while i < self.toks.len() && self.toks[i].tok != Tok::Close {
            if self.toks[i].tok != Tok::Text {
                return Err("a block in the file has no name".to_string());
            }
            match self.toks.get(i + 1).map(|t| t.tok) {
                Some(Tok::Text) => {
                    out.push((i, Val::Text(i + 1)));
                    i += 2;
                }
                Some(Tok::Open) => {
                    let mut depth = 0usize;
                    let mut j = i + 1;
                    loop {
                        match self.toks[j].tok {
                            Tok::Open => depth += 1,
                            Tok::Close => depth -= 1,
                            Tok::Text => {}
                        }
                        if depth == 0 {
                            break;
                        }
                        j += 1;
                    }
                    out.push((i, Val::Block { first: i + 2, close: j }));
                    i = j + 1;
                }
                _ => return Err("a name in the file has no value".to_string()),
            }
        }
        Ok(out)
    }

    /// Steam compares key names without case.
    fn find(&self, first: usize, key: &str) -> Result<Option<Val>, String> {
        Ok(self
            .entries(first)?
            .into_iter()
            .find(|(k, _)| self.text(*k).eq_ignore_ascii_case(key))
            .map(|(_, v)| v))
    }
}

/// The tool mapped to "0" (every title without its own choice); `None` when nothing is set.
pub fn default_compat_tool(text: &str) -> Result<Option<String>, String> {
    let v = Vdf::parse(text)?;
    let mut first = 0;
    for key in DEFAULT_PATH {
        match v.find(first, key)? {
            Some(Val::Block { first: f, .. }) => first = f,
            _ => return Ok(None),
        }
    }
    Ok(match v.find(first, "name")? {
        Some(Val::Text(i)) if !v.text(i).is_empty() => Some(v.text(i).to_string()),
        _ => None,
    })
}

/// Return `text` with CompatToolMapping → "0" set to `tool` at global fallback priority ("75",
/// so non-native titles use `tool` while native Linux builds stay native instead of being
/// forced into a compatibility layer). Every other byte stays as it is.
pub fn set_default_compat_tool(text: &str, tool: &str) -> Result<String, String> {
    if tool.is_empty() || tool.contains(['"', '\\', '\n', '{', '}']) {
        return Err("invalid compatibility tool name".to_string());
    }
    merge_pairs(text, &DEFAULT_PATH, &[("name", tool), ("config", ""), ("priority", "75")], true)
}

/// Return `text` with the block at `path` holding every `want` pair: missing blocks and keys are
/// added as new lines, keys that exist get the wanted value only when `replace` is set. Every other
/// byte stays as it is.
fn merge_pairs(text: &str, path: &[&str], want: &[(&str, &str)], replace: bool) -> Result<String, String> {
    let tabs = |n: usize| "\t".repeat(n);
    let pairs = |depth: usize, list: &[(&str, &str)]| -> String {
        list.iter().map(|(k, v)| format!("{}\"{k}\"\t\t\"{v}\"\n", tabs(depth))).collect()
    };
    // path[from..] as nested blocks, outermost at depth `from`.
    let nested = |from: usize| -> String {
        let n = path.len();
        let mut s = String::new();
        for (d, key) in path.iter().enumerate().skip(from) {
            s.push_str(&format!("{0}\"{key}\"\n{0}{{\n", tabs(d)));
        }
        s.push_str(&pairs(n, want));
        for d in (from..n).rev() {
            s.push_str(&format!("{}}}\n", tabs(d)));
        }
        s
    };
    // Insert `add` as the last lines before the closing brace at byte `brace`.
    let insert = |brace: usize, depth: usize, add: &str| -> String {
        let line = text[..brace].rfind('\n').map_or(0, |i| i + 1);
        if text[line..brace].trim().is_empty() {
            format!("{}{add}{}", &text[..line], &text[line..])
        } else {
            format!("{}\n{add}{}{}", &text[..brace], tabs(depth), &text[brace..])
        }
    };

    let v = Vdf::parse(text)?;
    if v.toks.is_empty() {
        return Ok(format!("{text}{}", nested(0)));
    }
    let (mut first, mut close) = (0, None);
    for (depth, key) in path.iter().enumerate() {
        match (v.find(first, key)?, close) {
            (Some(Val::Block { first: f, close: c }), _) => (first, close) = (f, Some(c)),
            (Some(Val::Text(_)), _) => return Err(format!("{key} is not a block in this file")),
            (None, Some(c)) => return Ok(insert(v.toks[c].start, depth - 1, &nested(depth))),
            (None, None) => return Err("this is not a Steam configuration file".to_string()),
        }
    }
    let close = close.ok_or("this is not a Steam configuration file")?;

    let mut missing = Vec::new();
    let mut edits = Vec::new();
    for &(k, val) in want {
        match v.find(first, k)? {
            Some(Val::Text(i)) if replace => edits.push((v.toks[i], val)),
            Some(Val::Text(_)) => {}
            Some(Val::Block { .. }) => return Err(format!("{k} is a block in this file")),
            None => missing.push((k, val)),
        }
    }
    // Back to front, so earlier byte positions stay valid.
    let mut out = if missing.is_empty() {
        text.to_string()
    } else {
        insert(v.toks[close].start, path.len() - 1, &pairs(path.len(), &missing))
    };
    edits.sort_by_key(|(t, _)| std::cmp::Reverse(t.start));
    for (t, val) in edits {
        out.replace_range(t.start..t.end, &format!("\"{val}\""));
    }
    Ok(out)
}

/// Value of `key` in the block at `path`; `None` when the block or the key is missing.
fn value_at(text: &str, path: &[&str], key: &str) -> Result<Option<String>, String> {
    let v = Vdf::parse(text)?;
    let mut first = 0;
    for p in path {
        match v.find(first, p)? {
            Some(Val::Block { first: f, .. }) => first = f,
            _ => return Ok(None),
        }
    }
    Ok(match v.find(first, key)? {
        Some(Val::Text(i)) => Some(v.text(i).to_string()),
        _ => None,
    })
}

/// Return `text` with Steam's "Enable Shader Pre-Caching" off (and its background processing with
/// it), the way Steam's own Downloads setting writes it. A `DisableShaderCache` that is already in
/// the file is the user's own choice: then nothing changes. Every other byte stays as it is.
pub fn disable_shader_precaching_in_text(text: &str) -> Result<String, String> {
    if value_at(text, &SHADER_PATH, "DisableShaderCache")?.is_some() {
        return Ok(text.to_string());
    }
    merge_pairs(text, &SHADER_PATH, &SHADER_OFF, false)
}

/// The name Steam knows a tool folder by (`compatibilitytool.vdf`), else the folder's own name.
pub fn tool_name(dir: &Path) -> String {
    let named = || -> Option<String> {
        let text = fs::read_to_string(dir.join("compatibilitytool.vdf")).ok()?;
        let v = Vdf::parse(&text).ok()?;
        let Val::Block { first, .. } = v.find(0, "compatibilitytools").ok()?? else { return None };
        let Val::Block { first, .. } = v.find(first, "compat_tools").ok()?? else { return None };
        let (key, _) = *v.entries(first).ok()?.first()?;
        Some(v.text(key).to_string())
    };
    named()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| dir.file_name().unwrap_or_default().to_string_lossy().into_owned())
}

// --------------------------------------------------------------------------- Default tool on disk

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultOutcome {
    /// GE-Proton is the default now (or already was).
    Set,
    /// The user chose another tool; nothing was changed.
    KeptOther(String),
    /// Steam rewrites the file when it closes, so a change now would be lost.
    SteamRunning,
    /// The build needs Steam Linux Runtime 4.0, which this Steam does not have. As the default it would
    /// keep every title from starting, native ones too.
    NeedsRuntime4,
    NoSteam,
}

pub const RUNTIME4_NOTE: &str = "It is not Steam's default: it needs Steam Linux Runtime 4.0, which is not \
                                 installed here, and games would not start";

pub fn steam_running(home: &Path) -> bool {
    let pid = fs::read_to_string(home.join(".steam/steam.pid")).unwrap_or_default();
    let pid = pid.trim();
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "steam")
}

/// `config.vdf` of every Steam installation in `home`, each real file once.
fn config_files(home: &Path) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    STEAM_SUBDIRS
        .iter()
        .filter_map(|sub| fs::canonicalize(home.join(sub)).ok())
        .filter(|root| root.is_dir() && seen.insert(root.clone()))
        .map(|root| root.join("config/config.vdf"))
        .collect()
}

/// Write `new` atomically, keeping the mode of the file it replaces. The first time App Installer
/// changes a file the user already had, that file is copied to `config.vdf.nfua-backup`; later
/// changes (shader setting, then GE-Proton, then a newer GE-Proton) keep that copy, so the backup
/// always holds the user's own settings rather than an earlier App Installer edit.
fn write_config(path: &Path, old: Option<&str>, new: &str) -> std::io::Result<()> {
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let backup = path.with_extension("vdf.nfua-backup");
    if old.is_some() && fs::symlink_metadata(&backup).is_err() {
        fs::copy(path, &backup)?;
    }
    let mode = fs::metadata(path).map_or(0o600, |m| m.permissions().mode() & 0o777);
    let tmp = path.with_extension(format!("vdf.{}.tmp", std::process::id()));
    let done = (|| {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(new.as_bytes())?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

/// Whether an installed copy of `tool` asks for Steam Linux Runtime 4.0.
fn tool_needs_runtime4(home: &Path, tool: &str) -> bool {
    geproton::target_compat_dirs(Some(home))
        .iter()
        .filter_map(|d| fs::read_dir(d).ok())
        .flat_map(|rd| rd.flatten())
        .map(|e| e.path())
        .any(|d| d.is_dir() && tool_name(&d) == tool && geproton::requires_runtime4(&d))
}

/// Make `tool` Steam's default compatibility tool. Unless `replace_other` is set, a default that is
/// not a GE-Proton build is the user's own choice and stays. A Steam that lacks the runtime the build
/// needs is never changed.
pub fn apply_default(home: &Path, tool: &str, replace_other: bool) -> Result<DefaultOutcome, String> {
    let files = config_files(home);
    if files.is_empty() {
        return Ok(DefaultOutcome::NoSteam);
    }
    let needs_runtime4 = tool_needs_runtime4(home, tool);
    let mut blocked = false;
    let mut kept = None;
    let mut changes = Vec::new();
    for path in files {
        let root = path.ancestors().nth(2).unwrap_or(home);
        if needs_runtime4 && !geproton::steam_runtime4_ready(root) {
            blocked = true;
            continue;
        }
        let fail = |e: String| format!("{} was not changed: {e}", path.display());
        let old = match fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(fail(e.to_string())),
        };
        let text = old.as_deref().unwrap_or("");
        match default_compat_tool(text).map_err(fail)? {
            Some(cur) if cur == tool => continue,
            Some(cur) if !replace_other && !cur.to_ascii_lowercase().starts_with("ge-proton") => {
                kept = Some(cur);
                continue;
            }
            _ => {}
        }
        let new = set_default_compat_tool(text, tool).map_err(fail)?;
        changes.push((path.clone(), old, new));
    }
    if !changes.is_empty() && steam_running(home) {
        return Ok(DefaultOutcome::SteamRunning);
    }
    for (path, old, new) in &changes {
        write_config(path, old.as_deref(), new).map_err(|e| format!("{} was not changed: {e}", path.display()))?;
    }
    if blocked {
        return Ok(DefaultOutcome::NeedsRuntime4);
    }
    Ok(kept.map_or(DefaultOutcome::Set, DefaultOutcome::KeptOther))
}

// --------------------------------------------------------------------------- Shader pre-caching

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShaderOutcome {
    /// Pre-caching is off now in every Steam folder, or a choice was already there.
    Set,
    /// Steam rewrites the file when it closes, so a change now would be lost.
    SteamRunning,
    NoSteam,
}

/// Turn Steam's shader pre-caching off in every Steam installation in `home`, creating `config.vdf`
/// where it is missing. A file that already says what to do with the shader cache keeps it.
pub fn disable_shader_precaching_for_home(home: &Path) -> Result<ShaderOutcome, String> {
    let files = config_files(home);
    if files.is_empty() {
        return Ok(ShaderOutcome::NoSteam);
    }
    let mut changes = Vec::new();
    for path in files {
        let fail = |e: String| format!("{} was not changed: {e}", path.display());
        let old = match fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(fail(e.to_string())),
        };
        let text = old.as_deref().unwrap_or("");
        let new = disable_shader_precaching_in_text(text).map_err(fail)?;
        if old.is_none() || new != text {
            changes.push((path, old, new));
        }
    }
    if !changes.is_empty() && steam_running(home) {
        return Ok(ShaderOutcome::SteamRunning);
    }
    for (path, old, new) in &changes {
        write_config(path, old.as_deref(), new).map_err(|e| format!("{} was not changed: {e}", path.display()))?;
    }
    Ok(ShaderOutcome::Set)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GE: &str = "GE-Proton10-4";

    struct Home(PathBuf);
    impl Home {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("nfua-steam-{}-{}", std::process::id(), deb::new_token()));
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn balanced(t: &str) {
        Vdf::parse(t).unwrap();
        assert_eq!(default_compat_tool(t).unwrap().as_deref(), Some(GE));
    }

    #[test]
    fn vdf_fresh_file() {
        let t = set_default_compat_tool("", GE).unwrap();
        assert_eq!(
            t,
            "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\
             \t\t\t\t\"CompatToolMapping\"\n\t\t\t\t{\n\t\t\t\t\t\"0\"\n\t\t\t\t\t{\n\
             \t\t\t\t\t\t\"name\"\t\t\"GE-Proton10-4\"\n\t\t\t\t\t\t\"config\"\t\t\"\"\n\
             \t\t\t\t\t\t\"priority\"\t\t\"75\"\n\
             \t\t\t\t\t}\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n"
        );
        balanced(&t);
        assert_eq!(set_default_compat_tool(&t, GE).unwrap(), t, "idempotent");
    }

    #[test]
    fn vdf_without_mapping_keeps_everything_else() {
        let old = "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\
                   \t\t\t\t\"Note\"\t\t\"a \\\"quoted\\\" { brace // text\"\n\
                   \t\t\t}\n\t\t}\n\t}\n\t// comment }\n\t\"Pad\"\t\t\"x\"\n}\n";
        let t = set_default_compat_tool(old, GE).unwrap();
        balanced(&t);
        // Only lines were added: without them the file is the old one.
        let i = t.find("\t\t\t\t\"CompatToolMapping\"").unwrap();
        let j = t[i..].find("\n\t\t\t\t}\n").unwrap() + i + "\n\t\t\t\t}\n".len();
        assert_eq!(format!("{}{}", &t[..i], &t[j..]), old);
        assert_eq!(t.matches("alve\"").count(), 1, "key names match without case");

        // Missing from the root's first level on, and everything on one line.
        for old in ["\"InstallConfigStore\"\n{\n}\n", "\"InstallConfigStore\" { \"Software\" { \"a\" \"b\" } }"] {
            balanced(&set_default_compat_tool(old, GE).unwrap());
        }
    }

    #[test]
    fn vdf_with_mapping_changes_only_the_default() {
        let old = set_default_compat_tool("", "proton_9").unwrap().replace(
            "\t\t\t\t\t\"0\"\n",
            "\t\t\t\t\t\"203160\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"name\"\t\t\"other\"\n\t\t\t\t\t}\n\t\t\t\t\t\"0\"\n",
        );
        let t = set_default_compat_tool(&old, GE).unwrap();
        assert_eq!(t, old.replace("proton_9", GE));
        assert!(t.contains("\"203160\"") && t.contains("\"other\""));

        // A mapping without "0", and a "0" that lacks two of its keys.
        let per_title = old.replace("\"0\"\n", "\"1\"\n");
        let t = set_default_compat_tool(&per_title, GE).unwrap();
        balanced(&t);
        assert!(t.contains("proton_9") && t.contains("\"1\""));
        let short = old
            .replace("\t\t\t\t\t\t\"config\"\t\t\"\"\n", "")
            .replace("\t\t\t\t\t\t\"priority\"\t\t\"75\"\n", "");
        let t = set_default_compat_tool(&short, GE).unwrap();
        balanced(&t);
        assert!(t.contains("\"config\"\t\t\"\"") && t.contains("\"priority\"\t\t\"75\""));
        // An overly high forced priority ("250") on global "0" is lowered to "75" so native Linux
        // games are never forced into Proton.
        let t = set_default_compat_tool(&old.replace("\"75\"", "\"250\""), GE).unwrap();
        assert!(t.contains("\"75\"") && !t.contains("\"250\""));
    }

    #[test]
    fn vdf_damaged_files_are_refused() {
        for bad in [
            "\"InstallConfigStore\"\n{\n",
            "}",
            "\"InstallConfigStore",
            "\"Other\" { }",
            "\"InstallConfigStore\" \"text\"",
            "\"InstallConfigStore\" { \"Software\" }",
            "{ }",
        ] {
            assert!(set_default_compat_tool(bad, GE).is_err(), "{bad}");
        }
        assert!(set_default_compat_tool("", "a\"b").is_err());
    }

    #[test]
    fn default_is_written_to_every_real_steam_folder_once() {
        let h = Home::new();
        assert_eq!(apply_default(&h.0, GE, false), Ok(DefaultOutcome::NoSteam));
        assert!(!h.0.join(".local").exists(), "no phantom Steam folder");

        let dir = ensure_steam_dir(&h.0).unwrap();
        assert!(dir.ends_with(".steam/debian-installation"));
        assert_eq!(ensure_steam_dir(&h.0).unwrap(), fs::canonicalize(&dir).unwrap());
        let other = h.0.join(".local/share/Steam");
        fs::create_dir_all(&other).unwrap();
        assert_eq!(config_files(&h.0).len(), 2);
        assert_eq!(apply_default(&h.0, GE, false), Ok(DefaultOutcome::Set));
        for d in [&dir, &other] {
            balanced(&fs::read_to_string(d.join("config/config.vdf")).unwrap());
        }

        // A newer build replaces the older one and leaves a backup.
        let cfg = dir.join("config/config.vdf");
        assert_eq!(apply_default(&h.0, "GE-Proton10-5", false), Ok(DefaultOutcome::Set));
        assert!(fs::read_to_string(&cfg).unwrap().contains("GE-Proton10-5"));
        let backup = fs::read_to_string(dir.join("config/config.vdf.nfua-backup")).unwrap();
        assert!(backup.contains(GE));
        // A third change keeps that first backup instead of overwriting it.
        assert_eq!(apply_default(&h.0, "GE-Proton10-6", false), Ok(DefaultOutcome::Set));
        assert_eq!(fs::read_to_string(dir.join("config/config.vdf.nfua-backup")).unwrap(), backup);
    }

    #[test]
    fn own_choice_and_damaged_file_stay_untouched() {
        let h = Home::new();
        let cfg = ensure_steam_dir(&h.0).unwrap().join("config/config.vdf");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let own = set_default_compat_tool("", "proton_experimental").unwrap();
        fs::write(&cfg, &own).unwrap();
        assert_eq!(
            apply_default(&h.0, GE, false),
            Ok(DefaultOutcome::KeptOther("proton_experimental".into()))
        );
        assert_eq!(fs::read_to_string(&cfg).unwrap(), own);
        assert_eq!(apply_default(&h.0, GE, true), Ok(DefaultOutcome::Set));
        balanced(&fs::read_to_string(&cfg).unwrap());

        fs::write(&cfg, "\"InstallConfigStore\" {").unwrap();
        assert!(apply_default(&h.0, GE, true).is_err());
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "\"InstallConfigStore\" {");
    }

    #[test]
    fn build_without_its_runtime_never_becomes_the_default() {
        const NEW: &str = "GE-Proton11-16-x86_64";
        let h = Home::new();
        let root = ensure_steam_dir(&h.0).unwrap();
        let cfg = root.join("config/config.vdf");
        let install = |name: &str, appid: &str| {
            let d = root.join("compatibilitytools.d").join(name);
            fs::create_dir_all(&d).unwrap();
            let text = format!("\"manifest\"\n{{\n  \"require_tool_appid\" \"{appid}\"\n}}\n");
            fs::write(d.join("toolmanifest.vdf"), text).unwrap();
        };
        install(NEW, "4183110");
        install(GE, "1628350");
        // Not even on request, and no file appears.
        for replace_other in [false, true] {
            assert_eq!(apply_default(&h.0, NEW, replace_other), Ok(DefaultOutcome::NeedsRuntime4));
        }
        assert!(!cfg.exists());
        // The build for the older runtime is fine and stays the default.
        assert_eq!(apply_default(&h.0, GE, false), Ok(DefaultOutcome::Set));
        let set = fs::read_to_string(&cfg).unwrap();
        balanced(&set);
        // An empty runtime folder changes nothing.
        let rt = root.join("steamapps/common/SteamLinuxRuntime_4");
        fs::create_dir_all(&rt).unwrap();
        assert_eq!(apply_default(&h.0, NEW, true), Ok(DefaultOutcome::NeedsRuntime4));
        assert_eq!(fs::read_to_string(&cfg).unwrap(), set);
        // A broken default from before is replaced by the working build.
        fs::write(&cfg, set_default_compat_tool("", NEW).unwrap()).unwrap();
        assert_eq!(apply_default(&h.0, GE, false), Ok(DefaultOutcome::Set));
        balanced(&fs::read_to_string(&cfg).unwrap());
        // With the runtime it is allowed, but only in the Steam that has it.
        fs::write(rt.join("toolmanifest.vdf"), "\"manifest\" { }").unwrap();
        fs::write(rt.join("_v2-entry-point"), "#!/bin/sh\n").unwrap();
        let other = h.0.join(".local/share/Steam");
        fs::create_dir_all(&other).unwrap();
        assert_eq!(apply_default(&h.0, NEW, false), Ok(DefaultOutcome::NeedsRuntime4));
        assert!(fs::read_to_string(&cfg).unwrap().contains(NEW));
        assert!(!other.join("config").exists());
        fs::remove_dir_all(&other).unwrap();
        assert_eq!(apply_default(&h.0, NEW, false), Ok(DefaultOutcome::Set));
    }

    #[test]
    fn tool_name_comes_from_the_manifest() {
        let h = Home::new();
        let d = h.0.join("GE-Proton10-4");
        fs::create_dir_all(&d).unwrap();
        assert_eq!(tool_name(&d), "GE-Proton10-4");
        fs::write(
            d.join("compatibilitytool.vdf"),
            "\"compatibilitytools\"\n{\n \"compat_tools\"\n {\n  \"GE-Proton10-4-x86_64\" // Internal name\n  {\n   \
             \"install_path\" \".\"\n  }\n }\n}\n",
        )
        .unwrap();
        assert_eq!(tool_name(&d), "GE-Proton10-4-x86_64");
    }

    #[test]
    fn wrapper_pins_are_read() {
        let sha = "7f".repeat(32);
        let script = format!(
            "export STEAMSCRIPT_VERSION='1'\nversion=\"1.0.0.85\"\ndeb_version=\"${{version}}\"\nsha256=\"{sha}\"\n\
             url=\"https://repo.steampowered.com/steam/archive/beta/steam_${{version}}.tar.gz\"\n"
        );
        let b = parse_wrapper(&script).unwrap();
        assert_eq!(b.version, "1.0.0.85");
        assert_eq!(b.url, "https://repo.steampowered.com/steam/archive/beta/steam_1.0.0.85.tar.gz");
        assert_eq!(b.sha256, sha);
        assert!(parse_wrapper(&script.replace(&sha, "7f")).is_none());
        assert!(parse_wrapper(&script.replace("steam_${version}", "$x")).is_none());
        assert!(parse_wrapper("").is_none());
    }

    #[test]
    fn bootstrap_is_checked_and_unpacked() {
        let h = Home::new();
        let dir = ensure_steam_dir(&h.0).unwrap();
        assert!(!is_bootstrapped(&dir));
        // Build an archive shaped like the real one.
        let (src, pack, work) = (h.0.join("src"), h.0.join("pack/steam-launcher"), h.0.join("work"));
        for n in NEEDED {
            let p = src.join(n);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::create_dir_all(&pack).unwrap();
        fs::create_dir_all(&work).unwrap();
        let tar = |args: &[&str], out: &Path, from: &Path, what: &str| {
            let st = Command::new("tar").args(args).arg(out).arg("-C").arg(from).arg(what).status().unwrap();
            assert!(st.success());
        };
        let archive = h.0.join("steam.tar.gz");
        tar(&["-cJf"], &h.0.join("pack").join(BOOTSTRAP_MEMBER), &src, ".");
        tar(&["-czf"], &archive, &h.0.join("pack"), "steam-launcher");
        let (_, sha) = deb::sha256_file(&archive).unwrap();

        assert!(unpack_bootstrap(&archive, &"0".repeat(64), &work, &dir).unwrap_err().contains("checksum"));
        assert!(!is_bootstrapped(&dir));
        unpack_bootstrap(&archive, &sha, &work, &dir).unwrap();
        assert!(is_bootstrapped(&dir));
        assert!(dir.join("bootstrap.tar.xz").is_file());
    }

    #[test]
    fn vdf_byte_order_mark_and_crlf_files_are_merged() {
        let crlf = "\"InstallConfigStore\"\r\n{\r\n\t\"Software\"\r\n\t{\r\n\t\t\"Valve\"\r\n\t\t{\r\n\
                    \t\t\t\"Steam\"\r\n\t\t\t{\r\n\t\t\t\t\"AutoUpdateWindowEnabled\"\t\t\"0\"\r\n\
                    \t\t\t}\r\n\t\t}\r\n\t}\r\n}\r\n";
        let t = set_default_compat_tool(crlf, GE).unwrap();
        balanced(&t);
        assert!(t.contains("\"AutoUpdateWindowEnabled\"\t\t\"0\""));
        let bom = format!("\u{feff}{crlf}");
        let t = set_default_compat_tool(&bom, GE).unwrap();
        assert!(t.starts_with('\u{feff}'), "the mark stays where it was");
        balanced(&t);
        assert_eq!(t.matches("InstallConfigStore").count(), 1);
        shader_off(&disable_shader_precaching_in_text(&t).unwrap());
    }

    #[test]
    fn fresh_steam_with_empty_or_missing_config_is_set_up() {
        let h = Home::new();
        let dir = ensure_steam_dir(&h.0).unwrap();
        // A brand-new client has no config folder yet at all.
        assert!(!dir.join("config").exists());
        assert_eq!(disable_shader_precaching_for_home(&h.0), Ok(ShaderOutcome::Set));
        assert!(!dir.join("config/config.vdf.nfua-backup").exists(), "nothing of the user's to back up");
        shader_off(&fs::read_to_string(dir.join("config/config.vdf")).unwrap());

        // An empty file (client stopped while writing it) is treated like a new one.
        fs::write(dir.join("config/config.vdf"), "").unwrap();
        fs::remove_file(dir.join("config/config.vdf.nfua-backup")).ok();
        assert_eq!(apply_default(&h.0, GE, false), Ok(DefaultOutcome::Set));
        balanced(&fs::read_to_string(dir.join("config/config.vdf")).unwrap());
    }

    #[test]
    fn backup_keeps_the_users_own_settings_across_later_changes() {
        let h = Home::new();
        let dir = ensure_steam_dir(&h.0).unwrap();
        fs::create_dir_all(dir.join("config")).unwrap();
        let own = "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\
                   \t\t\t\t\"SteamDefaultDialog\"\t\t\"#app_games\"\n\t\t\t}\n\t\t}\n\t}\n}\n";
        let cfg = dir.join("config/config.vdf");
        fs::write(&cfg, own).unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(disable_shader_precaching_for_home(&h.0), Ok(ShaderOutcome::Set));
        assert_eq!(apply_default(&h.0, GE, false), Ok(DefaultOutcome::Set));
        assert_eq!(apply_default(&h.0, "GE-Proton10-5", false), Ok(DefaultOutcome::Set));
        assert_eq!(fs::read_to_string(dir.join("config/config.vdf.nfua-backup")).unwrap(), own);
        let now = fs::read_to_string(&cfg).unwrap();
        assert!(now.contains("\"SteamDefaultDialog\"\t\t\"#app_games\""));
        assert!(now.contains("GE-Proton10-5"));
        shader_off(&now);
        assert_eq!(fs::metadata(&cfg).unwrap().permissions().mode() & 0o777, 0o640);
    }

    // ----------------------------------------------------------------------- Shader pre-caching

    fn shader_value(t: &str, key: &str) -> Option<String> {
        value_at(t, &SHADER_PATH, key).unwrap()
    }

    fn shader_off(t: &str) {
        Vdf::parse(t).unwrap();
        assert_eq!(shader_value(t, "DisableShaderCache").as_deref(), Some("1"));
        assert_eq!(shader_value(t, "EnableShaderBackgroundProcessing").as_deref(), Some("0"));
        assert_eq!(t.matches("\"DisableShaderCache\"").count(), 1);
        assert_eq!(t.matches("\"EnableShaderBackgroundProcessing\"").count(), 1);
        assert_eq!(t.matches("\"ShaderCacheManager\"").count(), 1);
    }

    #[test]
    fn shader_fresh_file() {
        let t = disable_shader_precaching_in_text("").unwrap();
        assert_eq!(
            t,
            "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\
             \t\t\t\t\"ShaderCacheManager\"\n\t\t\t\t{\n\
             \t\t\t\t\t\"DisableShaderCache\"\t\t\"1\"\n\
             \t\t\t\t\t\"EnableShaderBackgroundProcessing\"\t\t\"0\"\n\
             \t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n"
        );
        shader_off(&t);
        assert_eq!(disable_shader_precaching_in_text(&t).unwrap(), t, "idempotent");
    }

    #[test]
    fn shader_block_added_next_to_compat_mapping() {
        let old = set_default_compat_tool("", GE).unwrap();
        let t = disable_shader_precaching_in_text(&old).unwrap();
        shader_off(&t);
        balanced(&t);
        // Only lines were added: without them the file is the old one, byte for byte.
        let i = t.find("\t\t\t\t\"ShaderCacheManager\"").unwrap();
        let j = t[i..].find("\n\t\t\t\t}\n").unwrap() + i + "\n\t\t\t\t}\n".len();
        assert_eq!(format!("{}{}", &t[..i], &t[j..]), old);
        assert_eq!(disable_shader_precaching_in_text(&t).unwrap(), t, "idempotent");
        // Both settings live side by side in either order.
        assert_eq!(set_default_compat_tool(&t, GE).unwrap(), t);
    }

    #[test]
    fn shader_keys_join_an_existing_block() {
        let block = "\t\t\t\t\"ShaderCacheManager\"\n\t\t\t\t{\n\
                     \t\t\t\t\t\"HasCurrentBucket\"\t\t\"1\"\n\
                     \t\t\t\t\t\"CurrentBucketGPU\"\t\t\"abc123\"\n\
                     \t\t\t\t}\n";
        let old = format!(
            "\"InstallConfigStore\"\n{{\n\t\"Software\"\n\t{{\n\t\t\"Valve\"\n\t\t{{\n\t\t\t\"Steam\"\n\t\t\t{{\n\
             {block}\t\t\t}}\n\t\t}}\n\t}}\n}}\n"
        );
        let t = disable_shader_precaching_in_text(&old).unwrap();
        shader_off(&t);
        assert_eq!(shader_value(&t, "HasCurrentBucket").as_deref(), Some("1"));
        assert_eq!(shader_value(&t, "CurrentBucketGPU").as_deref(), Some("abc123"));
        let added = "\t\t\t\t\t\"DisableShaderCache\"\t\t\"1\"\n\
                     \t\t\t\t\t\"EnableShaderBackgroundProcessing\"\t\t\"0\"\n";
        assert_eq!(t.replacen(added, "", 1), old, "only the two lines were added");
        assert_eq!(disable_shader_precaching_in_text(&t).unwrap(), t, "idempotent");

        // Background processing set on its own keeps its value; only the switch is added.
        let own_bg = old.replace("\"HasCurrentBucket\"", "\"EnableShaderBackgroundProcessing\"");
        let t = disable_shader_precaching_in_text(&own_bg).unwrap();
        assert_eq!(shader_value(&t, "DisableShaderCache").as_deref(), Some("1"));
        assert_eq!(shader_value(&t, "EnableShaderBackgroundProcessing").as_deref(), Some("1"));
        assert_eq!(t.matches("EnableShaderBackgroundProcessing").count(), 1);
    }

    #[test]
    fn shader_own_choice_is_kept() {
        let own = disable_shader_precaching_in_text("").unwrap().replace(
            "\t\t\t\t\t\"DisableShaderCache\"\t\t\"1\"\n\t\t\t\t\t\"EnableShaderBackgroundProcessing\"\t\t\"0\"\n",
            "\t\t\t\t\t\"disableshadercache\"\t\t\"0\"\n",
        );
        assert_eq!(disable_shader_precaching_in_text(&own).unwrap(), own, "case-blind, untouched");
        for bad in ["\"InstallConfigStore\"\n{\n", "\"Other\" { }", "{ }"] {
            assert!(disable_shader_precaching_in_text(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn shader_setting_written_to_every_steam_folder() {
        let h = Home::new();
        assert_eq!(disable_shader_precaching_for_home(&h.0), Ok(ShaderOutcome::NoSteam));
        assert!(!h.0.join(".local").exists(), "no phantom Steam folder");

        // A freshly set-up Steam gets a new file; a second one keeps its other settings.
        let dir = ensure_steam_dir(&h.0).unwrap();
        let other = h.0.join(".local/share/Steam");
        fs::create_dir_all(other.join("config")).unwrap();
        let mapped = set_default_compat_tool("", GE).unwrap();
        fs::write(other.join("config/config.vdf"), &mapped).unwrap();
        assert_eq!(disable_shader_precaching_for_home(&h.0), Ok(ShaderOutcome::Set));
        let fresh = fs::read_to_string(dir.join("config/config.vdf")).unwrap();
        shader_off(&fresh);
        let merged = fs::read_to_string(other.join("config/config.vdf")).unwrap();
        shader_off(&merged);
        balanced(&merged);
        assert_eq!(fs::read_to_string(other.join("config/config.vdf.nfua-backup")).unwrap(), mapped);

        // Running again changes nothing; GE-Proton after it keeps the shader setting.
        assert_eq!(disable_shader_precaching_for_home(&h.0), Ok(ShaderOutcome::Set));
        assert_eq!(fs::read_to_string(dir.join("config/config.vdf")).unwrap(), fresh);
        assert_eq!(apply_default(&h.0, GE, false), Ok(DefaultOutcome::Set));
        let both = fs::read_to_string(dir.join("config/config.vdf")).unwrap();
        shader_off(&both);
        balanced(&both);

        // A damaged file is refused and stays as it is.
        fs::write(dir.join("config/config.vdf"), "\"InstallConfigStore\" {").unwrap();
        assert!(disable_shader_precaching_for_home(&h.0).is_err());
        assert_eq!(fs::read_to_string(dir.join("config/config.vdf")).unwrap(), "\"InstallConfigStore\" {");
    }
}
