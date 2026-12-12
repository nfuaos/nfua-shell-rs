//! Changing a ZIP or 7z archive in place, so a folder inside an archive works like any folder:
//! add (paste / drop), delete, rename and new folder.
//!
//! Every change goes through `7z` (never a shell, `-spd` so names are never patterns, `--` before
//! names). `7z` writes `<archive>.tmp` and swaps it in at the end, so a cancelled or failed change
//! leaves the archive as it was. Archives inside archives (temporary copies), TAR and RAR stay
//! read-only with a message that says why.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::archive_fs::{self, ArchiveKind};
use crate::fs_ops::FileJobHandle;

/// Why `archive` cannot be changed here; `None` when it can.
pub fn write_refusal(archive: &Path) -> Option<String> {
    if archive_fs::nested_origin(archive).is_some() {
        return Some("This archive is inside another archive: extract it first to change it".into());
    }
    match archive_fs::archive_kind(archive) {
        Some(ArchiveKind::Zip | ArchiveKind::SevenZip) => {}
        Some(ArchiveKind::Tar) => {
            return Some("TAR archives are read-only here: extract, change and compress again".into());
        }
        Some(ArchiveKind::Rar) => return Some("RAR archives are read-only: there is no free RAR writer".into()),
        None => return Some("This is not an archive".into()),
    }
    if archive_fs::find_7z().is_err() {
        return Some("Changing archives needs '7z', which is not installed".into());
    }
    let dir = archive.parent().unwrap_or(Path::new("/"));
    if !writable(archive) || !writable(dir) {
        return Some("You do not have permission to change this archive".into());
    }
    None
}

fn writable(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return false };
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// A name the user typed for a new or renamed item: one plain path segment.
pub fn check_new_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() || n == "." || n == ".." {
        return Err("Type a name".into());
    }
    if n.contains('/') || n.contains('\\') || n.contains('\0') {
        return Err("A name cannot contain / or \\".into());
    }
    if n.len() > 255 {
        return Err("The name is too long".into());
    }
    Ok(n.to_string())
}

fn join_member(inner_dir: &str, name: &str) -> String {
    let inner = archive_fs::normalize_inner_dir(inner_dir);
    if inner.is_empty() { name.to_string() } else { format!("{inner}/{name}") }
}

/// Run one `7z` update; `job` may cancel it, which leaves the archive untouched.
fn run_7z(archive: &Path, args: &[&str], names: &[String], cwd: Option<&Path>, job: &FileJobHandle) -> Result<(), String> {
    let bin = archive_fs::find_7z()?;
    let tmp = PathBuf::from(format!("{}.tmp", archive.display()));
    if fs::symlink_metadata(&tmp).is_ok() {
        return Err(format!("'{}' is in the way: move it first", tmp.display()));
    }
    let mut cmd: Command = archive_fs::tool(&bin);
    // `-bsp1`: percentages on stdout, which become the progress of the copy window
    cmd.args(args).args(["-bsp1", "-bso0", "-y", "-spd", "-sccUTF-8", "--"]).arg(archive).args(names);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn().map_err(|e| format!("7z: {e}"))?;
    let out = child.stdout.take();
    let total = job.total_bytes.load(Ordering::Relaxed);
    let started = std::time::Instant::now();
    // The reader is joined when the scope ends; killing 7z closes its stdout, which ends it.
    let status = std::thread::scope(|sc| {
        if let Some(out) = out {
            sc.spawn(move || {
                follow_percentages(out, |pct| {
                    let done = total / 100 * pct + total % 100 * pct / 100;
                    job.done_bytes.store(done, Ordering::Relaxed);
                    let secs = started.elapsed().as_secs_f64();
                    if secs > 0.2 {
                        let bps = (done as f64 / secs) as u64;
                        job.speed_bps.store(bps, Ordering::Relaxed);
                        if let Ok(mut hist) = job.speed_samples.lock() {
                            hist.push_back(bps as f64);
                            if hist.len() > 80 {
                                hist.pop_front();
                            }
                        }
                    }
                });
            });
        }
        // Pause holds our own 7z process (and only it) until Resume
        let pid = child.id() as libc::pid_t;
        let mut stopped = false;
        loop {
            let paused = job.paused.load(Ordering::SeqCst);
            if paused != stopped {
                unsafe { libc::kill(pid, if paused { libc::SIGSTOP } else { libc::SIGCONT }) };
                stopped = paused;
            }
            if job.cancelled.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&tmp);
                return Err("Cancelled".to_string());
            }
            match child.try_wait() {
                Ok(Some(st)) => return Ok(st),
                Ok(None) => std::thread::sleep(Duration::from_millis(15)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("7z: {e}"));
                }
            }
        }
    })?;
    archive_fs::forget_index(archive);
    if status.success() {
        job.done_bytes.store(job.total_bytes.load(Ordering::Relaxed), Ordering::Relaxed);
        job.done_files.store(job.total_files.load(Ordering::Relaxed), Ordering::Relaxed);
        return Ok(());
    }
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        use std::io::Read;
        let _ = e.read_to_string(&mut err);
    }
    let line = err
        .lines()
        .map(|l| l.trim().trim_start_matches("ERROR:").trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    Err(if line.is_empty() {
        "The archive could not be changed (damaged, locked with a password or read-only)".into()
    } else {
        format!("The archive could not be changed: {line}")
    })
}

