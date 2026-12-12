//! Background work: page rendering, metadata, text search, the open dialog and printing.
//! Every result reaches the UI thread as a [`UiEvent`] plus one byte on a wake socket.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use nfua_common_rs::i18n;
use nfua_common_rs::paths;

use crate::pdf::{self, PdfInfo, Pixmap};

const RENDER_THREADS: usize = 2;

pub enum UiEvent {
    Opened {
        doc: u64,
        result: Result<PdfInfo, String>,
    },
    PageSizes {
        doc: u64,
        sizes: Vec<(f32, f32)>,
    },
    Rendered {
        job: RenderJob,
        result: Result<Pixmap, String>,
    },
    SearchDone {
        serial: u64,
        result: Result<Vec<pdf::Match>, String>,
    },
    FilePicked(Result<Option<PathBuf>, String>),
    PrintDone(String),
}

/// Cloneable sender that also wakes the UI thread's `poll(2)`.
#[derive(Clone)]
pub struct Notifier {
    tx: Sender<UiEvent>,
    wake: Arc<UnixStream>,
}

impl Notifier {
    /// Returns the notifier, the event receiver and the socket to poll for wake-ups.
    pub fn new() -> std::io::Result<(Self, Receiver<UiEvent>, UnixStream)> {
        let (wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;
        let (tx, rx) = mpsc::channel();
        let notifier = Self {
            tx,
            wake: Arc::new(wake_tx),
        };
        Ok((notifier, rx, wake_rx))
    }

    pub fn send(&self, ev: UiEvent) {
        if self.tx.send(ev).is_ok() {
            // A full socket means the UI thread already has a wake-up pending.
            let mut wake: &UnixStream = &self.wake;
            let _ = wake.write(&[1]);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn spawn_thread(name: &str, body: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new().name(name.to_string()).spawn(body);
}

// ---------------------------------------------------------------------------
// Page rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderJob {
    pub generation: u64,
    pub page: u32,
    pub rotation: u8,
    /// Target unrotated pixel bounds passed to `pdftoppm -scale-to-x/-scale-to-y`.
    pub width_px: u32,
    pub height_px: u32,
}

struct Running {
    token: u64,
    job: RenderJob,
    child: Option<Child>,
    cancelled: bool,
}

impl Running {
    fn cancel(&mut self) {
        self.cancelled = true;
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
    }
}

#[derive(Default)]
struct RenderState {
    path: PathBuf,
    wanted: VecDeque<RenderJob>,
    running: Vec<Running>,
    invert: bool,
    next_token: u64,
    quit: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<RenderState>,
    ready: Condvar,
}

/// Render threads fed by a small replaceable wish list (current page first, then neighbours).
pub struct Renderer {
    shared: Arc<Shared>,
}

impl Renderer {
    pub fn new(notifier: &Notifier) -> Self {
        let shared = Arc::new(Shared::default());
        for _ in 0..RENDER_THREADS {
            let shared = Arc::clone(&shared);
            let notifier = notifier.clone();
            spawn_thread("pdf-render", move || render_loop(&shared, &notifier));
        }
        Self { shared }
    }

    /// Switch to another file and drop all work for the previous one.
    pub fn set_document(&self, path: &Path) {
        let mut st = lock(&self.shared.state);
        st.path = path.to_path_buf();
        st.wanted.clear();
        st.running.iter_mut().for_each(Running::cancel);
    }

    /// Replace the wish list. Running renders that are no longer wanted are killed at once.
    pub fn request(&self, jobs: Vec<RenderJob>, invert: bool) {
        let mut st = lock(&self.shared.state);
        for r in &mut st.running {
            if !r.cancelled && !jobs.contains(&r.job) {
                r.cancel();
            }
        }
        let busy: Vec<RenderJob> = st
            .running
            .iter()
            .filter(|r| !r.cancelled)
            .map(|r| r.job)
            .collect();
        st.wanted = jobs.into_iter().filter(|j| !busy.contains(j)).collect();
        st.invert = invert;
        drop(st);
        self.shared.ready.notify_all();
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let mut st = lock(&self.shared.state);
        st.quit = true;
        st.wanted.clear();
        st.running.iter_mut().for_each(Running::cancel);
        drop(st);
        self.shared.ready.notify_all();
    }
}

fn render_loop(shared: &Shared, notifier: &Notifier) {
    loop {
        let (token, job, path, invert) = {
            let mut st = lock(&shared.state);
            loop {
                if st.quit {
                    return;
                }
                if let Some(job) = st.wanted.pop_front() {
                    st.next_token += 1;
                    let token = st.next_token;
                    st.running.push(Running {
                        token,
                        job,
                        child: None,
                        cancelled: false,
                    });
                    break (token, job, st.path.clone(), st.invert);
                }
                st = shared.ready.wait(st).unwrap_or_else(PoisonError::into_inner);
            }
        };
        if let Some(result) = render_page(shared, token, job, &path, invert) {
            notifier.send(UiEvent::Rendered { job, result });
        }
    }
}

/// Remove the bookkeeping entry of one render.
fn finish_running(shared: &Shared, token: u64) -> Option<Running> {
    let mut st = lock(&shared.state);
    let idx = st.running.iter().position(|r| r.token == token)?;
    Some(st.running.swap_remove(idx))
}

/// Expected maximum raw PPM (`P6`) byte size for an explicit `-scale-to-x W -scale-to-y H` render.
pub(crate) fn ppm_byte_cap(width_px: u32, height_px: u32) -> u64 {
    let w = u64::from(width_px.max(1));
    let h = u64::from(height_px.max(1));
    w.saturating_add(1)
        .saturating_mul(h.saturating_add(1))
        .saturating_mul(3)
        .saturating_add(64)
}

/// Rasterize one page through a pipe. `None` means the render was cancelled meanwhile.
fn render_page(
    shared: &Shared,
    token: u64,
    job: RenderJob,
    path: &Path,
    invert: bool,
) -> Option<Result<Pixmap, String>> {
    let page = job.page.to_string();
    let req_w = job.width_px.max(1);
    let req_h = job.height_px.max(1);
    if (req_w as f64) * (req_h as f64) > f64::from(pdf::MAX_RASTER_PX) {
        let cancelled = finish_running(shared, token).is_some_and(|r| r.cancelled);
        return (!cancelled).then(|| Err("Requested page raster exceeds limit".into()));
    }
    let sw = req_w.to_string();
    let sh = req_h.to_string();
    let max_ppm = ppm_byte_cap(req_w, req_h);
    let spawned = Command::new("pdftoppm")
        .args([
            "-q",
            "-cropbox",
            "-f",
            &page,
            "-l",
            &page,
            "-scale-to-x",
            &sw,
            "-scale-to-y",
            &sh,
            "--",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let cancelled = finish_running(shared, token).is_some_and(|r| r.cancelled);
            return (!cancelled).then(|| Err(tool_error("pdftoppm", &e)));
        }
    };
    let stdout = child.stdout.take();
    {
        let mut st = lock(&shared.state);
        if let Some(r) = st.running.iter_mut().find(|r| r.token == token) {
            r.child = Some(child);
            if r.cancelled {
                r.cancel();
            }
        }
    }
    let ppm = read_capped(stdout, max_ppm + 1);
    let overflowed = ppm.len() as u64 > max_ppm;
    if overflowed {
        let mut st = lock(&shared.state);
        if let Some(r) = st.running.iter_mut().find(|r| r.token == token) {
            if let Some(c) = r.child.as_mut() {
                let _ = c.kill();
            }
        }
    }

    // The entry leaves the shared list before `wait`, so nobody can signal a reaped process.
    let mut running = finish_running(shared, token)?;
    let exit_ok = running
        .child
        .as_mut()
        .and_then(|c| c.wait().ok())
        .is_some_and(|s| s.success());
    if running.cancelled {
        return None;
    }
    let decoded = if !overflowed && exit_ok {
        pdf::parse_ppm_p6(&ppm)
    } else {
        None
    };
    drop(ppm);
    let Some(decoded) = decoded else {
        return Some(Err(if i18n::current_locale() == "en" {
            format!("Page {} could not be displayed", job.page)
        } else {
            format!("{} {}: {}", i18n::tr("Page"), job.page, i18n::tr("Failed"))
        }));
    };
    let mut pix = pdf::rotate_cw(decoded, job.rotation);
    if invert {
        pdf::invert_bgra(&mut pix.bgra);
        pix.inverted = true;
    }
    Some(Ok(pix))
}

// ---------------------------------------------------------------------------
// Metadata
// ---------------------------------------------------------------------------

fn tool_error(tool: &str, e: &std::io::Error) -> String {
    if i18n::current_locale() != "en" {
        return format!("{tool}: {}", i18n::tr("Failed"));
    }
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("{tool} is missing (install the poppler-utils package)")
    } else {
        format!("{tool} could not be started: {e}")
    }
}

/// Run a short poppler tool and return its stdout.
fn run_tool(tool: &str, args: &[&str], path: &Path, tail: &[&str]) -> Result<String, String> {
    let out = Command::new(tool)
        .args(args)
        .arg("--")
        .arg(path)
        .args(tail)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| tool_error(tool, &e))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    if String::from_utf8_lossy(&out.stderr).contains("Incorrect password") {
        Err(i18n::tr("This PDF is protected with a password").to_string())
    } else {
        Err(i18n::tr("This file is damaged or not a PDF").to_string())
    }
}

/// Read page count, title and page 1's size, then (second, slower call) the size of every page.
pub fn load_document(path: PathBuf, doc: u64, notifier: Notifier) {
    spawn_thread("pdf-info", move || {
        let result = if path.is_dir() {
            Err(i18n::tr("This is a folder, not a PDF file").to_string())
        } else if path.is_file() {
            run_tool("pdfinfo", &["-enc", "UTF-8"], &path, &[]).and_then(|out| {
                pdf::parse_pdfinfo(&out)
                    .ok_or_else(|| i18n::tr("This PDF has no readable pages").to_string())
            })
        } else {
            Err(i18n::tr("The file does not exist").to_string())
        };
        let info = result.as_ref().ok().cloned();
        notifier.send(UiEvent::Opened { doc, result });
        // Beyond this count every page is assumed to have the size of page 1.
        let Some(info) = info.filter(|i| (2..=50_000).contains(&i.pages)) else {
            return;
        };
        let last = info.pages.to_string();
        if let Ok(out) = run_tool("pdfinfo", &["-enc", "UTF-8", "-f", "1", "-l", &last], &path, &[]) {
            let sizes = pdf::parse_page_sizes(&out, info.pages, (info.page_w_pt, info.page_h_pt));
            notifier.send(UiEvent::PageSizes { doc, sizes });
        }
    });
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

type PageText = Arc<Vec<pdf::PageWords>>;

/// Text search over one document. The text is extracted once, on the first query.
pub struct Searcher {
    path: PathBuf,
    text: Arc<Mutex<Option<PageText>>>,
    latest: Arc<AtomicU64>,
    dropped: Arc<AtomicBool>,
}

impl Drop for Searcher {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl Searcher {
    /// `latest` is shared by all documents, so results of a closed document are never taken
    /// for new ones.
    pub fn new(path: PathBuf, latest: Arc<AtomicU64>) -> Self {
        Self {
            path,
            text: Arc::default(),
            latest,
            dropped: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Start a search that replaces any earlier one. Returns its serial.
    pub fn start(&self, query: String, notifier: &Notifier) -> u64 {
        let serial = self.latest.fetch_add(1, Ordering::SeqCst) + 1;
        let path = self.path.clone();
        let text = Arc::clone(&self.text);
        let latest = Arc::clone(&self.latest);
        let dropped = Arc::clone(&self.dropped);
        let notifier = notifier.clone();
        spawn_thread("pdf-search", move || {
            let outdated = || dropped.load(Ordering::SeqCst) || latest.load(Ordering::SeqCst) != serial;
            let mut slot = lock(&text);
            if outdated() {
                return;
            }
            let cached = slot.clone();
            let pages = match cached {
                Some(p) => p,
                None => match extract_text(&path, outdated) {
                    Ok(p) => {
                        let p = Arc::new(p);
                        *slot = Some(Arc::clone(&p));
                        p
                    }
                    Err(_) if outdated() => return,
                    Err(e) => {
                        notifier.send(UiEvent::SearchDone {
                            serial,
                            result: Err(e),
                        });
                        return;
                    }
                },
            };
            drop(slot);
            if outdated() {
                return;
            }
            let Some(hits) = pdf::search_words_cancellable(&pages, &query, outdated) else {
                return;
            };
            notifier.send(UiEvent::SearchDone {
                serial,
                result: Ok(hits),
            });
        });
        serial
    }
}

/// Words and their boxes for every page, measured on the same crop box the pages are drawn with.
/// Huge documents are searched only as far as this much `-bbox` output (about 10x the text):
/// memory stays bounded and the cut-off dump still parses.
const MAX_TEXT_BYTES: u64 = 256 * 1024 * 1024;

fn extract_text(path: &Path, outdated: impl Fn() -> bool) -> Result<Vec<pdf::PageWords>, String> {
    let mut child = Command::new("pdftotext")
        .args(["-q", "-bbox", "-cropbox", "-enc", "UTF-8", "--"])
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| tool_error("pdftotext", &e))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing pdftotext stdout".to_string())?;
    let fd = stdout.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }

    let mut out = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    let mut cancelled = false;
    let mut truncated = false;
    loop {
        if outdated() {
            cancelled = true;
            break;
        }
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let left = (MAX_TEXT_BYTES as usize).saturating_sub(out.len());
                if n >= left {
                    out.extend_from_slice(&buf[..left]);
                    truncated = true;
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe {
                    let _ = libc::poll(&mut pfd, 1, 40);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    drop(stdout);
    if cancelled || truncated {
        let _ = child.kill();
    }
    // Always reaped, also after a kill.
    let ok = child.wait().is_ok_and(|s| s.success());
    if cancelled {
        return Err("search cancelled".into());
    }
    if !ok && !truncated {
        return Err(i18n::tr("The text of this file could not be read").to_string());
    }
    Ok(pdf::parse_bbox_pages(&String::from_utf8_lossy(&out)))
}

/// Read at most `limit` bytes. The pipe is closed on return, so a writer still running stops.
fn read_capped(src: Option<impl Read>, limit: u64) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(src) = src {
        let _ = src.take(limit).read_to_end(&mut out);
    }
    out
}

// ---------------------------------------------------------------------------
// Open dialog and printing
// ---------------------------------------------------------------------------

/// Show the file dialog on a background thread and report the choice.
pub fn pick_file(start_dir: Option<PathBuf>, notifier: Notifier) {
    spawn_thread("pdf-open", move || {
        let result = run_file_dialog(start_dir.as_deref());
        notifier.send(UiEvent::FilePicked(result));
    });
}

fn run_file_dialog(start_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
    // Without an installed dialog the resolver falls back to our own executable: skip it then.
    let bin = paths::resolve_applet_bin("nfua-filedialog");
    let have_native = matches!(
        bin.file_name().and_then(|s| s.to_str()),
        Some("nfua-filedialog" | "nfua-filedialog-rs" | "nfua-shell-bin")
    );
    if have_native {
        let mut cmd = paths::applet_command("nfua-filedialog");
        let title = i18n::tr("Open PDF");
        let filter_name = if i18n::current_locale() == "en" {
            "PDF documents"
        } else {
            i18n::tr("PDF file")
        };
        let filter_arg = format!("{filter_name}|*.pdf;*.PDF");
        cmd.args(["--open", "--json", "--title", title, "--filter", &filter_arg]);
        if let Some(dir) = start_dir {
            cmd.arg("--dir").arg(dir);
        }
        if let Some(choice) = dialog_choice_json(&mut cmd) {
            return Ok(choice);
        }
    }
    let mut cmd = Command::new("zenity");
    cmd.args(zenity_args(start_dir));
    dialog_choice(&mut cmd).ok_or_else(|| i18n::tr("No file dialog is available").to_string())
}

/// Fallback dialog arguments. A folder given as `--filename` with a trailing slash makes the
/// dialog start inside it, like the native dialog's `--dir`.
pub fn zenity_args(start_dir: Option<&Path>) -> Vec<OsString> {
    let title = i18n::tr("Open PDF");
    let filter_name = if i18n::current_locale() == "en" {
        "PDF documents"
    } else {
        i18n::tr("PDF file")
    };
    let mut args: Vec<OsString> = [
        "--file-selection".to_string(),
        format!("--title={title}"),
        format!("--file-filter={filter_name} | *.pdf *.PDF"),
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    if let Some(dir) = start_dir.filter(|d| d.is_absolute()) {
        let mut arg = OsString::from("--filename=");
        arg.push(dir.as_os_str());
        if !dir.as_os_str().as_encoded_bytes().ends_with(b"/") {
            arg.push("/");
        }
        args.push(arg);
    }
    args
}

/// Parse `--json` output from `nfua-filedialog` so paths containing newlines are never truncated.
fn parse_filedialog_json_choice(stdout: &[u8]) -> Option<PathBuf> {
    let v: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let first = v.get("paths")?.as_array()?.first()?.as_str()?;
    (!first.is_empty()).then(|| PathBuf::from(first))
}

fn dialog_choice_json(cmd: &mut Command) -> Option<Option<PathBuf>> {
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    match out.status.code() {
        Some(0) => Some(parse_filedialog_json_choice(&out.stdout)),
        Some(1) => Some(None),
        _ => None,
    }
}

/// `None`: the dialog did not work. `Some(None)`: cancelled.
fn dialog_choice(cmd: &mut Command) -> Option<Option<PathBuf>> {
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    match out.status.code() {
        Some(0) => {
            let line = out.stdout.split(|&b| b == b'\n').next().unwrap_or_default();
            Some((!line.is_empty()).then(|| PathBuf::from(OsString::from_vec(line.to_vec()))))
        }
        Some(1) => Some(None),
        _ => None,
    }
}

/// Send the file to the default printer. Never prints from automated sessions or tests.
pub fn print_file(path: PathBuf, notifier: Notifier) {
    spawn_thread("pdf-print", move || {
        notifier.send(UiEvent::PrintDone(run_print(&path)));
    });
}

fn run_print(path: &Path) -> String {
    if paths::in_automation() || paths::in_test() {
        return i18n::tr("Printing is turned off in automated sessions").to_string();
    }
    let default_set = Command::new("lpstat")
        .arg("-d")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("default destination:"));
    if !default_set {
        return i18n::tr("No default printer is set").to_string();
    }
    let mut cmd = Command::new("lp");
    cmd.arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match paths::spawn_reaped(&mut cmd) {
        Ok(_) => i18n::tr("Sent to the default printer").to_string(),
        Err(e) => {
            if i18n::current_locale() == "en" {
                format!("Printing failed: {e}")
            } else {
                format!("{} — {}: {e}", i18n::tr("Print"), i18n::tr("Failed"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_capped_read_stops_at_the_limit() {
        assert_eq!(read_capped(Some(&b"abcdef"[..]), 4), b"abcd");
        assert_eq!(read_capped(Some(&b"ab"[..]), 4), b"ab");
        assert!(read_capped(None::<&[u8]>, 4).is_empty());
        assert!(read_capped(Some(std::io::repeat(7)), 1 << 16).len() == 1 << 16, "endless pipe");
    }

    #[test]
    fn test_ppm_byte_cap_bounds_large_pages_without_overflow() {
        assert_eq!(ppm_byte_cap(100, 200), 101 * 201 * 3 + 64);
        assert!(ppm_byte_cap(800, 1000) < 3 * 1024 * 1024);
        assert_eq!(ppm_byte_cap(0, 0), 2 * 2 * 3 + 64);
    }

    #[test]
    fn test_fallback_dialog_starts_in_the_document_folder() {
        let args = zenity_args(Some(Path::new("/tmp/some dir")));
        assert_eq!(args.last().unwrap(), "--filename=/tmp/some dir/");
        assert_eq!(zenity_args(Some(Path::new("/"))).last().unwrap(), "--filename=/");
        let plain = zenity_args(None);
        assert!(plain.iter().all(|a| !a.to_string_lossy().starts_with("--filename")));
        assert_eq!(zenity_args(Some(Path::new("relative"))), plain, "only absolute folders");
    }

    #[test]
    fn test_filedialog_json_choice_preserves_newlines() {
        let raw = br#"{"code":0,"paths":["/tmp/dir/file\nwith\nnewline.pdf"],"uris":["file:///tmp/dir/file%0Awith%0Anewline.pdf"]}"#;
        assert_eq!(
            parse_filedialog_json_choice(raw),
            Some(PathBuf::from("/tmp/dir/file\nwith\nnewline.pdf"))
        );
    }
}
