//! NFUA OS JSON settings as registry keys.
//!
//! - `HKEY_CURRENT_USER\Software\NFUA`: the user's `~/.config/nfua` (`$XDG_CONFIG_HOME/nfua`),
//!   writable (atomic temp file + fsync + rename under the apps' own `<file>.lock` flock).
//! - `HKEY_LOCAL_MACHINE\SOFTWARE\NFUA`: system defaults in `/usr/share/nfua` and `/etc/nfua`
//!   (later folders win), read-only.
//!
//! Layout: every folder is a key, every `<name>.json` settings file is a key named `<name>`
//! (`<name>.json` when a folder of the same name sits next to it), every JSON object member that
//! is itself an object is a subkey, everything else is a typed value. Caches, logs, histories,
//! install records, journals, secret-looking files and values, dotfiles, symlinks and oversized
//! files are left out on purpose.

use crate::stores::{config_home, StoreError, TreeNode};
use crate::values::{GVal, Val};
use nfua_common_rs::config;
use serde_json::{Map, Value as JsonValue};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// Settings files larger than this are data (positions, caches), not settings.
pub const MAX_FILE_BYTES: u64 = 128 * 1024;
/// Folder depth below the root that is still scanned (`a/b/c/x.json`).
pub const MAX_DIR_DEPTH: usize = 3;
/// Object nesting below which members are shown as one JSON value instead of subkeys.
pub const MAX_JSON_DEPTH: usize = 24;
/// Reserved name under `HKCU\Software\NFUA` for the live app options (`--status` / `--set`).
pub const APPS_KEY: &str = "Apps";

/// Name parts that mark a file or folder as data rather than settings.
const SKIP_PARTS: &[&str] = &[
    "install", "journal", "changes", "history", "cache", "log", "backup", "positions", "usage",
    "ratings", "migrated", "lastgood", "broken", "tmp", "old",
];

/// Name parts that look like secrets: never shown, exported, or written.
const SECRET_PARTS: &[&str] = &[
    "token", "secret", "password", "passwd", "credential", "apikey", "api_key", "api-key",
    "private_key", "private-key", "cookie", "auth",
];

fn lower_has_any(name: &str, parts: &[&str]) -> bool {
    let l = name.to_ascii_lowercase();
    parts.iter().any(|p| l.contains(p))
}

/// A value or file name that looks like it holds a secret.
pub fn looks_secret(name: &str) -> bool {
    lower_has_any(name, SECRET_PARTS)
}

/// A file stem or folder name that is data, not settings.
fn looks_like_data(name: &str) -> bool {
    name.split(['-', '_', '.'])
        .any(|w| SKIP_PARTS.contains(&w.to_ascii_lowercase().as_str()))
}

/// A name that can be one registry key (path separators would split it).
pub fn key_name_ok(name: &str) -> bool {
    !name.is_empty() && !name.contains('\\') && !name.contains('/') && !name.chars().any(char::is_control)
}

/// JSON -> typed registry value. Integers keep their width, string / number / bool lists become
/// REG_MULTI_SZ; everything else (null, mixed lists, lists of objects) stays JSON (read-only).
pub fn json_to_val(v: &JsonValue) -> Val {
    match v {
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                if let Ok(i32v) = i32::try_from(i) {
                    return Val::of_gval(GVal::Int32(i32v));
                }
                return Val::of_gval(GVal::Int64(i));
            }
            if let Some(u) = n.as_u64() {
                return Val::of_gval(GVal::Uint64(u));
            }
            match n.as_f64() {
                Some(f) => Val::of_gval(GVal::Double(f)),
                None => Val::Json(v.clone()),
            }
        }
        JsonValue::Array(arr) if !arr.is_empty() && arr.iter().all(JsonValue::is_boolean) => {
            Val::of_gval(GVal::Array {
                elem_sig: "b".into(),
                items: arr.iter().filter_map(JsonValue::as_bool).map(GVal::Bool).collect(),
            })
        }
        JsonValue::Array(arr) if !arr.is_empty() && arr.iter().all(|x| x.as_i64().is_some()) => {
            Val::of_gval(GVal::Array {
                elem_sig: "x".into(),
                items: arr.iter().filter_map(JsonValue::as_i64).map(GVal::Int64).collect(),
            })
        }
        // Only lists of fractions: a mixed [1.5, 2] stays JSON so the 2 is never written back as 2.0.
        JsonValue::Array(arr)
            if !arr.is_empty() && arr.iter().all(|x| x.is_f64() && x.as_f64().is_some()) =>
        {
            Val::of_gval(GVal::Array {
                elem_sig: "d".into(),
                items: arr.iter().filter_map(JsonValue::as_f64).map(GVal::Double).collect(),
            })
        }
        other => Val::of_json(other),
    }
}

