//! Open and copy a file with the rights of the caller, never with those of root.

use crate::hash::Sha256;
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

struct Identity {
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: Vec<libc::gid_t>,
}

/// The primary group and the sign-in groups of an account.
fn identity(uid: u32) -> Result<Identity, String> {
    let unknown = || "the caller's account is unknown".to_string();
    let mut buf = vec![0 as libc::c_char; 65536];
    // SAFETY: an all-zero value is valid for this plain C struct.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: all pointers live through the call; `found` is null when there is no such account.
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) };
    if rc != 0 || found.is_null() || pw.pw_name.is_null() {
        return Err(unknown());
    }
    // SAFETY: a successful lookup filled `pw_name` with a NUL-terminated string inside `buf`, which is still alive.
    let name = unsafe { CStr::from_ptr(pw.pw_name) }.to_owned();
    let mut n: libc::c_int = 1024;
    let mut groups = vec![0; n as usize];
    // SAFETY: `name` is a valid C string and `groups` has room for `n` entries.
    let rc = unsafe { libc::getgrouplist(name.as_ptr(), pw.pw_gid, groups.as_mut_ptr(), &mut n) };
    if rc < 0 || n < 0 {
        return Err(unknown());
    }
    groups.truncate(n as usize);
    Ok(Identity { uid, gid: pw.pw_gid, groups })
}

/// Give this thread (and only it) the file rights of an account. The signal and process rights stay
/// root's, so the account cannot reach into the helper meanwhile.
fn become_user(id: &Identity) -> io::Result<()> {
    // SAFETY: the raw call changes one thread; the C library's own would change all of them.
    let rc = unsafe { libc::syscall(libc::SYS_setgroups, id.groups.len(), id.groups.as_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: setfsgid/setfsuid take plain ids, change only this thread's filesystem ids and have no
    // memory preconditions.
    unsafe {
        libc::setfsgid(id.gid);
        libc::setfsuid(id.uid);
        // An impossible id changes nothing and answers with the current one.
        if libc::setfsgid(u32::MAX) as u32 != id.gid || libc::setfsuid(u32::MAX) as u32 != id.uid {
            return Err(io::Error::other("the rights could not be changed"));
        }
    }
    Ok(())
}

/// Open `path` below `root` for reading, as the kernel allows it for `uid`. No part of the path may be
/// a link; pipes and devices never block here.
pub fn open(root: &Path, path: &str, uid: u32) -> Result<File, String> {
    // SAFETY: `geteuid` has no preconditions.
    let me = unsafe { libc::geteuid() };
    let id = match uid {
        u if u == me => None,
        u if me == 0 => Some(identity(u)?),
        _ => return Err("the file cannot be opened as the caller".into()),
    };
    let rel = CString::new(path.trim_start_matches('/')).map_err(|_| "not a plain path")?;
    let top = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(root)
        .map_err(|e| e.to_string())?;
    let opened = std::thread::scope(|s| {
        s.spawn(|| {
            if let Some(id) = &id {
                become_user(id)?;
            }
            // SAFETY: an all-zero value is valid for this plain C struct.
            let mut how: libc::open_how = unsafe { std::mem::zeroed() };
            how.flags = (libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC) as u64;
            how.resolve = libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS | libc::RESOLVE_BENEATH;
            let size = std::mem::size_of::<libc::open_how>();
            // SAFETY: valid descriptor, C string and `open_how` of the size passed, all alive for the call.
            let fd = unsafe { libc::syscall(libc::SYS_openat2, top.as_raw_fd(), rel.as_ptr(), &how, size) };
            // SAFETY: a fresh descriptor that nothing else owns.
            if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { File::from_raw_fd(fd as i32) }) }
        })
        .join()
    });
    match opened {
        Ok(Ok(f)) => Ok(f),
        Ok(Err(e)) if e.raw_os_error() == Some(libc::ELOOP) => Err("the path goes through a link".into()),
        Ok(Err(e)) => Err(format!("the file cannot be opened: {e}")),
        Err(_) => Err("the file cannot be opened".into()),
    }
}

