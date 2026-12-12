//! Safe restore engine mirroring `nfua_backup.restore`: conflict resolution, symlink-escape
//! protection, directory-handle confinement, staged writes, and an undo journal. Every
//! file a restore replaces is first kept in an undo folder; when the restore cannot finish,
//! every change is put back.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use nfua_common_rs::paths;
use serde_json::{json, Map, Value};

use crate::fmt_util::{fmt_size, format_stamp, now_unix, LocalTm};
use crate::restore_fs::{self as rfs, Dir, Stat};
use crate::safety;
use crate::settings::{self, SETTINGS_EXTRA, SETTINGS_ITEMS};

pub const CONFLICTS: &[&str] = &["keep_both", "replace", "skip"];

/// Never restored back into their original place inside `$HOME`.
pub const OWN: &[&str] = &[
    ".config/nfua/backup",
    ".local/state/nfua/backup",
    ".config/systemd/user/nfua-backup.timer",
    ".config/systemd/user/nfua-backup.service",
    ".config/systemd/user/nfua-backup.timer.d",
];

/// True when `dst` is a file inside `<home>/.config/nfua/` (live daemon config space).
fn is_nfua_config_target(dst: &Path, home: &Path) -> bool {
    let nfua_cfg = home.join(".config").join("nfua");
    dst.starts_with(&nfua_cfg)
}

/// True when the path ends with `.lock` (live daemon lockfile, never overwritten by restore).
fn is_lock_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".lock"))
}

pub fn own_file(dst: &Path, home: &Path) -> bool {
    let Ok(rel) = dst.strip_prefix(home) else {
        return false;
    };
    let rel_s = rel.to_string_lossy();
    OWN.iter()
        .any(|o| rel_s == *o || rel_s.starts_with(&format!("{o}/")))
}

/// Validate a snapshot-relative item path (`home/...` or `root/...`, no `.` / `..` / NUL).
pub fn check_item(item: &str) -> Result<String, String> {
    if item.contains('\0') {
        return Err(format!("not a path inside a version: {item:?}"));
    }
    let clean = item.trim_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    if clean.is_empty()
        || !matches!(parts[0], "home" | "root")
        || parts.iter().any(|&p| matches!(p, "" | "." | ".."))
    {
        return Err(format!("not a path inside a version: {item:?}"));
    }
    Ok(clean.to_string())
}

/// Compute destination path for `item` (to original place or into `to`).
pub fn destination(item: &str, to: Option<&Path>, home: Option<&Path>) -> Result<PathBuf, String> {
    let clean = check_item(item)?;
    let (kind, rest) = match clean.split_once('/') {
        Some((k, r)) => (k, r),
        None => (clean.as_str(), ""),
    };
    if let Some(t) = to {
        let sub = t.join(kind);
        return Ok(if rest.is_empty() { sub } else { sub.join(rest) });
    }
    if kind == "home" {
        let h = home
            .map(Path::to_path_buf)
            .unwrap_or_else(settings::home);
        return Ok(if rest.is_empty() { h } else { h.join(rest) });
    }
    Ok(PathBuf::from(format!("/{rest}")))
}

fn inside(root_real: &Path, path: &Path) -> bool {
    let real = safety::realpath_lenient(path);
    real == root_real || real.starts_with(root_real)
}

/// Generate conflict-avoiding `name (restored YYYY-MM-DD).ext` path.
pub fn both_name(path: &Path, when: f64) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let (stem, ext) = split_ext_like_python(&name);
    let tm = LocalTm::from_unix(when.floor() as i64);
    let tag = format!("{:04}-{:02}-{:02}", tm.year, tm.month, tm.day);
    let mut cand = parent.join(format!("{stem} (restored {tag}){ext}"));
    let mut i = 2u32;
    while fs::symlink_metadata(&cand).is_ok() {
        cand = parent.join(format!("{stem} (restored {tag} {i}){ext}"));
        i += 1;
    }
    cand
}

fn split_ext_like_python(name: &str) -> (&str, &str) {
    // Matches os.path.splitext + dotfile special-case in restore.py
    if let Some(dot) = name.rfind('.') {
        let stem = &name[..dot];
        if stem.is_empty() || stem.chars().all(|c| c == '.') {
            return (name, "");
        }
        return (stem, &name[dot..]);
    }
    (name, "")
}

// =========================================================================
// Messages
// =========================================================================

/// Ukrainian or English text for messages added by the restore engine.
pub fn say(uk: &'static str, en: &'static str) -> &'static str {
    if nfua_common_rs::i18n::current_locale() == "uk" {
        uk
    } else {
        en
    }
}

/// Fixed headroom on top of every free-space requirement.
const SPACE_MARGIN: u64 = 64 * 1024 * 1024;

/// Bytes that must be free before writing `bytes`: the data plus a safety margin.
pub fn space_needed(bytes: u64) -> u64 {
    bytes
        .saturating_add(SPACE_MARGIN)
        .saturating_add(bytes / 50)
}

/// "Not enough free space" refusal shown before anything is written.
pub fn space_error(place: &Path, need: u64, free: u64) -> String {
    say(
        "Недостатньо вільного місця ({place}): потрібно {need}, вільно {free}. Нічого не змінено.",
        "Not enough free space ({place}): {need} is needed, {free} is free. Nothing was changed.",
    )
    .replace("{place}", &place.display().to_string())
    .replace("{need}", &fmt_size(need))
    .replace("{free}", &fmt_size(free))
}

pub fn cancelled_text() -> String {
    say(
        "Відновлення скасовано. Нічого не змінено.",
        "The restore was cancelled. Nothing was changed.",
    )
    .to_string()
}

fn round_block(n: u64) -> u64 {
    n.div_ceil(4096).saturating_mul(4096).max(4096)
}

// =========================================================================
// Journal (undo record of one restore)
// =========================================================================

pub const JOURNAL_NAME: &str = "restore-journal.txt";
const UNDO_FILES: &str = "files";
/// Finished undo folders under `restore-undo/` are removed after this many days.
const UNDO_KEEP_DAYS: f64 = 30.0;

fn esc(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    for chunk in b.utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch == '\\' {
                out.push_str("\\\\");
            } else if ch.is_control() || ch == '/' {
                let mut tmp = [0u8; 4];
                for byte in ch.encode_utf8(&mut tmp).bytes() {
                    out.push_str(&format!("\\x{byte:02x}"));
                }
            } else {
                out.push(ch);
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}

fn unesc(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        match b.get(i + 1) {
            Some(b'\\') => {
                out.push(b'\\');
                i += 2;
            }
            Some(b'x') => {
                let hex = s.get(i + 2..i + 4)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 4;
            }
            _ => return None,
        }
    }
    Some(out)
}

fn rel_str(rel: &[OsString]) -> String {
    rel.iter()
        .map(|c| esc(c.as_bytes()))
        .collect::<Vec<_>>()
        .join("/")
}

fn rel_parse(s: &str) -> Option<Vec<OsString>> {
    if s.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for part in s.split('/') {
        let raw = unesc(part)?;
        if raw.is_empty() || raw == b"." || raw == b".." || raw.contains(&b'/') {
            return None;
        }
        out.push(OsString::from_vec(raw));
    }
    Some(out)
}

fn abs_comps(p: &Path) -> Vec<OsString> {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_os_string()),
            _ => None,
        })
        .collect()
}

#[derive(Debug, Clone)]
enum Rec {
    MkdirPath(PathBuf),
    Mkdir { root: usize, rel: Vec<OsString> },
    Stage { root: usize, rel: Vec<OsString> },
    Replace { root: usize, rel: Vec<OsString>, ino: u64, undo: Vec<OsString> },
    Create { root: usize, rel: Vec<OsString>, ino: u64 },
}

struct Journal {
    file: File,
    recs: Vec<Rec>,
}

impl Journal {
    fn create(undo: &Dir, undo_path: &Path) -> io::Result<Journal> {
        let mut file = undo.create_new(OsStr::new(JOURNAL_NAME), 0o600)?;
        rfs::lock_file(&file, false)?;
        let tm = LocalTm::from_unix(now_unix().floor() as i64);
        let head = format!(
            "NFUA Backup restore journal\n\
             # Each line below is written to disk before the change it describes.\n\
             # The files that were replaced are kept under {UNDO_FILES}/ in this folder.\n\
             # If the restore stops half-way, Backup and Restore puts them back on its next start.\n\
             pid\t{}\nstarted\t{:04}-{:02}-{:02} {:02}:{:02}:{:02}\nundo\t{}\n",
            std::process::id(),
            tm.year,
            tm.month,
            tm.day,
            tm.hour,
            tm.min,
            tm.sec,
            esc(undo_path.as_os_str().as_bytes()),
        );
        file.write_all(head.as_bytes())?;
        file.sync_all()?;
        undo.sync()?;
        Ok(Journal {
            file,
            recs: Vec::new(),
        })
    }