/// Typed registry value -> JSON for the settings file.
pub fn val_to_json(v: &Val) -> JsonValue {
    v.json_value()
}

fn object_to_node(obj: &Map<String, JsonValue>, depth: usize) -> TreeNode {
    let mut node = TreeNode::default();
    for (k, v) in obj {
        if looks_secret(k) {
            continue;
        }
        match v {
            JsonValue::Object(inner) if depth < MAX_JSON_DEPTH && key_name_ok(k) => {
                node.kids.insert(k.clone(), object_to_node(inner, depth + 1));
            }
            other => {
                node.vals.insert(k.clone(), json_to_val(other));
            }
        }
    }
    node
}

/// Merge `over` into `base` (values and keys of `over` win).
fn merge_node(base: &mut TreeNode, over: TreeNode) {
    for (k, v) in over.vals {
        base.vals.insert(k, v);
    }
    for (k, kid) in over.kids {
        merge_node(base.kids.entry(k).or_default(), kid);
    }
}

/// Where a key path lands inside the settings folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// The root or a folder: holds settings files, not values.
    Folder,
    /// Inside settings file `file`, at object path `inner` (empty = the file's top object).
    File { file: PathBuf, inner: Vec<String> },
}

pub struct NfuaConfigStore {
    pub error: Option<String>,
    /// `Some(reason)` for the read-only system store.
    pub why_readonly: Option<String>,
    roots: Vec<PathBuf>,
    tree: Option<TreeNode>,
    /// Key path of each settings file's top object -> the file (writable store only).
    files: BTreeMap<Vec<String>, PathBuf>,
}

impl NfuaConfigStore {
    /// `HKCU\Software\NFUA`: `$NFUA_REGEDIT_CONFIG_DIR`, else `$XDG_CONFIG_HOME/nfua`.
    /// Unit tests never read the real folder unless they set the override.
    pub fn user() -> Self {
        let root = match env::var_os("NFUA_REGEDIT_CONFIG_DIR").filter(|v| !v.is_empty()) {
            Some(p) => Some(PathBuf::from(p)),
            None if cfg!(test) => None,
            None => Some(config_home().join("nfua")),
        };
        Self::with_roots(root.into_iter().collect(), None)
    }

    /// `HKLM\SOFTWARE\NFUA`: `$NFUA_REGEDIT_SYSTEM_CONFIG_DIRS` (`:`-separated), else
    /// `/usr/share/nfua` then `/etc/nfua` (the admin's `/etc` wins).
    pub fn system() -> Self {
        let roots: Vec<PathBuf> = match env::var("NFUA_REGEDIT_SYSTEM_CONFIG_DIRS") {
            Ok(s) if !s.is_empty() => s.split(':').filter(|p| !p.is_empty()).map(PathBuf::from).collect(),
            _ if cfg!(test) => Vec::new(),
            _ => vec![PathBuf::from("/usr/share/nfua"), PathBuf::from("/etc/nfua")],
        };
        let shown: Vec<String> = if roots.is_empty() {
            vec!["/usr/share/nfua".into(), "/etc/nfua".into()]
        } else {
            roots.iter().map(|p| p.display().to_string()).collect()
        };
        let why = format!(
            "HKEY_LOCAL_MACHINE\\SOFTWARE\\NFUA shows the system-wide NFUA OS defaults from {}: they belong to the installed packages and would need root, which the Registry Editor never uses.",
            shown.join(" and ")
        );
        Self::with_roots(roots, Some(why))
    }

