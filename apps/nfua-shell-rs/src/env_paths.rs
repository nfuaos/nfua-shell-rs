//! Environment, path resolution, legacy-name tables, `apps.toml` loader,
//! shlex / fnmatch / time utilities, and subprocess execution with timeouts.

use crate::toml_lite::{self, Table, Value};
use nfua_common_rs::paths::{self, XdgKind};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const DROP_NAMES: &[&str] = &[
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    "NOTIFY_SOCKET",
    "SYSTEMD_EXEC_PID",
    "MANAGERPID",
    "MANAGERPIDFDID",
    "_",
];

#[derive(Debug, Clone)]
pub struct ProcSpec {
    pub script: String,
    pub packaged_script: Option<String>,
    pub args: Vec<String>,
    pub role: String,
    pub optional: bool,
}

#[derive(Debug, Clone)]
pub struct StartupItem {
    pub item: String,
    pub autostart: Option<String>,
    pub role: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RestartSpec {
    pub how: String,
    pub cmd: Vec<String>,
    pub exec: Vec<String>,
    pub quit: Vec<String>,
    pub unit: Option<String>,
    pub doc: String,
    pub default_restart: bool,
    pub why: String,
    pub also: Vec<String>,
    pub busy_key: Option<String>,
    pub busy_keys: Vec<String>,
    pub drop_env: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PackagedSpec {
    pub package: Option<String>,
    pub status: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct TestSpec {
    pub name: String,
    pub cmd: String,
    pub timeout: u64,
    pub slow: bool,
    pub exclusive: bool,
    pub light: bool,
    pub note: String,
    pub shares: Option<String>,
    pub locks: Vec<String>,
    pub reads: Vec<String>,
    pub root: Vec<String>,
    pub root_refused_ok: Vec<String>,
    pub summary: Option<String>,
    pub snapshots: bool,
    pub expected_crashes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AppSpec {
    pub id: String,
    pub name: String,
    pub dir: String,
    pub new_dir: String,
    pub old_dirs: Vec<String>,
    pub path: PathBuf,
    pub kind: String,
    pub launcher: Option<String>,
    pub hotkeys: Vec<String>,
    pub autostart: Vec<String>,
    pub startup_items: Vec<StartupItem>,
    pub unit: Option<String>,
    pub order: i64,
    pub procs: Vec<ProcSpec>,
    pub status: Option<Vec<String>>,
    pub status_kind: String,
    pub status_limit: Option<f64>,
    pub status_needs: Option<String>,
    pub restart: Option<RestartSpec>,
    pub switched_on_when: Option<String>,
    pub theme: Option<String>,
    pub theme_scaled: Vec<String>,
    pub x_events: Option<String>,
    pub shares: Option<String>,
    pub distro: bool,
    pub not_shipped: Vec<String>,
    pub packaged: PackagedSpec,
    pub derived_licence: BTreeMap<String, Vec<String>>,
    pub root_licence: Option<String>,
    pub copyright: Option<String>,
    pub no_test: Option<String>,
    pub tests: Vec<TestSpec>,
    pub not_run: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ShellContext {
    pub here: PathBuf,
    pub root: PathBuf,
    pub home: PathBuf,
    pub cache: PathBuf,
    pub autostart_dir: PathBuf,
    pub packaged_root: PathBuf,
    pub system_bin: Vec<PathBuf>,
    pub legacy: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    pub agent_prefixes: Vec<String>,
    pub keep_displays: BTreeSet<String>,
    pub packaged_dirs: BTreeMap<String, String>,
    pub packaged_commands: BTreeMap<String, String>,
    pub packaged_launchers: BTreeMap<String, String>,
    pub packaged_autostart: BTreeMap<String, String>,
    pub test_slots: Option<usize>,
    pub test_slots_light: Option<usize>,
    pub apps: Vec<AppSpec>,
}

impl ShellContext {
    pub fn from_env() -> Result<Self, String> {
        let home = paths::home_dir();
        let packaged_root = env::var_os("NFUA_SHELL_PACKAGED_ROOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/lib/nfua"));
        let system_bin: Vec<PathBuf> = env::var("NFUA_SHELL_SYSTEM_BIN")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/usr/local/bin:/usr/bin".to_string())
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();

        let here = discover_here(&home, &packaged_root)?;
        let legacy = load_legacy_file(&here.join("legacy-names.txt"));
        let root = discover_root(&here, &legacy);

        let cache_base = paths::xdg_base(XdgKind::Cache);
        let cache = cache_base.join("nfua-shell");
        let autostart_dir = paths::xdg_base(XdgKind::Config).join("autostart");

        let agent_prefixes = load_agent_prefixes(&here, &root);
        let keep_displays = load_keep_displays(&home, &legacy);

        let mut ctx = Self {
            here,
            root,
            home,
            cache,
            autostart_dir,
            packaged_root,
            system_bin,
            legacy,
            agent_prefixes,
            keep_displays,
            packaged_dirs: BTreeMap::new(),
            packaged_commands: BTreeMap::new(),
            packaged_launchers: BTreeMap::new(),
            packaged_autostart: BTreeMap::new(),
            test_slots: None,
            test_slots_light: None,
            apps: Vec::new(),
        };
        ctx.load_apps()?;
        Ok(ctx)
    }

    pub fn load_apps(&mut self) -> Result<(), String> {
        let apps_path = self.here.join("apps.toml");
        let text = fs::read_to_string(&apps_path)
            .map_err(|e| format!("cannot read {}: {}", apps_path.display(), e))?;
        let top = toml_lite::parse(&text)
            .map_err(|e| format!("cannot parse {}: {}", apps_path.display(), e))?;

        self.test_slots = top
            .get("test_slots")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 1)
            .map(|v| v as usize);
        self.test_slots_light = top
            .get("test_slots_light")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 1)
            .map(|v| v as usize);

        let raw_apps = top
            .get("app")
            .and_then(Value::as_array)
            .ok_or_else(|| "apps.toml: missing [[app]] entries".to_string())?;

        // First pass: populate packaged_* maps before resolving paths.
        self.packaged_dirs.clear();
        self.packaged_commands.clear();
        self.packaged_launchers.clear();
        self.packaged_autostart.clear();
        for item in raw_apps {
            let Some(t) = item.as_table() else { continue };
            if let Some(pk) = t.get("packaged").and_then(Value::as_table) {
                if let (Some(dir), Some(pk_dir)) = (
                    t.get("dir").and_then(Value::as_str),
                    pk.get("dir").and_then(Value::as_str),
                ) {
                    self.packaged_dirs.insert(dir.into(), pk_dir.into());
                }
                if let (Some(l), Some(pkl)) = (
                    t.get("launcher").and_then(Value::as_str),
                    pk.get("launcher").and_then(Value::as_str),
                ) {
                    self.packaged_launchers.insert(l.into(), pkl.into());
                }
                if let Some(cmds) = pk.get("commands").and_then(Value::as_table) {
                    for (k, v) in cmds {
                        if let Some(s) = v.as_str() {
                            self.packaged_commands.insert(k.clone(), s.into());
                        }
                    }
                }
                if let Some(auto) = pk.get("autostart").and_then(Value::as_table) {
                    for (k, v) in auto {
                        if let Some(s) = v.as_str() {
                            self.packaged_autostart.insert(k.clone(), s.into());
                        }
                    }
                }
            }
        }

        let mut seen = BTreeSet::new();
        let mut apps = Vec::with_capacity(raw_apps.len());
        for item in raw_apps {
            let t = item
                .as_table()
                .ok_or_else(|| "apps.toml: [[app]] item is not a table".to_string())?;
            let id = req_str(t, "id")?;
            if !seen.insert(id.clone()) {
                return Err(format!("apps.toml: id '{}' twice", id));
            }
            let name = req_str(t, "name")?;
            let new_dir = req_str(t, "dir")?;
            let kind_raw = req_str(t, "kind")?;

            let old_dirs = self.legacy_vals("folder", &new_dir);
            let dir = self.folder_name(&new_dir, None);
            let path = self.resolve_path(&dir);
            let launcher = t
                .get("launcher")
                .and_then(Value::as_str)
                .map(|l| self.command_name(l, None));

            let switched_on_when = t
                .get("switched_on_when")
                .and_then(Value::as_str)
                .map(String::from);
            let kind = self.effective_kind(&kind_raw, switched_on_when.as_deref());

            let procs = parse_procs(t.get("procs"));
            let startup_items = parse_startup_items(t.get("startup_items"));
            let restart = parse_restart(t.get("restart"));
            let packaged = parse_packaged(t.get("packaged"));
            let tests = parse_tests(t.get("test"));
            let not_run = parse_not_run(t.get("not_run"));
            let derived_licence = parse_derived_licence(t.get("licence"));

            apps.push(AppSpec {
                id,
                name,
                dir,
                new_dir,
                old_dirs,
                path,
                kind,
                launcher,
                hotkeys: t.get("hotkeys").map(Value::str_vec).unwrap_or_default(),
                autostart: t.get("autostart").map(Value::str_vec).unwrap_or_default(),
                startup_items,
                unit: t.get("unit").and_then(Value::as_str).map(String::from),
                order: t.get("order").and_then(Value::as_i64).unwrap_or(1000),
                procs,
                status: t.get("status").map(Value::str_vec),
                status_kind: t
                    .get("status_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("json")
                    .to_string(),
                status_limit: t.get("status_limit").and_then(Value::as_f64),
                status_needs: t
                    .get("status_needs")
                    .and_then(Value::as_str)
                    .map(String::from),
                restart,
                switched_on_when,
                theme: t.get("theme").and_then(Value::as_str).map(String::from),
                theme_scaled: t
                    .get("theme_scaled")
                    .map(Value::str_vec)
                    .unwrap_or_default(),
                x_events: t.get("x_events").and_then(Value::as_str).map(String::from),
                shares: t.get("shares").and_then(Value::as_str).map(String::from),
                distro: t.get("distro").and_then(Value::as_bool).unwrap_or(true),
                not_shipped: t.get("not_shipped").map(Value::str_vec).unwrap_or_default(),
                packaged,
                derived_licence,
                root_licence: t
                    .get("root_licence")
                    .and_then(Value::as_str)
                    .map(String::from),
                copyright: t.get("copyright").and_then(Value::as_str).map(String::from),
                no_test: t.get("no_test").and_then(Value::as_str).map(String::from),
                tests,
                not_run,
            });
        }
        self.apps = apps;
        Ok(())
    }

    pub fn installed_system(&self) -> bool {
        let here_real = fs::canonicalize(&self.here).unwrap_or_else(|_| self.here.clone());
        let pkg_real =
            fs::canonicalize(&self.packaged_root).unwrap_or_else(|_| self.packaged_root.clone());
        here_real.starts_with(&pkg_real) && here_real != pkg_real
    }

    pub fn legacy_vals(&self, kind: &str, new: &str) -> Vec<String> {
        let mut out = self
            .legacy
            .get(kind)
            .and_then(|m| m.get(new))
            .cloned()
            .unwrap_or_default();
        if kind == "env" {
            if let Some(suffix) = new.strip_prefix("NFUA_SHELL_") {
                if let Some(cmds) = self.legacy.get("command").and_then(|m| m.get("nfua-shell")) {
                    for cmd in cmds {
                        let cand1 = format!("{}_{}", cmd.to_ascii_uppercase(), suffix);
                        if !out.contains(&cand1) {
                            out.push(cand1);
                        }
                        let b = cmd.as_bytes();
                        if b.len() > 5 && b[3].is_ascii_digit() && b[4].is_ascii_digit() {
                            let pre = format!("{}{}", b[0] as char, &cmd[3..]);
                            let cand2 = format!("{}_{}", pre.to_ascii_uppercase(), suffix);
                            if !out.contains(&cand2) {
                                out.push(cand2);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    pub fn legacy_first(&self, kind: &str, new: &str) -> Option<String> {
        self.legacy_vals(kind, new).into_iter().next()
    }

    pub fn legacy_getenv(&self, new: &str) -> Option<String> {
        if let Ok(v) = env::var(new) {
            if !v.is_empty() {
                return Some(v);
            }
        }
        for old in self.legacy_vals("env", new) {
            if let Ok(v) = env::var(&old) {
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        None
    }

    pub fn folder_name(&self, name: &str, base: Option<&Path>) -> String {
        let table = self.legacy.get("folder");
        let new_name = table
            .and_then(|m| {
                m.iter()
                    .find(|(_, olds)| olds.iter().any(|o| o == name))
                    .map(|(k, _)| k.as_str())
            })
            .unwrap_or(name);
        let base_dir = base.unwrap_or(&self.root);
        let mut cands = vec![new_name.to_string()];
        if let Some(olds) = table.and_then(|m| m.get(new_name)) {
            cands.extend(olds.iter().cloned());
        }
        for c in cands {
            if base_dir.join(&c).symlink_metadata().is_ok() {
                return c;
            }
        }
        new_name.to_string()
    }

    pub fn command_name(&self, name: &str, bindir: Option<&Path>) -> String {
        let table = self.legacy.get("command");
        let new_name = table
            .and_then(|m| {
                m.iter()
                    .find(|(_, olds)| olds.iter().any(|o| o == name))
                    .map(|(k, _)| k.as_str())
            })
            .unwrap_or(name);
        let default_bin = self.home.join(".local/bin");
        let bin = bindir.unwrap_or(&default_bin);
        let mut cands = vec![new_name.to_string()];
        if let Some(olds) = table.and_then(|m| m.get(new_name)) {
            cands.extend(olds.iter().cloned());
        }
        for c in cands {
            if bin.join(&c).symlink_metadata().is_ok() {
                return c;
            }
        }
        new_name.to_string()
    }

    pub fn packaged_command(&self, name: &str) -> Option<PathBuf> {
        for d in &self.system_bin {
            let p = d.join(self.command_name(name, Some(d)));
            if is_executable_file(&p) {
                return Some(p);
            }
        }
        if let Some(other) = self.packaged_commands.get(name) {
            if other.contains('/') {
                let p = self.resolve_path(other);
                return if is_executable_file(&p) {
                    Some(p)
                } else {
                    None
                };
            }
            if other != name {
                return self.packaged_command(other);
            }
        }
        None
    }

    pub fn launcher_path(&self, name: &str) -> Option<PathBuf> {
        let user = self.home.join(".local/bin").join(self.command_name(name, None));
        if is_executable_file(&user) {
            return Some(user);
        }
        if let Some(pk) = self.packaged_launchers.get(name) {
            return self.packaged_command(pk);
        }
        self.packaged_command(name)
    }

    pub fn app_folder(&self, name: &str) -> (PathBuf, String) {
        let folder = self.folder_name(name, None);
        if self.root.join(&folder).symlink_metadata().is_err() {
            let mut cands = Vec::new();
            if let Some(v) = self.packaged_dirs.get(name) {
                cands.push(v.clone());
            }
            if let Some(v) = self.packaged_dirs.get(&folder) {
                cands.push(v.clone());
            }
            cands.push(self.folder_name(name, Some(&self.packaged_root)));
            for pk in cands {
                if self.packaged_root.join(&pk).is_dir() {
                    return (self.packaged_root.clone(), pk);
                }
            }
            if folder == "nfua-common" {
                if let Some(dist) = installed_library_dir() {
                    if let (Some(parent), Some(base)) = (dist.parent(), dist.file_name()) {
                        return (parent.to_path_buf(), base.to_string_lossy().into_owned());
                    }
                }
            }
        }
        (self.root.clone(), folder)
    }

    pub fn resolve_path(&self, p: &str) -> PathBuf {
        if let Some(rest) = p.strip_prefix("~/.local/bin/") {
            if !rest.contains('/') {
                let user = self.home.join(".local/bin").join(self.command_name(rest, None));
                if user.symlink_metadata().is_ok() {
                    return user;
                }
                return self.packaged_command(rest).unwrap_or(user);
            }
        }
        if let Some(rest) = p.strip_prefix("~/") {
            return self.home.join(rest);
        }
        if p == "~" {
            return self.home.clone();
        }
        let pp = Path::new(p);
        if pp.is_absolute() {
            return pp.to_path_buf();
        }
        let (first, rest) = match p.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (p, None),
        };
        let (base, folder) = self.app_folder(first);
        match rest {
            Some(r) => base.join(folder).join(r),
            None => base.join(folder),
        }
    }

    pub fn argv_of(&self, words: &[String]) -> Vec<String> {
        words
            .iter()
            .map(|w| {
                if w.starts_with('~') {
                    self.resolve_path(w).to_string_lossy().into_owned()
                } else if !w.starts_with('-') && !w.starts_with('/') && w.contains('/') {
                    let resolved = self.resolve_path(w);
                    if resolved.exists() {
                        resolved.to_string_lossy().into_owned()
                    } else {
                        w.clone()
                    }
                } else {
                    w.clone()
                }
            })
            .collect()
    }

    pub fn system_autostart_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Ok(extra) = env::var("NFUA_SHELL_NFUA_AUTOSTART") {
            if !extra.is_empty() && Path::new(&extra).is_dir() {
                dirs.push(PathBuf::from(extra));
            }
        }
        let raw = env::var("XDG_CONFIG_DIRS")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/etc/xdg".to_string());
        for d in raw.split(':').filter(|s| !s.is_empty()) {
            if d == "/etc/xdg" {
                let nfua_auto = PathBuf::from("/etc/xdg/xdg-nfua/autostart");
                if nfua_auto.is_dir() && !dirs.contains(&nfua_auto) {
                    dirs.push(nfua_auto);
                }
            }
            let ad = Path::new(d).join("autostart");
            if !dirs.contains(&ad) {
                dirs.push(ad);
            }
        }
        dirs
    }

    pub fn autostart_file(&self, name: &str) -> Option<PathBuf> {
        let user = self.autostart_dir.join(name);
        if user.symlink_metadata().is_ok() {
            return Some(user);
        }
        for d in self.system_autostart_dirs() {
            let p = d.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Some(other) = self.packaged_autostart.get(name) {
            for d in self.system_autostart_dirs() {
                let p = d.join(other);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }

    pub fn autostart_state(&self, name: &str) -> &'static str {
        let path = self
            .autostart_file(name)
            .unwrap_or_else(|| self.autostart_dir.join(name));
        let Ok(text) = fs::read_to_string(&path) else {
            return "missing";
        };
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                if k.eq_ignore_ascii_case("Hidden") && v.eq_ignore_ascii_case("true") {
                    return "off";
                }
                if k.eq_ignore_ascii_case("X-GNOME-Autostart-enabled")
                    && v.eq_ignore_ascii_case("false")
                {
                    return "off";
                }
            }
        }
        "on"
    }

    fn effective_kind(&self, kind: &str, switched_on_when: Option<&str>) -> String {
        if let Some(sw) = switched_on_when {
            if let Some(base) = sw.strip_prefix("~/.config/autostart/") {
                if self.autostart_file(base).is_none() {
                    return "off".to_string();
                }
            } else if !self.resolve_path(sw).exists() {
                return "off".to_string();
            }
        }
        kind.to_string()
    }

    pub fn pick<'a>(&'a self, names: &[String], what: &str) -> Result<Vec<&'a AppSpec>, String> {
        if names.is_empty() {
            return Ok(self.apps.iter().collect());
        }
        let mut by_id: HashMap<String, usize> = HashMap::new();
        for (i, a) in self.apps.iter().enumerate() {
            by_id.insert(a.id.clone(), i);
        }
        for (i, a) in self.apps.iter().enumerate() {
            by_id.entry(a.new_dir.clone()).or_insert(i);
            by_id.entry(a.dir.clone()).or_insert(i);
            for o in &a.old_dirs {
                by_id.entry(o.clone()).or_insert(i);
            }
        }
        let bad: Vec<&str> = names
            .iter()
            .filter(|n| !by_id.contains_key(n.split(':').next().unwrap_or("")))
            .map(String::as_str)
            .collect();
        if !bad.is_empty() {
            let known: Vec<&str> = self.apps.iter().map(|a| a.id.as_str()).collect();
            return Err(format!(
                "unknown app{} for {}: {}\nknown: {}",
                if bad.len() > 1 { "s" } else { "" },
                what,
                bad.join(", "),
                known.join(" ")
            ));
        }
        let mut out: Vec<&AppSpec> = Vec::new();
        let mut seen = BTreeSet::new();
        for n in names {
            let key = n.split(':').next().unwrap_or("");
            let idx = by_id[key];
            if seen.insert(idx) {
                out.push(&self.apps[idx]);
            }
        }
        Ok(out)
    }

    pub fn is_agent_env_key(&self, key: &str) -> bool {
        self.agent_prefixes.iter().any(|p| key.starts_with(p.as_str()))
    }

    pub fn keep_env(&self, name: &str, extra_prefixes: &[String]) -> bool {
        if DROP_NAMES.contains(&name) {
            return false;
        }
        if self.is_agent_env_key(name) || name.starts_with("MEMORY_PRESSURE_") {
            return false;
        }
        !extra_prefixes.iter().any(|p| name.starts_with(p.as_str()))
    }

    pub fn clean_env(&self, extra_drop: &[&str]) -> BTreeMap<String, String> {
        env::vars()
            .filter(|(k, _)| {
                !self.is_agent_env_key(k) && !extra_drop.iter().any(|p| k.starts_with(p))
            })
            .collect()
    }

    pub fn tilde(&self, path: &Path) -> String {
        let s = path.to_string_lossy();
        let h = self.home.to_string_lossy();
        if !h.is_empty() && (s == h || s.starts_with(&format!("{}/", h))) {
            format!("~{}", &s[h.len()..])
        } else {
            s.into_owned()
        }
    }

    pub fn theme_file(&self) -> PathBuf {
        self.home.join(".config/nfua/shell/theme.json")
    }

    pub fn old_theme_file(&self) -> Option<PathBuf> {
        let old = self
            .legacy_first("config", "nfua/shell")
            .or_else(|| self.legacy_first("command", "nfua-shell"))?;
        Some(self.home.join(".config").join(old).join("theme.json"))
    }

    pub fn lib_dir(&self) -> Option<PathBuf> {
        let mut cands = Vec::new();
        if let Some(v) = self.legacy_getenv("NFUA_COMMON") {
            cands.push(PathBuf::from(expand_tilde(&v, &self.home)));
        }
        if let Some(p) = self.here.parent() {
            cands.push(p.join("nfua-common"));
        }
        cands.push(self.root.join(self.folder_name("nfua-common", None)));
        for c in cands {
            if c.join("nfua_common/__init__.py").is_file() {
                return Some(fs::canonicalize(&c).unwrap_or(c));
            }
        }
        None
    }
}

fn discover_here(home: &Path, packaged_root: &Path) -> Result<PathBuf, String> {
    if let Ok(over) = env::var("NFUA_SHELL_HERE") {
        if !over.is_empty() {
            let p = PathBuf::from(expand_tilde(&over, home));
            if p.join("apps.toml").is_file() {
                return Ok(fs::canonicalize(&p).unwrap_or(p));
            }
        }
    }
    if let Ok(exe) = env::current_exe() {
        let exe_real = fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(dir) = exe_real.parent() {
            if dir.join("apps.toml").is_file() {
                return Ok(dir.to_path_buf());
            }
        }
        // Check env roots before walking up.
        for key in &["NFUA_SHELL_ROOT", "NFUA_APPS_DIR"] {
            if let Ok(val) = env::var(key) {
                if !val.is_empty() {
                    let p = PathBuf::from(expand_tilde(&val, home)).join("nfua-shell");
                    if p.join("apps.toml").is_file() {
                        return Ok(fs::canonicalize(&p).unwrap_or(p));
                    }
                }
            }
        }
        // Walk up ancestors looking for sibling `nfua-shell/apps.toml`.
        let mut cur = exe_real.parent();
        while let Some(d) = cur {
            let cand = d.join("nfua-shell");
            if cand.join("apps.toml").is_file() {
                return Ok(fs::canonicalize(&cand).unwrap_or(cand));
            }
            cur = d.parent();
        }
    }
    installed_here(packaged_root).ok_or_else(|| {
        "cannot locate apps.toml (set NFUA_SHELL_HERE or NFUA_SHELL_ROOT)".into()
    })
}

/// The `nfua-shell` folder for a program file that lies somewhere else, such as a multi-call binary in
/// a libexec folder: the package, then the system copy. A development checkout is pointed at with
/// `NFUA_SHELL_HERE` / `NFUA_SHELL_ROOT` (no personal folder names are built in).
pub fn installed_here(packaged_root: &Path) -> Option<PathBuf> {
    [packaged_root.to_path_buf(), PathBuf::from("/usr/lib/nfua")]
        .into_iter()
        .map(|d| d.join("nfua-shell"))
        .find(|d| d.join("apps.toml").is_file())
        .map(|d| fs::canonicalize(&d).unwrap_or(d))
}

fn discover_root(
    here: &Path,
    legacy: &BTreeMap<String, BTreeMap<String, Vec<String>>>,
) -> PathBuf {
    let home = paths::home_dir();
    if let Ok(v) = env::var("NFUA_SHELL_ROOT") {
        if !v.is_empty() {
            return PathBuf::from(expand_tilde(&v, &home));
        }
    }
    if let Some(cmds) = legacy.get("command").and_then(|m| m.get("nfua-shell")) {
        for c in cmds {
            if let Ok(v) = env::var(format!("{}_ROOT", c.to_ascii_uppercase())) {
                if !v.is_empty() {
                    return PathBuf::from(expand_tilde(&v, &home));
                }
            }
        }
    }
    if let Ok(v) = env::var("NFUA_APPS_DIR") {
        if !v.is_empty() {
            return PathBuf::from(expand_tilde(&v, &home));
        }
    }
    let parent = here.parent().unwrap_or(here).to_path_buf();
    // Inside committed-N/<tree>/nfua-shell: follow symlinked entries back to real root.
    if let Some(gp) = parent.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()) {
        if gp
            .strip_prefix("committed-")
            .map(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or(false)
        {
            if let Ok(rd) = fs::read_dir(&parent) {
                let mut names: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
                names.sort();
                for p in names {
                    if p.symlink_metadata()
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false)
                        && p.is_dir()
                    {
                        if let Ok(real) = fs::canonicalize(&p) {
                            if let Some(rp) = real.parent() {
                                return rp.to_path_buf();
                            }
                        }
                    }
                }
            }
        }
    }
    parent
}

pub fn load_legacy_file(path: &Path) -> BTreeMap<String, BTreeMap<String, Vec<String>>> {
    let mut out: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let body = line.split('#').next().unwrap_or("");
        let words: Vec<&str> = body.split_whitespace().collect();
        if words.len() >= 3 {
            let entry = out
                .entry(words[0].to_string())
                .or_default()
                .entry(words[1].to_string())
                .or_default();
            for &w in &words[2..] {
                if !entry.iter().any(|x| x == w) {
                    entry.push(w.to_string());
                }
            }
        }
    }
    out
}

fn load_agent_prefixes(here: &Path, root: &Path) -> Vec<String> {
    let mut cands = Vec::new();
    if let Ok(over) = env::var("NFUA_AUTOMATION_FILE") {
        if !over.is_empty() {
            cands.push(PathBuf::from(over));
        }
    }
    if let Ok(nc) = env::var("NFUA_COMMON") {
        if !nc.is_empty() {
            cands.push(PathBuf::from(nc).join("nfua_common/data/automation.txt"));
        }
    }
    if let Some(parent) = here.parent() {
        cands.push(parent.join("nfua-common/nfua_common/data/automation.txt"));
    }
    cands.push(root.join("nfua-common/nfua_common/data/automation.txt"));
    cands.push(PathBuf::from("/usr/lib/python3/dist-packages/nfua_common/data/automation.txt"));
    cands.push(PathBuf::from("/usr/share/nfua/automation.txt"));

    for p in cands {
        if let Ok(text) = fs::read_to_string(&p) {
            let mut out = Vec::new();
            for line in text.lines() {
                let body = line.split('#').next().unwrap_or("").trim();
                if let Some(rest) = body.strip_prefix("prefix ") {
                    let pref = rest.trim();
                    if !pref.is_empty() {
                        out.push(pref.to_string());
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    Vec::new()
}

fn load_keep_displays(
    home: &Path,
    legacy: &BTreeMap<String, BTreeMap<String, Vec<String>>>,
) -> BTreeSet<String> {
    let cfg_base = paths::xdg_base(XdgKind::Config);
    let mut cands = vec![cfg_base.join("nfua/shell/config.toml")];
    if let Some(old) = legacy
        .get("config")
        .and_then(|m| m.get("nfua/shell"))
        .and_then(|v| v.first())
        .or_else(|| {
            legacy
                .get("command")
                .and_then(|m| m.get("nfua-shell"))
                .and_then(|v| v.first())
        })
    {
        cands.push(cfg_base.join(old).join("config.toml"));
    }
    let _ = home;
    for p in cands {
        if let Ok(text) = fs::read_to_string(&p) {
            if let Ok(tbl) = toml_lite::parse(&text) {
                let mut set = BTreeSet::new();
                if let Some(arr) = tbl.get("keep_displays").and_then(Value::as_array) {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            set.insert(format!(":{}", s.trim_start_matches(':')));
                        }
                    }
                }
                return set;
            }
            return BTreeSet::new();
        }
    }
    BTreeSet::new()
}

pub fn installed_library_dir() -> Option<PathBuf> {
    for base in &[
        "/usr/lib/python3/dist-packages/nfua_common",
        "/usr/local/lib/python3/dist-packages/nfua_common",
    ] {
        let p = Path::new(base);
        if p.join("__init__.py").is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

pub fn expand_tilde(p: &str, home: &Path) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        home.join(rest).to_string_lossy().into_owned()
    } else if p == "~" {
        home.to_string_lossy().into_owned()
    } else {
        p.to_string()
    }
}

pub fn is_executable_file(p: &Path) -> bool {
    let Ok(meta) = fs::metadata(p) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

pub fn which_in_path(name: &str, path_env: Option<&str>) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if is_executable_file(&p) { Some(p) } else { None };
    }
    let env_str = match path_env {
        Some(s) => s.to_string(),
        None => env::var("PATH").unwrap_or_default(),
    };
    for dir in env_str.split(':').filter(|s| !s.is_empty()) {
        let cand = Path::new(dir).join(name);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn is_interpreter(base: &str) -> bool {
    if matches!(base, "sh" | "bash" | "dash") {
        return true;
    }
    if let Some(rest) = base.strip_prefix("python") {
        return rest.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    }
    false
}

/// Run an external command with timeout, returning `(Option<exit_code>, stdout, stderr)`.
pub fn run_cmd(
    argv: &[String],
    timeout_secs: f64,
    env_map: Option<&BTreeMap<String, String>>,
    cwd: Option<&Path>,
) -> (Option<i32>, String, String) {
    if argv.is_empty() {
        return (None, String::new(), "empty command".into());
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(m) = env_map {
        cmd.env_clear();
        for (k, v) in m {
            cmd.env(k, v);
        }
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (None, String::new(), e.to_string()),
    };

    // Read stdout and stderr on helper threads to avoid pipe deadlock.  The
    // readers fill shared buffers and are only waited for a short, bounded
    // time: a program the command started in the background (a daemon from an
    // app's own `--restart`) may keep the pipes open for hours, and joining the
    // readers unconditionally would hang nfua-shell with it.
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let spawn_reader = |pipe: Option<Box<dyn Read + Send>>| {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let shared = std::sync::Arc::clone(&buf);
        let tx = done_tx.clone();
        std::thread::spawn(move || {
            if let Some(mut p) = pipe {
                let mut chunk = [0u8; 8192];
                loop {
                    match p.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => match shared.lock() {
                            Ok(mut b) => b.extend_from_slice(&chunk[..n]),
                            Err(_) => break,
                        },
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            let _ = tx.send(());
        });
        buf
    };
    let out_buf = spawn_reader(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err_buf = spawn_reader(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    drop(done_tx);
    // Wait for both readers to reach EOF, at most until `until`.
    let wait_readers = |until: Instant| {
        let mut left = 2;
        while left > 0 {
            let now = Instant::now();
            if now >= until {
                break;
            }
            match done_rx.recv_timeout(until - now) {
                Ok(()) => left -= 1,
                Err(_) => break,
            }
        }
    };
    let snapshot = |b: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>| {
        b.lock()
            .map(|v| String::from_utf8_lossy(&v).into_owned())
            .unwrap_or_default()
    };
    const READER_GRACE: Duration = Duration::from_millis(1500);

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(0.1));
    let mut poll_n = 0u32;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                break status.code().or(Some(-1));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    wait_readers(Instant::now() + Duration::from_millis(200));
                    return (
                        None,
                        String::new(),
                        format!("Command timed out after {} seconds", timeout_secs),
                    );
                }
                let sleep_us = if poll_n < 15 {
                    200
                } else if poll_n < 40 {
                    1000
                } else {
                    5000
                };
                poll_n = poll_n.saturating_add(1);
                std::thread::sleep(Duration::from_micros(sleep_us));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return (None, String::new(), e.to_string());
            }
        }
    };

    // The command itself has exited: its own output is already in the pipes.
    // Normally both readers see EOF at once; a background program that kept
    // the pipes open only costs a short grace, then whatever was read is used.
    wait_readers(Instant::now() + READER_GRACE);
    (code, snapshot(&out_buf), snapshot(&err_buf))
}

pub fn shlex_split(input: &str, comments: bool) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has_token = false;
    let mut chars = input.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                        chars.next();
                        if next != '\n' {
                            cur.push(next);
                        }
                    } else {
                        cur.push('\\');
                    }
                } else {
                    return Err("unterminated escape".into());
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        if c == '#' && comments && !has_token {
            break;
        }
        if c.is_whitespace() {
            if has_token {
                out.push(std::mem::take(&mut cur));
                has_token = false;
            }
            continue;
        }
        has_token = true;
        match c {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => {
                if let Some(next) = chars.next() {
                    if next != '\n' {
                        cur.push(next);
                    }
                } else {
                    return Err("trailing backslash".into());
                }
            }
            _ => cur.push(c),
        }
    }
    if in_single || in_double {
        return Err("unclosed quote".into());
    }
    if has_token {
        out.push(cur);
    }
    Ok(out)
}

pub fn shlex_join(words: &[String]) -> String {
    words
        .iter()
        .map(|w| shlex_quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

pub fn fnmatch(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fnmatch_inner(&t, &p)
}

fn fnmatch_inner(t: &[char], p: &[char]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                '?' => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_bracket(t[ti], &p[pi + 1..]) {
                        if matched {
                            ti += 1;
                            pi = pi + 1 + next_pi;
                            continue;
                        }
                    } else if t[ti] == '[' {
                        ti += 1;
                        pi += 1;
                        continue;
                    }
                }
                c if c == t[ti] => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_bracket(c: char, pat: &[char]) -> Option<(bool, usize)> {
    let mut i = 0;
    let negated = if pat.first() == Some(&'!') || pat.first() == Some(&'^') {
        i += 1;
        true
    } else {
        false
    };
    let start = i;
    let mut hit = false;
    while i < pat.len() {
        if pat[i] == ']' && i > start {
            return Some((if negated { !hit } else { hit }, i + 1));
        }
        if i + 2 < pat.len() && pat[i + 1] == '-' && pat[i + 2] != ']' {
            if c >= pat[i] && c <= pat[i + 2] {
                hit = true;
            }
            i += 3;
        } else {
            if c == pat[i] {
                hit = true;
            }
            i += 1;
        }
    }
    None
}

pub fn format_local_time(epoch_secs: i64, fmt: &str) -> String {
    let ts = epoch_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&ts, &mut tm);
    }
    let Ok(c_fmt) = std::ffi::CString::new(fmt) else {
        return String::new();
    };
    let mut buf = [0u8; 128];
    let n = unsafe {
        libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            c_fmt.as_ptr(),
            &tm,
        )
    };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

pub fn now_epoch_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn midnight_today_epoch() -> i64 {
    let now = now_epoch_f64() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
        tm.tm_hour = 0;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm) as i64
    }
}

fn req_str(t: &Table, key: &str) -> Result<String, String> {
    t.get(key)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| format!("apps.toml: an entry lacks '{}'", key))
}

fn parse_procs(val: Option<&Value>) -> Vec<ProcSpec> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(t) = item.as_table() else { continue };
        let Some(script) = t.get("script").and_then(Value::as_str) else {
            continue;
        };
        out.push(ProcSpec {
            script: script.to_string(),
            packaged_script: t
                .get("packaged_script")
                .and_then(Value::as_str)
                .map(String::from),
            args: t.get("args").map(Value::str_vec).unwrap_or_default(),
            role: t
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("main")
                .to_string(),
            optional: t.get("optional").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    out
}

fn parse_startup_items(val: Option<&Value>) -> Vec<StartupItem> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(t) = item.as_table() else { continue };
        let Some(name) = t.get("item").and_then(Value::as_str) else {
            continue;
        };
        out.push(StartupItem {
            item: name.to_string(),
            autostart: t.get("autostart").and_then(Value::as_str).map(String::from),
            role: t.get("role").and_then(Value::as_str).map(String::from),
        });
    }
    out
}

fn parse_restart(val: Option<&Value>) -> Option<RestartSpec> {
    let t = val?.as_table()?;
    Some(RestartSpec {
        how: t
            .get("how")
            .and_then(Value::as_str)
            .unwrap_or("systemd-run")
            .to_string(),
        cmd: t.get("cmd").map(Value::str_vec).unwrap_or_default(),
        exec: t.get("exec").map(Value::str_vec).unwrap_or_default(),
        quit: t.get("quit").map(Value::str_vec).unwrap_or_default(),
        unit: t.get("unit").and_then(Value::as_str).map(String::from),
        doc: t
            .get("doc")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        default_restart: t.get("default").and_then(Value::as_bool).unwrap_or(true),
        why: t
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        also: t.get("also").map(Value::str_vec).unwrap_or_default(),
        busy_key: t.get("busy_key").and_then(Value::as_str).map(String::from),
        busy_keys: t.get("busy_keys").map(Value::str_vec).unwrap_or_default(),
        drop_env: t.get("drop_env").map(Value::str_vec).unwrap_or_default(),
    })
}

fn parse_packaged(val: Option<&Value>) -> PackagedSpec {
    let Some(t) = val.and_then(Value::as_table) else {
        return PackagedSpec::default();
    };
    PackagedSpec {
        package: t.get("package").and_then(Value::as_str).map(String::from),
        status: t.get("status").map(Value::str_vec),
    }
}

fn parse_tests(val: Option<&Value>) -> Vec<TestSpec> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(t) = item.as_table() else { continue };
        let Some(name) = t.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(cmd) = t.get("cmd").and_then(Value::as_str) else {
            continue;
        };
        out.push(TestSpec {
            name: name.to_string(),
            cmd: cmd.to_string(),
            timeout: t.get("timeout").and_then(Value::as_i64).unwrap_or(600) as u64,
            slow: t.get("slow").and_then(Value::as_bool).unwrap_or(false),
            exclusive: t.get("exclusive").and_then(Value::as_bool).unwrap_or(false),
            light: t.get("light").and_then(Value::as_bool).unwrap_or(false),
            note: t
                .get("note")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            shares: t.get("shares").and_then(Value::as_str).map(String::from),
            locks: t.get("locks").map(Value::str_vec).unwrap_or_default(),
            reads: t.get("reads").map(Value::str_vec).unwrap_or_default(),
            root: t.get("root").map(Value::str_vec).unwrap_or_default(),
            root_refused_ok: t
                .get("root_refused_ok")
                .map(Value::str_vec)
                .unwrap_or_default(),
            summary: t.get("summary").and_then(Value::as_str).map(String::from),
            snapshots: t.get("snapshots").and_then(Value::as_bool).unwrap_or(false),
            expected_crashes: t
                .get("expected_crashes")
                .map(Value::str_vec)
                .unwrap_or_default(),
        });
    }
    out
}

fn parse_not_run(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| {
            v.as_table()
                .and_then(|t| t.get("file"))
                .and_then(Value::as_str)
                .map(String::from)
        })
        .collect()
}

fn parse_derived_licence(val: Option<&Value>) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    let Some(derived) = val
        .and_then(Value::as_table)
        .and_then(|t| t.get("derived"))
        .and_then(Value::as_table)
    else {
        return out;
    };
    for (k, v) in derived {
        out.insert(k.clone(), v.str_vec());
    }
    out
}