    fn line(&mut self, text: &str) -> io::Result<()> {
        self.file.write_all(format!("{text}\n").as_bytes())?;
        self.file.sync_data()
    }

    fn root(&mut self, idx: usize, path: &Path) -> io::Result<()> {
        self.line(&format!("root\t{idx}\t{}", esc(path.as_os_str().as_bytes())))
    }

    fn rec(&mut self, r: Rec) -> io::Result<()> {
        let text = match &r {
            Rec::MkdirPath(p) => format!("mkdir-path\t{}", esc(p.as_os_str().as_bytes())),
            Rec::Mkdir { root, rel } => format!("mkdir\t{root}\t{}", rel_str(rel)),
            Rec::Stage { root, rel } => format!("stage\t{root}\t{}", rel_str(rel)),
            Rec::Replace { root, rel, ino, undo } => {
                format!("replace\t{root}\t{}\t{ino}\t{}", rel_str(rel), rel_str(undo))
            }
            Rec::Create { root, rel, ino } => format!("create\t{root}\t{}\t{ino}", rel_str(rel)),
        };
        self.line(&text)?;
        self.recs.push(r);
        Ok(())
    }
}

/// Parsed journal: root paths, records and the last status line.
struct ParsedJournal {
    roots: Vec<(usize, PathBuf)>,
    recs: Vec<Rec>,
    status: Option<String>,
}

fn parse_journal(text: &str) -> ParsedJournal {
    let mut out = ParsedJournal {
        roots: Vec::new(),
        recs: Vec::new(),
        status: None,
    };
    let path_of = |s: &str| unesc(s).map(|b| PathBuf::from(OsString::from_vec(b)));
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let num = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok());
        let rel = |i: usize| f.get(i).and_then(|v| rel_parse(v));
        match f[0] {
            "root" => {
                if let (Some(i), Some(p)) = (num(1), f.get(2).and_then(|v| path_of(v))) {
                    out.roots.push((i as usize, p));
                }
            }
            "mkdir-path" => {
                if let Some(p) = f.get(1).and_then(|v| path_of(v)) {
                    out.recs.push(Rec::MkdirPath(p));
                }
            }
            "mkdir" | "stage" => {
                if let (Some(root), Some(rel)) = (num(1), rel(2)) {
                    let root = root as usize;
                    out.recs.push(if f[0] == "mkdir" {
                        Rec::Mkdir { root, rel }
                    } else {
                        Rec::Stage { root, rel }
                    });
                }
            }
            "replace" => {
                if let (Some(root), Some(rel), Some(ino), Some(undo)) =
                    (num(1), rel(2), num(3), rel(4))
                {
                    out.recs.push(Rec::Replace {
                        root: root as usize,
                        rel,
                        ino,
                        undo,
                    });
                }
            }
            "create" => {
                if let (Some(root), Some(rel), Some(ino)) = (num(1), rel(2), num(3)) {
                    out.recs.push(Rec::Create {
                        root: root as usize,
                        rel,
                        ino,
                    });
                }
            }
            "done" | "rolled-back" | "recovered" | "rollback-incomplete" => {
                out.status = Some(f[0].to_string());
            }
            _ => {}
        }
    }
    out
}

fn split_leaf(rel: &[OsString]) -> Option<(&[OsString], &OsStr)> {
    let (leaf, parent) = rel.split_last()?;
    Some((parent, leaf.as_os_str()))
}

