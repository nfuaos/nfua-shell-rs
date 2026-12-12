//! Settings stores behind the Registry Editor tree.
//!
//! - `NfuaConfigStore` (see `nfua_config`): `HKEY_CURRENT_USER\Software\NFUA` (`~/.config/nfua` JSON)
//!   and `HKEY_LOCAL_MACHINE\SOFTWARE\NFUA` (`/usr/share/nfua`, `/etc/nfua`, read-only)
//! - `DconfStore`:     `HKEY_CURRENT_USER\Software\dconf` (`~/.config/dconf/user` GVDB + `ca.desrt.dconf.Writer`)
//! - `DconfSystem`:    `HKEY_LOCAL_MACHINE\SOFTWARE\dconf` (`/etc/dconf/db/*`, read-only)
//! - `AppsStore`:      `HKEY_CURRENT_USER\Software\NFUA\Apps` (live app options via `--status` / `--set`)

use crate::gvdb;
use crate::values::{encode_dconf_changeset, GVal, Val};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const DC_NAME: &str = "ca.desrt.dconf";
const DC_PATH: &str = "/ca/desrt/dconf/Writer/user";
const DC_IFACE: &str = "ca.desrt.dconf.Writer";

#[derive(Debug, Clone)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn config_home() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

/// In-memory key/value tree built from flat store paths.
#[derive(Debug, Default, Clone)]
pub struct TreeNode {
    pub kids: BTreeMap<String, TreeNode>,
    pub vals: BTreeMap<String, Val>,
}

impl TreeNode {
    pub fn node(&self, sub: &[String]) -> Option<&TreeNode> {
        let mut cur = self;
        for name in sub {
            cur = cur.kids.get(name)?;
        }
        Some(cur)
    }

    pub fn node_mut(&mut self, sub: &[String]) -> &mut TreeNode {
        let mut cur = self;
        for name in sub {
            cur = cur.kids.entry(name.clone()).or_default();
        }
        cur
    }

    pub fn put(&mut self, parts: &[String], val: Val) {
        if parts.is_empty() {
            return;
        }
        let parent = self.node_mut(&parts[..parts.len() - 1]);
        parent.vals.insert(parts[parts.len() - 1].clone(), val);
    }

    pub fn sorted_keys(&self, sub: &[String]) -> Vec<String> {
        let Some(n) = self.node(sub) else {
            return Vec::new();
        };
        let mut keys: Vec<String> = n.kids.keys().cloned().collect();
        keys.sort_by_key(|a| a.to_lowercase());
        keys
    }

    pub fn values_at(&self, sub: &[String]) -> BTreeMap<String, Val> {
        self.node(sub).map(|n| n.vals.clone()).unwrap_or_default()
    }
}

fn session_bus() -> Result<zbus::blocking::Connection, StoreError> {
    zbus::blocking::Connection::session()
        .map_err(|e| StoreError(format!("The session bus cannot be reached: {e}")))
}

fn split_prop(prop: &str) -> Vec<String> {
    prop.split('/')
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect()
}

pub fn check_generic_name(name: &str) -> Option<String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Some("A name cannot be empty or contain \"/\" or \"\\\".".into());
    }
    None
}

pub fn dconf_writer_ok() -> bool {
    if Path::new("/usr/libexec/dconf-service").exists() {
        return true;
    }
    which_in_path("dconf-service").is_some()
}

