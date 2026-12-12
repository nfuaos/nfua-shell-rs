//! Atomic JSON configuration storage mirroring `nfua_common.config`.
//!
//! Features:
//! - Atomic write via unique temp file + `fsync` + `rename` + parent dir `fsync`
//! - `flock`-serialized `merge_write` so concurrent writers never clobber sibling keys
//! - `(mtime_ns, size, ino)` signature change detection for cheap polling/caching
//! - Corrupted-file resilience with `.lastgood` backup recovery

use serde_json::{Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Lightweight metadata signature used to detect on-disk file changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSig {
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub size: u64,
    pub ino: u64,
}

/// Stat a file and return its signature, or `None` if missing/unreadable.
pub fn signature(path: &Path) -> Option<FileSig> {
    let meta = fs::metadata(path).ok()?;
    Some(FileSig {
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        size: meta.size(),
        ino: meta.ino(),
    })
}

/// Read a JSON object file.
///
/// Missing file returns `Ok(empty map)`. Read error, invalid JSON, or non-object
/// JSON returns `Err(reason)`.
pub fn read_checked(path: &Path) -> Result<Map<String, Value>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let parsed: Value =
        serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(format!("{}: must hold one {{ }} object", path.display())),
    }
}

/// Read a JSON object file, returning an empty map when missing or unreadable.
pub fn read(path: &Path) -> Map<String, Value> {
    read_checked(path).unwrap_or_default()
}

const MAX_CONFIG_BYTES: usize = 16 * 1024 * 1024;

fn read_string_no_follow(path: &Path) -> io::Result<String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.file_type().is_file() || meta.len() > MAX_CONFIG_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a small regular config file",
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take((MAX_CONFIG_BYTES as u64) + 1).read_to_end(&mut buf)?;
    if buf.len() > MAX_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "config file exceeds cap",
        ));
    }
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn read_checked_no_follow(path: &Path) -> Result<Map<String, Value>, String> {
    let raw = match read_string_no_follow(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let parsed: Value =
        serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(format!("{}: must hold one {{ }} object", path.display())),
    }
}

/// Atomically write UTF-8 text to `path` via temp file + `fsync` + `rename`.
///
/// Preserves existing permissions (default `0644`) and follows symlinks.
pub fn atomic_write_text(path: &Path, text: &str) -> io::Result<()> {
    atomic_write_text_with(path, text, 0o644, true, false)
}

/// Atomically write UTF-8 text to `path` with strict `0600` permissions and
/// without following symlinks at the target path.
pub fn atomic_write_private(path: &Path, text: &str) -> io::Result<()> {
    atomic_write_text_with(path, text, 0o600, false, true)
}

fn atomic_write_text_with(
    path: &Path,
    text: &str,
    default_mode: u32,
    follow_symlinks: bool,
    force_mode: bool,
) -> io::Result<()> {
    let target = if follow_symlinks {
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_symlink() => {
                fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
            }
            _ => path.to_path_buf(),
        }
    } else {
        match fs::symlink_metadata(path) {
            Ok(m) if !m.file_type().is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing symlink or non-regular target",
                ));
            }
            _ => path.to_path_buf(),
        }
    };
    let folder = target.parent().unwrap_or_else(|| Path::new("."));
    if !folder.as_os_str().is_empty() {
        crate::paths::create_dir_0700(folder)?;
    }

    let mode = if force_mode {
        default_mode
    } else {
        fs::metadata(&target)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(default_mode)
    };

    let base = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cfg");
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = folder.join(format!(".{base}.tmp.{pid}.{seq}"));

    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp_path)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        if mode != 0o600 {
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        drop(f);
        fs::rename(&tmp_path, &target)?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    // Best-effort parent directory fsync for crash durability.
    if let Ok(dir) = File::open(folder) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Atomically serialize and write a JSON object to `path`.
pub fn atomic_write_json(path: &Path, data: &Map<String, Value>) -> io::Result<()> {
    let mut text = serde_json::to_string_pretty(&Value::Object(data.clone()))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    text.push('\n');
    atomic_write_text(path, &text)
}

/// Look up a dotted key (`"a.b.c"`) inside a JSON object.
pub fn get_in<'a>(data: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    let mut parts = key.split('.');
    let first = parts.next()?;
    let mut cur = data.get(first)?;
    for part in parts {
        cur = cur.as_object()?.get(part)?;
    }
    Some(cur)
}

