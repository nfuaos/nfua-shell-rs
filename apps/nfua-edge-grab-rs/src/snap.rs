//! Snap Assist reporter: sends `snap <client> <area> <wx> <wy> <ww> <wh>\n`
//! to `nfua-alttab`'s Unix domain socket when a window lands in a half/quarter tile.

use std::env;
use std::ffi::CString;
use std::mem;
use std::path::Path;

use x11rb::protocol::xproto::Window;

use crate::geometry::TileArea;
use crate::settings::normalize_display;

pub struct SnapAssist {
    pub enabled: bool,
    pub sock_path: String,
    seen: [(Window, Option<TileArea>); 128],
    seen_next: usize,
    pub candidate: Option<Window>,
    pub check_ms: f64,
}

impl SnapAssist {
    pub fn new(display_str: &str) -> Self {
        let enabled = env::var("EDGE_GRAB_SNAP")
            .ok()
            .and_then(|v| v.trim().parse::<i32>().ok())
            .map(|n| n != 0)
            .unwrap_or(true);

        let sock_path = if !enabled {
            String::new()
        } else if let Ok(p) = env::var("EDGE_GRAB_SNAP_SOCKET") {
            if !p.is_empty() {
                p
            } else {
                default_snap_socket(display_str)
            }
        } else {
            default_snap_socket(display_str)
        };

        Self {
            enabled,
            sock_path,
            seen: [(0, None); 128],
            seen_next: 0,
            candidate: None,
            check_ms: 0.0,
        }
    }

    pub fn seen_area(&mut self, frame: Window, area: Option<TileArea>, store: bool) -> Option<TileArea> {
        for slot in &mut self.seen {
            if slot.0 == frame {
                let prev = slot.1;
                if store {
                    slot.1 = area;
                }
                return prev;
            }
        }
        if store {
            self.seen[self.seen_next] = (frame, area);
            self.seen_next = (self.seen_next + 1) % self.seen.len();
        }
        None
    }

    pub fn send_line(&self, line: &str, debug: i32) -> bool {
        if self.sock_path.is_empty() {
            return false;
        }
        let ok = send_unix_nonblock(&self.sock_path, line.as_bytes());
        if !ok && debug > 0 {
            eprintln!("snap assist: nobody on {}", self.sock_path);
        }
        ok
    }
}

fn is_private_runtime_dir(path: &Path, uid: u32) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_dir() {
        return false;
    }
    use std::os::unix::fs::MetadataExt;
    meta.uid() == uid && (meta.mode() & 0o777) == 0o700
}

fn default_snap_socket_with(display_str: &str, xdg_runtime: Option<&str>, uid: u32) -> String {
    let norm = normalize_display(display_str).replace('/', "_");
    if let Some(rt) = xdg_runtime.filter(|s| !s.is_empty()) {
        if is_private_runtime_dir(Path::new(rt), uid) {
            return format!("{rt}/nfua-alttab{norm}.sock");
        }
    }
    let run_user = format!("/run/user/{uid}");
    if is_private_runtime_dir(Path::new(&run_user), uid) {
        return format!("{run_user}/nfua-alttab{norm}.sock");
    }
    // Never fall back to world-writable `/tmp`: disable Snap Assist IPC when no private 0700 runtime dir exists.
    String::new()
}

pub fn default_snap_socket(display_str: &str) -> String {
    let uid = unsafe { libc::geteuid() };
    let xdg = env::var("XDG_RUNTIME_DIR").ok();
    default_snap_socket_with(display_str, xdg.as_deref(), uid)
}