fn which_in_path(cmd: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(cmd);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

// ====================================================================== DconfStore

fn dconf_put(t: &mut TreeNode, path: &str, val: Val, prefix: &[String]) {
    let mut parts: Vec<String> = prefix.to_vec();
    parts.extend(split_prop(path));
    if parts.len() > prefix.len() {
        t.put(&parts, val);
    }
}

pub struct DconfStore {
    pub error: Option<String>,
    tree: Option<TreeNode>,
}

impl DconfStore {
    pub fn new() -> Self {
        Self {
            error: None,
            tree: None,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        config_home().join("dconf").join("user")
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            let t = self.load();
            self.tree = Some(t);
        }
        self.tree.get_or_insert_with(TreeNode::default)
    }

    fn load(&mut self) -> TreeNode {
        let mut t = TreeNode::default();
        let db = self.db_path();
        match gvdb::read_gvdb(&db) {
            Ok(map) => {
                for (path, gval) in map {
                    dconf_put(&mut t, &path, Val::of_gval(gval), &[]);
                }
            }
            Err(e) => {
                self.error = Some(format!(
                    "The dconf database {} cannot be read: {}",
                    db.display(),
                    e
                ));
            }
        }
        t
    }

    pub fn keys(&mut self, sub: &[String]) -> Vec<String> {
        self.ensure_loaded().sorted_keys(sub)
    }

    pub fn values(&mut self, sub: &[String]) -> BTreeMap<String, Val> {
        self.ensure_loaded().values_at(sub)
    }

    pub fn has_key(&mut self, sub: &[String]) -> bool {
        self.ensure_loaded().node(sub).is_some()
    }

    #[allow(dead_code)]
    pub fn get(&mut self, sub: &[String], name: &str) -> Option<Val> {
        self.values(sub).remove(name)
    }

    fn dconf_path(sub: &[String], name: &str) -> String {
        let mut segs: Vec<&str> = sub.iter().map(String::as_str).collect();
        segs.push(name);
        format!("/{}", segs.join("/"))
    }

    pub fn set_many(&mut self, ops: &[(Vec<String>, String, Option<Val>)]) -> Result<(), StoreError> {
        let mut changes: HashMap<String, Option<GVal>> = HashMap::new();
        for (sub, name, val) in ops {
            if name.is_empty() || name.contains('/') {
                return Err(StoreError(
                    "A dconf value name cannot be empty or contain \"/\".".into(),
                ));
            }
            let gv = match val {
                None => None,
                Some(Val::Json(_)) => {
                    return Err(StoreError("dconf cannot store a JSON value.".into()))
                }
                Some(Val::GVariant(g)) => Some(g.clone()),
            };
            changes.insert(Self::dconf_path(sub, name), gv);
        }
        if changes.is_empty() {
            return Ok(());
        }
        let blob = encode_dconf_changeset(&changes)
            .map_err(|e| StoreError(format!("dconf encoding failed: {e}")))?;
        let bus = session_bus()?;
        bus.call_method(
            Some(DC_NAME),
            DC_PATH,
            Some(DC_IFACE),
            "Change",
            &(blob.as_slice(),),
        )
        .map_err(|e| StoreError(format!("dconf did not take the change: {e}")))?;
        self.wait_written(&changes, Duration::from_secs(2));
        self.tree = None;
        Ok(())
    }

    fn wait_written(&self, changes: &HashMap<String, Option<GVal>>, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let db = self.db_path();
        while Instant::now() < deadline {
            if let Ok(data) = gvdb::read_gvdb(&db) {
                let all_ok = changes.iter().all(|(p, expected)| match expected {
                    None => !data.contains_key(p),
                    Some(v) => data.get(p) == Some(v),
                });
                if all_ok {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(30));
        }
    }
}

// ====================================================================== DconfSystem (HKLM)

pub struct DconfSystem {
    pub error: Option<String>,
    pub why_readonly: String,
    folder: PathBuf,
    tree: Option<TreeNode>,
}

impl DconfSystem {
    pub fn new() -> Self {
        let folder = env::var("NFUA_REGEDIT_DCONF_SYSTEM")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/dconf/db"));
        Self {
            error: None,
            why_readonly: "HKEY_LOCAL_MACHINE\\SOFTWARE\\dconf shows the system databases in /etc/dconf/db: read-only (root).".into(),
            folder,
            tree: None,
        }
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            let t = self.load();
            self.tree = Some(t);
        }
        self.tree.get_or_insert_with(TreeNode::default)
    }

    fn load(&self) -> TreeNode {
        let mut t = TreeNode::default();
        let Ok(rd) = fs::read_dir(&self.folder) else {
            return t;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for fn_name in names {
            let p = self.folder.join(&fn_name);
            t.node_mut(std::slice::from_ref(&fn_name));
            if let Ok(map) = gvdb::read_gvdb(&p) {
                for (path, gval) in map {
                    dconf_put(&mut t, &path, Val::of_gval(gval), std::slice::from_ref(&fn_name));
                }
            }
        }
        t
    }

    pub fn keys(&mut self, sub: &[String]) -> Vec<String> {
        self.ensure_loaded().sorted_keys(sub)
    }

    pub fn values(&mut self, sub: &[String]) -> BTreeMap<String, Val> {
        self.ensure_loaded().values_at(sub)
    }

    pub fn has_key(&mut self, sub: &[String]) -> bool {
        self.ensure_loaded().node(sub).is_some()
    }

    #[allow(dead_code)]
    pub fn get(&mut self, sub: &[String], name: &str) -> Option<Val> {
        self.values(sub).remove(name)
    }
}

// ====================================================================== AppsStore (HKCU\Software\NFUA)

#[derive(Debug, Clone)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub status_argv: Vec<String>,
    pub set_argv: Vec<String>,
    pub top_keys: Option<Vec<String>>,
    pub eq_style: bool,
}

fn top_level_keys_for(id: &str) -> Option<Vec<String>> {
    match id {
        "taskmgr" => Some(
            [
                "themeMode",
                "alwaysOnTop",
                "minimizeOnUse",
                "hideWhenMinimized",
                "trayIcon",
                "keepRunning",
                "appHistory",
                "confirmEndTask",
                "font",
                "textSize",
                "netUnit",
                "updateSpeed",
                "graphSpan",
                "defaultTab",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        ),
        "actioncenter" => Some(
            [
                "toast_ms",
                "keep_low_urgency",
                "toasts_over_fullscreen",
                "low_urgency_toasts",
                "tray_icon",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        ),
        _ => None,
    }
}

fn expand_tilde(arg: &str) -> String {
    if let Some(rest) = arg.strip_prefix("~/") {
        home_dir().join(rest).display().to_string()
    } else {
        arg.to_string()
    }
}

fn resolve_argv(argv: &[String], base: &Path) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    for (i, raw) in argv.iter().enumerate() {
        let mut a = expand_tilde(raw);
        if !a.starts_with('-') && !Path::new(&a).is_absolute() && a.contains('/') {
            a = base.join(&a).display().to_string();
        } else if i == 0 && !Path::new(&a).is_absolute() && !a.contains('/') {
            if let Some(found) = which_in_path(&a) {
                a = found.display().to_string();
            }
        }
        out.push(a);
    }
    out
}

/// Discover `apps.toml` path (test env override first, else standard NFUA locations).
fn find_apps_toml() -> Option<(PathBuf, PathBuf, bool)> {
    if let Ok(p) = env::var("NFUA_REGEDIT_APPS") {
        if !p.is_empty() {
            let base = env::var("NFUA_REGEDIT_APPS_BASE")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&p).parent().unwrap_or(Path::new(".")).to_path_buf());
            return Some((PathBuf::from(p), base, true));
        }
    }
    // Unit tests never discover (and run `--status` of) the installed shell apps.
    if cfg!(test) {
        return None;
    }
    let candidates = [
        env::var("NFUA_SHELL_DIR")
            .ok()
            .map(|d| PathBuf::from(d).join("apps.toml")),
        Some(PathBuf::from("/usr/share/nfua/apps.toml")),
        Some(PathBuf::from("/usr/lib/nfua/nfua-shell/apps.toml")),
        Some(home_dir().join(".local/share/nfua/apps.toml")),
    ];
    for cand in candidates.into_iter().flatten() {
        if cand.is_file() {
            let base = cand
                .parent()
                .and_then(Path::parent)
                .unwrap_or(Path::new("/usr/lib/nfua"))
                .to_path_buf();
            return Some((cand, base, false));
        }
    }
    None
}