    pub fn with_roots(roots: Vec<PathBuf>, why_readonly: Option<String>) -> Self {
        Self {
            error: None,
            why_readonly,
            roots,
            tree: None,
            files: BTreeMap::new(),
        }
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            let (t, files, problems) = scan_roots(&self.roots);
            self.files = files;
            self.error = if problems.is_empty() {
                None
            } else {
                let shown: Vec<String> = problems.iter().take(3).cloned().collect();
                let more = if problems.len() > 3 {
                    format!(" (and {} more)", problems.len() - 3)
                } else {
                    String::new()
                };
                Some(format!("Settings files left out: {}{more}", shown.join("; ")))
            };
            self.tree = Some(t);
        }
        self.tree.get_or_insert_with(TreeNode::default)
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

    /// Read the folders now (if not read yet), so [`Self::place`] knows every settings file.
    pub fn load(&mut self) {
        self.ensure_loaded();
    }

    /// Where `sub` lands: a folder, or inside one settings file (longest matching file key).
    /// Before the folders were read nothing is a file, so nothing is writable (fails closed).
    pub fn place(&self, sub: &[String]) -> Place {
        for cut in (1..=sub.len()).rev() {
            if let Some(file) = self.files.get(&sub[..cut]) {
                return Place::File {
                    file: file.clone(),
                    inner: sub[cut..].to_vec(),
                };
            }
        }
        Place::Folder
    }

    /// Why values cannot be written at `sub` (`None` = writable).
    pub fn readonly_reason(&self, sub: &[String]) -> Option<String> {
        if let Some(why) = &self.why_readonly {
            return Some(why.clone());
        }
        if self.roots.is_empty() {
            return Some("No NFUA OS settings folder is set.".into());
        }
        match self.place(sub) {
            Place::Folder => Some(
                "This key is a settings folder: values live inside a settings file's key (for example NFUA\\wm\\config)."
                    .into(),
            ),
            Place::File { .. } => None,
        }
    }

    /// `true` when `sub` is the top key of one settings file (it cannot be deleted or renamed here).
    pub fn is_file_root(&self, sub: &[String]) -> bool {
        matches!(self.place(sub), Place::File { inner, .. } if inner.is_empty())
    }

    pub fn set(&mut self, sub: &[String], name: &str, val: &Val) -> Result<(), StoreError> {
        let json = val_to_json(val);
        self.edit(sub, name, Some(json))
    }

    pub fn delete(&mut self, sub: &[String], name: &str) -> Result<(), StoreError> {
        self.edit(sub, name, None)
    }

    fn edit(&mut self, sub: &[String], name: &str, val: Option<JsonValue>) -> Result<(), StoreError> {
        self.ensure_loaded();
        if let Some(why) = self.readonly_reason(sub) {
            return Err(StoreError(why));
        }
        if name.is_empty() {
            return Err(StoreError("A value name cannot be empty.".into()));
        }
        if looks_secret(name) {
            return Err(StoreError(format!(
                "\"{name}\" looks like a secret: such values are hidden here on purpose and are changed only in their own app."
            )));
        }
        let Place::File { file, inner } = self.place(sub) else {
            return Err(StoreError("Values live inside a settings file's key.".into()));
        };
        let res = write_member(&file, &inner, name, val);
        self.tree = None;
        res
    }
}

fn scan_roots(roots: &[PathBuf]) -> (TreeNode, BTreeMap<Vec<String>, PathBuf>, Vec<String>) {
    let mut tree = TreeNode::default();
    let mut files = BTreeMap::new();
    let mut problems = Vec::new();
    for root in roots {
        let mut one = TreeNode::default();
        scan_dir(root, &[], 0, &mut one, &mut files, &mut problems);
        merge_node(&mut tree, one);
    }
    (tree, files, problems)
}

