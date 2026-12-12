//! 7z and RAR through the `7zz` / `7z` program (7-Zip 26 with its RAR plugin).
//!
//! No shell; `-spd` and `--` so no name can act as an option or wildcard; `LC_ALL=C.UTF-8`.
//! Passwords never appear on a command line: 7-Zip reads them from its standard input (a bare
//! `-p` when creating; no `-p` at all when reading, so it prompts and reads the pipe).
//! Extraction streams every file through `-so` into the caller's [`SafeTree`], split by the
//! listed sizes, so 7-Zip itself never writes to the destination.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};

use crate::sink::SafeTree;
use crate::{Error, JobControl, Result};

/// The 7-Zip program, if installed.
pub fn exe() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    for name in ["7zz", "7z", "7za"] {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn tool() -> Result<Command> {
    let exe = exe().ok_or_else(|| Error::Unsupported("7-Zip (7z) is not installed".into()))?;
    let mut c = Command::new(exe);
    c.env("LC_ALL", "C.UTF-8").stderr(Stdio::null());
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        c.pre_exec(move || {
            // 7-Zip never outlives the worker, even when the worker is killed.
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0) != 0 || libc::getppid() != parent {
                return Err(io::Error::other("parent gone"));
            }
            Ok(())
        });
    }
    Ok(c)
}

/// Kills and reaps the child when dropped early.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

impl Reaped {
    /// Wait for the exit, polling so a cancel kills 7-Zip instead of waiting for it.
    fn wait(&mut self, ctl: &JobControl) -> Result<std::process::ExitStatus> {
        loop {
            if let Some(st) = self.0.try_wait()? {
                return Ok(st);
            }
            if ctl.is_cancelled() {
                let _ = self.0.kill();
                let _ = self.0.wait();
                return Err(Error::Cancelled);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// 7-Zip's standard output, read with a timeout so cancel is seen while 7-Zip is busy.
struct Pipe<'a> {
    out: ChildStdout,
    ctl: &'a JobControl,
}

impl Read for Pipe<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.ctl.checkpoint().map_err(|_| crate::cancelled_io())?;
            let mut p = libc::pollfd { fd: self.out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd for an open pipe.
            let r = unsafe { libc::poll(&mut p, 1, 100) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if r > 0 {
                return self.out.read(buf);
            }
        }
    }
}

fn feed_password(child: &mut Child, password: Option<&[u8]>) {
    if let Some(mut stdin) = child.stdin.take() {
        if let Some(p) = password {
            let mut line = zeroize::Zeroizing::new(Vec::with_capacity(p.len() + 1));
            line.extend_from_slice(p);
            line.push(b'\n');
            let _ = stdin.write_all(&line);
        }
    }
}

/// Longest `7z l` output line accepted (a name is at most `MAX_PATH` bytes).
const MAX_LINE: usize = 64 * 1024;

/// Read one line (without its `\n`) of at most `MAX_LINE` bytes; `false` at the end.
fn read_line_capped(r: &mut dyn BufRead, line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    loop {
        let buf = r.fill_buf().map_err(map_io)?;
        if buf.is_empty() {
            return Ok(!line.is_empty());
        }
        let (take, end) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (i, true),
            None => (buf.len(), false),
        };
        if line.len() + take > MAX_LINE {
            return Err(Error::Damaged("7-Zip listed an over-long line".into()));
        }
        line.extend_from_slice(&buf[..take]);
        r.consume(take + usize::from(end));
        if end {
            return Ok(true);
        }
    }
}

fn map_io(e: io::Error) -> Error {
    Error::from(e)
}

/// One member as `7z l -slt` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    pub packed: u64,
    pub mtime: i64,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub mode: Option<u32>,
    pub encrypted: bool,
}