/// Lightweight parser for `[[app]]` sections of `apps.toml`.
fn parse_apps_toml(text: &str, base: &Path) -> Vec<AppEntry> {
    let mut blocks: Vec<HashMap<String, String>> = Vec::new();
    let mut cur: Option<HashMap<String, String>> = None;
    let mut multiline_key: Option<(String, String)> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some((ref k, ref mut acc)) = multiline_key {
            acc.push(' ');
            acc.push_str(line);
            if line.contains(']') {
                let done_k = k.clone();
                let done_v = acc.clone();
                multiline_key = None;
                if let Some(ref mut map) = cur {
                    map.insert(done_k, done_v);
                }
            }
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[app]]" {
            if let Some(prev) = cur.take() {
                blocks.push(prev);
            }
            cur = Some(HashMap::new());
            continue;
        }
        if line.starts_with('[') {
            if let Some(prev) = cur.take() {
                blocks.push(prev);
            }
            continue;
        }
        if let Some(ref mut map) = cur {
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim().to_string();
                let val = strip_toml_comment(v.trim());
                if val.starts_with('[') && !val.contains(']') {
                    multiline_key = Some((key, val));
                } else {
                    map.insert(key, val);
                }
            }
        }
    }
    if let Some(prev) = cur.take() {
        blocks.push(prev);
    }

    let mut out = Vec::new();
    for b in blocks {
        let kind = b.get("status_kind").map(|s| parse_toml_string(s)).unwrap_or_default();
        if kind != "json" {
            continue;
        }
        let Some(st_raw) = b.get("status") else {
            continue;
        };
        let st = parse_toml_string_array(st_raw);
        if st.last().map(String::as_str) != Some("--status") {
            continue;
        }
        let id = b.get("id").map(|s| parse_toml_string(s)).unwrap_or_default();
        let name = b
            .get("name")
            .map(|s| parse_toml_string(s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        let status_argv = resolve_argv(&st, base);
        let mut set_argv = status_argv[..status_argv.len() - 1].to_vec();
        set_argv.push("--set".into());
        let eq_style = id == "photoviewer";
        let top_keys = top_level_keys_for(&id);
        out.push(AppEntry {
            id,
            name,
            status_argv,
            set_argv,
            top_keys,
            eq_style,
        });
    }
    out
}

fn strip_toml_comment(v: &str) -> String {
    let mut in_str = false;
    let mut quote = '"';
    let mut esc = false;
    for (idx, ch) in v.char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' && quote == '"' {
                esc = true;
            } else if ch == quote {
                in_str = false;
            }
        } else if ch == '"' || ch == '\'' {
            in_str = true;
            quote = ch;
        } else if ch == '#' {
            return v[..idx].trim().to_string();
        }
    }
    v.trim().to_string()
}