fn scan_dir(
    dir: &Path,
    prefix: &[String],
    depth: usize,
    node: &mut TreeNode,
    files: &mut BTreeMap<Vec<String>, PathBuf>,
    problems: &mut Vec<String>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut jsons: Vec<(String, PathBuf, u64)> = Vec::new();
    for ent in rd.flatten() {
        // Invalid UTF-8 names cannot be shown as key names: left out.
        let Ok(name) = ent.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || !key_name_ok(&name) {
            continue;
        }
        // symlink_metadata: a symlink is never followed (no escapes out of the settings folder).
        let Ok(meta) = fs::symlink_metadata(ent.path()) else {
            continue;
        };
        if meta.file_type().is_dir() {
            if depth < MAX_DIR_DEPTH && !looks_like_data(&name) && !looks_secret(&name) {
                dirs.push((name, ent.path()));
            }
        } else if meta.file_type().is_file() {
            if let Some(stem) = name.strip_suffix(".json") {
                if !stem.is_empty() && !looks_like_data(stem) && !looks_secret(stem) {
                    jsons.push((stem.to_string(), ent.path(), meta.len()));
                }
            }
        }
    }
    dirs.sort();
    jsons.sort();
    let dir_names: Vec<String> = dirs.iter().map(|(n, _)| n.clone()).collect();
    for (name, path) in dirs {
        if prefix.is_empty() && name == APPS_KEY {
            continue;
        }
        let mut sub = prefix.to_vec();
        sub.push(name.clone());
        let kid = node.kids.entry(name).or_default();
        scan_dir(&path, &sub, depth + 1, kid, files, problems);
    }
    for (stem, path, len) in jsons {
        let key = if dir_names.contains(&stem) {
            format!("{stem}.json")
        } else {
            stem
        };
        if prefix.is_empty() && key == APPS_KEY {
            continue;
        }
        let shown = || {
            let mut p = prefix.join("/");
            if !p.is_empty() {
                p.push('/');
            }
            p.push_str(&key);
            p
        };
        if len > MAX_FILE_BYTES {
            problems.push(format!("{}.json is too large", shown()));
            continue;
        }
        let parsed = fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|raw| serde_json::from_str::<JsonValue>(&raw).map_err(|e| e.to_string()));
        let obj = match parsed {
            Ok(JsonValue::Object(o)) => o,
            Ok(_) => continue, // a list or a plain value: no key / value layout to show
            Err(e) => {
                problems.push(format!("{}.json cannot be read ({e})", shown()));
                continue;
            }
        };
        let mut sub = prefix.to_vec();
        sub.push(key.clone());
        files.insert(sub, path);
        merge_node(node.kids.entry(key).or_default(), object_to_node(&obj, 0));
    }
}

/// Set (`Some`) or delete (`None`) member `name` at object path `inner` of `file`, under the
/// apps' own `<file>.lock` flock, atomically (temp file + fsync + rename + folder fsync).
/// A file that is not valid JSON is never overwritten.
pub fn write_member(
    file: &Path,
    inner: &[String],
    name: &str,
    val: Option<JsonValue>,
) -> Result<(), StoreError> {
    let shown = file.display();
    match fs::symlink_metadata(file) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(StoreError(format!("{shown} is a symbolic link: not written.")))
        }
        Ok(m) if !m.file_type().is_file() => {
            return Err(StoreError(format!("{shown} is not a regular file.")))
        }
        Ok(m) if m.len() > MAX_FILE_BYTES => {
            return Err(StoreError(format!("{shown} is too large to edit here.")))
        }
        Ok(_) => {}
        Err(e) => return Err(StoreError(format!("{shown}: {e}"))),
    }
    let lock_path = PathBuf::from(format!("{}.lock", file.display()));
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| StoreError(format!("{}: {e}", lock_path.display())))?;
    // SAFETY: `lock` is a valid open descriptor; the lock ends when it is dropped.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(StoreError(format!(
            "{}: {}",
            lock_path.display(),
            std::io::Error::last_os_error()
        )));
    }
    let mut data = config::read_checked(file)
        .map_err(|e| StoreError(format!("Not changed, the settings file is damaged: {e}")))?;
    match val {
        Some(v) => set_member(&mut data, inner, name, v)?,
        None => {
            if !delete_member(&mut data, inner, name) {
                return Ok(()); // already gone: nothing to write
            }
        }
    }
    config::atomic_write_json(file, &data).map_err(|e| StoreError(format!("{shown}: {e}")))?;
    drop(lock);
    Ok(())
}