/// Copy the caller's file into `dir` (only root can look into it), and only when its content has the
/// hash the user was shown. The name of the copy comes from the hash.
pub fn stage(root: &Path, path: &str, uid: u32, sha: &str, dir: &Path, max: u64) -> Result<PathBuf, String> {
    let mut from = open(root, path, uid)?;
    let m = from.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err("not a regular file".into());
    }
    if m.len() > max {
        return Err("the file is too large".into());
    }
    let fail = |e: io::Error| format!("the file could not be copied: {e}");
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(fail(e)),
        _ => {}
    }
    let d = fs::symlink_metadata(dir).map_err(fail)?;
    // SAFETY: `geteuid` has no preconditions.
    if !d.is_dir() || d.uid() != unsafe { libc::geteuid() } {
        return Err("the staging folder is not the helper's own".into());
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(fail)?;
    let (part, dest) = (dir.join(format!("{sha}.part")), dir.join(format!("{sha}.deb")));
    let _ = fs::remove_file(&part);
    let copied = (|| {
        let mut to = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&part)
            .map_err(fail)?;
        let (mut hash, mut total, mut buf) = (Sha256::default(), 0u64, vec![0u8; 1 << 18]);
        loop {
            let n = from.read(&mut buf).map_err(fail)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > max {
                return Err("the file is too large".into());
            }
            hash.update(&buf[..n]);
            to.write_all(&buf[..n]).map_err(fail)?;
        }
        if hash.finish() != sha {
            return Err("the file changed after it was shown (its checksum differs)".into());
        }
        to.sync_all().and_then(|()| fs::rename(&part, &dest)).map_err(fail)
    })();
    if copied.is_err() {
        let _ = fs::remove_file(&part);
    }
    copied.map(|()| dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;
    use crate::testing::temp_root;

    fn me() -> u32 {
        // SAFETY: `geteuid` has no preconditions.
        unsafe { libc::geteuid() }
    }

    #[test]
    fn links_anywhere_on_the_way_are_refused() {
        let r = temp_root("asuser");
        r.write("/home/u/a.deb", "x");
        assert!(open(&r.path("/"), "/home/u/a.deb", me()).is_ok());
        r.link("/home/u/b.deb", "a.deb");
        r.link("/home/v", "u");
        r.link("/home/u/abs.deb", r.path("/home/u/a.deb").to_str().unwrap());
        for no in ["/home/u/b.deb", "/home/v/a.deb", "/home/u/abs.deb"] {
            assert!(open(&r.path("/"), no, me()).unwrap_err().contains("link"), "{no}");
        }
        assert!(open(&r.path("/home"), "/../home/u/a.deb", me()).is_err());
        assert!(open(&r.path("/"), "/home/u/none.deb", me()).is_err());
    }

    #[test]
    fn another_user_is_never_played_without_the_right_to() {
        let r = temp_root("asuser-other");
        r.write("/a.deb", "x");
        if me() != 0 {
            assert!(open(&r.path("/"), "/a.deb", me() + 1).unwrap_err().contains("as the caller"));
            assert!(open(&r.path("/"), "/a.deb", 0).is_err());
        }
        // The rights of an account are found by its number; an unknown one is refused.
        assert!(identity(me()).is_ok_and(|i| i.uid == me() && i.groups.contains(&i.gid)));
        assert!(identity(u32::MAX - 7).is_err());
    }

    #[test]
    fn only_the_shown_content_is_staged() {
        let r = temp_root("stage");
        r.write("/home/u/a.deb", "content");
        let (dir, sha) = (r.path("/staging"), sha256_hex(b"content"));
        let go = |path: &str, sha: &str, max| stage(&r.path("/"), path, me(), sha, &dir, max);
        let f = go("/home/u/a.deb", &sha, 100).unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"content");
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_file(f).unwrap();
        assert!(go("/home/u/a.deb", &sha256_hex(b"other"), 100).unwrap_err().contains("checksum"));
        assert!(go("/home/u/a.deb", &sha, 3).is_err());
        assert!(go("/home/u", &sha, 100).is_err());
        let fifo = CString::new(r.path("/home/u/pipe.deb").to_str().unwrap()).unwrap();
        // SAFETY: a valid C string for the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(go("/home/u/pipe.deb", &sha, 100).unwrap_err().contains("regular"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "no half copy stays");
        // A planted staging folder is not used.
        r.link("/linked", r.path("/home").to_str().unwrap());
        assert!(stage(&r.path("/"), "/home/u/a.deb", me(), &sha, &r.path("/linked"), 100).is_err());
    }
}