fn parse_toml_string(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        serde_json::from_str::<String>(t).unwrap_or_else(|_| t[1..t.len() - 1].to_string())
    } else if t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2 {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn parse_toml_string_array(raw: &str) -> Vec<String> {
    let t = raw.trim();
    if let Ok(arr) = serde_json::from_str::<Vec<String>>(t) {
        return arr;
    }
    // Fallback for single-quoted or trailing-comma arrays
    let inner = t.trim_start_matches('[').trim_end_matches(']');
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q: Option<char> = None;
    let mut esc = false;
    for ch in inner.chars() {
        if let Some(q) = in_q {
            if esc {
                cur.push(ch);
                esc = false;
            } else if ch == '\\' && q == '"' {
                esc = true;
            } else if ch == q {
                out.push(std::mem::take(&mut cur));
                in_q = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            in_q = Some(ch);
        }
    }
    out
}

fn run_cmd_timeout(argv: &[String], timeout: Duration) -> (i32, String, String) {
    if argv.is_empty() {
        return (-1, String::new(), "empty command".into());
    }
    let child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return (-1, String::new(), e.to_string()),
    };
    let (tx, rx) = mpsc::channel();
    let pid = child.id();
    thread::spawn(move || {
        let res = child.wait_with_output();
        let _ = tx.send(res);
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(out)) => (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Ok(Err(e)) => (-1, String::new(), e.to_string()),
        Err(_) => {
            // SAFETY: kill the exact spawned child PID on timeout.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            (
                -1,
                String::new(),
                format!("timed out after {} s", timeout.as_secs()),
            )
        }
    }
}

pub fn json_as_set_text(v: &JsonValue) -> String {
    match v {
        JsonValue::Bool(b) => if *b { "true" } else { "false" }.into(),
        JsonValue::Array(_) | JsonValue::Object(_) => serde_json::to_string(v).unwrap_or_default(),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                let s = format!("{f}");
                s.strip_suffix(".0").unwrap_or(&s).to_string()
            } else {
                n.to_string()
            }
        }
        JsonValue::String(s) => s.clone(),
        JsonValue::Null => "null".into(),
    }
}

