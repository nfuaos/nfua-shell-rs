//! Background work: page rendering, metadata, text search, the open dialog and printing.
//! Every result reaches the UI thread as a [`UiEvent`] plus one byte on a wake socket.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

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
        result: Result<Vec<u32>, String>,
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
    /// Resolution in hundredths of a DPI.
    pub dpi_centi: u32,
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

/// Rasterize one page through a pipe. `None` means the render was cancelled meanwhile.
fn render_page(
    shared: &Shared,
    token: u64,
    job: RenderJob,
    path: &Path,
    invert: bool,
) -> Option<Result<Pixmap, String>> {
    let page = job.page.to_string();
    let spawned = Command::new("pdftoppm")
        .args(["-q", "-cropbox", "-f", &page, "-l", &page, "-r"])
        .arg(format!("{}.{:02}", job.dpi_centi / 100, job.dpi_centi % 100))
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
    let mut ppm = Vec::new();
    let read_ok = stdout.is_some_and(|mut out| out.read_to_end(&mut ppm).is_ok());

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
    let decoded = if read_ok && exit_ok {
        pdf::parse_ppm_p6(&ppm)
    } else {
        None
    };
    drop(ppm);
    let Some(decoded) = decoded else {
        return Some(Err(format!("Page {} could not be displayed", job.page)));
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
        .arg(path)
        .args(tail)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| tool_error(tool, &e))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    if String::from_utf8_lossy(&out.stderr).contains("Incorrect password") {
        Err("This PDF is protected with a password".to_string())
    } else {
        Err("This file is damaged or not a PDF".to_string())
    }
}

/// Read page count, title and page 1's size, then (second, slower call) the size of every page.
pub fn load_document(path: PathBuf, doc: u64, notifier: Notifier) {
    spawn_thread("pdf-info", move || {
        let result = if path.is_file() {
            run_tool("pdfinfo", &["-enc", "UTF-8"], &path, &[]).and_then(|out| {
                pdf::parse_pdfinfo(&out).ok_or_else(|| "This PDF has no readable pages".to_string())
            })
        } else {
            Err("The file does not exist".to_string())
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

type PageText = Arc<Vec<String>>;

/// Text search over one document. The text is extracted once, on the first query.
pub struct Searcher {
    path: PathBuf,
    text: Arc<Mutex<Option<PageText>>>,
    latest: Arc<AtomicU64>,
}

impl Searcher {
    /// `latest` is shared by all documents, so results of a closed document are never taken
    /// for new ones.
    pub fn new(path: PathBuf, latest: Arc<AtomicU64>) -> Self {
        Self {
            path,
            text: Arc::default(),
            latest,
        }
    }

    /// Start a search that replaces any earlier one. Returns its serial.
    pub fn start(&self, query: String, notifier: &Notifier) -> u64 {
        let serial = self.latest.fetch_add(1, Ordering::SeqCst) + 1;
        let path = self.path.clone();
        let text = Arc::clone(&self.text);
        let latest = Arc::clone(&self.latest);
        let notifier = notifier.clone();
        spawn_thread("pdf-search", move || {
            let outdated = || latest.load(Ordering::SeqCst) != serial;
            let mut slot = lock(&text);
            if outdated() {
                return;
            }
            let cached = slot.clone();
            let pages = match cached {
                Some(p) => p,
                None => match extract_text(&path) {
                    Ok(p) => {
                        let p = Arc::new(p);
                        *slot = Some(Arc::clone(&p));
                        p
                    }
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
            let hits = pdf::search_folded(&pages, &query);
            notifier.send(UiEvent::SearchDone {
                serial,
                result: Ok(hits),
            });
        });
        serial
    }
}

fn extract_text(path: &Path) -> Result<Vec<String>, String> {
    let out = run_tool("pdftotext", &["-q", "-enc", "UTF-8"], path, &["-"])?;
    // Every page ends with a form feed.
    Ok(out.split('\u{c}').map(pdf::fold_text).collect())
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
        cmd.args(["--open", "--title", "Open PDF", "--filter", "PDF documents|*.pdf;*.PDF"]);
        if let Some(dir) = start_dir {
            cmd.arg("--dir").arg(dir);
        }
        if let Some(choice) = dialog_choice(&mut cmd) {
            return Ok(choice);
        }
    }
    let mut cmd = Command::new("zenity");
    cmd.args([
        "--file-selection",
        "--title=Open PDF",
        "--file-filter=PDF documents | *.pdf *.PDF",
    ]);
    dialog_choice(&mut cmd).ok_or_else(|| "No file dialog is available".to_string())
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
        return "Printing is turned off in automated sessions".to_string();
    }
    let default_set = Command::new("lpstat")
        .arg("-d")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("default destination:"));
    if !default_set {
        return "No default printer is set".to_string();
    }
    let mut cmd = Command::new("lp");
    cmd.arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match paths::spawn_reaped(&mut cmd) {
        Ok(_) => "Sent to the default printer".to_string(),
        Err(e) => format!("Printing failed: {e}"),
    }
}