/// Insert or replace a dotted key (`"a.b.c"`) inside a JSON object.
pub fn set_in(data: &mut Map<String, Value>, key: &str, value: Value) {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.is_empty() {
        return;
    }
    let mut cur = data;
    for part in &parts[..parts.len() - 1] {
        let entry = cur
            .entry((*part).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        cur = entry.as_object_mut().expect("ensured object");
    }
    cur.insert(parts[parts.len() - 1].to_string(), value);
}

/// Delete a dotted key (`"a.b.c"`) inside a JSON object if present.
pub fn del_in(data: &mut Map<String, Value>, key: &str) {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.is_empty() {
        return;
    }
    let mut cur = data;
    for part in &parts[..parts.len() - 1] {
        let Some(next) = cur.get_mut(*part).and_then(Value::as_object_mut) else {
            return;
        };
        cur = next;
    }
    cur.remove(parts[parts.len() - 1]);
}

/// Merge `changes` into `path` (and delete `remove` keys) under an exclusive
/// `flock` lock on `<path>.lock`, then atomically replace `path`.
///
/// If the existing file is corrupted JSON and `replace_broken` is `false`, returns
/// an error without overwriting the broken file. If `replace_broken` is `true`,
/// preserves the broken file once as `<path>.broken` and starts fresh.
pub fn merge_write(
    path: &Path,
    changes: &Map<String, Value>,
    remove: &[&str],
    replace_broken: bool,
) -> Result<Map<String, Value>, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::paths::create_dir_0700(parent)
                .map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    let lock_meta = lock_file
        .metadata()
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    if !lock_meta.file_type().is_file() {
        return Err(format!("{}: lock path is not a regular file", lock_path.display()));
    }
    if lock_meta.uid() != crate::paths::effective_uid() {
        return Err(format!("{}: lock owned by unexpected uid", lock_path.display()));
    }
    if (lock_meta.permissions().mode() & 0o777) != 0o600 {
        let _ = lock_file.set_permissions(fs::Permissions::from_mode(0o600));
    }

    // SAFETY: `lock_file` is a valid open file descriptor.
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(format!(
            "flock {}: {}",
            lock_path.display(),
            io::Error::last_os_error()
        ));
    }

    let mut data = match read_checked(path) {
        Ok(d) => d,
        Err(err) => {
            if !replace_broken {
                return Err(err);
            }
            let broken = PathBuf::from(format!("{}.broken", path.display()));
            let _ = fs::rename(path, broken);
            Map::new()
        }
    };

    for (k, v) in changes {
        set_in(&mut data, k, v.clone());
    }
    for k in remove {
        del_in(&mut data, k);
    }

    atomic_write_json(path, &data).map_err(|e| format!("{}: {e}", path.display()))?;
    drop(lock_file);
    Ok(data)
}

/// Deep-merge `over` on top of `base`.
pub fn deep_merge(base: &mut Map<String, Value>, over: &Map<String, Value>) {
    for (k, v) in over {
        if let (Some(Value::Object(base_sub)), Value::Object(over_sub)) = (base.get_mut(k), v) {
            deep_merge(base_sub, over_sub);
        } else {
            base.insert(k.clone(), v.clone());
        }
    }
}

/// Stateful config store with defaults, mtime change detection, and `.lastgood`
/// fallback on corrupted JSON files.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    pub path: PathBuf,
    pub defaults: Map<String, Value>,
    pub data: Map<String, Value>,
    pub user: Map<String, Value>,
    pub last_error: Option<String>,
    sig: Option<FileSig>,
    good: Option<(Map<String, Value>, Map<String, Value>)>,
    lastgood: bool,
}