pub struct AppsStore {
    pub error: Option<String>,
    pub apps: HashMap<String, AppEntry>,
    pub problems: HashMap<String, String>,
    pub is_test_override: bool,
    tree: Option<TreeNode>,
}

impl AppsStore {
    pub fn new() -> Self {
        Self {
            error: None,
            apps: HashMap::new(),
            problems: HashMap::new(),
            is_test_override: false,
            tree: None,
        }
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
        self.is_test_override = false;
    }

    /// Tests: the options the apps would report (no app runs).
    #[cfg(test)]
    pub fn set_fake(&mut self, tree: TreeNode) {
        self.tree = Some(tree);
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            let t = self.load();
            self.tree = Some(t);
        }
        self.tree.get_or_insert_with(TreeNode::default)
    }

    fn load(&mut self) -> TreeNode {
        let mut t = TreeNode::default();
        self.apps.clear();
        self.problems.clear();

        let Some((toml_path, base, is_test)) = find_apps_toml() else {
            return t;
        };
        self.is_test_override = is_test;
        let Ok(raw) = fs::read_to_string(&toml_path) else {
            return t;
        };
        let entries = parse_apps_toml(&raw, &base);
        if entries.is_empty() {
            return t;
        }

        let mut handles = Vec::with_capacity(entries.len());
        for a in entries {
            handles.push(thread::spawn(move || {
                let res = run_cmd_timeout(&a.status_argv, Duration::from_secs(6));
                (a, res)
            }));
        }

        let mut collected = Vec::new();
        for h in handles {
            if let Ok(item) = h.join() {
                collected.push(item);
            }
        }
        collected.sort_by(|(a, _), (b, _)| a.name.cmp(&b.name));

        for (a, (rc, out, err)) in collected {
            let parsed = serde_json::from_str::<JsonValue>(&out).ok();
            let Some(JsonValue::Object(obj)) = parsed else {
                let msg = if !err.trim().is_empty() {
                    err.trim().lines().last().unwrap_or("").to_string()
                } else if !out.trim().is_empty() {
                    out.trim().lines().last().unwrap_or("").to_string()
                } else {
                    format!("exit code {rc}")
                };
                self.problems.insert(a.name.clone(), msg);
                continue;
            };
            let settings: serde_json::Map<String, JsonValue> = if let Some(ref top) = a.top_keys {
                let mut m = serde_json::Map::new();
                for k in top {
                    if let Some(v) = obj.get(k) {
                        m.insert(k.clone(), v.clone());
                    }
                }
                m
            } else if a.id == "copydialog" {
                obj
            } else {
                match obj.get("settings") {
                    Some(JsonValue::Object(m)) => m.clone(),
                    _ => continue,
                }
            };
            if settings.is_empty() {
                continue;
            }
            let app_name = a.name.clone();
            self.apps.insert(app_name.clone(), a);
            let node = t.node_mut(&[app_name]);
            for (k, v) in settings {
                node.vals.insert(k, Val::of_json(&v));
            }
        }
        t
    }

    pub fn keys(&mut self, sub: &[String]) -> Vec<String> {
        self.ensure_loaded().sorted_keys(sub)
    }

    pub fn values(&mut self, sub: &[String]) -> BTreeMap<String, Val> {
        self.ensure_loaded().values_at(sub)
    }

    pub fn has_key(&mut self, sub: &[String]) -> bool {
        self.ensure_loaded().node(sub).is_some()
    }

    #[allow(dead_code)]
    pub fn get(&mut self, sub: &[String], name: &str) -> Option<Val> {
        self.values(sub).remove(name)
    }

    pub fn set(&mut self, sub: &[String], name: &str, val: &Val) -> Result<(), StoreError> {
        if sub.len() != 1 {
            return Err(StoreError(
                "Each app's options are values of its own key.".into(),
            ));
        }
        self.ensure_loaded();
        let app_name = &sub[0];
        let Some(a) = self.apps.get(app_name).cloned() else {
            return Err(StoreError(format!(
                "{app_name} is not a shell app with options."
            )));
        };
        if self.get(sub, name).is_none() {
            return Err(StoreError(format!(
                "{app_name} has no option \"{name}\": the apps define their own options; new values cannot be added here."
            )));
        }
        let text = json_as_set_text(&val.json_value());
        let mut argv = a.set_argv.clone();
        if a.eq_style {
            argv.push(format!("{name}={text}"));
        } else {
            argv.push(name.to_string());
            argv.push(text);
        }
        let (rc, out, err) = run_cmd_timeout(&argv, Duration::from_secs(60));
        self.tree = None;
        if rc != 0 {
            let msg = if !err.trim().is_empty() {
                err.trim().lines().last().unwrap_or("").to_string()
            } else if !out.trim().is_empty() {
                out.trim().lines().last().unwrap_or("").to_string()
            } else {
                format!("exit code {rc}")
            };
            return Err(StoreError(format!("{app_name} refused the change: {msg}")));
        }
        Ok(())
    }

    pub fn delete(&mut self, _sub: &[String], _name: &str) -> Result<(), StoreError> {
        Err(StoreError(
            "The shell apps define their own options: they cannot be deleted or renamed here, only changed (through the app's --set)."
                .into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_apps_toml_and_set_text() {
        let toml = r#"
[[app]]
id = "taskbar"
name = "Test Taskbar"
status_kind = "json"
status = ["/usr/bin/python3", "fake.py", "--status"]

[[app]]
id = "photoviewer"
name = "Test Photo Viewer"
status_kind = "json"
status = ["/usr/bin/python3", "pv.py", "--status"]

[[app]]
id = "ignored"
name = "Plain Text App"
status_kind = "text"
status = ["/bin/true", "--status"]
"#;
        let parsed = parse_apps_toml(toml, Path::new("/tmp"));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "Test Taskbar");
        assert!(!parsed[0].eq_style);
        assert_eq!(parsed[1].name, "Test Photo Viewer");
        assert!(parsed[1].eq_style);

        assert_eq!(json_as_set_text(&serde_json::json!(true)), "true");
        assert_eq!(json_as_set_text(&serde_json::json!(false)), "false");
        assert_eq!(json_as_set_text(&serde_json::json!(42)), "42");
        assert_eq!(json_as_set_text(&serde_json::json!(["x", "y"])), "[\"x\",\"y\"]");
    }
}
