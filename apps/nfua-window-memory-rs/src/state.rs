//! State paths, environment variables, NAME validation, logging, migration, and atomic spot I/O.
//!
//! 1:1 drop-in contract with `nfua-window-memory`:
//! - Spots live in `$XDG_STATE_HOME/nfua/window-memory/spots/NAME`
//! - Format: `"frame_x frame_y client_w client_h [left top]\n"`
//! - Legacy `$XDG_STATE_HOME/window-memory/` is atomically moved once with a relative symlink left
//!   behind and `.migrated-from` mark file written.
//! - Atomic per-process writes via `NAME.tmp<pid>` + `rename`.

use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

pub const PROG: &str = "nfua-window-memory";
pub const MAX_LOG_BYTES: u64 = 256 * 1024;
/// A spot file is one short line; anything bigger is not ours and is ignored.
const MAX_SPOT_BYTES: u64 = 4096;

/// Largest absolute screen coordinate / size accepted from spot files, the CLI, or X11 replies.
/// X11 itself caps coordinates at `i16` and sizes at `u16`, so this is generous while keeping every
/// sum/difference in `geom::fit` / `geom::browser_rect` far away from `i32` overflow.
pub const COORD_LIMIT: i32 = 1 << 16;
/// Largest WM frame border width (`_NET_FRAME_EXTENTS` left/top) accepted.
pub const FRAME_LIMIT: i32 = 4096;

/// Clamp a screen coordinate into `-COORD_LIMIT..=COORD_LIMIT`.
pub fn clamp_coord(v: i64) -> i32 {
    v.clamp(-i64::from(COORD_LIMIT), i64::from(COORD_LIMIT)) as i32
}

/// Clamp a width/height into `0..=COORD_LIMIT`.
pub fn clamp_size(v: i64) -> i32 {
    v.clamp(0, i64::from(COORD_LIMIT)) as i32
}

/// Clamp a frame border width into `0..=FRAME_LIMIT`.
pub fn clamp_frame(v: i64) -> i32 {
    v.clamp(0, i64::from(FRAME_LIMIT)) as i32
}

impl Spot {
    /// Same spot with every field range-limited (see [`COORD_LIMIT`]).
    pub fn sanitized(self) -> Self {
        Self {
            x: clamp_coord(i64::from(self.x)),
            y: clamp_coord(i64::from(self.y)),
            w: clamp_size(i64::from(self.w)),
            h: clamp_size(i64::from(self.h)),
        }
    }

    /// True when every field is already inside the accepted range.
    pub fn in_range(self) -> bool {
        self == self.sanitized()
    }
}

impl Frame {
    /// Same frame with both borders range-limited to `0..=FRAME_LIMIT`.
    pub fn sanitized(self) -> Self {
        Self {
            left: clamp_frame(i64::from(self.left)),
            top: clamp_frame(i64::from(self.top)),
        }
    }

    /// True when both borders are already inside `0..=FRAME_LIMIT`.
    pub fn in_range(self) -> bool {
        self == self.sanitized()
    }
}

/// A saved window geometry: frame outer top-left `(x, y)` and client `(w, h)` in screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spot {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Saved WM frame border widths `(left, top)` in screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub left: i32,
    pub top: i32,
}

/// Resolved directory paths for window-memory state.
#[derive(Debug, Clone)]
pub struct StatePaths {
    pub state_home: PathBuf,
    pub app_dir: PathBuf,
    pub spots_dir: PathBuf,
    pub log_file: PathBuf,
    pub mark_file: PathBuf,
    pub old_state_dir: PathBuf,
}

impl StatePaths {
    /// Resolve paths from the current environment (`XDG_STATE_HOME` / `HOME`).
    pub fn from_env() -> Self {
        let state_home = paths::xdg_base(XdgKind::State);
        Self::from_state_home(state_home)
    }

    /// Resolve paths under an explicit `XDG_STATE_HOME` root.
    pub fn from_state_home(state_home: PathBuf) -> Self {
        let app_dir = state_home.join("nfua").join("window-memory");
        let spots_dir = app_dir.join("spots");
        let log_file = app_dir.join(format!("{PROG}.log"));
        let mark_file = app_dir.join(".migrated-from");
        let old_state_dir = state_home.join("window-memory");
        Self {
            state_home,
            app_dir,
            spots_dir,
            log_file,
            mark_file,
            old_state_dir,
        }
    }