/// Call `seen` with each percentage `7z -bsp1` prints (`  42% 3 + name`, redrawn with
/// backspaces or carriage returns), until the stream ends.
fn follow_percentages(mut out: impl std::io::Read, mut seen: impl FnMut(u64)) {
    let mut buf = [0u8; 4096];
    let mut cur: Vec<u8> = Vec::new();
    let mut last = None;
    loop {
        let n = match out.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if matches!(b, b'\x08' | b'\r' | b'\n') {
                if let Some(pct) = parse_percent(&cur).filter(|p| Some(*p) != last) {
                    last = Some(pct);
                    seen(pct);
                }
                cur.clear();
            } else if cur.len() < 512 {
                cur.push(b);
            }
        }
    }
    if let Some(pct) = parse_percent(&cur).filter(|p| Some(*p) != last) {
        seen(pct);
    }
}

fn parse_percent(chunk: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(chunk).ok()?.trim_start();
    let (num, _) = text.split_once('%')?;
    num.trim().parse::<u64>().ok().filter(|p| *p <= 100)
}

/// Bytes below `p`, links not followed.
fn tree_size(p: &Path) -> u64 {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::read_dir(p).into_iter().flatten().flatten().map(|e| tree_size(&e.path())).sum(),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

fn type_flag(archive: &Path) -> &'static str {
    match archive_fs::archive_kind(archive) {
        Some(ArchiveKind::SevenZip) => "-t7z",
        _ => "-tzip",
    }
}

/// The name `src` gets in an archive: its own.
pub fn plain_name(src: &Path) -> Result<String, String> {
    src.file_name().and_then(|n| n.to_str()).map(str::to_string).ok_or_else(|| "A name is not valid text".into())
}

/// `name (2).ext`, `name (3).ext` ... that is not in `taken`.
pub fn unique_name_among(name: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    (2..10_000).map(|n| format!("{stem} ({n}){ext}")).find(|n| !taken(n)).unwrap_or_else(|| name.to_string())
}

/// Copy each `(source, name)` into the folder `inner_dir` of the archive under `name`. Existing
/// items with the same name are replaced. Returns the member paths that were added at the top.
pub fn add_to_archive(
    archive: &Path,
    inner_dir: &str,
    items: &[(PathBuf, String)],
    job: &FileJobHandle,
) -> Result<Vec<String>, String> {
    if let Some(why) = write_refusal(archive) {
        return Err(why);
    }
    let real_archive = fs::canonicalize(archive).unwrap_or_else(|_| archive.to_path_buf());
    let mut names = Vec::new();
    for (src, name) in items {
        let real = fs::canonicalize(src).unwrap_or_else(|_| src.clone());
        if real == real_archive || real_archive.starts_with(&real) {
            return Err("An archive cannot be added to itself".into());
        }
        names.push(join_member(inner_dir, &check_new_name(name)?));
    }
    if names.is_empty() {
        return Ok(Vec::new());
    }
    // The items are copied to a private folder laid out as they will be in the archive, so the
    // paths `7z` stores are exactly the ones the user sees.
    let stage = archive_fs::stage_root(u64::MAX)?.join(archive_fs::unique_name("add"));
    archive_fs::private_dir(&stage)?;
    let res = (|| {
        let inner = archive_fs::normalize_inner_dir(inner_dir);
        let at = if inner.is_empty() { stage.clone() } else { stage.join(&inner) };
        fs::create_dir_all(&at).map_err(|e| e.to_string())?;
        for (src, name) in items {
            if job.cancelled.load(Ordering::SeqCst) {
                return Err("Cancelled".to_string());
            }
            if let Ok(mut cur) = job.current_file.lock() {
                *cur = name.clone();
            }
            let ok = Command::new("cp")
                .args(["-a", "--reflink=auto", "--"])
                .arg(src)
                .arg(at.join(name))
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                return Err(format!("'{}' could not be read", src.display()));
            }
        }
        job.total_bytes.store(tree_size(&stage), Ordering::Relaxed);
        job.scanning.store(false, Ordering::SeqCst);
        run_7z(archive, &["a", type_flag(archive), "-snl"], &names, Some(&stage), job)
    })();
    let _ = fs::remove_dir_all(&stage);
    res.map(|()| names)
}

