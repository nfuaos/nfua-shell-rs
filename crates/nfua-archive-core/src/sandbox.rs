//! Landlock confinement of the archive worker (raw syscalls, no extra crate).
//!
//! After [`confine`], the process (and anything it starts, such as `7z`) may read the given
//! read paths and run only the system's programs and libraries; it may write only below the
//! directories it holds descriptors for (the private stage or work folder), and execute
//! nothing there. Where the kernel supports it, it also may not: reach pathname UNIX sockets
//! (ABI 9) or abstract ones (ABI 6), signal processes outside the sandbox (ABI 6), use device
//! ioctls (ABI 5), or open TCP (ABI 4) or UDP (ABI 10) traffic.

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: libc::c_int = 1;

// Filesystem access rights (ABI 1 unless noted).
const FS_EXECUTE: u64 = 1 << 0;
const FS_WRITE_FILE: u64 = 1 << 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_REMOVE_DIR: u64 = 1 << 4;
const FS_REMOVE_FILE: u64 = 1 << 5;
const FS_MAKE_CHAR: u64 = 1 << 6;
const FS_MAKE_DIR: u64 = 1 << 7;
const FS_MAKE_REG: u64 = 1 << 8;
const FS_MAKE_SOCK: u64 = 1 << 9;
const FS_MAKE_FIFO: u64 = 1 << 10;
const FS_MAKE_BLOCK: u64 = 1 << 11;
const FS_MAKE_SYM: u64 = 1 << 12;
/// ABI 2.
const FS_REFER: u64 = 1 << 13;
/// ABI 3.
const FS_TRUNCATE: u64 = 1 << 14;
/// ABI 5.
const FS_IOCTL_DEV: u64 = 1 << 15;
/// ABI 9: connecting to pathname UNIX sockets.
const FS_RESOLVE_UNIX: u64 = 1 << 16;
// Network rights.
const NET_BIND_TCP: u64 = 1 << 0;
const NET_CONNECT_TCP: u64 = 1 << 1;
/// ABI 10.
const NET_BIND_UDP: u64 = 1 << 2;
const NET_CONNECT_SEND_UDP: u64 = 1 << 3;
// Scopes (ABI 6).
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The kernel's Landlock ABI version (0 = not available).
pub fn abi_version() -> u32 {
    // SAFETY: the version query takes no attribute.
    let v = unsafe {
        libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<RulesetAttr>(), 0usize, CREATE_RULESET_VERSION)
    };
    if v < 0 {
        0
    } else {
        v as u32
    }
}

/// What [`confine`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Landlock rules apply (with this ABI version).
    Enforced(u32),
    /// The kernel has no Landlock; only `no_new_privs` applies. The worker refuses to run then:
    /// there is no switch that lets it run unconfined.
    Unavailable,
}

/// Directories may carry every right; files only file rights.
fn rights_for(fd: RawFd, access: u64) -> u64 {
    // SAFETY: zeroed stat is a valid out-buffer for an open descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    unsafe { libc::fstat(fd, &mut st) };
    let file_only = FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV;
    if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        access
    } else {
        access & file_only
    }
}