    /// Validate `name` and return its spot file path inside `spots_dir`, or `None` if unsafe.
    pub fn spot_path(&self, name: &str) -> Option<PathBuf> {
        if !is_valid_spot_name(name) {
            return None;
        }
        Some(self.spots_dir.join(name))
    }

    /// Error text emitted to stderr when `name` is invalid.
    pub fn bad_name_message(&self) -> String {
        format!(
            "{PROG}: NAME must be a plain file name (no '/', not '.' or '..', not empty); it names the state file in {}",
            self.spots_dir.display()
        )
    }
}

/// Validate a spot name: must be one plain file name (not empty, `.`, `..`, no `/` or `\0`).
pub fn is_valid_spot_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

/// Read `$NFUA_WINDOW_MEMORY_<NAME>`, falling back to `$WINDOW_MEMORY_<NAME>`.
/// Preserves empty string `""` as `Some("")` so empty overrides (e.g. `MONITORS=""`) take effect.
pub fn env_opt(name: &str) -> Option<String> {
    for prefix in ["NFUA_WINDOW_MEMORY_", "WINDOW_MEMORY_"] {
        let key = format!("{prefix}{name}");
        if let Some(val) = env::var_os(&key) {
            return Some(val.to_string_lossy().into_owned());
        }
    }
    None
}

/// Return `$XDG_RUNTIME_DIR` if non-empty, else `/run/user/<uid>`.
pub fn runtime_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", paths::real_uid())))
}

static LOGGED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn local_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    } else {
        format!("{secs}")
    }
}

/// Log an error to stderr and to `<log_file>` (rolling over at 256 KB), once per process per text.
pub fn log_error(sp: &StatePaths, text: &str) {
    let set = LOGGED.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock() {
        if !guard.insert(text.to_string()) {
            return;
        }
    }
    // Not `eprintln!`: it panics on EPIPE, and the forked recorder may outlive its launcher's
    // stderr reader; with `panic = "abort"` that would kill the recorder mid-session.
    let _ = writeln!(io::stderr(), "{PROG}: {text}");
    let _ = append_log(&sp.log_file, text);
}

fn append_log(log_file: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = log_file.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(log_file) {
        if meta.len() > MAX_LOG_BYTES {
            let mut old = log_file.as_os_str().to_os_string();
            old.push(".old");
            let _ = fs::rename(log_file, PathBuf::from(old));
        }
    }
    let mut f = OpenOptions::new().create(true).append(true).open(log_file)?;
    writeln!(f, "{} {text}", local_timestamp())
}

fn lexists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn is_dir_following_links(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

fn write_mark(mark_file: &Path, data: &Value) -> io::Result<()> {
    let tmp = PathBuf::from(format!("{}.tmp{}", mark_file.display(), std::process::id()));
    let bytes = serde_json::to_vec(data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, mark_file)?;
    Ok(())
}

fn link_old(sp: &StatePaths) -> io::Result<()> {
    // Relative path from STATE_HOME to STATE is always "nfua/window-memory/spots".
    let rel = sp
        .spots_dir
        .strip_prefix(&sp.state_home)
        .unwrap_or(Path::new("nfua/window-memory/spots"));
    match unix_fs::symlink(rel, &sp.old_state_dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// Recursively copy directory `src` into `dst`, preserving symlinks inside `src`
/// (equivalent to `shutil.copytree(src, dst, symlinks=True)`).
fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = fs::symlink_metadata(&from)?.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&from)?;
            unix_fs::symlink(target, &to)?;
        } else if ft.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Migrate legacy `$XDG_STATE_HOME/window-memory/` into `$XDG_STATE_HOME/nfua/window-memory/spots`.
///
/// Returns one of: `"none"`, `"done"`, `"moved"`, `"copied"`, `"linked"`, `"failed"`.
pub fn migrate(sp: &StatePaths) -> &'static str {
    migrate_with_rename(sp, |from, to| fs::rename(from, to))
}

/// Inner implementation allowing unit tests to inject `EXDEV` on rename.
pub fn migrate_with_rename<F>(sp: &StatePaths, mut rename_fn: F) -> &'static str
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    match migrate_inner(sp, &mut rename_fn) {
        Ok(status) => status,
        Err(e) => {
            log_error(
                sp,
                &format!(
                    "could not move the spots from {} to {}: {e}",
                    sp.old_state_dir.display(),
                    sp.spots_dir.display()
                ),
            );
            "failed"
        }
    }
}