fn set_member(
    data: &mut Map<String, JsonValue>,
    inner: &[String],
    name: &str,
    val: JsonValue,
) -> Result<(), StoreError> {
    let mut cur = data;
    for part in inner {
        let slot = cur
            .entry(part.clone())
            .or_insert_with(|| JsonValue::Object(Map::new()));
        cur = match slot {
            JsonValue::Object(m) => m,
            _ => {
                return Err(StoreError(format!(
                    "\"{part}\" is a value in the settings file, not a key."
                )))
            }
        };
    }
    if matches!(cur.get(name), Some(JsonValue::Object(_))) {
        return Err(StoreError(format!(
            "\"{name}\" is a key in the settings file: a value cannot replace it."
        )));
    }
    cur.insert(name.to_string(), val);
    Ok(())
}

/// Remove `name` at `inner`; objects left empty by it along `inner` go too (a key without values
/// disappears, as after Delete Key). Returns whether anything changed.
fn delete_member(data: &mut Map<String, JsonValue>, inner: &[String], name: &str) -> bool {
    fn rec(cur: &mut Map<String, JsonValue>, inner: &[String], name: &str) -> bool {
        match inner.split_first() {
            None => matches!(cur.get(name), Some(v) if !v.is_object()) && cur.remove(name).is_some(),
            Some((head, rest)) => {
                let Some(JsonValue::Object(next)) = cur.get_mut(head) else {
                    return false;
                };
                let changed = rec(next, rest, name);
                if changed && next.is_empty() {
                    cur.remove(head);
                }
                changed
            }
        }
    }
    rec(data, inner, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "nfua-regedit-cfg-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn k(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn json_types_map_to_registry_types_and_back() {
        let cases = [
            (json!(true), "REG_DWORD"),
            (json!(7), "REG_DWORD"),
            (json!(5_000_000_000i64), "REG_QWORD"),
            (json!(u64::MAX), "REG_QWORD"),
            (json!(1.5), "REG_SZ (double)"),
            (json!("x"), "REG_SZ"),
            (json!(["a", "b"]), "REG_MULTI_SZ"),
            (json!([1, 2, 3]), "REG_MULTI_SZ"),
            (json!([true, false]), "REG_MULTI_SZ"),
            (json!([1.5, 2.5]), "REG_MULTI_SZ"),
            (json!([1.5, 2]), "REG_SZ (JSON)"),
            (json!(null), "REG_SZ (JSON)"),
            (json!([1, "mixed"]), "REG_SZ (JSON)"),
            (json!([{"a": 1}]), "REG_SZ (JSON)"),
        ];
        for (j, rt) in cases {
            let v = json_to_val(&j);
            assert_eq!(v.reg_type(), rt, "{j}");
            assert_eq!(val_to_json(&v), j, "round trip of {j}");
        }
    }

    #[test]
    fn scan_maps_folders_files_and_objects_and_skips_data_secrets_and_junk() {
        let root = temp_dir("scan");
        fs::create_dir_all(root.join("wm")).unwrap();
        fs::write(root.join("wm/config.json"), r#"{"general":{"theme":"Plain","snap":true},"edge":4}"#).unwrap();
        fs::write(root.join("wm/install-state.json"), r#"{"a":1}"#).unwrap();
        fs::write(root.join("wm/config.json.lastgood"), r#"{"a":1}"#).unwrap();
        fs::write(root.join("wm/.hidden.json"), r#"{"a":1}"#).unwrap();
        fs::write(root.join("wm/damaged.json"), "{ not json").unwrap();
        fs::write(root.join("wm/empty.json"), "").unwrap();
        fs::write(root.join("wm/list.json"), "[1,2]").unwrap();
        fs::write(root.join("wm/tokens.json"), r#"{"a":1}"#).unwrap();
        fs::write(root.join("wm/big.json"), format!("{{\"a\":\"{}\"}}", "x".repeat(MAX_FILE_BYTES as usize))).unwrap();
        fs::write(root.join("theme.json"), r#"{"mode":"dark","api_token":"hide-me","nested":{"password":"x"}}"#).unwrap();
        // A folder and a file with the same name both stay visible.
        fs::create_dir_all(root.join("theme")).unwrap();
        fs::write(root.join("theme/accent.json"), r##"{"rgb":"#0078d7"}"##).unwrap();
        fs::create_dir_all(root.join("explorer/cache")).unwrap();
        fs::write(root.join("explorer/cache/x.json"), r#"{"a":1}"#).unwrap();
        std::os::unix::fs::symlink("/etc", root.join("escape")).unwrap();
        std::os::unix::fs::symlink(root.join("theme.json"), root.join("link.json")).unwrap();
        // Five folders deep is beyond the scan.
        fs::create_dir_all(root.join("a/b/c/d")).unwrap();
        fs::write(root.join("a/b/c/d/deep.json"), r#"{"a":1}"#).unwrap();
        fs::write(root.join("a/b/c/ok.json"), r#"{"a":1}"#).unwrap();
        // Invalid UTF-8 names are left out without a panic.
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = std::ffi::OsStr::from_bytes(b"bad\xff.json");
            fs::write(root.join(bad), r#"{"a":1}"#).unwrap();
        }

        let mut st = NfuaConfigStore::with_roots(vec![root.clone()], None);
        assert_eq!(st.keys(&[]), k(&["a", "explorer", "theme", "theme.json", "wm"]));
        assert_eq!(st.keys(&k(&["wm"])), k(&["config"]));
        assert_eq!(st.keys(&k(&["wm", "config"])), k(&["general"]));
        let vals = st.values(&k(&["wm", "config", "general"]));
        assert_eq!(vals.get("theme").map(Val::data_text).as_deref(), Some("Plain"));
        assert_eq!(vals.get("snap").map(Val::data_text).as_deref(), Some("0x00000001 (1)"));
        assert!(st.keys(&k(&["explorer"])).is_empty());
        assert_eq!(st.keys(&k(&["a", "b", "c"])), k(&["ok"]));
        let theme = st.values(&k(&["theme.json"]));
        assert!(theme.contains_key("mode") && !theme.contains_key("api_token"));
        assert!(st.values(&k(&["theme.json", "nested"])).is_empty());
        let err = st.error.clone().unwrap();
        assert!(err.contains("damaged.json") && err.contains("too large"), "{err}");

        assert!(st.readonly_reason(&[]).is_some());
        assert!(st.readonly_reason(&k(&["wm"])).is_some());
        assert!(st.readonly_reason(&k(&["wm", "config"])).is_none());
        assert!(st.is_file_root(&k(&["wm", "config"])));
        assert!(!st.is_file_root(&k(&["wm", "config", "general"])));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn writes_are_atomic_nested_typed_and_keep_other_members() {
        let root = temp_dir("write");
        fs::create_dir_all(root.join("power")).unwrap();
        let f = root.join("power/config.json");
        fs::write(&f, r#"{"plan":"balanced","sleep_after":0,"keep":{"me":1}}"#).unwrap();
        let mut st = NfuaConfigStore::with_roots(vec![root.clone()], None);
        let cfg = k(&["power", "config"]);
        st.set(&cfg, "sleep_after", &Val::of_gval(GVal::Int32(30))).unwrap();
        st.set(&k(&["power", "config", "new", "deeper"]), "flag", &Val::of_gval(GVal::Bool(true))).unwrap();
        let data: JsonValue = serde_json::from_str(&fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(data["sleep_after"], json!(30));
        assert_eq!(data["plan"], json!("balanced"));
        assert_eq!(data["keep"]["me"], json!(1));
        assert_eq!(data["new"]["deeper"]["flag"], json!(true));
        assert_eq!(st.keys(&cfg), k(&["keep", "new"]));
        // No temp files are left behind.
        let left: Vec<String> = fs::read_dir(root.join("power")).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(left.iter().all(|n| !n.contains(".tmp.")), "{left:?}");

        // Deleting the last value of a key removes the emptied key.
        st.delete(&k(&["power", "config", "new", "deeper"]), "flag").unwrap();
        assert_eq!(st.keys(&cfg), k(&["keep"]));
        // Deleting a missing value is a no-op.
        st.delete(&cfg, "nope").unwrap();
        // A value cannot replace a key, and a key path cannot run through a value.
        assert!(st.set(&cfg, "keep", &Val::of_gval(GVal::Int32(1))).is_err());
        assert!(st.set(&k(&["power", "config", "plan", "x"]), "y", &Val::of_gval(GVal::Int32(1))).is_err());
        // Secret-looking names are refused.
        assert!(st.set(&cfg, "auth_token", &Val::of_gval(GVal::Str("x".into()))).is_err());
        // Folders take no values.
        assert!(st.set(&k(&["power"]), "x", &Val::of_gval(GVal::Int32(1))).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn damaged_or_swapped_files_are_never_overwritten() {
        let root = temp_dir("damaged");
        let f = root.join("session.json");
        fs::write(&f, r#"{"a":1}"#).unwrap();
        let mut st = NfuaConfigStore::with_roots(vec![root.clone()], None);
        let key = k(&["session"]);
        assert!(st.has_key(&key));
        // The file breaks after the scan: the write refuses and leaves it as it is.
        fs::write(&f, "{ truncated").unwrap();
        let e = st.set(&key, "a", &Val::of_gval(GVal::Int32(2))).unwrap_err();
        assert!(e.0.contains("damaged"), "{e}");
        assert_eq!(fs::read_to_string(&f).unwrap(), "{ truncated");
        // Swapped for a symlink after the scan: refused, the target is untouched.
        fs::write(&f, r#"{"a":1}"#).unwrap();
        st.refresh();
        assert!(st.has_key(&key));
        let victim = root.join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink(&victim, &f).unwrap();
        assert!(st.set(&key, "a", &Val::of_gval(GVal::Int32(2))).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn system_store_merges_roots_and_is_read_only() {
        let a = temp_dir("sys-a");
        let b = temp_dir("sys-b");
        fs::write(a.join("theme.json"), r#"{"mode":"light","accent":"blue"}"#).unwrap();
        fs::write(b.join("theme.json"), r#"{"mode":"dark"}"#).unwrap();
        let mut st = NfuaConfigStore::with_roots(vec![a.clone(), b.clone()], Some("read-only".into()));
        let v = st.values(&k(&["theme"]));
        assert_eq!(v.get("mode").map(Val::data_text).as_deref(), Some("dark"));
        assert_eq!(v.get("accent").map(Val::data_text).as_deref(), Some("blue"));
        assert!(st.set(&k(&["theme"]), "mode", &Val::of_gval(GVal::Str("x".into()))).is_err());
        assert_eq!(fs::read_to_string(b.join("theme.json")).unwrap(), r#"{"mode":"dark"}"#);
        // Missing folders are simply empty.
        let mut none = NfuaConfigStore::with_roots(vec![a.join("missing")], Some("ro".into()));
        assert!(none.keys(&[]).is_empty() && none.error.is_none());
        let _ = fs::remove_dir_all(&a);
        let _ = fs::remove_dir_all(&b);
    }
}