/// `2026-12-10 01:09:01[.fraction]` (UTC as 7-Zip prints it) -> seconds since the epoch.
pub fn parse_datetime(s: &str) -> i64 {
    let s = s.trim();
    let (d, t) = s.split_once(' ').unwrap_or((s, "00:00:00"));
    let dp: Vec<i64> = d.split('-').filter_map(|x| x.parse().ok()).collect();
    let tp: Vec<i64> = t.split('.').next().unwrap_or("").split(':').filter_map(|x| x.parse().ok()).collect();
    if dp.len() != 3 || tp.len() != 3 {
        return 0;
    }
    let (y, m, day) = (dp[0], dp[1], dp[2]);
    // Days from civil (Howard Hinnant's algorithm).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + tp[0] * 3600 + tp[1] * 60 + tp[2]
}

/// Builds entries from `7z l -slt -ba` lines. Every block must start with `Path`, carry `Size`
/// and repeat no key: a member name with a line break in it cannot pass as extra members or
/// fake sizes.
#[derive(Default)]
struct Parser {
    e: Entry,
    keys: Vec<String>,
    /// 7-Zip asked for a password (its prompt shows up between blocks).
    prompted: bool,
}

impl Parser {
    fn line(&mut self, line: &str) -> Result<Option<Entry>> {
        if line.is_empty() {
            return self.end();
        }
        let Some((k, v)) = line.split_once(" = ").or_else(|| Some((line.strip_suffix(" =")?, ""))) else {
            // Between blocks 7-Zip may print its own lines (the password prompt). Inside a
            // block such a line can only come from a name with a line break.
            if self.keys.is_empty() {
                self.prompted |= line.contains("password");
                return Ok(None);
            }
            return Err(Error::Damaged("a member name breaks the 7-Zip listing".into()));
        };
        if self.keys.is_empty() && k != "Path" || self.keys.iter().any(|x| x == k) {
            return Err(Error::Damaged("a member name breaks the 7-Zip listing".into()));
        }
        if self.keys.len() >= 64 {
            return Err(Error::Damaged("unexpected 7-Zip listing block".into()));
        }
        self.keys.push(k.to_string());
        let e = &mut self.e;
        match k {
            "Path" => e.name = v.to_string(),
            "Folder" => e.is_dir |= v == "+",
            "Attributes" => {
                e.is_dir |= v.starts_with(['D', 'd']);
                let unix = v.split(' ').next_back().unwrap_or("");
                if unix.len() == 10 {
                    e.is_symlink = unix.starts_with('l');
                    let b = unix.as_bytes();
                    let mut m = 0u32;
                    for (i, bit) in (1..10).zip((0..9).rev()) {
                        if b[i] != b'-' {
                            m |= 1 << bit;
                        }
                    }
                    e.mode = Some(m);
                }
            }
            "Symbolic Link" => e.is_symlink |= !v.is_empty(),
            "Size" => e.size = v.parse().unwrap_or(0),
            "Packed Size" => e.packed = v.parse().unwrap_or(0),
            "Modified" => e.mtime = parse_datetime(v),
            "Encrypted" => e.encrypted = v == "+",
            _ => {}
        }
        Ok(None)
    }

    fn end(&mut self) -> Result<Option<Entry>> {
        if self.keys.is_empty() {
            return Ok(None);
        }
        if !self.keys.iter().any(|k| k == "Size") {
            return Err(Error::Damaged("a member name breaks the 7-Zip listing".into()));
        }
        self.keys.clear();
        let mut e = std::mem::take(&mut self.e);
        if e.name.is_empty() {
            return Ok(None);
        }
        if e.is_dir {
            e.size = 0;
        }
        Ok(Some(e))
    }
}

/// Parse `7z l -slt -ba` output.
pub fn parse_listing(text: &str) -> Result<Vec<Entry>> {
    let mut p = Parser::default();
    let mut out = Vec::new();
    for line in text.split('\n') {
        out.extend(p.line(line)?);
    }
    out.extend(p.end()?);
    Ok(out)
}