fn migrate_inner<F>(sp: &StatePaths, rename_fn: &mut F) -> io::Result<&'static str>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    if lexists(&sp.spots_dir) {
        let mut mark: Map<String, Value> = fs::read_to_string(&sp.mark_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .and_then(|v: Value| v.as_object().cloned())
            .unwrap_or_default();
        if mark.get("link").and_then(Value::as_str) == Some("pending")
            && !lexists(&sp.old_state_dir)
        {
            link_old(sp)?;
            mark.insert("link".to_string(), json!("made"));
            write_mark(&sp.mark_file, &Value::Object(mark))?;
            return Ok("linked");
        }
        return Ok("done");
    }

    if !is_dir_following_links(&sp.old_state_dir) {
        return Ok(if lexists(&sp.spots_dir) { "done" } else { "none" });
    }

    paths::create_dir_0700(&sp.app_dir)?;
    let old_str = sp.old_state_dir.to_string_lossy().into_owned();

    let need_copy = if is_symlink(&sp.old_state_dir) {
        true
    } else {
        write_mark(
            &sp.mark_file,
            &json!({ "from": old_str, "time": unix_now(), "link": "pending" }),
        )?;
        match rename_fn(&sp.old_state_dir, &sp.spots_dir) {
            Ok(()) => false,
            Err(e) => {
                if lexists(&sp.spots_dir) {
                    return Ok("done");
                }
                if e.raw_os_error() == Some(libc::EXDEV) {
                    true
                } else {
                    return Err(e);
                }
            }
        }
    };

    if need_copy {
        let tmp = PathBuf::from(format!(
            "{}.migrating-{}",
            sp.spots_dir.display(),
            std::process::id()
        ));
        copy_tree(&sp.old_state_dir, &tmp)?;
        if let Err(e) = fs::rename(&tmp, &sp.spots_dir) {
            let _ = fs::remove_dir_all(&tmp);
            if lexists(&sp.spots_dir) {
                return Ok("done");
            }
            return Err(e);
        }
        write_mark(
            &sp.mark_file,
            &json!({ "from": old_str, "time": unix_now(), "link": "none (copied)" }),
        )?;
        return Ok("copied");
    }

    link_old(sp)?;
    write_mark(
        &sp.mark_file,
        &json!({ "from": old_str, "time": unix_now(), "link": "made" }),
    )?;
    Ok("moved")
}