fn add_fd_rule(ruleset: i32, fd: RawFd, access: u64) -> io::Result<()> {
    let attr = PathBeneathAttr { allowed_access: rights_for(fd, access), parent_fd: fd };
    // SAFETY: valid ruleset descriptor and attribute.
    let r = unsafe { libc::syscall(libc::SYS_landlock_add_rule, ruleset, RULE_PATH_BENEATH, &attr as *const PathBeneathAttr, 0u32) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn add_rule(ruleset: i32, path: &Path, access: u64) -> io::Result<()> {
    let c = CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: valid C string; O_PATH opens without reading.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        // A path that does not exist (e.g. /lib64 on some systems) simply grants nothing.
        return Ok(());
    }
    let r = add_fd_rule(ruleset, fd, access);
    // SAFETY: `fd` is ours.
    unsafe { libc::close(fd) };
    r
}

/// Confine this process: read access to `read` and the system's library and config paths,
/// write access only below the directories open at `write` (never by name, so a renamed or
/// swapped path cannot widen it), execute only system programs. `PR_SET_NO_NEW_PRIVS` is
/// always set.
pub fn confine(read: &[&Path], write: &[RawFd]) -> io::Result<Status> {
    // SAFETY: plain prctl.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let abi = abi_version();
    if abi == 0 {
        return Ok(Status::Unavailable);
    }
    let mut fs_all = FS_EXECUTE
        | FS_WRITE_FILE
        | FS_READ_FILE
        | FS_READ_DIR
        | FS_REMOVE_DIR
        | FS_REMOVE_FILE
        | FS_MAKE_CHAR
        | FS_MAKE_DIR
        | FS_MAKE_REG
        | FS_MAKE_SOCK
        | FS_MAKE_FIFO
        | FS_MAKE_BLOCK
        | FS_MAKE_SYM;
    if abi >= 2 {
        fs_all |= FS_REFER;
    }
    if abi >= 3 {
        fs_all |= FS_TRUNCATE;
    }
    if abi >= 5 {
        fs_all |= FS_IOCTL_DEV;
    }
    if abi >= 9 {
        // Handled and never granted: no D-Bus, no systemd, no session sockets by path.
        fs_all |= FS_RESOLVE_UNIX;
    }
    let mut net = 0;
    if abi >= 4 {
        net |= NET_BIND_TCP | NET_CONNECT_TCP;
    }
    if abi >= 10 {
        net |= NET_BIND_UDP | NET_CONNECT_SEND_UDP;
    }
    let attr = RulesetAttr {
        handled_access_fs: fs_all,
        handled_access_net: net,
        scoped: if abi >= 6 { SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL } else { 0 },
    };
    let size = match abi {
        6.. => std::mem::size_of::<RulesetAttr>(),
        4..=5 => 2 * std::mem::size_of::<u64>(),
        _ => std::mem::size_of::<u64>(),
    };
    // SAFETY: valid attribute, at least `size` bytes long.
    let rs = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attr as *const RulesetAttr, size, 0u32) };
    if rs < 0 {
        return Err(io::Error::last_os_error());
    }
    let rs = rs as i32;
    let sys = FS_EXECUTE | FS_READ_FILE | FS_READ_DIR;
    let data = FS_READ_FILE | FS_READ_DIR;
    let result = (|| {
        for p in ["/usr", "/lib", "/lib64", "/etc/ld.so.cache", "/etc/ld.so.conf", "/etc/ld.so.conf.d"] {
            add_rule(rs, Path::new(p), sys)?;
        }
        for p in ["/etc/localtime", "/proc/self", "/sys/devices/system/cpu", "/run/nfua-sched-pub", "/dev/urandom"] {
            add_rule(rs, Path::new(p), data)?;
        }
        // Child programs (7-Zip) get their unused output sent here.
        add_rule(rs, Path::new("/dev/null"), FS_READ_FILE | FS_WRITE_FILE)?;
        for p in read {
            add_rule(rs, p, data)?;
        }
        let w = fs_all & !(FS_EXECUTE | FS_IOCTL_DEV | FS_RESOLVE_UNIX | FS_MAKE_CHAR | FS_MAKE_BLOCK | FS_MAKE_SOCK | FS_MAKE_FIFO);
        for &fd in write {
            add_fd_rule(rs, fd, w)?;
        }
        // SAFETY: plain syscall on our ruleset.
        if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, rs, 0u32) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    // SAFETY: the ruleset descriptor is ours.
    unsafe { libc::close(rs) };
    result.map(|()| Status::Enforced(abi))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Runs in a child copy of the test binary (see the test below), never in the harness.
    #[test]
    fn child_side() {
        let Some(dir) = std::env::var_os("NFUA_LANDLOCK_CHILD") else { return };
        let dir = Path::new(&dir);
        let allowed = dir.join("allowed");
        let input = dir.join("input.txt");
        // Things to try once confined, set up before.
        let abstract_name = format!("nfua-landlock-test-{}", std::process::id());
        let abs = {
            use std::os::linux::net::SocketAddrExt;
            let a = std::os::unix::net::SocketAddr::from_abstract_name(abstract_name.as_bytes()).unwrap();
            std::os::unix::net::UnixListener::bind_addr(&a).unwrap()
        };
        let path_sock = dir.join("sock");
        let _ps = std::os::unix::net::UnixListener::bind(&path_sock).unwrap();
        let dfd = fs::File::open(&allowed).unwrap();
        use std::os::fd::AsRawFd;
        let st = confine(&[&input, dir], &[dfd.as_raw_fd()]).unwrap();
        assert!(matches!(st, Status::Enforced(_)));
        fs::write(allowed.join("ok.txt"), "x").expect("write inside");
        fs::create_dir(allowed.join("sub")).expect("mkdir inside");
        assert_eq!(fs::read_to_string(&input).unwrap(), "in");
        let e = fs::write(dir.join("outside.txt"), "x").unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EACCES), "{e}");
        // Nothing written may be run, and readable data may not be run either.
        let e = std::process::Command::new(allowed.join("tool")).status().unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EACCES), "exec from the write folder: {e}");
        let e = std::process::Command::new(dir.join("tool")).status().unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EACCES), "exec from a read folder: {e}");
        assert!(std::process::Command::new("/usr/bin/true").status().unwrap().success(), "system programs still run");
        let abi = abi_version();
        if abi >= 4 {
            let e = std::net::TcpStream::connect("127.0.0.1:9").unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::EACCES), "{e}");
        }
        if abi >= 6 {
            use std::os::linux::net::SocketAddrExt;
            let a = std::os::unix::net::SocketAddr::from_abstract_name(abstract_name.as_bytes()).unwrap();
            let e = std::os::unix::net::UnixStream::connect_addr(&a).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::EPERM), "abstract socket: {e}");
            // SAFETY: signal 0 only checks permission.
            let r = unsafe { libc::kill(libc::getppid(), 0) };
            assert_eq!((r, io::Error::last_os_error().raw_os_error()), (-1, Some(libc::EPERM)), "signal outside");
        }
        if abi >= 9 {
            let e = std::os::unix::net::UnixStream::connect(&path_sock).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::EACCES), "pathname socket: {e}");
        }
        if abi >= 10 {
            let sent = std::net::UdpSocket::bind("127.0.0.1:0").and_then(|s| s.send_to(b"x", "127.0.0.1:9"));
            assert!(sent.is_err(), "UDP must be refused");
        }
        drop(abs);
        println!("CHILD-CHECKS-DONE");
    }

    #[test]
    fn confinement_blocks_writes_exec_and_ipc_outside() {
        eprintln!("landlock abi {}", abi_version());
        if abi_version() == 0 {
            return;
        }
        let dir = std::env::temp_dir().join(format!("nfua-arc-landlock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("allowed")).unwrap();
        fs::write(dir.join("input.txt"), "in").unwrap();
        fs::write(dir.join("secret.txt"), "s").unwrap();
        for p in [dir.join("tool"), dir.join("allowed/tool")] {
            fs::copy("/usr/bin/true", &p).unwrap();
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sandbox::tests::child_side", "--test-threads=1", "--nocapture"])
            .env("NFUA_LANDLOCK_CHILD", &dir)
            .output()
            .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{text}");
        assert!(text.contains("CHILD-CHECKS-DONE") && text.contains("1 passed"), "{text}");
        assert!(dir.join("allowed/ok.txt").is_file());
        assert!(!dir.join("outside.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