impl ConfigStore {
    pub fn new(path: PathBuf, defaults: Map<String, Value>) -> Self {
        let mut store = Self {
            path,
            defaults: defaults.clone(),
            data: defaults,
            user: Map::new(),
            last_error: None,
            sig: None,
            good: None,
            lastgood: true,
        };
        store.load();
        store
    }

    fn build(&self, user: &Map<String, Value>) -> Map<String, Value> {
        let mut merged = self.defaults.clone();
        deep_merge(&mut merged, user);
        merged
    }

    fn lastgood_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.lastgood", self.path.display()))
    }

    /// Load (or reload) from disk. On parse failure, keeps last good data (or
    /// `<file>.lastgood`, or defaults) and records `last_error`.
    pub fn load(&mut self) {
        self.last_error = None;
        self.sig = signature(&self.path);
        match read_checked(&self.path) {
            Ok(user) => {
                let data = self.build(&user);
                self.data = data.clone();
                self.user = user.clone();
                self.good = Some((data, user.clone()));
                if self.lastgood && !user.is_empty() {
                    if let Ok(raw) = fs::read_to_string(&self.path) {
                        let lg = self.lastgood_path();
                        let same = read_string_no_follow(&lg).ok().as_deref() == Some(raw.as_str());
                        let mode_ok = fs::symlink_metadata(&lg)
                            .is_ok_and(|m| m.file_type().is_file() && (m.permissions().mode() & 0o777) == 0o600);
                        if !same || !mode_ok {
                            let _ = atomic_write_text_with(&lg, &raw, 0o600, false, true);
                        }
                    }
                }
            }
            Err(err) => {
                self.last_error = Some(err);
                if let Some((data, user)) = self.good.clone() {
                    self.data = data;
                    self.user = user;
                } else if let Ok(lg_user) = read_checked_no_follow(&self.lastgood_path()) {
                    if !lg_user.is_empty() {
                        let data = self.build(&lg_user);
                        self.data = data.clone();
                        self.user = lg_user.clone();
                        self.good = Some((data, lg_user));
                    } else {
                        self.data = self.defaults.clone();
                        self.user = Map::new();
                    }
                } else {
                    self.data = self.defaults.clone();
                    self.user = Map::new();
                }
            }
        }
    }

    /// True if the file's `(mtime, size, inode)` differs from the last load.
    pub fn changed_on_disk(&self) -> bool {
        signature(&self.path) != self.sig
    }

    /// Reload only when `changed_on_disk()` is true. Returns `true` if reloaded.
    pub fn reload_if_changed(&mut self) -> bool {
        if self.changed_on_disk() {
            self.load();
            true
        } else {
            false
        }
    }

    /// Atomically merge `changes` on disk and refresh in-memory state.
    pub fn change(&mut self, changes: &Map<String, Value>) -> Result<(), String> {
        let merged = merge_write(&self.path, changes, &[], false)?;
        self.sig = signature(&self.path);
        self.data = self.build(&merged);
        self.user = merged.clone();
        self.good = Some((self.data.clone(), merged));
        self.last_error = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-cfg-test-{}-{}-{}",
            name,
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_atomic_write_and_merge_preserves_siblings() {
        let dir = temp_dir("merge");
        let path = dir.join("config.json");

        let mut initial = Map::new();
        initial.insert("enabled".into(), json!(true));
        initial.insert("step".into(), json!(2));
        atomic_write_json(&path, &initial).unwrap();

        let mut patch = Map::new();
        patch.insert("step".into(), json!(5));
        patch.insert("nested.value".into(), json!("ok"));
        let merged = merge_write(&path, &patch, &[], false).unwrap();

        assert_eq!(merged.get("enabled"), Some(&json!(true)));
        assert_eq!(merged.get("step"), Some(&json!(5)));
        assert_eq!(get_in(&merged, "nested.value"), Some(&json!("ok")));

        let reread = read_checked(&path).unwrap();
        assert_eq!(reread, merged);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_file_resilience_and_lastgood() {
        let dir = temp_dir("corrupt");
        let path = dir.join("config.json");

        let mut defaults = Map::new();
        defaults.insert("timeout".into(), json!(3000));
        defaults.insert("step".into(), json!(2));

        let mut first = Map::new();
        first.insert("step".into(), json!(4));
        atomic_write_json(&path, &first).unwrap();

        let mut store = ConfigStore::new(path.clone(), defaults.clone());
        assert_eq!(store.data.get("step"), Some(&json!(4)));
        assert_eq!(store.data.get("timeout"), Some(&json!(3000)));
        assert!(store.last_error.is_none());

        // Corrupt the file on disk.
        fs::write(&path, "{ not valid json !!!").unwrap();
        assert!(store.changed_on_disk());
        store.load();
        assert!(store.last_error.is_some());
        // Last good settings stay in force.
        assert_eq!(store.data.get("step"), Some(&json!(4)));

        // A brand-new ConfigStore instance recovers from `.lastgood` across restarts.
        let store2 = ConfigStore::new(path.clone(), defaults);
        assert!(store2.last_error.is_some());
        assert_eq!(store2.data.get("step"), Some(&json!(4)));

        // merge_write refuses to clobber broken file when replace_broken=false.
        let mut patch = Map::new();
        patch.insert("step".into(), json!(6));
        assert!(merge_write(&path, &patch, &[], false).is_err());

        // With replace_broken=true, backs up to `.broken` and writes clean file.
        let replaced = merge_write(&path, &patch, &[], true).unwrap();
        assert_eq!(replaced.get("step"), Some(&json!(6)));
        assert!(PathBuf::from(format!("{}.broken", path.display())).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_lastgood_0600_nofollow_and_new_dir_0700() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("sec");
        let nested_cfg = dir.join("sub").join("config.json");
        let mut defaults = Map::new();
        defaults.insert("k".into(), json!("default"));

        let mut init = Map::new();
        init.insert("k".into(), json!("user"));
        atomic_write_json(&nested_cfg, &init).unwrap();

        let sub_mode = fs::symlink_metadata(dir.join("sub"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sub_mode, 0o700);

        let _store = ConfigStore::new(nested_cfg.clone(), defaults.clone());
        let lg = PathBuf::from(format!("{}.lastgood", nested_cfg.display()));
        let lg_mode = fs::symlink_metadata(&lg).unwrap().permissions().mode() & 0o777;
        assert_eq!(lg_mode, 0o600);

        // If `.lastgood` is replaced by a symlink, recovery must refuse to follow it.
        fs::remove_file(&lg).unwrap();
        let decoy = dir.join("decoy.json");
        fs::write(&decoy, "{\"k\":\"decoy\"}\n").unwrap();
        symlink(&decoy, &lg).unwrap();
        fs::write(&nested_cfg, "{ broken").unwrap();
        let store2 = ConfigStore::new(nested_cfg.clone(), defaults);
        assert_eq!(store2.data.get("k"), Some(&json!("default")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_atomic_write_private_enforces_0600_and_refuses_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("private");
        let path = dir.join("nested").join("secret.json");
        atomic_write_private(&path, "{\"token\":\"a\"}\n").unwrap();
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::symlink_metadata(dir.join("nested"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        // Even if permissions were loosened on disk, atomic_write_private restores 0600.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write_private(&path, "{\"token\":\"b\"}\n").unwrap();
        let mode2 = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode2, 0o600);

        // Symlink target is refused and the pointed-to file stays untouched.
        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        let link = dir.join("link.json");
        symlink(&victim, &link).unwrap();
        assert!(atomic_write_private(&link, "overwrite").is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");

        let _ = fs::remove_dir_all(&dir);
    }
}
