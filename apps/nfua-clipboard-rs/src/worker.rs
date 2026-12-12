//! The daemon's second thread: everything slow about a copy happens here, never on the thread
//! that answers Win+V, the IPC socket and paste requests.
//!
//! - reading `CLIPBOARD` from its owner (up to `COPY_IMAGE_DEADLINE`) on a connection of its own
//! - the privacy checks (secret hints, the owner's application)
//! - hashing, decoding and the thumbnail of a picture
//! - writing the payload to `data/<id>` and publishing `index.json`, both flushed to disk
//!
//! The queue is bounded by design: one capture waiting (a newer copy replaces it), one index
//! write waiting (a newer one replaces it and inherits its removals), and at most one result per
//! capture. Results come back through an eventfd the main `poll(2)` loop watches. The thread
//! sleeps in `poll(2)` while idle: no timers, no wakeups.

use std::collections::VecDeque;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use x11rb::connection::Connection;
use x11rb::protocol::res;
use x11rb::protocol::xfixes::{self, SelectionEventMask};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::capture;
use crate::selection::Selection;
use crate::store::{prepare_item, publish_index, IndexWrite, PreparedItem};

/// One copy to record.
#[derive(Debug, Clone)]
pub struct CaptureJob {
    /// Count of `CLIPBOARD` changes when the job was made; a newer change cancels it.
    pub gen: u64,
    pub owner: Window,
    pub selection_time: u32,
    /// `excluded_apps`, lowercase.
    pub excluded: Vec<String>,
    pub persist: bool,
    pub data_path: PathBuf,
}

#[derive(Debug)]
pub enum Done {
    /// A capture finished; `None` = nothing to record.
    Captured(Option<PreparedItem>),
}

#[derive(Default)]
struct State {
    capture: Option<CaptureJob>,
    index: Option<IndexWrite>,
    capturing: bool,
    done: VecDeque<Done>,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    /// Latest `CLIPBOARD` change count seen by the main loop.
    latest_gen: AtomicU64,
    stop: AtomicBool,
    /// Wakes the worker (new job or stop).
    job_fd: OwnedFd,
    /// Wakes the main loop (a result is ready).
    done_fd: OwnedFd,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn new_eventfd() -> std::io::Result<OwnedFd> {
    // SAFETY: plain syscall; a valid descriptor or -1 comes back.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn signal(fd: &OwnedFd) {
    let one: u64 = 1;
    // SAFETY: writes 8 bytes from a valid u64 to an eventfd we own.
    unsafe {
        let _ = libc::write(fd.as_raw_fd(), (&one as *const u64).cast(), 8);
    }
}

fn drain(fd: RawFd) {
    let mut v: u64 = 0;
    // SAFETY: reads 8 bytes into a valid u64 from a non-blocking eventfd.
    unsafe {
        let _ = libc::read(fd, (&mut v as *mut u64).cast(), 8);
    }
}

pub struct Worker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start() -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            latest_gen: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            job_fd: new_eventfd()?,
            done_fd: new_eventfd()?,
        });
        let th = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("nfua-clip-work".into())
            .stack_size(1 << 20)
            .spawn(move || run(&th))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// The descriptor the main loop polls for results.
    pub fn done_fd(&self) -> RawFd {
        self.shared.done_fd.as_raw_fd()
    }

    /// `CLIPBOARD` changed hands (count `gen`): a capture still reading for an older owner stops.
    pub fn note_change(&self, gen: u64) {
        self.shared.latest_gen.store(gen, Ordering::Release);
    }

    /// Queue a capture; one still waiting is older and is dropped.
    pub fn capture(&self, job: CaptureJob) {
        self.shared.lock().capture = Some(job);
        signal(&self.shared.job_fd);
    }

    /// A store index sink that hands writes to this worker: one still waiting is replaced, its
    /// removals are kept.
    pub fn index_sink(&self) -> crate::store::IndexSink {
        let shared = Arc::clone(&self.shared);
        Box::new(move |mut w: IndexWrite| {
            let mut st = shared.lock();
            if let Some(old) = st.index.take() {
                for p in old.then_remove {
                    if !w.then_remove.contains(&p) {
                        w.then_remove.push(p);
                    }
                }
            }
            st.index = Some(w);
            drop(st);
            signal(&shared.job_fd);
        })
    }

    /// A capture is waiting or running.
    pub fn capturing(&self) -> bool {
        let st = self.shared.lock();
        st.capturing || st.capture.is_some()
    }

    /// Results ready so far.
    pub fn take_done(&self) -> Vec<Done> {
        drain(self.shared.done_fd.as_raw_fd());
        self.shared.lock().done.drain(..).collect()
    }

    /// Stop: a running capture is cancelled, a waiting one dropped, a waiting index write still
    /// happens. Returns the results nobody took yet.
    pub fn finish(mut self) -> Vec<Done> {
        self.stop_and_join();
        self.shared.lock().done.drain(..).collect()
    }

    fn stop_and_join(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.lock().stop = true;
        signal(&self.shared.job_fd);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// The worker's own X11 client: a hidden window to receive selection data.
struct Reader {
    conn: RustConnection,
    root: Window,
    clip: Selection,
    xres: bool,
}

impl Reader {
    fn connect() -> Option<Self> {
        let (conn, screen_num) = RustConnection::connect(None).ok()?;
        let screen = conn.setup().roots.get(screen_num)?;
        let root = screen.root;
        let win = conn.generate_id().ok()?;
        conn.create_window(
            0,
            win,
            root,
            -10,
            -10,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::PROPERTY_CHANGE),
        )
        .ok()?;
        xfixes::query_version(&conn, 5, 0).ok()?.reply().ok()?;
        let xres = res::query_version(&conn, 1, 2)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        conn.flush().ok()?;
        let clip = Selection::new(&conn, win).ok()?;
        Some(Self {
            conn,
            root,
            clip,
            xres,
        })
    }

    fn watch_clipboard(&self, on: bool) {
        let mask = if on {
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE
        } else {
            SelectionEventMask::default()
        };
        let _ = xfixes::select_selection_input(&self.conn, self.root, self.clip.clipboard, mask);
        let _ = self.conn.flush();
    }

    fn capture(&mut self, job: &CaptureJob, cancelled: &dyn Fn() -> bool) -> Option<crate::store::Captured> {
        self.watch_clipboard(true);
        self.clip.expect_owner(Some((job.owner, job.selection_time)));
        self.clip.discard_pending(&self.conn);
        let out = (|| {
            // The owner may be gone already, or another one took over before the watch began.
            if self.clip.current_owner(&self.conn) != Some(job.owner) || cancelled() {
                return None;
            }
            if !job.excluded.is_empty() {
                let mut names = owner_identity(&self.conn, self.root, job.owner, self.xres);
                if names.is_empty() {
                    // Nothing names the owner: the focused window is the best remaining guess.
                    names = focused_identity(&self.conn, self.root);
                }
                if is_excluded(&names, &job.excluded) {
                    return None;
                }
            }
            capture::capture(&self.conn, &mut self.clip, cancelled)
        })();
        self.watch_clipboard(false);
        self.clip.expect_owner(None);
        out
    }
}