/// Members of a 7z / RAR archive, streamed from 7-Zip with the listing caps of
/// [`crate::job::MAX_LIST_ENTRIES`] and [`crate::job::MAX_LIST_NAME_BYTES`].
pub fn list(archive: &Path, password: Option<&[u8]>, ctl: &JobControl) -> Result<Vec<Entry>> {
    // 7-Zip opens the archive by name: refuse pipes and devices before it can hang on one.
    crate::open_regular(archive)?;
    let mut child = tool()?
        .args(["l", "-slt", "-ba", "-spd", "-sccUTF-8", "--"])
        .arg(archive)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    feed_password(&mut child, password);
    let stdout = child.stdout.take().ok_or_else(|| Error::Io(io::Error::other("no pipe")))?;
    let mut child = Reaped(child);
    let mut r = BufReader::with_capacity(64 * 1024, Pipe { out: stdout, ctl });
    let mut p = Parser::default();
    let mut out = crate::job::Collect::default();
    let mut line = Vec::new();
    let push = |e: Entry, out: &mut crate::job::Collect| {
        out.push(crate::job::ListEntry { name: e.name, size: e.size, packed: e.packed, mtime: e.mtime, is_dir: e.is_dir, is_link: e.is_symlink, encrypted: e.encrypted })
            .map(|()| e.mode)
    };
    let mut modes = Vec::new();
    let parsed = (|| -> Result<()> {
        while read_line_capped(&mut r, &mut line)? {
            let text = String::from_utf8_lossy(&line);
            if let Some(e) = p.line(text.trim_end_matches('\r'))? {
                modes.push(push(e, &mut out)?);
            }
        }
        if let Some(e) = p.end()? {
            modes.push(push(e, &mut out)?);
        }
        Ok(())
    })();
    drop(r);
    // A failing 7-Zip (a password prompt, an unreadable archive) explains a garbled listing.
    let ok = match parsed {
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(e) => match child.wait(ctl)?.success() {
            true => return Err(e),
            false => false,
        },
        Ok(()) => child.wait(ctl)?.success(),
    };
    if !ok {
        // Only a failure after a password prompt is about the password.
        return Err(if p.prompted { Error::WrongPassword } else { Error::Damaged("7-Zip cannot open it".into()) });
    }
    Ok(out
        .entries
        .into_iter()
        .zip(modes)
        .map(|(e, mode)| Entry { name: e.name, size: e.size, packed: e.packed, mtime: e.mtime, is_dir: e.is_dir, is_symlink: e.is_link, mode, encrypted: e.encrypted })
        .collect())
}

/// Extract every file (and directory) of `entries` into `tree`, streaming through 7-Zip's
/// standard output in archive order. Symlinks go through the tree's policy.
pub fn extract(archive: &Path, entries: &[Entry], password: Option<&[u8]>, tree: &mut SafeTree, ctl: &JobControl) -> Result<()> {
    for e in entries.iter().filter(|e| e.is_dir) {
        tree.mkdir(&e.name, e.mode, e.mtime)?;
    }
    // Every non-directory member is in the stream, symlinks too (their data is the target).
    let files: Vec<&Entry> = entries.iter().filter(|e| !e.is_dir).collect();
    crate::open_regular(archive)?;
    let mut child = tool()?
        .args(["x", "-so", "-bd", "-spd", "-scsUTF-8", "--"])
        .arg(archive)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    feed_password(&mut child, password);
    let stdout = child.stdout.take().ok_or_else(|| Error::Io(io::Error::other("no pipe")))?;
    let mut child = Reaped(child);
    let mut from = BufReader::with_capacity(256 * 1024, Pipe { out: stdout, ctl });
    for e in &files {
        ctl.checkpoint()?;
        let mut part = (&mut from).take(e.size);
        if e.is_symlink {
            if e.size > crate::path_guard::MAX_PATH as u64 {
                tree.skip_symlink();
                io::copy(&mut part, &mut io::sink())?;
                continue;
            }
            let mut target = String::new();
            part.read_to_string(&mut target).map_err(|e2| match Error::from(e2) {
                Error::Cancelled => Error::Cancelled,
                _ => Error::Damaged(format!("{}: bad link target", e.name)),
            })?;
            tree.symlink(&e.name, &target, e.mtime);
            continue;
        }
        match tree.write_file(&e.name, &mut part, Some(e.size), e.mode, e.mtime, ctl) {
            Ok(_) => {}
            // A refused name still has its bytes in the stream: skip them.
            Err(err @ Error::Refused(_)) => return Err(err),
            Err(Error::Damaged(_)) if password.is_some() || e.encrypted => return Err(Error::WrongPassword),
            Err(err) => return Err(err),
        }
        // Names refused by the path guard were not read: drain their bytes.
        io::copy(&mut part, &mut io::sink())?;
    }
    let mut rest = [0u8; 1];
    let extra = from.read(&mut rest)?;
    drop(from);
    let ok = child.wait(ctl)?.success();
    if extra != 0 || !ok {
        return Err(if entries.iter().any(|e| e.encrypted) { Error::WrongPassword } else { Error::Damaged("7-Zip reported an error".into()) });
    }
    Ok(())
}