/// Remove `members` (folders with all they hold) from the archive.
pub fn delete_from_archive(archive: &Path, members: &[String], job: &FileJobHandle) -> Result<usize, String> {
    if let Some(why) = write_refusal(archive) {
        return Err(why);
    }
    let members: Vec<String> = members.iter().map(|m| archive_fs::safe_archive_member_path(m)).collect::<Result<_, _>>()?;
    if members.is_empty() {
        return Ok(0);
    }
    job.total_bytes.store(fs::metadata(archive).map_or(0, |m| m.len()), Ordering::Relaxed);
    job.scanning.store(false, Ordering::SeqCst);
    run_7z(archive, &["d"], &members, None, job)?;
    Ok(members.len())
}

/// Rename one member (a folder renames everything inside it). Returns the new member path.
pub fn rename_in_archive(archive: &Path, member: &str, new_name: &str, job: &FileJobHandle) -> Result<String, String> {
    if let Some(why) = write_refusal(archive) {
        return Err(why);
    }
    let member = archive_fs::safe_archive_member_path(member)?;
    let new_name = check_new_name(new_name)?;
    let (dir, old_name) = archive_fs::split_member(&member);
    if old_name == new_name {
        return Ok(member);
    }
    let target = join_member(dir, &new_name);
    let idx = archive_fs::open_index(archive)?;
    if idx.find(&target).is_some() && !old_name.eq_ignore_ascii_case(&new_name) {
        return Err(format!("There is already an item named '{new_name}' here"));
    }
    job.total_bytes.store(fs::metadata(archive).map_or(0, |m| m.len()), Ordering::Relaxed);
    job.scanning.store(false, Ordering::SeqCst);
    run_7z(archive, &["rn"], &[member, target.clone()], None, job)?;
    Ok(target)
}

/// Add an empty folder named "New folder" (or "New folder (2)" ...) to `inner_dir`.
pub fn new_folder_in_archive(archive: &Path, inner_dir: &str, job: &FileJobHandle) -> Result<String, String> {
    if let Some(why) = write_refusal(archive) {
        return Err(why);
    }
    let idx = archive_fs::open_index(archive)?;
    let name = (1..1000)
        .map(|n| if n == 1 { "New folder".to_string() } else { format!("New folder ({n})") })
        .find(|n| idx.find(&join_member(inner_dir, n)).is_none())
        .ok_or("Too many new folders")?;
    let stage = archive_fs::stage_root(0)?.join(archive_fs::unique_name("mkdir"));
    archive_fs::private_dir(&stage)?;
    let src = stage.join(&name);
    let res = fs::create_dir(&src)
        .map_err(|e| e.to_string())
        .and_then(|()| add_to_archive(archive, inner_dir, &[(src, name.clone())], job));
    let _ = fs::remove_dir_all(&stage);
    res?.into_iter().next().ok_or_else(|| "The folder could not be added".into())
}