fn run(sh: &Shared) {
    let mut reader: Option<Reader> = None;
    loop {
        drain(sh.job_fd.as_raw_fd());
        let (index, capture, stop) = {
            let mut st = sh.lock();
            let index = st.index.take();
            let capture = if st.stop { None } else { st.capture.take() };
            if st.stop {
                st.capture = None;
            }
            st.capturing = capture.is_some();
            (index, capture, st.stop)
        };
        if let Some(w) = index {
            let _ = publish_index(w);
        }
        if let Some(job) = capture {
            if reader.is_none() {
                reader = Reader::connect();
            }
            let cancelled = || {
                sh.stop.load(Ordering::Acquire) || sh.latest_gen.load(Ordering::Acquire) != job.gen
            };
            let captured = reader.as_mut().and_then(|r| r.capture(&job, &cancelled));
            let prepared = captured.and_then(|c| prepare_item(c, &job.data_path, job.persist));
            {
                let mut st = sh.lock();
                st.capturing = false;
                st.done.push_back(Done::Captured(prepared));
            }
            signal(&sh.done_fd);
            nfua_common_rs::shm_surface::trim_heap();
            continue;
        }
        if stop {
            let st = sh.lock();
            if st.index.is_none() {
                return;
            }
            continue;
        }
        let pending = {
            let st = sh.lock();
            st.index.is_some() || st.capture.is_some() || st.stop
        };
        if pending {
            continue;
        }
        // Idle: sleep until a job arrives, servicing abandoned transfers on the way.
        let mut pfds = [
            libc::pollfd {
                fd: sh.job_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: reader.as_ref().map_or(-1, |r| r.conn.stream().as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: two valid pollfd entries; a negative fd is ignored by poll(2).
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc > 0 && pfds[1].revents != 0 {
            if let Some(r) = reader.as_mut() {
                if pfds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    reader = None;
                } else {
                    r.clip.discard_pending(&r.conn);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Who owns the clipboard
// ---------------------------------------------------------------------------

fn intern(conn: &RustConnection, name: &str) -> Option<u32> {
    conn.intern_atom(true, name.as_bytes())
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
        .filter(|&a| a != x11rb::NONE)
}

fn wm_class(conn: &RustConnection, win: Window) -> Vec<String> {
    conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::ANY, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 8 && !r.value.is_empty())
        .map(|r| split_wm_class(&r.value))
        .unwrap_or_default()
}

/// `instance\0class\0` as lowercase names.
pub fn split_wm_class(raw: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(raw)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn card32(conn: &RustConnection, win: Window, atom: Option<u32>) -> Option<u32> {
    conn.get_property(false, win, atom?, AtomEnum::ANY, 0, 1)
        .ok()?
        .reply()
        .ok()
        .filter(|r| r.format == 32)?
        .value32()?
        .next()
        .filter(|&v| v != 0)
}

/// PID of the client that created `win`, from the server itself (X-Resource 1.2).
fn client_pid(conn: &RustConnection, win: Window) -> Option<u32> {
    let spec = res::ClientIdSpec {
        client: win,
        mask: res::ClientIdMask::LOCAL_CLIENT_PID,
    };
    let rep = res::query_client_ids(conn, &[spec]).ok()?.reply().ok()?;
    rep.ids
        .iter()
        .find(|id| id.spec.mask == res::ClientIdMask::LOCAL_CLIENT_PID)
        .and_then(|id| id.value.first().copied())
        .filter(|&p| p != 0)
}

/// Process name and executable file name of `pid`, lowercase.
pub fn process_names(pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
        let c = comm.trim().to_lowercase();
        if !c.is_empty() {
            out.push(c);
        }
    }
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        let name = exe.file_name().map(|n| n.to_string_lossy().to_lowercase());
        if let Some(n) = name.map(|n| n.trim_end_matches(" (deleted)").to_string()) {
            if !n.is_empty() && !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

/// Names of the application that owns `owner`: `WM_CLASS` of the window or of the nearest
/// ancestor (toolkits often own the clipboard with a hidden child), of its `WM_CLIENT_LEADER`,
/// and the process behind it (`_NET_WM_PID`, else X-Resource).
pub fn owner_identity(conn: &RustConnection, root: Window, owner: Window, xres: bool) -> Vec<String> {
    if owner == x11rb::NONE || owner == root {
        return Vec::new();
    }
    let pid_atom = intern(conn, "_NET_WM_PID");
    let leader_atom = intern(conn, "WM_CLIENT_LEADER");
    let mut names: Vec<String> = Vec::new();
    let add = |v: Vec<String>, names: &mut Vec<String>| {
        for n in v {
            if !names.contains(&n) {
                names.push(n);
            }
        }
    };
    let mut pid = None;
    let mut win = owner;
    for _ in 0..16 {
        let cls = wm_class(conn, win);
        let found_class = !cls.is_empty();
        add(cls, &mut names);
        pid = pid.or_else(|| card32(conn, win, pid_atom));
        if found_class {
            break;
        }
        let Some(tree) = conn.query_tree(win).ok().and_then(|c| c.reply().ok()) else {
            break;
        };
        if tree.parent == x11rb::NONE || tree.parent == root {
            break;
        }
        win = tree.parent;
    }
    if let Some(leader) = card32(conn, owner, leader_atom).filter(|&l| l != owner) {
        add(wm_class(conn, leader), &mut names);
        pid = pid.or_else(|| card32(conn, leader, pid_atom));
    }
    if pid.is_none() && xres {
        pid = client_pid(conn, owner);
    }
    if let Some(p) = pid {
        add(process_names(p), &mut names);
    }
    names
}

/// Names of the focused window's application (`_NET_ACTIVE_WINDOW`).
fn focused_identity(conn: &RustConnection, root: Window) -> Vec<String> {
    let active = intern(conn, "_NET_ACTIVE_WINDOW");
    match card32(conn, root, active) {
        Some(w) => wm_class(conn, w),
        None => Vec::new(),
    }
}

pub fn is_excluded(names: &[String], excluded: &[String]) -> bool {
    names.iter().any(|n| excluded.iter().any(|e| e == n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_excluded_names_match_class_instance_and_process() {
        let names = split_wm_class(b"keepassxc\0KeePassXC\0");
        assert_eq!(names, vec!["keepassxc".to_string(), "keepassxc".to_string()]);
        let excluded = vec!["keepassxc".to_string(), "bitwarden".to_string()];
        assert!(is_excluded(&names, &excluded));
        assert!(!is_excluded(&split_wm_class(b"gedit\0Gedit\0"), &excluded));
        assert!(!is_excluded(&[], &excluded));
        // The test process itself: its name comes from /proc.
        let me = process_names(std::process::id());
        assert!(!me.is_empty());
        assert!(me.iter().all(|n| *n == n.to_lowercase()));
    }

    #[test]
    fn test_worker_coalesces_index_writes_and_keeps_removals() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-clip-worker-{}-{}",
            std::process::id(),
            crate::store::now_secs_f64().to_bits()
        ));
        fs::create_dir_all(dir.join("data/aaaaaaaaaaaaaaaa")).unwrap();
        fs::create_dir_all(dir.join("data/bbbbbbbbbbbbbbbb")).unwrap();
        let w = Worker::start().unwrap();
        let sink = w.index_sink();
        sink(IndexWrite {
            root: dir.clone(),
            bytes: br#"{"version":1,"items":[]}"#.to_vec(),
            then_remove: vec![dir.join("data/aaaaaaaaaaaaaaaa")],
        });
        sink(IndexWrite {
            root: dir.clone(),
            bytes: br#"{"version":1,"items":[],"n":2}"#.to_vec(),
            then_remove: vec![dir.join("data/bbbbbbbbbbbbbbbb")],
        });
        assert!(w.finish().is_empty());
        let idx = fs::read_to_string(dir.join("index.json")).unwrap();
        assert!(idx.contains("\"n\":2"), "{idx}");
        assert!(!dir.join("data/aaaaaaaaaaaaaaaa").exists());
        assert!(!dir.join("data/bbbbbbbbbbbbbbbb").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