/// Check every member (CRC, password) without writing anything.
pub fn test(archive: &Path, password: Option<&[u8]>, ctl: &JobControl) -> Result<()> {
    crate::open_regular(archive)?;
    let mut child = tool()?
        .args(["t", "-bd", "-spd", "--"])
        .arg(archive)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    feed_password(&mut child, password);
    if Reaped(child).wait(ctl)?.success() {
        Ok(())
    } else {
        Err(Error::Damaged("7-Zip found errors".into()))
    }
}

/// Name of the archive 7-Zip writes inside the private work directory (with an extension, so
/// 7-Zip does not add `.7z`).
pub const WORK_OUT: &str = "archive.part";

/// Create a 7z archive `work/archive.part` from `names` (relative to `base`): level 0–9,
/// `threads`, AES with a password (headers too with `encrypt_names`), symlinks stored as links.
/// `work` is a private directory only this job writes to; the name list goes there too.
#[allow(clippy::too_many_arguments)]
pub fn create(
    work: &Path,
    base: &Path,
    names: &[String],
    level: u32,
    threads: usize,
    password: Option<&[u8]>,
    encrypt_names: bool,
    ctl: &JobControl,
) -> Result<PathBuf> {
    // The list file has one name per line: a name with a line break cannot be said in it.
    if names.iter().any(|n| n.contains(['\n', '\r']) || n.is_empty()) {
        return Err(Error::Refused("7z: a name with a line break cannot be packed".into()));
    }
    let list = work.join("names.txt");
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&list)?;
        f.write_all(names.iter().map(|n| format!("{n}\n")).collect::<String>().as_bytes())?;
    }
    let out = work.join(WORK_OUT);
    let mut include = std::ffi::OsString::from("-i@");
    include.push(&list);
    let mut cmd = tool()?;
    cmd.current_dir(base)
        .args(["a", "-t7z", "-bd", "-snl", "-spd", "-y"])
        .arg(format!("-mx={}", level.min(9)))
        .arg(format!("-mmt={}", threads.max(1)));
    if password.is_some() {
        cmd.arg("-p");
        if encrypt_names {
            cmd.arg("-mhe=on");
        }
    }
    cmd.arg(include).arg("--").arg(&out).stdin(Stdio::piped()).stdout(Stdio::null());
    let res = (|| {
        let mut child = Reaped(cmd.spawn()?);
        feed_password(&mut child.0, password);
        if child.wait(ctl)?.success() {
            Ok(out.clone())
        } else {
            Err(Error::Refused("7-Zip could not create the archive".into()))
        }
    })();
    let _ = std::fs::remove_file(&list);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::SymlinkPolicy;
    use std::fs;

    #[test]
    fn listing_and_dates() {
        let text = "Path = a/b.txt\nSize = 5\nPacked Size = 3\nModified = 2026-12-10 01:09:01.5\nAttributes = A -rwxr-x---\nEncrypted = -\n\nPath = a\nFolder = +\nSize = \nAttributes = D drwxr-xr-x\n";
        let l = parse_listing(text).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].size, l[0].mode, l[0].is_dir), (5, Some(0o750), false));
        assert_eq!(l[0].mtime, 1_796_864_941, "date -u -d '2026-12-10 01:09:01' +%s");
        assert!(l[1].is_dir);
        assert_eq!(parse_datetime("1970-01-01 00:00:00"), 0);
        assert_eq!(parse_datetime("garbage"), 0);
    }

    #[test]
    fn names_with_line_breaks_cannot_forge_members() {
        // `a` + "\nSize = 999": a repeated key.
        let forged = "Path = a\nSize = 999\nSize = 5\nAttributes = A -rw-r--r--\n";
        assert!(matches!(parse_listing(forged), Err(Error::Damaged(_))));
        // `a\n\nPath = evil`: the first block loses its Size, the second repeats one.
        let forged = "Path = a\n\nPath = evil\nSize = 9\nSize = 5\n";
        assert!(matches!(parse_listing(forged), Err(Error::Damaged(_))));
        let forged = "Path = a\n\nPath = evil\nSize = 5\n";
        assert!(matches!(parse_listing(forged), Err(Error::Damaged(_))));
        // A block not starting with Path.
        assert!(matches!(parse_listing("Size = 1\nPath = x\n"), Err(Error::Damaged(_))));
        assert!(matches!(parse_listing("Path = a\ngarbage\nSize = 1\n"), Err(Error::Damaged(_))));
        assert_eq!(parse_listing("\nEnter password (will not be echoed):\nPath = a\nSize = 1\n").unwrap().len(), 1);
        // Over-long lines are refused while streaming.
        let long = format!("Path = {}\n", "x".repeat(MAX_LINE + 1));
        let mut line = Vec::new();
        assert!(matches!(read_line_capped(&mut long.as_bytes(), &mut line), Err(Error::Damaged(_))));
        assert!(read_line_capped(&mut &b"Path = a\nSize = 1"[..], &mut line).unwrap());
        assert_eq!(line, b"Path = a");
    }

    #[test]
    fn create_refuses_names_the_list_file_cannot_hold() {
        let ctl = JobControl::new();
        let d = std::env::temp_dir();
        let r = create(&d, &d, &["a\nb".to_string()], 5, 1, None, false, &ctl);
        assert!(matches!(r, Err(Error::Refused(_)) | Err(Error::Unsupported(_))), "{r:?}");
    }

    #[test]
    fn round_trip_with_password_on_stdin_only() {
        if exe().is_none() {
            return;
        }
        let d = std::env::temp_dir().join(format!("nfua-arc-7z-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("src/Звіт")).unwrap();
        fs::write(d.join("src/Звіт/їжак.txt"), "hello").unwrap();
        fs::write(d.join("src/-rf"), "not an option").unwrap();
        let ctl = JobControl::new();
        fs::create_dir(d.join("work")).unwrap();
        let names = vec!["Звіт".to_string(), "-rf".to_string()];
        let out = create(&d.join("work"), &d.join("src"), &names, 5, 2, Some(b"s3cret"), true, &ctl).unwrap();
        assert_eq!(fs::read_dir(d.join("work")).unwrap().count(), 1, "only the archive is left in the work dir");
        assert!(matches!(list(&out, None, &ctl), Err(Error::WrongPassword)), "names are encrypted");
        assert!(matches!(list(&out, Some(b"wrong"), &ctl), Err(Error::WrongPassword)));
        let junk = d.join("junk.7z");
        fs::write(&junk, b"7z\xbc\xaf\x27\x1c this is not a real archive").unwrap();
        assert!(matches!(list(&junk, None, &ctl), Err(Error::Damaged(_))), "a broken archive is not a password problem");
        let l = list(&out, Some(b"s3cret"), &ctl).unwrap();
        assert!(l.iter().any(|e| e.name == "Звіт/їжак.txt" && e.encrypted));
        test(&out, Some(b"s3cret"), &ctl).unwrap();
        assert!(test(&out, Some(b"wrong"), &ctl).is_err());
        let dest = d.join("dest");
        fs::create_dir(&dest).unwrap();
        let mut tree = SafeTree::open(&dest, SymlinkPolicy::Skip).unwrap();
        extract(&out, &l, Some(b"s3cret"), &mut tree, &ctl).unwrap();
        tree.finish(&ctl).unwrap();
        assert_eq!(fs::read_to_string(dest.join("Звіт/їжак.txt")).unwrap(), "hello");
        assert_eq!(fs::read_to_string(dest.join("-rf")).unwrap(), "not an option");
        let _ = fs::remove_dir_all(&d);
    }
}