/// Atomically save `spot` (and optional `frame` borders) under `name` using `NAME.tmp<pid>`.
pub fn save_spot(
    sp: &StatePaths,
    name: &str,
    spot: Spot,
    frame: Option<Frame>,
) -> io::Result<()> {
    let Some(path) = sp.spot_path(name) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            sp.bad_name_message(),
        ));
    };
    fs::create_dir_all(&sp.spots_dir)?;
    let tmp = PathBuf::from(format!("{}.tmp{}", path.display(), std::process::id()));
    let line = match frame {
        Some(f) => format!("{} {} {} {} {} {}\n", spot.x, spot.y, spot.w, spot.h, f.left, f.top),
        None => format!("{} {} {} {}\n", spot.x, spot.y, spot.w, spot.h),
    };
    let res = (|| -> io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(line.as_bytes())?;
        drop(f);
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Read `(Spot, Option<Frame>)` from `spots_dir/name` without work-area fitting. Values are only
/// range-limited (see [`COORD_LIMIT`] / [`FRAME_LIMIT`]) so a corrupt or hand-edited file can never
/// drive later geometry arithmetic into `i32` overflow. Files over 4 KiB are ignored.
pub fn read_raw_spot(sp: &StatePaths, name: &str) -> Option<(Spot, Option<Frame>)> {
    let path = sp.spot_path(name)?;
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SPOT_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let nums: Vec<i32> = text
        .split_whitespace()
        .filter_map(|t| t.parse::<i32>().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let spot = Spot {
        x: nums[0],
        y: nums[1],
        w: nums[2],
        h: nums[3],
    }
    .sanitized();
    let frame = if nums.len() >= 6 {
        Some(
            Frame {
                left: nums[4],
                top: nums[5],
            }
            .sanitized(),
        )
    } else {
        None
    };
    Some((spot, frame))
}

/// Read saved `(left, top)` frame border widths for `name`, if present.
pub fn load_frame(sp: &StatePaths, name: &str) -> Option<Frame> {
    read_raw_spot(sp, name).and_then(|(_, f)| f)
}

/// Delete a saved spot file if it exists. Returns `Ok(true)` if removed, `Ok(false)` if absent.
pub fn delete_spot(sp: &StatePaths, name: &str) -> io::Result<bool> {
    let Some(path) = sp.spot_path(name) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            sp.bad_name_message(),
        ));
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// List all valid saved spots in `spots_dir`, sorted alphabetically by name.
pub fn list_spots(sp: &StatePaths) -> Vec<(String, Spot, Option<Frame>)> {
    let Ok(rd) = fs::read_dir(&sp.spots_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if name.starts_with('.') || name.contains(".tmp") {
            continue;
        }
        if let Some((spot, frame)) = read_raw_spot(sp, name) {
            if spot.w >= 100 && spot.h >= 100 {
                out.push((name.to_string(), spot, frame));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn tmp_state(tag: &str) -> (PathBuf, StatePaths) {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-wm-state-{}-{}-{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sp = StatePaths::from_state_home(dir.join("state"));
        (dir, sp)
    }

    #[test]
    fn test_spot_name_validation() {
        assert!(is_valid_spot_name("plain.name-1"));
        assert!(is_valid_spot_name("ha"));
        assert!(!is_valid_spot_name(""));
        assert!(!is_valid_spot_name("."));
        assert!(!is_valid_spot_name(".."));
        assert!(!is_valid_spot_name("../outside"));
        assert!(!is_valid_spot_name("/abs/path"));
        assert!(!is_valid_spot_name("a/b"));
        assert!(!is_valid_spot_name("a\0b"));
    }

    #[test]
    fn test_atomic_save_and_read() {
        let (dir, sp) = tmp_state("save");
        fs::create_dir_all(&sp.spots_dir).unwrap();
        let other = sp.spots_dir.join("same.tmp");
        fs::write(&other, "half written by another recorder").unwrap();

        let s = Spot {
            x: 10,
            y: 20,
            w: 300,
            h: 400,
        };
        let f = Frame { left: 2, top: 62 };
        save_spot(&sp, "same", s, Some(f)).unwrap();
        assert_eq!(
            fs::read_to_string(sp.spots_dir.join("same")).unwrap(),
            "10 20 300 400 2 62\n"
        );
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            "half written by another recorder"
        );
        assert_eq!(read_raw_spot(&sp, "same"), Some((s, Some(f))));
        assert!(save_spot(&sp, "../escape", s, None).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_migrate_move_stopped_fresh_link_exdev() {
        // 1. Move + relative symlink
        let (dir, sp) = tmp_state("move");
        fs::create_dir_all(&sp.old_state_dir).unwrap();
        fs::write(sp.old_state_dir.join("one"), "10 20 300 400 2 60\n").unwrap();
        assert_eq!(migrate(&sp), "moved");
        assert!(is_symlink(&sp.old_state_dir));
        assert_eq!(
            fs::read_link(&sp.old_state_dir).unwrap(),
            PathBuf::from("nfua/window-memory/spots")
        );
        assert_eq!(
            fs::read_to_string(sp.spots_dir.join("one")).unwrap(),
            "10 20 300 400 2 60\n"
        );
        assert_eq!(migrate(&sp), "done");
        let _ = fs::remove_dir_all(&dir);

        // 2. Stopped run -> pending link repaired
        let (dir, sp) = tmp_state("stopped");
        fs::create_dir_all(&sp.spots_dir).unwrap();
        fs::write(sp.spots_dir.join("k"), "1 2 300 400\n").unwrap();
        write_mark(
            &sp.mark_file,
            &json!({"from": sp.old_state_dir.to_string_lossy(), "time": 1, "link": "pending"}),
        )
        .unwrap();
        assert_eq!(migrate(&sp), "linked");
        assert!(is_symlink(&sp.old_state_dir));
        assert_eq!(migrate(&sp), "done");
        let _ = fs::remove_dir_all(&dir);

        // 3. Fresh account
        let (dir, sp) = tmp_state("fresh");
        assert_eq!(migrate(&sp), "none");
        assert!(!lexists(&sp.old_state_dir));
        assert!(!lexists(&sp.spots_dir));
        let _ = fs::remove_dir_all(&dir);

        // 4. Old path is a symlink -> copied, symlink preserved
        let (dir, sp) = tmp_state("oldlink");
        let elsewhere = dir.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("c"), "1 2 300 400\n").unwrap();
        fs::create_dir_all(&sp.state_home).unwrap();
        unix_fs::symlink(&elsewhere, &sp.old_state_dir).unwrap();
        assert_eq!(migrate(&sp), "copied");
        assert_eq!(fs::read_link(&sp.old_state_dir).unwrap(), elsewhere);
        assert_eq!(
            fs::read_to_string(sp.spots_dir.join("c")).unwrap(),
            "1 2 300 400\n"
        );
        let _ = fs::remove_dir_all(&dir);

        // 5. EXDEV -> copied, old folder preserved
        let (dir, sp) = tmp_state("exdev");
        fs::create_dir_all(&sp.old_state_dir).unwrap();
        fs::write(sp.old_state_dir.join("d"), "1 2 300 400\n").unwrap();
        let res = migrate_with_rename(&sp, |_, _| Err(io::Error::from_raw_os_error(libc::EXDEV)));
        assert_eq!(res, "copied");
        assert!(sp.old_state_dir.is_dir() && !is_symlink(&sp.old_state_dir));
        assert!(sp.spots_dir.join("d").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_spot_files_never_panic_and_are_range_limited() {
        let (dir, sp) = tmp_state("corrupt");
        fs::create_dir_all(&sp.spots_dir).unwrap();
        let cases: &[(&str, &[u8])] = &[
            ("empty", b""),
            ("short", b"1 2 3"),
            ("garbage", b"\xff\xfe not numbers at all"),
            ("letters", b"a b c d e f"),
        ];
        for (name, bytes) in cases {
            fs::write(sp.spots_dir.join(name), bytes).unwrap();
            assert_eq!(read_raw_spot(&sp, name), None, "{name}");
        }
        fs::write(
            sp.spots_dir.join("huge"),
            "2147483647 -2147483648 2147483647 2147483647 -2147483648 2147483647\n",
        )
        .unwrap();
        let (s, f) = read_raw_spot(&sp, "huge").unwrap();
        assert_eq!(
            s,
            Spot { x: COORD_LIMIT, y: -COORD_LIMIT, w: COORD_LIMIT, h: COORD_LIMIT }
        );
        assert_eq!(f, Some(Frame { left: 0, top: FRAME_LIMIT }));
        assert!(s.in_range() && f.unwrap().in_range());
        assert!(!Spot { x: i32::MAX, y: 0, w: 100, h: 100 }.in_range());
        assert!(!Frame { left: -1, top: 0 }.in_range());

        // Oversized file (> 4 KiB) and a directory named like a spot are ignored.
        let mut big = "10 20 300 400 ".to_string();
        big.push_str(&"9 ".repeat(4000));
        fs::write(sp.spots_dir.join("big"), big).unwrap();
        assert_eq!(read_raw_spot(&sp, "big"), None);
        fs::create_dir_all(sp.spots_dir.join("adir")).unwrap();
        assert_eq!(read_raw_spot(&sp, "adir"), None);
        // list_spots skips all of them without panicking and keeps the clamped valid one.
        let names: Vec<String> = list_spots(&sp).into_iter().map(|t| t.0).collect();
        assert_eq!(names, vec!["huge".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_fifo_spot_file_does_not_block() {
        let (dir, sp) = tmp_state("fifo");
        fs::create_dir_all(&sp.spots_dir).unwrap();
        let fifo = sp.spots_dir.join("pipe");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // Opening a FIFO for reading with no writer would block forever; must return None at once.
        assert_eq!(read_raw_spot(&sp, "pipe"), None);
        assert!(list_spots(&sp).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_spots_dir_is_a_file_or_missing() {
        let (dir, sp) = tmp_state("notdir");
        assert!(list_spots(&sp).is_empty());
        assert_eq!(read_raw_spot(&sp, "x"), None);
        assert_eq!(delete_spot(&sp, "x").unwrap(), false);
        fs::create_dir_all(&sp.app_dir).unwrap();
        fs::write(&sp.spots_dir, "not a dir").unwrap();
        assert!(list_spots(&sp).is_empty());
        assert!(save_spot(&sp, "x", Spot { x: 0, y: 0, w: 200, h: 200 }, None).is_err());
        // Failed save leaves no temp file behind next to the bogus spots "dir".
        let leftovers: Vec<_> = fs::read_dir(&sp.app_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_migration_mark_is_tolerated() {
        let (dir, sp) = tmp_state("mark");
        fs::create_dir_all(&sp.spots_dir).unwrap();
        for junk in ["", "{", "[1,2]", "null", "{\"link\": 5}"] {
            fs::write(&sp.mark_file, junk).unwrap();
            assert_eq!(migrate(&sp), "done", "{junk:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
