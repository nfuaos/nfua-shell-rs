//! User home installer mode (`--user`, `--refresh`, `--auto`, `--undo`, `--status`, `--browser`).
//! 1:1 with `nfua_hwsetup/user.py` and `nfua_common/installer.py` state compatibility.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::automation::{self, realpath, EnvMap};
use crate::detect;
use crate::plan::{self, UserPlan};
use crate::sha256;
use crate::system_mode::{self, APP};

pub const ENV_NAME: &str = "60-nfua-hwsetup-igpu.conf";
pub const BROWSER_FLAGS: &str = "chromium-flags.conf";
pub const ELECTRON_FLAGS: &str = "electron-flags.conf";
pub const AUTOSTART_NAME: &str = "nfua-hwsetup-igpu-refresh";
pub const MARK: &str = "# nfua-hwsetup: render on the integrated GPU (install.py --user --undo removes it)";
pub const MERGED: &str =
    "# nfua-hwsetup: hardware video decoding; your own --enable-features are merged into this one line";
pub const FLAG: &str = "--render-node-override=";
pub const FEATURES: &str = "--enable-features=";
pub const DISABLED: &str = "--disable-features=";

pub fn home_dir(env: &EnvMap) -> PathBuf {
    env.get("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(nfua_common_rs::paths::home_dir)
}

pub fn config_home(env: &EnvMap) -> PathBuf {
    env.get("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir(env).join(".config"))
}

pub fn env_path(env: &EnvMap) -> PathBuf {
    config_home(env).join("environment.d").join(ENV_NAME)
}

pub fn optout_path(env: &EnvMap) -> PathBuf {
    config_home(env).join(APP).join("auto-optout")
}

pub fn state_file_path(env: &EnvMap) -> PathBuf {
    config_home(env).join(APP).join("install-state.json")
}

pub fn app_flags_root(env: &EnvMap) -> PathBuf {
    home_dir(env).join(".var").join("app")
}

fn is_valid_appid(s: &str) -> bool {
    if s.is_empty() || s.len() > 255 {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() < 3 {
        return false;
    }
    let first = parts[0];
    let Some(fc) = first.bytes().next() else {
        return false;
    };
    if !fc.is_ascii_alphabetic() {
        return false;
    }
    if !first
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return false;
    }
    parts[1..].iter().all(|seg| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// `[Group Name]` → `Group Name`. A lone `[` (or `]`) is not a header and never panics.
pub(crate) fn group_header(line: &str) -> Option<&str> {
    line.strip_prefix('[')?.strip_suffix(']')
}

fn is_valid_flags_name(s: &str) -> bool {
    let Some(stem) = s.strip_suffix("-flags.conf") else {
        return false;
    };
    if stem.is_empty() || stem.len() > 41 {
        return false;
    }
    let bytes = stem.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

pub fn parse_browser(spec: &str, env: &EnvMap) -> Result<PathBuf, String> {
    let Some((appid, name)) = spec.split_once('=') else {
        return Err(format!(
            "install.py --user --browser takes APP-ID=NAME-flags.conf (an application id like \
             org.example.Browser and the name of its flags file): {spec:?}"
        ));
    };
    if !is_valid_appid(appid) || !is_valid_flags_name(name) || name == ELECTRON_FLAGS {
        return Err(format!(
            "install.py --user --browser takes APP-ID=NAME-flags.conf (an application id like \
             org.example.Browser and the name of its flags file): {spec:?}"
        ));
    }
    Ok(app_flags_root(env).join(appid).join("config").join(name))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum FileBefore {
    Absent,
    Link { target: String },
    Text { text: String, mode: u32 },
    Binary { hex: String, mode: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateEntry {
    pub before: FileBefore,
    pub ours: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InstallState {
    #[serde(default)]
    pub files: BTreeMap<String, StateEntry>,
}

struct UserInstaller<'a> {
    env: &'a EnvMap,
    fence: Option<PathBuf>,
    state_file: PathBuf,
    state: InstallState,
    quiet: bool,
}

impl<'a> UserInstaller<'a> {
    fn new(env: &'a EnvMap, quiet: bool) -> Self {
        let fence = env
            .get("NFUA_COMMON_INSTALL_FENCE")
            .filter(|s| !s.is_empty())
            .map(|s| realpath(Path::new(s)));
        let state_file = state_file_path(env);
        let state = fs::read_to_string(&state_file)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Self {
            env,
            fence,
            state_file,
            state,
            quiet,
        }
    }

    fn say(&self, msg: &str, out: &mut dyn FnMut(&str)) {
        if !self.quiet {
            out(msg);
        }
    }

    fn guard(&self, path: &Path) -> Result<(), String> {
        if let Some(ref fence) = self.fence {
            let parent = path.parent().unwrap_or(Path::new("/"));
            let p = realpath(parent);
            let ps = format!("{}/", p.to_string_lossy().trim_end_matches('/'));
            let fs_str = format!("{}/", fence.to_string_lossy().trim_end_matches('/'));
            if !ps.starts_with(&fs_str) {
                return Err(format!(
                    "{APP} install: refusing to write outside {}: {}",
                    fence.display(),
                    path.display()
                ));
            }
        }
        Ok(())
    }

    fn snapshot(path: &Path) -> FileBefore {
        match fs::symlink_metadata(path) {
            Err(_) => FileBefore::Absent,
            Ok(meta) if meta.file_type().is_symlink() => FileBefore::Link {
                target: fs::read_link(path)
                    .map(|t| t.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            },
            Ok(meta) => {
                let mode = meta.mode() & 0o777;
                let data = fs::read(path).unwrap_or_default();
                match String::from_utf8(data.clone()) {
                    Ok(text) => FileBefore::Text { text, mode },
                    Err(_) => FileBefore::Binary {
                        hex: sha256::hex_encode(&data),
                        mode,
                    },
                }
            }
        }
    }

    fn is_ours(path: &Path, rec: &StateEntry) -> bool {
        if let Some(target) = rec.ours.strip_prefix("link:") {
            return fs::symlink_metadata(path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
                && fs::read_link(path)
                    .map(|t| t.to_string_lossy() == target)
                    .unwrap_or(false);
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return false;
        }
        fs::read(path)
            .map(|b| sha256::sha256_hex(&b) == rec.ours)
            .unwrap_or(false)
    }

    fn save(&self) -> Result<(), String> {
        self.guard(&self.state_file)?;
        if let Some(parent) = self.state_file.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = PathBuf::from(format!(
            "{}.tmp{}",
            self.state_file.display(),
            std::process::id()
        ));
        let json = serde_json::to_string_pretty(&self.state).map_err(|e| e.to_string())?;
        fs::write(&tmp, json).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &self.state_file).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn write(&mut self, path: &Path, data: &[u8], mode: u32, out: &mut dyn FnMut(&str)) -> Result<(), String> {
        self.guard(path)?;
        let key = path.to_string_lossy().into_owned();
        let entry = self.state.files.entry(key).or_insert_with(|| StateEntry {
            before: Self::snapshot(path),
            ours: String::new(),
        });
        entry.ours = sha256::sha256_hex(data);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if fs::symlink_metadata(path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = fs::remove_file(path);
        }
        let tmp = PathBuf::from(format!("{}.tmp{}", path.display(), std::process::id()));
        fs::write(&tmp, data).map_err(|e| e.to_string())?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        self.save()?;
        self.say(&format!("installed {}", path.display()), out);
        Ok(())
    }

    fn autostart(&mut self, name: &str, exec_cmd: &str, out: &mut dyn FnMut(&str)) -> Result<(), String> {
        let path = config_home(self.env)
            .join("autostart")
            .join(format!("{name}.desktop"));
        let mut lines = vec![
            "[Desktop Entry]".to_string(),
            "Type=Application".to_string(),
            "NoDisplay=true".to_string(),
            "StartupNotify=false".to_string(),
            "OnlyShowIn=NFUA;XFCE;".to_string(),
            "Name=Hardware setup: integrated GPU render node".to_string(),
            "Comment=Keeps Chromium-based apps on the integrated GPU (nfua-hwsetup)".to_string(),
            format!("Exec={exec_cmd}"),
        ];
        // Preserve user's on/off overrides (Hidden, X-GNOME-Autostart-enabled, X-XFCE-Autostart-Override).
        if let Ok(existing) = fs::read_to_string(&path) {
            let mut inside = false;
            let mut overrides = BTreeMap::new();
            for line in existing.lines() {
                let s = line.trim();
                if let Some(name) = group_header(s) {
                    inside = name == "Desktop Entry";
                    continue;
                }
                if inside && !s.starts_with('#') {
                    if let Some((k, v)) = s.split_once('=') {
                        let k = k.trim();
                        if matches!(
                            k,
                            "Hidden" | "X-GNOME-Autostart-enabled" | "X-XFCE-Autostart-Override"
                        ) {
                            overrides.insert(k.to_string(), v.trim().to_string());
                        }
                    }
                }
            }
            for (k, v) in overrides {
                lines.push(format!("{k}={v}"));
            }
        }
        let text = format!("{}\n", lines.join("\n"));
        self.write(&path, text.as_bytes(), 0o644, out)
    }

    fn remove_managed_env(&mut self, out: &mut dyn FnMut(&str)) -> Result<bool, String> {
        let ep = env_path(self.env);
        let key = ep.to_string_lossy().into_owned();
        let Some(rec) = self.state.files.get(&key).cloned() else {
            return Ok(false);
        };
        self.guard(&ep)?;
        if fs::symlink_metadata(&ep).is_ok() && !Self::is_ours(&ep, &rec) {
            self.say(
                &format!("{} was changed since the install: left as it is", ep.display()),
                out,
            );
            return Ok(false);
        }
        if fs::symlink_metadata(&ep).is_ok() {
            let _ = fs::remove_file(&ep);
        }
        restore_before(&ep, &rec.before, |m| self.say(m, out))?;
        self.state.files.remove(&key);
        Ok(true)
    }

    fn stale_managed_env(&self) -> bool {
        let ep = env_path(self.env);
        let key = ep.to_string_lossy().into_owned();
        let Some(rec) = self.state.files.get(&key) else {
            return false;
        };
        fs::symlink_metadata(&ep).is_err() || Self::is_ours(&ep, rec)
    }

    fn undo(&mut self, out: &mut dyn FnMut(&str)) -> Result<bool, String> {
        let mut problems = Vec::new();
        let keys: Vec<String> = self.state.files.keys().cloned().collect();
        for key in keys {
            let path = PathBuf::from(&key);
            self.guard(&path)?;
            let rec = self.state.files[&key].clone();
            if fs::symlink_metadata(&path).is_ok() && !Self::is_ours(&path, &rec) {
                problems.push(format!(
                    "{} was changed since the install: left as it is",
                    path.display()
                ));
                continue;
            }
            if fs::symlink_metadata(&path).is_ok() {
                let _ = fs::remove_file(&path);
            }
            restore_before(&path, &rec.before, |m| self.say(m, out))?;
            self.state.files.remove(&key);
        }
        if !self.state.files.is_empty() {
            self.save()?;
        } else {
            let _ = fs::remove_file(&self.state_file);
            if let Some(parent) = self.state_file.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
        for p in &problems {
            eprintln!("{APP} install: {p}");
        }
        Ok(self.state.files.is_empty())
    }

    fn status(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (k, rec) in &self.state.files {
            let p = Path::new(k);
            let st = if fs::symlink_metadata(p).is_err() {
                "missing"
            } else if Self::is_ours(p, rec) {
                "installed"
            } else {
                "changed"
            };
            out.insert(k.clone(), st.to_string());
        }
        out
    }
}

fn restore_before<F>(path: &Path, before: &FileBefore, mut say: F) -> Result<(), String>
where
    F: FnMut(&str),
{
    match before {
        FileBefore::Link { target } => {
            std::os::unix::fs::symlink(target, path).map_err(|e| e.to_string())?;
            say(&format!("restored {} -> {target}", path.display()));
        }
        FileBefore::Text { text, mode } => {
            fs::write(path, text.as_bytes()).map_err(|e| e.to_string())?;
            fs::set_permissions(path, fs::Permissions::from_mode(*mode))
                .map_err(|e| e.to_string())?;
            say(&format!("restored {}", path.display()));
        }
        FileBefore::Binary { hex, mode } => {
            let bytes = sha256::hex_decode(hex).unwrap_or_default();
            fs::write(path, &bytes).map_err(|e| e.to_string())?;
            fs::set_permissions(path, fs::Permissions::from_mode(*mode))
                .map_err(|e| e.to_string())?;
            say(&format!("restored {}", path.display()));
        }
        FileBefore::Absent => {
            say(&format!("removed {}", path.display()));
        }
    }
    Ok(())
}

fn set_optout(env: &EnvMap, on: bool) {
    let p = optout_path(env);
    if on {
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&p, "disabled by user --undo\n");
    } else {
        let _ = fs::remove_file(&p);
    }
}

pub fn browser_paths(env: &EnvMap, extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = vec![config_home(env).join(BROWSER_FLAGS)];
    let root = format!("{}/", app_flags_root(env).to_string_lossy().trim_end_matches('/'));
    let ins = UserInstaller::new(env, true);
    for f in ins.state.files.keys() {
        let p = PathBuf::from(f);
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if f.starts_with(&root) && is_valid_flags_name(name) && !out.contains(&p) {
            out.push(p);
        }
    }
    for f in extra {
        if !out.contains(f) {
            out.push(f.clone());
        }
    }
    out
}

pub fn env_text(p: &UserPlan) -> String {
    let ig = p.igpu.as_ref().expect("user plan has igpu");
    format!(
        "# nfua-hwsetup: OpenGL / Vulkan programs render on the integrated GPU ({}) unless they set\n\
         # DRI_PRIME=1 themselves (games: in their launch options). Remove: install.py --user --undo\n\
         DRI_PRIME={}\n",
        ig.slot, ig.tag
    )
}

fn parse_feature_names(val: &str) -> Vec<String> {
    val.trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .split(',')
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

/// Pure flags file text builder (1:1 with `nfua_hwsetup.user.flags_text`).
pub fn flags_text(existing: Option<&str>, node: Option<&str>, features: &[&str]) -> String {
    let mut keep: Vec<String> = Vec::new();
    let mut own: Vec<String> = Vec::new();
    let mut disabled: BTreeSet<String> = BTreeSet::new();
    let mut block = false;

    for line in existing.unwrap_or("").lines() {
        let s = line.trim();
        if s == MARK || s == MERGED {
            block = true;
            continue;
        }
        if s.starts_with(FLAG) {
            continue;
        }
        if let Some(rest) = s.strip_prefix(FEATURES) {
            let mut vals = parse_feature_names(rest);
            if block {
                vals.retain(|v| !plan::VAAPI_FEATURES.contains(&v.as_str()));
            }
            if !features.is_empty() {
                own.extend(vals);
            } else if !vals.is_empty() {
                keep.push(format!("{FEATURES}{}", vals.join(",")));
            }
            continue;
        }
        block = false;
        if let Some(rest) = s.strip_prefix(DISABLED) {
            for v in parse_feature_names(rest) {
                disabled.insert(v);
            }
        }
        keep.push(line.to_string());
    }

    while keep.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        keep.pop();
    }

    let mut merged: Vec<String> = Vec::new();
    for v in own
        .into_iter()
        .filter(|v| !features.contains(&v.as_str()))
        .chain(
            features
                .iter()
                .filter(|f| !disabled.contains(**f))
                .map(|s| (*s).to_string()),
        )
    {
        if !merged.contains(&v) {
            merged.push(v);
        }
    }

    let mut ours: Vec<String> = Vec::new();
    if !merged.is_empty() {
        ours.push(format!("{FEATURES}{}", merged.join(",")));
    }
    if let Some(n) = node {
        ours.push(format!("{FLAG}{n}"));
    }

    if ours.is_empty() {
        return if keep.is_empty() {
            String::new()
        } else {
            format!("{}\n", keep.join("\n"))
        };
    }

    let mut lines = keep;
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines.push(MARK.to_string());
    if !features.is_empty() {
        lines.push(MERGED.to_string());
    }
    lines.extend(ours);
    format!("{}\n", lines.join("\n"))
}

pub fn current_node(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix(FLAG) {
            return Some(rest.to_string());
        }
    }
    None
}

pub fn current_features(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    for line in text.lines().rev() {
        if let Some(rest) = line.trim().strip_prefix(FEATURES) {
            return parse_feature_names(rest);
        }
    }
    Vec::new()
}

fn check_automation_user(action: &str, env: &EnvMap) -> Result<(), i32> {
    if let Some(why) = automation::session_problem(env, None, Path::new("/proc"), None) {
        eprintln!("{action}: {why}");
        return Err(3);
    }
    Ok(())
}

fn self_exe_for_autostart() -> String {
    nfua_common_rs::paths::self_exec_argv("nfua-hwsetup")
        .into_iter()
        .map(|a| {
            if a.contains(' ') || a.contains('"') {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                a
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn write_all(
    ins: &mut UserInstaller<'_>,
    p: &UserPlan,
    browsers: &[PathBuf],
    write_env: bool,
    out: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let node = p.igpu.as_ref().map(|ig| ig.render.as_str());
    let feats_owned: Vec<String> = p
        .video
        .as_ref()
        .map(|v| v.features.clone())
        .unwrap_or_default();
    let feats: Vec<&str> = feats_owned.iter().map(String::as_str).collect();

    if p.igpu.is_some() && write_env {
        let ep = env_path(ins.env);
        let text = env_text(p);
        ins.write(&ep, text.as_bytes(), 0o644, out)?;
    } else {
        ins.remove_managed_env(out)?;
    }

    if p.igpu.is_some() {
        let electron = config_home(ins.env).join(ELECTRON_FLAGS);
        let cur = fs::read_to_string(&electron).ok();
        let text = flags_text(cur.as_deref(), node, &[]);
        ins.write(&electron, text.as_bytes(), 0o644, out)?;
    }

    for f in browser_paths(ins.env, browsers) {
        let cur = fs::read_to_string(&f).ok();
        let text = flags_text(cur.as_deref(), node, &feats);
        ins.write(&f, text.as_bytes(), 0o644, out)?;
    }

    if p.igpu.is_some() {
        let exec = format!("{} --user --refresh", self_exe_for_autostart());
        ins.autostart(AUTOSTART_NAME, &exec, out)?;
    }
    ins.save()?;
    Ok(())
}

fn planned_files(p: &UserPlan, env: &EnvMap, browsers: &[PathBuf], write_env: bool) -> Vec<String> {
    let mut out = Vec::new();
    if p.igpu.is_some() && write_env {
        out.push(env_path(env).to_string_lossy().into_owned());
    }
    if p.igpu.is_some() {
        out.push(
            config_home(env)
                .join(ELECTRON_FLAGS)
                .to_string_lossy()
                .into_owned(),
        );
    }
    for f in browser_paths(env, browsers) {
        out.push(f.to_string_lossy().into_owned());
    }
    if p.igpu.is_some() {
        out.push(format!("autostart {AUTOSTART_NAME}.desktop"));
    }
    out
}

pub fn installed(env: &EnvMap) -> bool {
    let ins = UserInstaller::new(env, true);
    let ep = env_path(env).to_string_lossy().into_owned();
    let el = config_home(env)
        .join(ELECTRON_FLAGS)
        .to_string_lossy()
        .into_owned();
    ins.state.files.contains_key(&ep)
        || ins.state.files.contains_key(&el)
        || browser_paths(env, &[])
            .iter()
            .any(|p| ins.state.files.contains_key(&p.to_string_lossy().into_owned()))
}

pub fn install(
    dry: bool,
    env: &EnvMap,
    browser: Option<&str>,
    out: &mut dyn FnMut(&str),
) -> i32 {
    let mut browsers = Vec::new();
    if let Some(spec) = browser {
        match parse_browser(spec, env) {
            Ok(p) => browsers.push(p),
            Err(why) => {
                out(&why);
                return 2;
            }
        }
    }
    let h = detect::hybrid(env);
    let p = plan::user_plan(&h);
    let write_env = p.igpu.is_some() && !detect::is_nvidia_hybrid(&h);
    out(&format!("Graphics: {}", h.reason));
    system_mode::show_user_part(&p, out);
    if !p.install {
        out("Nothing to do on this computer. Nothing was changed.");
        return 0;
    }
    if dry {
        let mut msg = format!(
            "Would write: {}",
            planned_files(&p, env, &browsers, write_env).join(", ")
        );
        if !write_env && UserInstaller::new(env, true).stale_managed_env() {
            msg.push_str(&format!(
                "; would remove stale: {}",
                env_path(env).display()
            ));
        }
        out(&format!("{msg} (dry run: nothing changed)"));
        return 0;
    }
    if let Err(code) = check_automation_user("install.py --user", env) {
        return code;
    }
    set_optout(env, false);
    let mut ins = UserInstaller::new(env, false);
    if let Err(e) = write_all(&mut ins, &p, &browsers, write_env, out) {
        eprintln!("{e}");
        return 1;
    }
    let suffix = if !browsers.is_empty() && p.igpu.is_none() {
        " (a browser: at its next start)"
    } else {
        ""
    };
    out(&format!(
        "Done. Takes effect at the next sign-in{suffix}. Undo: python3 install.py --user --undo"
    ));
    0
}

pub fn refresh(env: &EnvMap, out: &mut dyn FnMut(&str)) -> i32 {
    if !installed(env) {
        return 0;
    }
    let h = detect::hybrid(env);
    let p = plan::user_plan(&h);
    let Some(ref ig) = p.igpu else {
        out(&format!(
            "install.py --user --refresh: {}; the files are left as they are",
            p.why
        ));
        return 0;
    };
    let write_env = !detect::is_nvidia_hybrid(&h);
    let mut ins = UserInstaller::new(env, true);
    let ep = env_path(env);
    let env_ok = if write_env {
        fs::read_to_string(&ep).ok().as_deref() == Some(env_text(&p).as_str())
    } else {
        !ins.stale_managed_env()
    };
    let mut paths = vec![config_home(env).join(ELECTRON_FLAGS)];
    paths.extend(browser_paths(env, &[]));
    let nodes_ok = paths
        .iter()
        .all(|f| current_node(f).as_deref() == Some(ig.render.as_str()));
    if nodes_ok && env_ok {
        return 0;
    }
    if let Err(code) = check_automation_user("install.py --user --refresh", env) {
        return code;
    }
    if let Err(e) = write_all(&mut ins, &p, &[], write_env, out) {
        eprintln!("{e}");
        return 1;
    }
    if !nodes_ok {
        out(&format!(
            "install.py --user --refresh: the integrated GPU's render node is {} now",
            ig.render
        ));
    } else {
        out("install.py --user --refresh: updated integrated GPU environment configuration");
    }
    0
}

pub fn auto(dry: bool, env: &EnvMap, out: &mut dyn FnMut(&str)) -> i32 {
    if optout_path(env).exists() {
        return 0;
    }
    if installed(env) {
        if dry {
            return 0;
        }
        return refresh(env, out);
    }
    let h = detect::hybrid(env);
    let p = plan::user_plan(&h);
    if !p.install {
        return 0;
    }
    let write_env = p.igpu.is_some() && !detect::is_nvidia_hybrid(&h);
    if dry {
        out(&format!(
            "Would write: {} (dry run: nothing changed)",
            planned_files(&p, env, &[], write_env).join(", ")
        ));
        return 0;
    }
    if let Err(code) = check_automation_user("install.py --user --auto", env) {
        return code;
    }
    let mut ins = UserInstaller::new(env, false);
    if let Err(e) = write_all(&mut ins, &p, &[], write_env, out) {
        eprintln!("{e}");
        return 1;
    }
    0
}

pub fn undo(dry: bool, env: &EnvMap, out: &mut dyn FnMut(&str)) -> i32 {
    if dry {
        let mut all = vec![config_home(env).join(ELECTRON_FLAGS)];
        all.extend(browser_paths(env, &[]));
        let joined = all
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        out(&format!(
            "install.py --user --undo would remove {}, the lines this part added to {joined} and the autostart entry \
             (dry run: nothing changed)",
            env_path(env).display()
        ));
        return 0;
    }
    if let Err(code) = check_automation_user("install.py --user --undo", env) {
        return code;
    }
    let was = installed(env);
    let mut ins = UserInstaller::new(env, false);
    match ins.undo(out) {
        Ok(true) => {
            if was {
                set_optout(env, true);
            }
            0
        }
        Ok(false) => 1,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

pub fn status(env: &EnvMap) -> Value {
    let p = plan::user_plan(&detect::hybrid(env));
    let ins = UserInstaller::new(env, true);
    let electron = config_home(env).join(ELECTRON_FLAGS);
    let browsers = browser_paths(env, &[]);

    let mut render_map = serde_json::Map::new();
    let mut feat_map = serde_json::Map::new();
    render_map.insert(
        electron.to_string_lossy().into_owned(),
        serde_json::json!(current_node(&electron)),
    );
    for b in &browsers {
        let k = b.to_string_lossy().into_owned();
        render_map.insert(k.clone(), serde_json::json!(current_node(b)));
        feat_map.insert(k, serde_json::json!(current_features(b)));
    }

    serde_json::json!({
        "plan": if p.install { "install" } else { "nothing to do" },
        "why": p.why,
        "files": ins.status(),
        "render_node": render_map,
        "features": feat_map,
        "environment": fs::read_to_string(env_path(env)).ok(),
    })
}