// ---------------------------------------------------------------------------
// Tests (fenced to /tmp/nfua-explorer-test-*)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_ops::{JobKind, SortBy};

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = PathBuf::from(format!("/tmp/nfua-explorer-test-arcw-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn job() -> FileJobHandle {
        FileJobHandle::new(JobKind::Copy, &[], Path::new("/"))
    }

    fn names(arc: &Path, dir: &str) -> Vec<String> {
        archive_fs::list_for_window(arc, dir, None, SortBy::Name, false, true)
            .expect("index in time")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect()
    }

    /// `KESH/{a.txt, sub/b.txt, we*ird [1]/c.txt}` packed as `kind` (zip without folder entries).
    fn fixture(root: &Path, file: &str) -> PathBuf {
        let src = root.join("src");
        fs::create_dir_all(src.join("KESH/sub")).unwrap();
        fs::create_dir_all(src.join("KESH/we*ird [1]")).unwrap();
        fs::write(src.join("KESH/a.txt"), "a").unwrap();
        fs::write(src.join("KESH/sub/b.txt"), "b").unwrap();
        fs::write(src.join("KESH/we*ird [1]/c.txt"), "c").unwrap();
        let out = root.join(file);
        let ok = if file.ends_with(".zip") {
            Command::new("zip").args(["-qrD"]).arg(&out).args(["--", "KESH"]).current_dir(&src).status()
        } else {
            Command::new(archive_fs::find_7z().unwrap())
                .args(["a", "-bd", "--"])
                .arg(&out)
                .arg("KESH")
                .current_dir(&src)
                .stdout(Stdio::null())
                .status()
        };
        assert!(ok.unwrap().success());
        out
    }

    fn outside(root: &Path) -> Vec<(PathBuf, String)> {
        let o = root.join("outside");
        fs::create_dir_all(o.join("-rf dir/deep")).unwrap();
        fs::write(o.join("-rf dir/deep/x.txt"), "x").unwrap();
        fs::write(o.join("new *.txt"), "new").unwrap();
        named(&[o.join("-rf dir"), o.join("new *.txt")])
    }

    fn named(paths: &[PathBuf]) -> Vec<(PathBuf, String)> {
        paths.iter().map(|p| (p.clone(), plain_name(p).unwrap())).collect()
    }

    fn roundtrip(file: &str) {
        let t = Tmp::new(&file.replace('.', "-"));
        let arc = fixture(&t.0, file);
        assert_eq!(write_refusal(&arc), None);

        // Add into a nested folder: paths are kept under it.
        let added = add_to_archive(&arc, "KESH/sub", &outside(&t.0), &job()).unwrap();
        assert_eq!(added, vec!["KESH/sub/-rf dir".to_string(), "KESH/sub/new *.txt".into()]);
        assert_eq!(names(&arc, "KESH/sub"), vec!["-rf dir", "b.txt", "new *.txt"]);
        assert_eq!(names(&arc, "KESH/sub/-rf dir/deep"), vec!["x.txt"]);

        // Add at the root, and replace an existing file.
        fs::write(t.0.join("a.txt"), "replaced").unwrap();
        add_to_archive(&arc, "", &named(&[t.0.join("a.txt")]), &job()).unwrap();
        add_to_archive(&arc, "KESH", &named(&[t.0.join("a.txt")]), &job()).unwrap();
        assert_eq!(names(&arc, ""), vec!["KESH", "a.txt"]);
        // "Keep both" stores the item under another name
        let kept = add_to_archive(&arc, "KESH", &[(t.0.join("a.txt"), "a (2).txt".into())], &job()).unwrap();
        assert_eq!(kept, vec!["KESH/a (2).txt".to_string()]);
        delete_from_archive(&arc, &kept, &job()).unwrap();
        let dest = t.0.join("out");
        archive_fs::extract_members(&arc, &["KESH/a.txt".into()], &dest, false, &job()).unwrap();
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "replaced");

        // Rename a file and a folder whose name looks like a pattern.
        assert_eq!(rename_in_archive(&arc, "KESH/we*ird [1]", "plain", &job()).unwrap(), "KESH/plain");
        assert_eq!(names(&arc, "KESH/plain"), vec!["c.txt"]);
        assert!(rename_in_archive(&arc, "KESH/a.txt", "plain", &job()).unwrap_err().contains("already"));
        assert!(rename_in_archive(&arc, "KESH/a.txt", "x/y", &job()).is_err());

        // New folder, then delete a folder (with content) and a file.
        assert_eq!(new_folder_in_archive(&arc, "KESH", &job()).unwrap(), "KESH/New folder");
        assert_eq!(new_folder_in_archive(&arc, "KESH", &job()).unwrap(), "KESH/New folder (2)");
        delete_from_archive(&arc, &["KESH/sub".into(), "KESH/a.txt".into(), "KESH/New folder (2)".into()], &job()).unwrap();
        assert_eq!(names(&arc, "KESH"), vec!["New folder", "plain"]);

        // The archive cannot swallow a folder that holds it.
        assert!(add_to_archive(&arc, "", &named(std::slice::from_ref(&t.0)), &job()).unwrap_err().contains("itself"));
        // No staging folders are left behind.
        assert!(!PathBuf::from(format!("{}.tmp", arc.display())).exists());
    }

    #[test]
    fn zip_add_rename_delete_roundtrip() {
        roundtrip("k.zip");
    }

    #[test]
    fn sevenzip_add_rename_delete_roundtrip() {
        roundtrip("k.7z");
    }

    #[test]
    fn read_only_kinds_and_nested_are_refused_with_a_reason() {
        let t = Tmp::new("ro");
        let tar = t.0.join("a.tar.gz");
        let rar = t.0.join("a.rar");
        fs::write(&tar, b"").unwrap();
        fs::write(&rar, b"").unwrap();
        assert!(write_refusal(&tar).unwrap().contains("TAR"));
        assert!(write_refusal(&rar).unwrap().contains("RAR"));
        let arc = fixture(&t.0, "n.zip");
        archive_fs::register_nested(&arc, &t.0.join("outer.zip"), "n.zip");
        assert!(write_refusal(&arc).unwrap().contains("inside another archive"));
        assert!(add_to_archive(&arc, "", &named(&[tar]), &job()).is_err());
    }

    #[test]
    fn a_leftover_temp_file_is_never_overwritten() {
        let t = Tmp::new("tmpfile");
        let arc = fixture(&t.0, "k.zip");
        let tmp = t.0.join("k.zip.tmp");
        fs::write(&tmp, "user data").unwrap();
        assert!(delete_from_archive(&arc, &["KESH/a.txt".into()], &job()).unwrap_err().contains("in the way"));
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "user data");
    }

    #[test]
    fn percentages_are_read_from_7z_progress_output() {
        let raw: &[u8] = b"  0%\x08\x08\x08\x08    \x08\x08\x08\x08  7% 1 + big.bin\x08\x08\x08 42% 1 + big.bin\r 42%\n100%";
        let mut seen = Vec::new();
        follow_percentages(raw, |p| seen.push(p));
        assert_eq!(seen, vec![0, 7, 42, 100]);
        assert_eq!(parse_percent(b"Everything is Ok"), None);
        assert_eq!(parse_percent(b"250%"), None);
    }

    #[test]
    fn adding_reports_progress_to_the_job() {
        let t = Tmp::new("progress");
        let arc = fixture(&t.0, "p.zip");
        fs::write(t.0.join("blob.bin"), vec![7u8; 3 << 20]).unwrap();
        let j = job();
        add_to_archive(&arc, "", &named(&[t.0.join("blob.bin")]), &j).unwrap();
        let total = j.total_bytes.load(Ordering::Relaxed);
        assert_eq!(total, 3 << 20);
        assert_eq!(j.done_bytes.load(Ordering::Relaxed), total);
    }

    #[test]
    fn pause_holds_and_cancel_ends_a_change_without_touching_the_archive() {
        let t = Tmp::new("pause");
        let arc = fixture(&t.0, "p.7z");
        let before = fs::read(&arc).unwrap();
        // Incompressible data, so 7z is busy for a while
        let mut blob = vec![0u8; 24 << 20];
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for b in blob.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        fs::write(t.0.join("blob.bin"), &blob).unwrap();
        let j = std::sync::Arc::new(job());
        j.paused.store(true, Ordering::SeqCst);
        let (j2, a2, src) = (j.clone(), arc.clone(), named(&[t.0.join("blob.bin")]));
        let worker = std::thread::spawn(move || add_to_archive(&a2, "", &src, &j2));
        std::thread::sleep(Duration::from_millis(600));
        assert!(!worker.is_finished(), "a paused change must not finish");
        j.cancelled.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap().unwrap_err(), "Cancelled");
        assert_eq!(fs::read(&arc).unwrap(), before);
        assert!(!PathBuf::from(format!("{}.tmp", arc.display())).exists());
    }

    #[test]
    fn keep_both_names_count_up() {
        let taken = |n: &str| ["a (2).txt", "dir (2)"].contains(&n);
        assert_eq!(unique_name_among("a.txt", &taken), "a (3).txt");
        assert_eq!(unique_name_among("dir", &taken), "dir (3)");
        assert_eq!(unique_name_among(".hidden", &taken), ".hidden (2)");
    }

    #[test]
    fn new_names_are_single_segments() {
        assert_eq!(check_new_name("  ok.txt ").unwrap(), "ok.txt");
        for bad in ["", " ", ".", "..", "a/b", "a\\b"] {
            assert!(check_new_name(bad).is_err(), "{bad:?}");
        }
    }
}