/// Non-blocking `AF_UNIX` connect + write, transparently falling back to `/proc/self/fd/<dfd>/<file>`
/// when `sock_path` exceeds `sun_path` capacity (e.g. inside deep temporary test directories).
pub fn send_unix_nonblock(sock_path: &str, payload: &[u8]) -> bool {
    unsafe {
        let fd = libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        );
        if fd < 0 {
            return false;
        }

        let mut sa: libc::sockaddr_un = mem::zeroed();
        sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let max_len = sa.sun_path.len();

        let mut dfd: libc::c_int = -1;
        let target_bytes: Vec<u8> = if sock_path.len() < max_len {
            sock_path.as_bytes().to_vec()
        } else {
            let p = Path::new(sock_path);
            let Some(parent) = p.parent().and_then(|d| d.to_str()) else {
                libc::close(fd);
                return false;
            };
            let Some(file) = p.file_name().and_then(|f| f.to_str()) else {
                libc::close(fd);
                return false;
            };
            let Ok(c_dir) = CString::new(parent) else {
                libc::close(fd);
                return false;
            };
            dfd = libc::open(c_dir.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
            if dfd < 0 {
                libc::close(fd);
                return false;
            }
            let short = format!("/proc/self/fd/{dfd}/{file}");
            if short.len() >= max_len {
                libc::close(dfd);
                libc::close(fd);
                return false;
            }
            short.into_bytes()
        };

        for (i, &b) in target_bytes.iter().enumerate() {
            sa.sun_path[i] = b as libc::c_char;
        }
        sa.sun_path[target_bytes.len()] = 0;

        let rc = libc::connect(
            fd,
            (&sa as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        );
        if dfd >= 0 {
            libc::close(dfd);
        }
        let ok = rc == 0;
        if ok {
            // MSG_NOSIGNAL: a listener that closes early must never SIGPIPE the daemon.
            let _ = libc::send(
                fd,
                payload.as_ptr().cast::<libc::c_void>(),
                payload.len(),
                libc::MSG_NOSIGNAL,
            );
            libc::shutdown(fd, libc::SHUT_WR);
        }
        libc::close(fd);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    #[test]
    fn test_default_snap_socket_format() {
        let s = default_snap_socket(":470.0");
        assert!(s.ends_with("/nfua-alttab:470.sock"), "got {s}");
    }

    #[test]
    fn test_send_unix_nonblock_missing_and_bogus_paths() {
        assert!(!send_unix_nonblock("/nonexistent-nfua-eg/x.sock", b"x\n"));
        assert!(!send_unix_nonblock("", b"x\n"));
        // Path longer than sun_path whose parent does not exist: clean false, no fd leak/panic.
        let long = format!("/nonexistent-nfua-eg/{}/x.sock", "d".repeat(200));
        assert!(!send_unix_nonblock(&long, b"x\n"));
    }

    #[test]
    fn test_seen_area_ring_wraps_without_panic() {
        let mut s = SnapAssist {
            enabled: true,
            sock_path: String::new(),
            seen: [(0, None); 128],
            seen_next: 0,
            candidate: None,
            check_ms: 0.0,
        };
        for w in 1..=300u32 {
            assert_eq!(s.seen_area(w, Some(TileArea::Left), true), None);
        }
        assert_eq!(s.seen_area(300, None, false), Some(TileArea::Left));
        assert!(!s.send_line("snap 1 left 0 0 1 1\n", 0));
    }

    #[test]
    fn test_send_unix_nonblock_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-eg-snaptest-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("nfua-alttab:470.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind unix sock");

        let msg = "snap 12345 left 0 0 3840 2068\n";
        assert!(send_unix_nonblock(sock.to_str().unwrap(), msg.as_bytes()));

        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = String::new();
        stream.read_to_string(&mut buf).expect("read");
        assert_eq!(buf, msg);

        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn test_default_snap_socket_requires_0700_and_never_uses_tmp() {
        use std::os::unix::fs::PermissionsExt;

        let uid = unsafe { libc::geteuid() };
        let base = std::env::temp_dir().join(format!("nfua-eg-rtcheck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let priv_dir = base.join("priv");
        let wide_dir = base.join("wide");
        std::fs::create_dir_all(&priv_dir).unwrap();
        std::fs::create_dir_all(&wide_dir).unwrap();
        std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&wide_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Private 0700 XDG_RUNTIME_DIR is accepted.
        let ok_sock = default_snap_socket_with(":470.0", priv_dir.to_str(), uid);
        assert_eq!(ok_sock, format!("{}/nfua-alttab:470.sock", priv_dir.display()));

        // World/group-readable dir (or `/tmp`) is rejected; fallback never uses `/tmp`.
        let wide_sock = default_snap_socket_with(":470.0", wide_dir.to_str(), uid);
        assert!(!wide_sock.starts_with("/tmp/"), "must never fall back to /tmp: {wide_sock}");
        assert!(
            wide_sock.is_empty() || wide_sock == format!("/run/user/{uid}/nfua-alttab:470.sock"),
            "unexpected fallback: {wide_sock}"
        );

        let tmp_sock = default_snap_socket_with(":470.0", Some("/tmp"), uid);
        assert!(!tmp_sock.starts_with("/tmp/"), "must reject /tmp: {tmp_sock}");

        let missing_sock = default_snap_socket_with(":470.0", None, uid);
        assert!(!missing_sock.starts_with("/tmp/"), "must never fall back to /tmp: {missing_sock}");

        // Impossible UID has no `/run/user/<uid>` -> returns empty string (disabled) instead of `/tmp`.
        let no_uid_sock = default_snap_socket_with(":470.0", None, u32::MAX - 1);
        assert_eq!(no_uid_sock, "");

        let _ = std::fs::remove_dir_all(&base);
    }
}