/// Walk `rel` below `root`; `Ok(None)` when a folder on the way does not exist.
fn walk_existing(root: &Dir, rel: &[OsString]) -> io::Result<Option<Dir>> {
    let mut d = root.dup()?;
    for c in rel {
        match d.sub(c) {
            Ok(x) => d = x,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(Some(d))
}

/// Walk `rel` below `root`, creating missing folders (never following symlinks).
/// `made` gets the relative path of every folder this call created, outermost first.
fn walk_create(root: &Dir, rel: &[OsString], made: &mut Vec<Vec<OsString>>) -> io::Result<Dir> {
    let mut d = root.dup()?;
    for (i, c) in rel.iter().enumerate() {
        if d.mkdir(c, 0o777)? {
            made.push(rel[..=i].to_vec());
        }
        d = d.sub(c)?;
    }
    Ok(d)
}

/// Copy one file or symlink to `dst_dir/dst_name` (new name, never replacing).
fn copy_entry(
    src_dir: &Dir,
    src_name: &OsStr,
    st: &Stat,
    dst_dir: &Dir,
    dst_name: &OsStr,
    mode: u32,
) -> io::Result<()> {
    if st.is_symlink() {
        let target = src_dir.read_link(src_name)?;
        return dst_dir.symlink(&target, dst_name);
    }
    let mut sf = src_dir.open_read(src_name)?;
    let res = (|| {
        let mut df = dst_dir.create_new(dst_name, 0o600)?;
        rfs::copy_data(&mut sf, &mut df)?;
        rfs::set_mode_times(&df, mode, Some(st))
    })();
    if res.is_err() {
        let _ = dst_dir.unlink(dst_name);
    }
    res
}

fn tmp_name(leaf: &OsStr, seq: &mut u32) -> OsString {
    let base: String = leaf.to_string_lossy().chars().take(40).collect();
    *seq = seq.wrapping_add(1);
    OsString::from(format!(".{base}.{}.{}.nfua-restore", std::process::id(), seq))
}

/// Undo every journaled change, newest first. Returns what could not be undone.
fn rollback(recs: &[Rec], roots: &[Option<Dir>], undo: &Dir) -> Vec<String> {
    let mut problems = Vec::new();
    let root_of = |i: usize| roots.get(i).and_then(Option::as_ref);
    let mut seq = 0u32;
    for r in recs.iter().rev() {
        let res: io::Result<()> = (|| match r {
            Rec::MkdirPath(p) => {
                let _ = fs::remove_dir(p);
                Ok(())
            }
            Rec::Mkdir { root, rel } => {
                let (Some(rd), Some((parent, leaf))) = (root_of(*root), split_leaf(rel)) else {
                    return Ok(());
                };
                if let Some(d) = walk_existing(rd, parent)? {
                    // A folder that is not empty now holds something else: leave it.
                    let _ = d.rmdir(leaf);
                }
                Ok(())
            }
            Rec::Stage { root, rel } | Rec::Create { root, rel, .. } => {
                let (Some(rd), Some((parent, leaf))) = (root_of(*root), split_leaf(rel)) else {
                    return Err(io::Error::other("folder is gone"));
                };
                let Some(d) = walk_existing(rd, parent)? else {
                    return Ok(());
                };
                let ours = match r {
                    Rec::Create { ino, .. } => d.stat(leaf)?.is_some_and(|s| s.ino == *ino),
                    _ => d.stat(leaf)?.is_some(),
                };
                if ours {
                    d.unlink(leaf)?;
                }
                Ok(())
            }
            Rec::Replace { root, rel, undo: urel, .. } => {
                let (Some(rd), Some((parent, leaf)), Some((uparent, uleaf))) =
                    (root_of(*root), split_leaf(rel), split_leaf(urel))
                else {
                    return Err(io::Error::other("folder is gone"));
                };
                let d = walk_existing(rd, parent)?
                    .ok_or_else(|| io::Error::other("folder is gone"))?;
                let ud = walk_existing(undo, uparent)?
                    .ok_or_else(|| io::Error::other("saved copy is gone"))?;
                let ust = ud
                    .stat(uleaf)?
                    .ok_or_else(|| io::Error::other("saved copy is gone"))?;
                match ud.rename(uleaf, &d, leaf) {
                    Ok(()) => Ok(()),
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                        let tmp = tmp_name(leaf, &mut seq);
                        copy_entry(&ud, uleaf, &ust, &d, &tmp, ust.perm())?;
                        if let Err(e) = d.rename(&tmp, &d, leaf) {
                            let _ = d.unlink(&tmp);
                            return Err(e);
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
        })();
        if let Err(e) = res {
            let what = match r {
                Rec::MkdirPath(p) => p.display().to_string(),
                Rec::Mkdir { rel, .. }
                | Rec::Stage { rel, .. }
                | Rec::Replace { rel, .. }
                | Rec::Create { rel, .. } => rel_str(rel),
            };
            problems.push(format!("{what}: {e}"));
        }
    }
    problems
}

/// Put back the changes of restores that stopped half-way (the process died or the
/// computer lost power). Looks in `<state>/restore-undo/*` and
/// `<state>/settings-before-restore-*`. Returns one line per journal it handled.
pub fn recover_interrupted(state_dir: &Path) -> Vec<String> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(state_dir.join("restore-undo")) {
        cands.extend(rd.flatten().map(|e| e.path()));
    }
    if let Ok(rd) = fs::read_dir(state_dir) {
        cands.extend(
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("settings-before-restore-"))
                .map(|e| e.path()),
        );
    }
    cands.sort();
    let mut out = Vec::new();
    for dir in cands {
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let jpath = dir.join(JOURNAL_NAME);
        let Ok(mut jf) = OpenOptions::new()
            .read(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&jpath)
        else {
            continue;
        };
        // A running restore holds this lock; only a dead one's journal is free.
        if rfs::lock_file(&jf, false).is_err() {
            continue;
        }
        let mut text = String::new();
        if io::Read::read_to_string(&mut jf, &mut text).is_err() {
            continue;
        }
        let pj = parse_journal(&text);
        if pj.status.is_some() || safety::check_write(&dir).is_err() {
            continue;
        }
        let Ok(undo) = Dir::open(&dir) else {
            continue;
        };
        let max = pj.roots.iter().map(|(i, _)| *i + 1).max().unwrap_or(0);
        let mut roots: Vec<Option<Dir>> = (0..max).map(|_| None).collect();
        for (i, p) in &pj.roots {
            roots[*i] = Dir::open(p).ok();
        }
        let problems = rollback(&pj.recs, &roots, &undo);
        let status = if problems.is_empty() {
            "recovered"
        } else {
            "rollback-incomplete"
        };
        let _ = jf.write_all(format!("{status}\n").as_bytes());
        let _ = jf.sync_data();
        out.push(format!("{}: {status}", dir.display()));
    }
    out
}

/// Remove finished undo folders under `<base>` older than [`UNDO_KEEP_DAYS`].
fn prune_finished(base: &Path) {
    let Ok(rd) = fs::read_dir(base) else {
        return;
    };
    let now = now_unix();
    for e in rd.flatten() {
        let dir = e.path();
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let jpath = dir.join(JOURNAL_NAME);
        let Ok(meta) = fs::symlink_metadata(&jpath) else {
            continue;
        };
        let age_days = (now - meta.mtime() as f64) / 86_400.0;
        if age_days < UNDO_KEEP_DAYS {
            continue;
        }
        let finished = fs::read_to_string(&jpath).is_ok_and(|t| {
            matches!(
                parse_journal(&t).status.as_deref(),
                Some("done" | "rolled-back" | "recovered")
            )
        });
        if finished && safety::check_write(&dir).is_ok() {
            let _ = crate::engine::rmtree(&dir);
        }
    }
}

// =========================================================================
// Restore engine
// =========================================================================

/// Options of one restore run.
pub struct Opts<'a> {
    pub to: Option<&'a Path>,
    pub conflict: &'a str,
    pub when: Option<f64>,
    pub dry: bool,
    pub home: Option<&'a Path>,
    /// Keep the replaced files in this folder (it also holds the journal).
    pub save_to: Option<&'a Path>,
    /// Parent of per-run undo folders; `<state>/restore-undo` when unset.
    pub undo_base: Option<&'a Path>,
    pub stop: Option<&'a dyn Fn() -> bool>,
    pub progress: Option<&'a mut dyn FnMut(u64, u64)>,
}

impl<'a> Opts<'a> {
    pub fn new(conflict: &'a str, dry: bool) -> Self {
        Opts {
            to: None,
            conflict,
            when: None,
            dry,
            home: None,
            save_to: None,
            undo_base: None,
            stop: None,
            progress: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    /// Folder that exists already.
    DirOk,
    /// Folder to create.
    Mkdir,
    New,
    Replace,
    Both,
}

struct Entry {
    /// Components below the snapshot root.
    src: Vec<OsString>,
    st: Stat,
    root: usize,
    /// Components below the destination root.
    rel: Vec<OsString>,
    /// Final name for `Both`, else the last component of `rel`.
    name: OsString,
    dst: PathBuf,
    act: Act,
    cfg: bool,
    dev: u64,
    old_size: u64,
    tmp: Option<OsString>,
    tmp_ino: u64,
}

struct Root {
    path: PathBuf,
    dir: Option<Dir>,
}

#[derive(Default)]
struct Tally {
    new: u64,
    replaced: u64,
    both: u64,
    skipped: u64,
    same: u64,
    failed: u64,
    folders: u64,
    bytes: u64,
    errors: Vec<String>,
    examples: Vec<Value>,
}

impl Tally {
    fn fail(&mut self, what: &Path, e: impl std::fmt::Display) {
        self.failed += 1;
        if self.errors.len() < 50 {
            self.errors.push(format!("{}: {e}", what.display()));
        }
    }

    fn note(&mut self, msg: String) {
        if self.errors.len() < 50 {
            self.errors.push(msg);
        }
    }
}

struct SrcEnt {
    item: String,
    comps: Vec<OsString>,
    /// Components below the selected item.
    rel: Vec<OsString>,
    st: Stat,
}

fn walk_err(e: &io::Error) -> String {
    if rfs::is_link_or_notdir(e) {
        "a folder on the way is a symbolic link or not a folder".to_string()
    } else {
        e.to_string()
    }
}

/// Every selected item and everything below it, read through directory handles. An item
/// that is missing or unreadable is a failure, never silently dropped.
fn walk_source(snap: &Dir, snap_path: &Path, items: &[String], t: &mut Tally) -> Vec<SrcEnt> {
    let mut out = Vec::new();
    for item in items {
        let Ok(clean) = check_item(item) else {
            continue;
        };
        let comps: Vec<OsString> = clean.split('/').map(OsString::from).collect();
        let shown = snap_path.join(&clean);
        let (parent, leaf) = comps.split_at(comps.len() - 1);
        let pdir = match snap.walk(parent) {
            Ok(d) => d,
            Err(e) => {
                t.fail(&shown, walk_err(&e));
                continue;
            }
        };
        let st = match pdir.stat(&leaf[0]) {
            Ok(Some(st)) => st,
            Ok(None) => {
                t.fail(&shown, say("цього немає в цій версії", "not in this version"));
                continue;
            }
            Err(e) => {
                t.fail(&shown, e);
                continue;
            }
        };
        out.push(SrcEnt {
            item: clean.clone(),
            comps: comps.clone(),
            rel: Vec::new(),
            st,
        });
        if st.is_dir() {
            match pdir.sub(&leaf[0]) {
                Ok(d) => walk_tree(&d, &clean, &comps, &[], snap_path, &mut out, t),
                Err(e) => t.fail(&shown, walk_err(&e)),
            }
        }
    }
    out
}

fn walk_tree(
    dir: &Dir,
    item: &str,
    comps: &[OsString],
    rel: &[OsString],
    snap_path: &Path,
    out: &mut Vec<SrcEnt>,
    t: &mut Tally,
) {
    let here = || {
        let mut p = snap_path.to_path_buf();
        p.extend(comps.iter());
        p
    };
    let mut names = match dir.entries() {
        Ok(n) => n,
        Err(e) => {
            t.fail(&here(), e);
            return;
        }
    };
    names.sort();
    let mut dirs: Vec<(OsString, Stat)> = Vec::new();
    for name in names {
        let st = match dir.stat(&name) {
            Ok(Some(st)) => st,
            Ok(None) => {
                t.fail(&here().join(&name), "vanished while reading");
                continue;
            }
            Err(e) => {
                t.fail(&here().join(&name), e);
                continue;
            }
        };
        if st.is_dir() {
            dirs.push((name, st));
            continue;
        }
        let mut c = comps.to_vec();
        c.push(name.clone());
        let mut r = rel.to_vec();
        r.push(name);
        out.push(SrcEnt {
            item: item.to_string(),
            comps: c,
            rel: r,
            st,
        });
    }
    for (name, st) in dirs {
        let mut c = comps.to_vec();
        c.push(name.clone());
        let mut r = rel.to_vec();
        r.push(name.clone());
        out.push(SrcEnt {
            item: item.to_string(),
            comps: c.clone(),
            rel: r.clone(),
            st,
        });
        match dir.sub(&name) {
            Ok(d) => walk_tree(&d, item, &c, &r, snap_path, out, t),
            Err(e) => t.fail(&here().join(&name), walk_err(&e)),
        }
    }
}

/// Same type, same permission bits and the same bytes (or the same link target).
fn same_content(snap: &Dir, e: &SrcEnt, dparent: &Dir, leaf: &OsStr, dst: &Stat, cfg: bool) -> bool {
    let Some((sparent, sleaf)) = split_leaf(&e.comps) else {
        return false;
    };
    let Ok(sdir) = snap.walk(sparent) else {
        return false;
    };
    if e.st.is_symlink() && dst.is_symlink() {
        return match (sdir.read_link(sleaf), dparent.read_link(leaf)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
    }
    let want_mode = if cfg { 0o600 } else { e.st.perm() };
    if !(e.st.is_file() && dst.is_file() && e.st.size == dst.size && dst.perm() == want_mode) {
        return false;
    }
    match (sdir.open_read(sleaf), dparent.open_read(leaf)) {
        (Ok(mut a), Ok(mut b)) => rfs::same_bytes(&mut a, &mut b).unwrap_or(false),
        _ => false,
    }
}

/// Undo folder + journal of a real (not dry) run.
struct Txn {
    path: PathBuf,
    dir: Dir,
    journal: Journal,
}

fn open_txn(save_to: Option<&Path>, base: &Path) -> Result<Txn, String> {
    let (path, dir) = if let Some(sv) = save_to {
        safety::check_write(sv)?;
        paths::create_dir_0700(sv).map_err(|e| format!("{}: {e}", sv.display()))?;
        let d = Dir::open(sv).map_err(|e| format!("{}: {e}", sv.display()))?;
        (sv.to_path_buf(), d)
    } else {
        safety::check_write(base)?;
        paths::create_dir_0700(base).map_err(|e| format!("{}: {e}", base.display()))?;
        let bd = Dir::open(base).map_err(|e| format!("{}: {e}", base.display()))?;
        let stem = format!("{}-{}", format_stamp(None), std::process::id());
        let mut name = OsString::from(&stem);
        let mut n = 2;
        while !bd
            .mkdir(&name, 0o700)
            .map_err(|e| format!("{}: {e}", base.display()))?
        {
            name = OsString::from(format!("{stem}-{n}"));
            n += 1;
        }
        let d = bd.sub(&name).map_err(|e| format!("{}: {e}", base.display()))?;
        (base.join(&name), d)
    };
    let journal = Journal::create(&dir, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Txn { path, dir, journal })
}

/// Anchor a destination root, creating the missing folders of `path` when `txn` is set.
fn anchor(path: &Path, txn: Option<&mut Txn>) -> io::Result<Option<Dir>> {
    let comps = abs_comps(path);
    let mut k = comps.len();
    let (mut d, found) = loop {
        let mut p = PathBuf::from("/");
        p.extend(comps[..k].iter());
        match Dir::open(&p) {
            Ok(d) => break (d, k),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) && k > 0 => k -= 1,
            Err(e) => return Err(e),
        }
    };
    if found == comps.len() {
        return Ok(Some(d));
    }
    let Some(txn) = txn else {
        return Ok(None);
    };
    for i in found..comps.len() {
        if d.mkdir(&comps[i], 0o777)? {
            let mut p = PathBuf::from("/");
            p.extend(comps[..=i].iter());
            txn.journal.rec(Rec::MkdirPath(p))?;
        }
        d = d.sub(&comps[i])?;
    }
    Ok(Some(d))
}

/// Perform a real or dry-run restore matching `nfua_backup.restore.run`.
#[allow(clippy::too_many_arguments)]
pub fn run(
    snap: &Path,
    items: &[String],
    to: Option<&Path>,
    conflict: &str,
    when_opt: Option<f64>,
    dry: bool,
    home_opt: Option<&Path>,
    save_to: Option<&Path>,
) -> Result<Map<String, Value>, String> {
    let mut o = Opts::new(conflict, dry);
    o.to = to;
    o.when = when_opt;
    o.home = home_opt;
    o.save_to = save_to;
    run_opts(snap, items, o)
}

/// [`run`] with cancel and progress hooks.
pub fn run_opts(snap: &Path, items: &[String], o: Opts<'_>) -> Result<Map<String, Value>, String> {
    if !CONFLICTS.contains(&o.conflict) {
        return Err(format!("conflict must be one of {}", CONFLICTS.join(", ")));
    }
    let mut fail_at = None;
    if !o.dry {
        safety::require()?;
        if o.undo_base.is_none() {
            let state = settings::state_dir();
            recover_interrupted(&state);
            prune_finished(&state.join("restore-undo"));
        }
        if safety::in_harness() {
            fail_at = std::env::var("NFUA_BACKUP_TEST_FAIL_RESTORE_AT")
                .ok()
                .and_then(|v| v.parse::<usize>().ok());
        }
    }
    run_inner(snap, items, o, fail_at)
}

fn run_inner(
    snap: &Path,
    items: &[String],
    mut o: Opts<'_>,
    fail_at: Option<usize>,
) -> Result<Map<String, Value>, String> {
    if !CONFLICTS.contains(&o.conflict) {
        return Err(format!("conflict must be one of {}", CONFLICTS.join(", ")));
    }
    for it in items {
        check_item(it)?;
    }
    let conflict = o.conflict;
    let dry = o.dry;
    let when = o.when.unwrap_or_else(now_unix);
    let h = o
        .home
        .map(safety::realpath_lenient)
        .unwrap_or_else(settings::home);
    let to_real = o.to.map(safety::realpath_lenient);
    let stopped = |o: &Opts<'_>| o.stop.is_some_and(|f| f());

    let snap_dir = Dir::open(snap).map_err(|e| format!("{}: {e}", snap.display()))?;
    let mut txn = if dry {
        None
    } else {
        let base = o
            .undo_base
            .map(Path::to_path_buf)
            .unwrap_or_else(|| settings::state_dir().join("restore-undo"));
        Some(open_txn(o.save_to, &base)?)
    };

    let mut t = Tally::default();
    let srcs = walk_source(&snap_dir, snap, items, &mut t);

    // ---- Plan -----------------------------------------------------------------------
    let mut roots: Vec<Root> = Vec::new();
    let mut root_idx: HashMap<PathBuf, usize> = HashMap::new();
    let mut seen: HashSet<(usize, Vec<OsString>)> = HashSet::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut free_by_dev: HashMap<u64, (u64, PathBuf)> = HashMap::new();
    for e in &srcs {
        let kind = e.item.split('/').next().unwrap_or("home");
        let rest: Vec<OsString> = e.item.split('/').skip(1).map(OsString::from).collect();
        let (root_path, sub_kind) = match (&to_real, kind) {
            (Some(tr), k) => (tr.clone(), Some(k)),
            (None, "home") => (h.clone(), None),
            (None, _) => (PathBuf::from("/"), None),
        };
        let key = match sub_kind {
            Some(k) => root_path.join(k),
            None => root_path.clone(),
        };
        let mut rel = rest.clone();
        rel.extend(e.rel.iter().cloned());
        let mut dst = key.clone();
        dst.extend(rel.iter());
        if is_lock_file(&dst) {
            t.skipped += 1;
            continue;
        }
        if to_real.is_none() && own_file(&dst, &h) {
            continue;
        }
        if !dry {
            if let Err(why) = safety::check_write(&dst) {
                t.fail(&dst, why);
                continue;
            }
        }
        let ri = match root_idx.get(&key) {
            Some(i) => *i,
            None => {
                let anchored: io::Result<Option<Dir>> = (|| {
                    let base = anchor(&root_path, txn.as_mut())?;
                    match (base, sub_kind) {
                        (Some(b), Some(k)) => {
                            let k = OsStr::new(k);
                            if let Some(tx) = txn.as_mut() {
                                if b.mkdir(k, 0o777)? {
                                    tx.journal.rec(Rec::MkdirPath(key.clone()))?;
                                }
                                return b.sub(k).map(Some);
                            }
                            match b.sub(k) {
                                Ok(d) => Ok(Some(d)),
                                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
                                Err(e) => Err(e),
                            }
                        }
                        (b, _) => Ok(b),
                    }
                })();
                let dir = match anchored {
                    Ok(d) => d,
                    Err(err) => {
                        let why = if rfs::is_link_or_notdir(&err) {
                            "destination subtree escapes target".to_string()
                        } else {
                            err.to_string()
                        };
                        t.fail(&key, why);
                        continue;
                    }
                };
                if !dry && dir.is_none() {
                    t.fail(&key, "destination folder is missing");
                    continue;
                }
                let i = roots.len();
                if let Some(tx) = txn.as_mut() {
                    if let Err(err) = tx.journal.root(i, &key) {
                        t.fail(&key, err);
                        continue;
                    }
                }
                roots.push(Root {
                    path: key.clone(),
                    dir,
                });
                root_idx.insert(key.clone(), i);
                i
            }
        };
        if !seen.insert((ri, rel.clone())) {
            continue;
        }
        let cfg = is_nfua_config_target(&dst, &h);
        let is_link = e.st.is_symlink();
        let is_dir = e.st.is_dir();

        if is_link {
            if cfg {
                t.fail(&dst, "refusing symlink restore into NFUA config");
                continue;
            }
            let target = match split_leaf(&e.comps)
                .ok_or_else(|| io::Error::other("bad path"))
                .and_then(|(p, l)| snap_dir.walk(p)?.read_link(l))
            {
                Ok(t) => t,
                Err(err) => {
                    t.fail(&dst, err);
                    continue;
                }
            };
            let scope = match (&to_real, kind) {
                (None, "root") => {
                    let base = destination(&e.item, None, Some(&h)).unwrap_or_default();
                    let item_root = safety::realpath_lenient(&base);
                    if e.rel.is_empty() {
                        item_root
                            .parent()
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| PathBuf::from("/"))
                    } else {
                        item_root
                    }
                }
                _ => safety::realpath_lenient(&key),
            };
            let parent_real =
                safety::realpath_lenient(dst.parent().unwrap_or_else(|| Path::new("/")));
            if !inside(&scope, &parent_real.join(&target)) {
                t.fail(
                    &dst,
                    format!(
                        "symlink escapes restore destination: {} -> {}",
                        dst.display(),
                        Path::new(&target).display()
                    ),
                );
                continue;
            }
        } else if !is_dir && !e.st.is_file() {
            t.skipped += 1;
            t.note(format!("{}: not a regular file, skipped", dst.display()));
            continue;
        }

        let rdir = roots[ri].dir.as_ref();
        let Some((rparent, leaf)) = split_leaf(&rel) else {
            // The destination root itself.
            if is_dir {
                t.folders += 1;
            } else {
                t.fail(&dst, "a folder is in the way");
            }
            continue;
        };
        let pdir = match rdir.map(|r| walk_existing(r, rparent)) {
            None => None,
            Some(Ok(d)) => d,
            Some(Err(err)) => {
                let why = if rfs::is_link_or_notdir(&err) {
                    format!("destination parent is a symlink or not a folder: {}", dst.display())
                } else {
                    err.to_string()
                };
                t.fail(&dst, why);
                continue;
            }
        };
        let dst_st = match pdir.as_ref().map(|p| p.stat(leaf)) {
            None => None,
            Some(Ok(s)) => s,
            Some(Err(err)) => {
                t.fail(&dst, err);
                continue;
            }
        };
        let probe = pdir.as_ref().or(rdir);
        let dev = match probe.map(Dir::fstat) {
            Some(Ok(s)) => s.dev,
            _ => 0,
        };
        if !dry && !free_by_dev.contains_key(&dev) {
            if let Some(Ok(free)) = probe.map(Dir::avail_bytes) {
                let place = dst.parent().unwrap_or_else(|| Path::new("/")).to_path_buf();
                free_by_dev.insert(dev, (free, place));
            }
        }
        let mut ent = Entry {
            src: e.comps.clone(),
            st: e.st,
            root: ri,
            rel: rel.clone(),
            name: leaf.to_os_string(),
            dst: dst.clone(),
            act: Act::New,
            cfg,
            dev,
            old_size: 0,
            tmp: None,
            tmp_ino: 0,
        };

        if is_dir {
            match dst_st {
                None => ent.act = Act::Mkdir,
                Some(s) if s.is_dir() => ent.act = Act::DirOk,
                Some(s) if s.is_symlink() => {
                    t.fail(&dst, format!("destination is a symlink: {}", dst.display()));
                    continue;
                }
                Some(_) => {
                    t.fail(&dst, "a file is in the way of a folder");
                    continue;
                }
            }
            t.folders += 1;
            entries.push(ent);
            continue;
        }

        match dst_st {
            None => {
                t.new += 1;
            }
            Some(ds) => {
                let pd = pdir.as_ref().expect("stat came from the parent");
                if same_content(&snap_dir, e, pd, leaf, &ds, cfg) {
                    t.same += 1;
                    continue;
                }
                match conflict {
                    "skip" => {
                        t.skipped += 1;
                        continue;
                    }
                    "keep_both" => {
                        let target = both_name(&dst, when);
                        if t.examples.len() < 20 {
                            t.examples.push(json!({
                                "from": snap.join(PathBuf::from_iter(e.comps.iter())).to_string_lossy(),
                                "to": target.to_string_lossy(),
                                "what": "keep_both",
                            }));
                        }
                        if !dry {
                            if let Err(why) = safety::check_write(&target) {
                                t.fail(&target, why);
                                continue;
                            }
                        }
                        ent.name = target
                            .file_name()
                            .map(OsStr::to_os_string)
                            .unwrap_or_else(|| leaf.to_os_string());
                        ent.dst = target;
                        ent.act = Act::Both;
                        t.both += 1;
                    }
                    _ => {
                        if ds.is_dir() {
                            t.skipped += 1;
                            t.note(format!("a folder is in the way: {}", dst.display()));
                            continue;
                        }
                        ent.act = Act::Replace;
                        ent.old_size = ds.size;
                        t.replaced += 1;
                    }
                }
            }
        }
        if !is_link {
            t.bytes += e.st.size;
        }
        entries.push(ent);
    }

    let mut out = Map::new();
    let finish = |t: Tally, out: &mut Map<String, Value>| {
        out.insert("new".into(), json!(t.new));
        out.insert("replaced".into(), json!(t.replaced));
        out.insert("both".into(), json!(t.both));
        out.insert("skipped".into(), json!(t.skipped));
        out.insert("same".into(), json!(t.same));
        out.insert("failed".into(), json!(t.failed));
        out.insert("folders".into(), json!(t.folders));
        out.insert("bytes".into(), json!(t.bytes));
        out.insert("errors".into(), json!(t.errors));
        out.insert("examples".into(), json!(t.examples));
    };
    let Some(mut txn) = txn else {
        finish(t, &mut out);
        return Ok(out);
    };

    // ---- Free space -------------------------------------------------------------------
    if t.failed == 0 {
        let mut need: HashMap<u64, u64> = HashMap::new();
        let undo_dev = txn.dir.fstat().map(|s| s.dev).unwrap_or(u64::MAX);
        for e in &entries {
            if matches!(e.act, Act::New | Act::Replace | Act::Both) {
                *need.entry(e.dev).or_default() += round_block(e.st.size);
            }
            if e.act == Act::Replace && e.dev != undo_dev {
                *need.entry(undo_dev).or_default() += round_block(e.old_size);
            }
        }
        if let Ok(free) = txn.dir.avail_bytes() {
            free_by_dev.insert(undo_dev, (free, txn.path.clone()));
        }
        let mut refuse = None;
        let mut devs: Vec<(u64, u64)> = need.into_iter().collect();
        devs.sort();
        for (dev, bytes) in devs {
            if let Some((free, place)) = free_by_dev.get(&dev) {
                let want = space_needed(bytes);
                if want > *free {
                    refuse = Some(space_error(place, want, *free));
                    break;
                }
            }
        }
        if let Some(msg) = refuse {
            let dirs: Vec<Option<Dir>> = roots.into_iter().map(|r| r.dir).collect();
            rollback(&txn.journal.recs, &dirs, &txn.dir);
            let _ = txn.journal.line("rolled-back");
            drop(txn.journal);
            let _ = crate::engine::rmtree(&txn.path);
            return Err(msg);
        }
    }

    // ---- Stage, then commit -----------------------------------------------------------
    let writes = entries
        .iter()
        .filter(|e| matches!(e.act, Act::New | Act::Replace | Act::Both))
        .count() as u64;
    let total = writes * 2 + entries.iter().filter(|e| e.act == Act::Mkdir).count() as u64;
    let mut done = 0u64;
    let mut seq = 0u32;
    let mut cancelled = false;
    let mut synced: HashSet<(usize, Vec<OsString>)> = HashSet::new();
    let res: Result<(), String> = if t.failed > 0 {
        Err(String::new())
    } else {
        (|| {
            for e in entries.iter_mut() {
                if stopped(&o) {
                    cancelled = true;
                    return Err(cancelled_text());
                }
                if matches!(e.act, Act::DirOk) {
                    continue;
                }
                let root = roots[e.root].dir.as_ref().ok_or("destination folder is missing")?;
                let (rparent, leaf) = split_leaf(&e.rel).ok_or("bad destination")?;
                let r: io::Result<()> = (|| {
                    let mut made = Vec::new();
                    let built = walk_create(root, rparent, &mut made);
                    for m in made {
                        txn.journal.rec(Rec::Mkdir { root: e.root, rel: m })?;
                    }
                    let pdir = built?;
                    if e.act == Act::Mkdir {
                        if pdir.mkdir(leaf, 0o777)? {
                            txn.journal.rec(Rec::Mkdir { root: e.root, rel: e.rel.clone() })?;
                        } else if !pdir.stat(leaf)?.is_some_and(|s| s.is_dir()) {
                            return Err(io::Error::other("a file is in the way of a folder"));
                        }
                        return Ok(());
                    }
                    let tmp = tmp_name(leaf, &mut seq);
                    let mut trel = rparent.to_vec();
                    trel.push(tmp.clone());
                    txn.journal.rec(Rec::Stage { root: e.root, rel: trel })?;
                    let (sp, sl) = split_leaf(&e.src).ok_or_else(|| io::Error::other("bad path"))?;
                    let sdir = snap_dir.walk(sp)?;
                    let mode = if e.cfg { 0o600 } else { e.st.perm() };
                    copy_entry(&sdir, sl, &e.st, &pdir, &tmp, mode)?;
                    e.tmp_ino = pdir.stat(&tmp)?.map(|s| s.ino).unwrap_or(0);
                    e.tmp = Some(tmp);
                    Ok(())
                })();
                r.map_err(|err| format!("{}: {}", e.dst.display(), walk_err(&err)))?;
                done += 1;
                if let Some(p) = o.progress.as_mut() {
                    p(done, total);
                }
            }
            let mut commits = 0usize;
            for e in entries.iter() {
                let Some(tmp) = e.tmp.as_ref() else {
                    continue;
                };
                if stopped(&o) {
                    cancelled = true;
                    return Err(cancelled_text());
                }
                if fail_at == Some(commits) {
                    return Err(format!("{}: simulated failure", e.dst.display()));
                }
                let root = roots[e.root].dir.as_ref().ok_or("destination folder is missing")?;
                let (rparent, leaf) = split_leaf(&e.rel).ok_or("bad destination")?;
                let r: io::Result<()> = (|| {
                    let pdir = walk_existing(root, rparent)?
                        .ok_or_else(|| io::Error::other("folder vanished"))?;
                    let _lock = if e.cfg {
                        let mut ln = leaf.to_os_string();
                        ln.push(".lock");
                        let lf = pdir.open_lock(&ln)?;
                        let meta = lf.metadata()?;
                        if !meta.file_type().is_file() || meta.uid() != paths::effective_uid() {
                            return Err(io::Error::other("unexpected lock file"));
                        }
                        if meta.permissions().mode() & 0o777 != 0o600 {
                            let _ = lf.set_permissions(fs::Permissions::from_mode(0o600));
                        }
                        rfs::lock_file(&lf, true)?;
                        Some(lf)
                    } else {
                        None
                    };
                    let mut frel = rparent.to_vec();
                    frel.push(e.name.clone());
                    let cur = if e.act == Act::Replace { pdir.stat(leaf)? } else { None };
                    match cur {
                        Some(cs) => {
                            if cs.is_dir() {
                                return Err(io::Error::other("a folder is in the way"));
                            }
                            if !(cs.is_file() || cs.is_symlink()) {
                                return Err(io::Error::other("not a regular file"));
                            }
                            let mut urel: Vec<OsString> = vec![OsString::from(UNDO_FILES)];
                            urel.extend(abs_comps(&roots[e.root].path));
                            urel.extend(e.rel.iter().cloned());
                            let (up, ul) = split_leaf(&urel).expect("non-empty");
                            let mut made = Vec::new();
                            let ud = walk_create(&txn.dir, up, &mut made)?;
                            if ud.stat(ul)?.is_some() {
                                return Err(io::Error::other("saved copy exists already"));
                            }
                            if pdir.link(leaf, &ud, ul).is_err() {
                                copy_entry(&pdir, leaf, &cs, &ud, ul, cs.perm())?;
                            }
                            ud.sync()?;
                            txn.journal.rec(Rec::Replace {
                                root: e.root,
                                rel: frel,
                                ino: e.tmp_ino,
                                undo: urel,
                            })?;
                            pdir.rename(tmp, &pdir, leaf)?;
                        }
                        None => {
                            txn.journal.rec(Rec::Create {
                                root: e.root,
                                rel: frel,
                                ino: e.tmp_ino,
                            })?;
                            pdir.rename_noreplace(tmp, &pdir, &e.name)?;
                        }
                    }
                    if synced.insert((e.root, rparent.to_vec())) {
                        let _ = pdir.sync();
                    }
                    Ok(())
                })();
                r.map_err(|err| format!("{}: {}", e.dst.display(), walk_err(&err)))?;
                commits += 1;
                done += 1;
                if let Some(p) = o.progress.as_mut() {
                    p(done, total);
                }
            }
            // Folders that only got new entries late: make every touched folder durable.
            for e in entries.iter().filter(|e| e.tmp.is_some()) {
                if let (Some(root), Some((rparent, _))) =
                    (roots[e.root].dir.as_ref(), split_leaf(&e.rel))
                {
                    if synced.insert((e.root, rparent.to_vec())) {
                        if let Ok(Some(d)) = walk_existing(root, rparent) {
                            let _ = d.sync();
                        }
                    }
                }
            }
            Ok(())
        })()
    };

    let replaced_any = entries.iter().any(|e| e.act == Act::Replace && e.tmp.is_some());
    match res {
        Ok(()) => {
            let _ = txn.journal.line("done");
            if replaced_any {
                let p = txn.path.to_string_lossy().to_string();
                if o.save_to.is_some() {
                    out.insert("saved_to".into(), json!(p));
                }
                out.insert("undo_dir".into(), json!(p));
            } else {
                drop(txn.journal);
                let _ = crate::engine::rmtree(&txn.path);
            }
            finish(t, &mut out);
        }
        Err(msg) => {
            let dirs: Vec<Option<Dir>> = roots.into_iter().map(|r| r.dir).collect();
            let problems = rollback(&txn.journal.recs, &dirs, &txn.dir);
            let _ = txn
                .journal
                .line(if problems.is_empty() { "rolled-back" } else { "rollback-incomplete" });
            if !msg.is_empty() {
                if !cancelled {
                    t.failed += 1;
                }
                t.errors.insert(0, msg);
            }
            for p in &problems {
                t.note(format!("could not put back {p}"));
            }
            out.insert("rolled_back".into(), json!(true));
            out.insert("rollback_incomplete".into(), json!(!problems.is_empty()));
            if replaced_any || !problems.is_empty() {
                out.insert("undo_dir".into(), json!(txn.path.to_string_lossy()));
            } else {
                // Nothing of the user's was moved aside: the journal alone is not worth keeping.
                drop(txn.journal);
                let _ = crate::engine::rmtree(&txn.path);
            }
            if cancelled {
                out.insert("cancelled".into(), json!(true));
            }
            finish(t, &mut out);
        }
    }
    Ok(out)
}

/// List settings items present in a version (for "Restore settings").
pub fn settings_items(exists: &mut dyn FnMut(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for &p in SETTINGS_ITEMS {
        let rel = format!("home/{p}");
        if exists(&rel) {
            out.push(rel);
        }
    }
    for &(_, p, _) in SETTINGS_EXTRA {
        let rel = format!("home/{p}");
        if exists(&rel) {
            out.push(rel);
        }
    }
    out
}

#[cfg(test)]
mod sec_tests {
    use super::*;
    use std::os::unix::fs as unix_fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// Private sandbox: a version (`snap/home/...`), a live home and a state folder.
    struct Sb {
        root: PathBuf,
        snap: PathBuf,
        home: PathBuf,
        undo: PathBuf,
    }

    impl Sb {
        fn new(tag: &str) -> Sb {
            let raw = std::env::temp_dir().join(format!(
                "nfua-restore-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&raw);
            fs::create_dir_all(&raw).unwrap();
            let root = fs::canonicalize(&raw).unwrap();
            let sb = Sb {
                snap: root.join("snap"),
                home: root.join("home"),
                undo: root.join("state/restore-undo"),
                root,
            };
            fs::create_dir_all(sb.snap.join("home")).unwrap();
            fs::create_dir_all(&sb.home).unwrap();
            sb
        }

        fn put(base: &Path, rel: &str, text: &str) {
            let p = base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }

        fn version(&self, rel: &str, text: &str) {
            Self::put(&self.snap.join("home"), rel, text);
        }

        fn live(&self, rel: &str, text: &str) {
            Self::put(&self.home, rel, text);
        }

        fn opts<'a>(&'a self, conflict: &'a str) -> Opts<'a> {
            let mut o = Opts::new(conflict, false);
            o.home = Some(&self.home);
            o.undo_base = Some(&self.undo);
            o
        }

        /// Every entry below `p`: path, kind, bytes (or link target) and permission bits.
        fn tree(p: &Path) -> Vec<(String, String, Vec<u8>, u32)> {
            let mut out = Vec::new();
            fn walk(base: &Path, cur: &Path, out: &mut Vec<(String, String, Vec<u8>, u32)>) {
                let mut names: Vec<_> = fs::read_dir(cur).unwrap().flatten().collect();
                names.sort_by_key(|e| e.file_name());
                for e in names {
                    let p = e.path();
                    let rel = p.strip_prefix(base).unwrap().to_string_lossy().to_string();
                    let m = fs::symlink_metadata(&p).unwrap();
                    let mode = m.permissions().mode() & 0o7777;
                    if m.file_type().is_symlink() {
                        let t = fs::read_link(&p).unwrap();
                        out.push((rel, "link".into(), t.as_os_str().as_bytes().to_vec(), 0));
                    } else if m.is_dir() {
                        out.push((rel, "dir".into(), Vec::new(), mode));
                        walk(base, &p, out);
                    } else {
                        out.push((rel, "file".into(), fs::read(&p).unwrap(), mode));
                    }
                }
            }
            walk(p, p, &mut out);
            out
        }

        fn journal_status(dir: &str) -> Option<String> {
            let text = fs::read_to_string(Path::new(dir).join(JOURNAL_NAME)).unwrap();
            parse_journal(&text).status
        }
    }

    impl Drop for Sb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn n(r: &Map<String, Value>, k: &str) -> u64 {
        r.get(k).and_then(Value::as_u64).unwrap_or(0)
    }

    fn errors(r: &Map<String, Value>) -> String {
        r["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e.as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn three_changed_files(sb: &Sb) {
        for (name, old, new) in [("a", "old a", "NEW A!"), ("b", "old b", "NEW B!"), ("c", "old c", "NEW C!")] {
            sb.live(&format!("Documents/{name}.txt"), old);
            sb.version(&format!("Documents/{name}.txt"), new);
        }
        sb.version("Documents/new/d.txt", "brand new");
        fs::set_permissions(sb.home.join("Documents/b.txt"), fs::Permissions::from_mode(0o640)).unwrap();
    }

    #[test]
    fn replace_rolls_back_every_change_on_failure_mid_restore() {
        let sb = Sb::new("rollback");
        three_changed_files(&sb);
        let before = Sb::tree(&sb.home);

        // Two replacements land, then the third commit fails.
        let r = run_inner(&sb.snap, &["home/Documents".into()], sb.opts("replace"), Some(2)).unwrap();
        assert_eq!(r["rolled_back"], json!(true), "{r:?}");
        assert_eq!(r["rollback_incomplete"], json!(false), "{r:?}");
        assert!(n(&r, "failed") >= 1);
        assert!(errors(&r).contains("simulated failure"), "{}", errors(&r));
        assert_eq!(Sb::tree(&sb.home), before, "live files must be byte-identical");

        let undo = r["undo_dir"].as_str().unwrap();
        assert_eq!(Sb::journal_status(undo).as_deref(), Some("rolled-back"));
    }

    #[test]
    fn cancel_mid_restore_puts_everything_back() {
        let sb = Sb::new("cancel");
        three_changed_files(&sb);
        let before = Sb::tree(&sb.home);
        let stop_now = std::cell::Cell::new(false);
        let mut step = |done: u64, total: u64| {
            // Cancel once half of the commits have landed.
            if done > total / 2 + 2 {
                stop_now.set(true);
            }
        };
        let stop = || stop_now.get();
        let mut o = sb.opts("replace");
        o.progress = Some(&mut step);
        o.stop = Some(&stop);
        let r = run_inner(&sb.snap, &["home/Documents".into()], o, None).unwrap();
        assert!(stop_now.get());
        assert_eq!(r["cancelled"], json!(true), "{r:?}");
        assert_eq!(r["rolled_back"], json!(true));
        assert_eq!(n(&r, "failed"), 0);
        assert_eq!(Sb::tree(&sb.home), before, "live files must be byte-identical");
    }

    #[test]
    fn replace_keeps_undo_copy_and_journal_on_success() {
        let sb = Sb::new("undo");
        sb.live("Documents/a.txt", "old a");
        sb.version("Documents/a.txt", "new a");
        let r = run_inner(&sb.snap, &["home/Documents/a.txt".into()], sb.opts("replace"), None).unwrap();
        assert_eq!(n(&r, "replaced"), 1, "{r:?}");
        assert_eq!(n(&r, "failed"), 0);
        assert_eq!(fs::read_to_string(sb.home.join("Documents/a.txt")).unwrap(), "new a");
        let undo = PathBuf::from(r["undo_dir"].as_str().unwrap());
        assert!(undo.starts_with(&sb.undo));
        let mut kept = undo.join(UNDO_FILES);
        kept.extend(abs_comps(&sb.home));
        assert_eq!(fs::read_to_string(kept.join("Documents/a.txt")).unwrap(), "old a");
        assert_eq!(Sb::journal_status(undo.to_str().unwrap()).as_deref(), Some("done"));
        let journal = fs::read_to_string(undo.join(JOURNAL_NAME)).unwrap();
        assert!(journal.contains("replace\t0\tDocuments/a.txt\t"), "{journal}");
    }

    #[test]
    fn interrupted_restore_is_put_back_on_next_start() {
        let sb = Sb::new("crash");
        three_changed_files(&sb);
        let before = Sb::tree(&sb.home);

        let mut o = sb.opts("replace");
        let mut boom = |done: u64, total: u64| {
            // After all but the last commit: as if the power went out.
            if done + 1 == total {
                panic!("simulated crash");
            }
        };
        o.progress = Some(&mut boom);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_inner(&sb.snap, &["home/Documents".into()], o, None)
        }));
        assert!(res.is_err(), "the restore must have been interrupted");
        assert_ne!(Sb::tree(&sb.home), before, "the crash left a half-done restore");

        let done = recover_interrupted(&sb.root.join("state"));
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(done[0].ends_with("recovered"), "{done:?}");
        assert_eq!(Sb::tree(&sb.home), before, "live files must be byte-identical");
        // A second start finds nothing left to do.
        assert!(recover_interrupted(&sb.root.join("state")).is_empty());
    }

    #[test]
    fn source_symlink_in_any_component_is_refused() {
        let sb = Sb::new("srclink");
        Sb::put(&sb.root, "outside/secret.txt", "not part of the version");
        unix_fs::symlink(sb.root.join("outside"), sb.snap.join("home/Docs")).unwrap();
        for dry in [true, false] {
            let mut o = sb.opts("replace");
            o.dry = dry;
            let r = run_inner(&sb.snap, &["home/Docs/secret.txt".into()], o, None).unwrap();
            assert_eq!(n(&r, "failed"), 1, "{r:?}");
            assert_eq!(n(&r, "new"), 0);
            assert!(errors(&r).contains("symbolic link"), "{}", errors(&r));
        }
        assert!(Sb::tree(&sb.home).is_empty());
    }

    #[test]
    fn destination_symlink_in_any_component_is_refused() {
        let sb = Sb::new("dstlink");
        fs::create_dir_all(sb.root.join("outside")).unwrap();
        unix_fs::symlink(sb.root.join("outside"), sb.home.join("Docs")).unwrap();
        sb.version("Docs/sub/a.txt", "payload");
        for dry in [true, false] {
            let mut o = sb.opts("replace");
            o.dry = dry;
            let r = run_inner(&sb.snap, &["home/Docs/sub/a.txt".into()], o, None).unwrap();
            assert_eq!(n(&r, "failed"), 1, "{r:?}");
            assert!(errors(&r).contains("symlink"), "{}", errors(&r));
        }
        assert!(Sb::tree(&sb.root.join("outside")).is_empty());
    }

    #[test]
    fn symlink_swapped_in_after_planning_is_refused() {
        let sb = Sb::new("swap");
        fs::create_dir_all(sb.root.join("outside")).unwrap();
        fs::create_dir_all(sb.home.join("A")).unwrap();
        fs::create_dir_all(sb.home.join("B")).unwrap();
        sb.version("A/x.txt", "x");
        sb.version("B/y.txt", "y");
        let before = Sb::tree(&sb.home);

        // While the first file is being staged, B becomes a link to a folder outside.
        let home = sb.home.clone();
        let outside = sb.root.join("outside");
        let mut swapped = false;
        let mut swap = |_: u64, _: u64| {
            if !swapped {
                swapped = true;
                fs::rename(home.join("B"), home.join("B.moved")).unwrap();
                unix_fs::symlink(&outside, home.join("B")).unwrap();
            }
        };
        let mut o = sb.opts("replace");
        o.progress = Some(&mut swap);
        let r = run_inner(&sb.snap, &["home/A/x.txt".into(), "home/B/y.txt".into()], o, None).unwrap();
        assert!(swapped);
        assert_eq!(r["rolled_back"], json!(true), "{r:?}");
        assert!(errors(&r).contains("symbolic link"), "{}", errors(&r));
        assert!(Sb::tree(&outside).is_empty(), "nothing may land outside");
        fs::remove_file(sb.home.join("B")).unwrap();
        fs::rename(sb.home.join("B.moved"), sb.home.join("B")).unwrap();
        assert_eq!(Sb::tree(&sb.home), before);
    }

    #[test]
    fn symlink_swapped_in_before_commit_is_refused() {
        let sb = Sb::new("swap2");
        fs::create_dir_all(sb.root.join("outside")).unwrap();
        sb.live("A/x.txt", "old x");
        sb.version("A/x.txt", "new x");

        // Everything is staged; before the commit A becomes a link to a folder outside.
        let home = sb.home.clone();
        let outside = sb.root.join("outside");
        let mut swap = |done: u64, total: u64| {
            if done * 2 == total {
                fs::rename(home.join("A"), home.join("A.moved")).unwrap();
                unix_fs::symlink(&outside, home.join("A")).unwrap();
            }
        };
        let mut o = sb.opts("replace");
        o.progress = Some(&mut swap);
        let r = run_inner(&sb.snap, &["home/A/x.txt".into()], o, None).unwrap();
        assert_eq!(r["rolled_back"], json!(true), "{r:?}");
        assert!(n(&r, "failed") >= 1);
        assert!(Sb::tree(&outside).is_empty(), "nothing may land outside");
        assert_eq!(fs::read_to_string(sb.home.join("A.moved/x.txt")).unwrap(), "old x");
    }

    #[test]
    fn setuid_setgid_sticky_bits_are_stripped() {
        let sb = Sb::new("suid");
        sb.version("bin/tool", "#!/bin/sh\n");
        fs::set_permissions(sb.snap.join("home/bin/tool"), fs::Permissions::from_mode(0o6755)).unwrap();
        let src_mode = fs::metadata(sb.snap.join("home/bin/tool")).unwrap().permissions().mode();
        assert_ne!(src_mode & 0o6000, 0, "the version file must carry the bits");
        let r = run_inner(&sb.snap, &["home/bin".into()], sb.opts("replace"), None).unwrap();
        assert_eq!(n(&r, "new"), 1, "{r:?}");
        let mode = fs::metadata(sb.home.join("bin/tool")).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o755);
    }

    #[test]
    fn unchanged_shortcut_compares_bytes_not_mtime() {
        let sb = Sb::new("same");
        sb.live("a.txt", "aaaa");
        sb.version("a.txt", "bbbb");
        sb.live("same.txt", "equal");
        sb.version("same.txt", "equal");
        let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for p in [sb.home.join("a.txt"), sb.snap.join("home/a.txt")] {
            File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        }
        let r = run_inner(&sb.snap, &["home/a.txt".into(), "home/same.txt".into()], sb.opts("replace"), None)
            .unwrap();
        assert_eq!(n(&r, "replaced"), 1, "{r:?}");
        assert_eq!(n(&r, "same"), 1, "{r:?}");
        assert_eq!(fs::read_to_string(sb.home.join("a.txt")).unwrap(), "bbbb");

        // Identical bytes but different permission bits are not "the same".
        fs::set_permissions(sb.home.join("same.txt"), fs::Permissions::from_mode(0o600)).unwrap();
        let mut o = sb.opts("replace");
        o.dry = true;
        let r = run_inner(&sb.snap, &["home/same.txt".into()], o, None).unwrap();
        assert_eq!(n(&r, "replaced"), 1, "{r:?}");
    }

    #[test]
    fn nothing_replaced_leaves_no_undo_folder() {
        let sb = Sb::new("noundo");
        sb.version("fresh.txt", "new");
        let r = run_inner(&sb.snap, &["home/fresh.txt".into()], sb.opts("replace"), None).unwrap();
        assert_eq!(n(&r, "new"), 1, "{r:?}");
        assert!(r.get("undo_dir").is_none());
        assert!(fs::read_dir(&sb.undo).unwrap().next().is_none());
    }

    #[test]
    fn missing_item_and_unreadable_folder_fail_the_restore() {
        let sb = Sb::new("missing");
        let mut o = sb.opts("keep_both");
        o.dry = true;
        let r = run_inner(&sb.snap, &["home/nope.txt".into()], o, None).unwrap();
        assert_eq!(n(&r, "failed"), 1, "{r:?}");

        sb.version("D/ok.txt", "ok");
        sb.version("D/locked/inner.txt", "hidden");
        let locked = sb.snap.join("home/D/locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&locked).is_ok() {
            // Running with privileges that ignore permissions: nothing to prove here.
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let r = run_inner(&sb.snap, &["home/D".into()], sb.opts("keep_both"), None).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(n(&r, "failed") >= 1, "{r:?}");
        assert_eq!(r["rolled_back"], json!(true));
        assert!(Sb::tree(&sb.home).is_empty(), "a failed restore writes nothing");
    }

    #[test]
    fn not_enough_space_refuses_before_writing() {
        let sb = Sb::new("space");
        sb.live("keep.txt", "untouched");
        let free = Dir::open(&sb.root).unwrap().avail_bytes().unwrap();
        sb.version("huge.bin", "");
        let big = File::options().write(true).open(sb.snap.join("home/huge.bin")).unwrap();
        if big.set_len(free.saturating_mul(2).saturating_add(1 << 30)).is_err() {
            return;
        }
        drop(big);
        let before = Sb::tree(&sb.home);
        let err = run_inner(&sb.snap, &["home/huge.bin".into()], sb.opts("replace"), None).unwrap_err();
        assert!(err.contains("free space") || err.contains("вільного місця"), "{err}");
        assert_eq!(Sb::tree(&sb.home), before);
        assert!(fs::read_dir(&sb.undo).unwrap().next().is_none(), "no undo folder is left");
    }

    #[test]
    fn restore_skips_lock_files_and_locks_nfua_config_with_0600() {
        let sb = Sb::new("cfg");
        sb.version(".config/nfua/taskbar/config.json", "{\"ok\":true}\n");
        sb.version(".config/nfua/taskbar/config.json.lock", "stale-lock");
        sb.live(".config/nfua/taskbar/config.json", "{\"ok\":false}\n");

        let mut o = sb.opts("replace");
        o.dry = true;
        let rep = run_inner(&sb.snap, &["home/.config/nfua/taskbar".into()], o, None).unwrap();
        assert_eq!(rep["skipped"], json!(1));
        assert_eq!(rep["replaced"], json!(1));

        let rep = run_inner(&sb.snap, &["home/.config/nfua/taskbar".into()], sb.opts("replace"), None)
            .unwrap();
        assert_eq!(rep["failed"], json!(0), "{rep:?}");
        let dst = sb.home.join(".config/nfua/taskbar/config.json");
        assert_eq!(fs::read_to_string(&dst).unwrap(), "{\"ok\":true}\n");
        assert_eq!(fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o777, 0o600);
        let lock = sb.home.join(".config/nfua/taskbar/config.json.lock");
        assert_eq!(fs::symlink_metadata(&lock).unwrap().permissions().mode() & 0o777, 0o600);
        assert_ne!(fs::read_to_string(&lock).unwrap(), "stale-lock");
    }

    #[test]
    fn root_restore_rejects_escaping_symlink() {
        let sb = Sb::new("rootlink");
        let root_item = sb.snap.join("root/tmp/nfua-test-subtree");
        fs::create_dir_all(&root_item).unwrap();
        unix_fs::symlink("/etc/passwd", root_item.join("escape")).unwrap();

        let rep = run(
            &sb.snap,
            &["root/tmp/nfua-test-subtree".to_string()],
            None,
            "replace",
            None,
            true,
            Some(&sb.root),
            None,
        )
        .unwrap();
        assert_eq!(rep["failed"], json!(1));
        assert!(errors(&rep).contains("symlink escapes"));
    }

    #[test]
    fn journal_names_round_trip() {
        let names: Vec<OsString> = vec![
            OsString::from("tab\there"),
            OsString::from("line\nbreak"),
            OsString::from("back\\slash"),
            OsString::from("Звіт.txt"),
            OsString::from_vec(vec![b'b', 0xff, b'x']),
        ];
        let s = rel_str(&names);
        assert!(!s.contains('\t') && !s.contains('\n'));
        assert_eq!(rel_parse(&s).unwrap(), names);
        assert!(rel_parse("ok/../x").is_none());
    }
}
