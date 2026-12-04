//! `nfua-cad-rs`: Drop-in Rust Ctrl+Alt+Del emergency screen with XInput2 raw-mode
//! fallback, compile-time leak-proof RAII grabs, `_NET_WM_PING` Not-responding monitor,
//! `R25` hidden-game detection, and 200% HiDPI pixel-perfect parity with `nfua-cad`.

mod actions;
mod hang;
mod model;
mod procs;
mod render;
mod x11_cad;

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::File;
use std::io::{self, BufWriter};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::lockwatch::{self, LockCheckOptions};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::protected::Protection;
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::res;
use x11rb::protocol::xinput;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::hang::{Candidate, PingTracker, Row, RowKey};
use crate::model::{ConfirmState, Model, POWER_ROWS, XK_ESCAPE};
use crate::render::{look, render_banner, render_page, CadLook, TileBlitter};
use crate::x11_cad::{Atoms, CadGrabGuard};

const APP: &str = "nfua-cad";
const ID: &str = "cad";

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Write end of the event loop's wake pipe (-1 = none). The handler pokes it so a SIGTERM that
/// lands between the loop's `STOP_REQUESTED` check and `poll(-1)` still ends the wait at once.
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SIGNAL_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = [b's'];
        // SAFETY: write(2) is async-signal-safe; the pipe is non-blocking.
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_signal as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_signal as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            on_signal as *const () as usize as libc::sighandler_t,
        );
    }
}

fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_CAD_SERVER") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    ipc::socket_path(APP, true)
}

fn config_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_CAD_CONFIG") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
        .join("config.json")
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "look of the page: follow the shell's dark / light mode, or always dark / light",
        ),
    );
    t.insert(
        "ping_ms",
        KeySpec::int(
            400,
            100,
            3000,
            "milliseconds a window has to answer _NET_WM_PING before it is listed as Not responding",
        ),
    );
    t.insert(
        "not_responding_s",
        KeySpec::int(
            5,
            1,
            60,
            "seconds a window may leave its pings unanswered before the page lists it as Not responding",
        ),
    );
    t.insert(
        "grab_settle_ms",
        KeySpec::int(
            150,
            0,
            2000,
            "after the Ctrl+Alt+Del keys are released, how long a refused grab is retried before raw mode",
        ),
    );
    t.insert(
        "show_footer_limits",
        KeySpec::bool(
            true,
            "the small line at the bottom: what to do when even this page cannot help (text console, SSH)",
        ),
    );
    t.insert(
        "end_wait_ms",
        KeySpec::int(
            2000,
            500,
            10000,
            "End task: how long a program gets to close (close request, then SIGTERM) before Force kill",
        ),
    );
    t
}

fn read_effective_settings(keys: &KeyTable) -> Map<String, Value> {
    let raw = config::read(&config_path());
    keys.effective(&raw)
}

fn read_command_overrides() -> Option<Map<String, Value>> {
    let raw = config::read(&config_path());
    raw.get("commands").and_then(|v| v.as_object()).cloned()
}

fn in_test_mode() -> bool {
    env::var("NFUA_CAD_TEST").as_deref() == Ok("1")
        || env::var("NFUA_COMMON_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
}

fn is_session_locked() -> bool {
    if let Ok(ov) = env::var("NFUA_CAD_LOCKED") {
        let low = ov.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "1" | "true") {
            return true;
        }
        if matches!(low.as_str(), "0" | "false") {
            return false;
        }
    }
    let opts = LockCheckOptions {
        fail_closed: false, // emergency Ctrl+Alt+Del stays reachable unless lock marker / logind confirms locked
        override_var: "NFUA_LOCK_STATE",
        allow_test_override: None,
        marker_dir_override: None,
        query_logind: !in_test_mode() && !paths::in_test(),
    };
    lockwatch::session_lock_state(&opts).is_locked()
}

fn monotonic_ms() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as f64) * 1000.0 + (ts.tv_nsec as f64) / 1_000_000.0
}

fn parse_show(rest: &str) -> (String, Option<f64>, Option<f64>) {
    let parts: Vec<&str> = rest.split_whitespace().collect();
    let source = parts
        .first()
        .filter(|p| !p.contains('='))
        .map(|s| (*s).to_string())
        .unwrap_or_else(|| "cli".to_string());
    let mut mono = None;
    let mut wait = None;
    for p in parts {
        if let Some((k, v)) = p.split_once('=') {
            if k == "mono" {
                mono = v.parse::<f64>().ok();
            } else if k == "wait" {
                wait = v.parse::<f64>().ok();
            }
        }
    }
    (source, mono, wait)
}

fn save_surface_png(surface: &ShmSurface, path: &Path) -> Result<(), String> {
    if surface.width() == 0 || surface.height() == 0 {
        return Err("surface not allocated".into());
    }
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let file = File::create(path).map_err(|e| format!("create png: {e}"))?;
    let mut enc = png::Encoder::new(BufWriter::new(file), surface.width(), surface.height());
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
    let bgra = surface.pixels();
    let mut rgba = vec![0u8; bgra.len()];
    for (dst, src) in rgba.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }
    writer
        .write_image_data(&rgba)
        .map_err(|e| format!("png write: {e}"))
}

// ---------------------------------------------------------------------------
// Background worker messages -> main event loop (via pipe wake fd)
// ---------------------------------------------------------------------------

enum WorkerMsg {
    EndTaskDone {
        gen: u64,
        key: RowKey,
        result: &'static str, // "closed" | "ended" | "still running" | "refused"
    },
    ForceKillDone {
        gen: u64,
        key: RowKey,
        refused: bool,
    },
    KillGameDone {
        gen: u64,
        key: RowKey,
        refused: bool,
    },
    SignoutDone {
        gen: u64,
        code: Option<i32>,
    },
    PowerDialogDone {
        code: Option<i32>,
    },
    TroubleshootDone {
        gen: u64,
        act: String,
        code: Option<i32>,
        detail: String,
    },
}

struct WakePipe {
    rfd: libc::c_int,
    wfd: libc::c_int,
}

impl WakePipe {
    fn new() -> Option<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `pipe2` initializes `fds` with valid non-blocking CLOEXEC descriptors.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return None;
        }
        Some(Self {
            rfd: fds[0],
            wfd: fds[1],
        })
    }

    fn wake_fd(&self) -> libc::c_int {
        self.wfd
    }

    fn drain(&self) {
        let mut buf = [0u8; 256];
        loop {
            let n = unsafe { libc::read(self.rfd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        let _ = SIGNAL_WAKE_FD.compare_exchange(self.wfd, -1, Ordering::SeqCst, Ordering::SeqCst);
        unsafe {
            libc::close(self.rfd);
            libc::close(self.wfd);
        }
    }
}

/// Status line for an action that did not start. Dry-run gets the same wording as the
/// row actions' "Dry-run mode: …" text instead of reading like a failure.
fn not_started_text(prefix: &str, detail: &str) -> String {
    if detail == "dry-run" {
        "Dry-run mode: nothing was started.".to_string()
    } else {
        format!("{prefix}: {detail}")
    }
}

fn notify_wake(wfd: libc::c_int) {
    let b = [b'w'];
    unsafe {
        let _ = libc::write(wfd, b.as_ptr().cast(), 1);
    }
}

// ---------------------------------------------------------------------------
// Daemon runtime state & statistics
// ---------------------------------------------------------------------------

struct Stats {
    shows: u64,
    already: u64,
    late: u64,
    blocked_locked: u64,
    sources: HashMap<String, u64>,
    show_ms: Vec<f64>,
    end_to_end_ms: Vec<f64>,
    actions: u64,
    kills: u64,
    raw_shows: u64,
    ping_rounds: u64,
    raised: u64,
    core_keys: u64,
    last_action: String,
    last_error: String,
}

impl Stats {
    fn new() -> Self {
        Self {
            shows: 0,
            already: 0,
            late: 0,
            blocked_locked: 0,
            sources: HashMap::new(),
            show_ms: Vec::new(),
            end_to_end_ms: Vec::new(),
            actions: 0,
            kills: 0,
            raw_shows: 0,
            ping_rounds: 0,
            raised: 0,
            core_keys: 0,
            last_action: String::new(),
            last_error: String::new(),
        }
    }

    fn push_show_ms(&mut self, ms: f64) {
        let v = (ms * 10.0).round() / 10.0;
        self.show_ms.push(v);
        if self.show_ms.len() > 20 {
            self.show_ms.remove(0);
        }
    }

    fn push_e2e_ms(&mut self, ms: f64) {
        let v = (ms * 10.0).round() / 10.0;
        self.end_to_end_ms.push(v);
        if self.end_to_end_ms.len() > 20 {
            self.end_to_end_ms.remove(0);
        }
    }
}

struct DaemonCtx<'a> {
    conn: &'a RustConnection,
    screen_num: usize,
    root: Window,
    depth: u8,
    scr_w: i32,
    scr_h: i32,
    atoms: Atoms,
    xres_ok: bool,
    xi2_ok: bool,
    scale: f32,
    win: Window,
    gc: u32,
    banner_win: Window,
    banner_gc: u32,
    blitter: TileBlitter,
    banner_surface: ShmSurface,
    text_engine: Option<TextEngine>,
    text_mode: TextMode,
    cursors: Option<CursorManager>,
    phys_keys: PhysicalKeys,
    model: Model,
    ping: PingTracker,
    cands: Vec<Candidate>,
    active_history: VecDeque<Window>,
    settings: Map<String, Value>,
    shown: bool,
    picking: bool,
    generation: u64,
    painted: u64,
    shown_at: Option<Instant>,
    keys_up_at: Option<Instant>,
    last_top_check: Instant,
    last_lock_check: Instant,
    pointer: Option<(i32, i32)>,
    grab_guard: Option<CadGrabGuard<'a>>,
    keylog: Vec<Value>,
    stats: Stats,
    tx: mpsc::Sender<WorkerMsg>,
    wfd: libc::c_int,
    act_lock: Arc<Mutex<()>>,
    test_mode: bool,
    sock: PathBuf,
    theme_override: Option<String>,
    dry_run: bool,
    last_grab_retry: Instant,
    ignore_release_until: Option<Instant>,
    pending_power_dialog: Option<Instant>,
}

impl<'a> DaemonCtx<'a> {
    fn current_look(&self) -> (CadLook, &'static str, String) {
        let th = theme::current_theme();
        let pin = self
            .theme_override
            .as_deref()
            .or_else(|| self.settings.get("theme").and_then(|v| v.as_str()))
            .unwrap_or("follow");
        let light = match pin {
            "light" => true,
            "dark" => false,
            _ => th.shell_mode == ThemeMode::Light,
        };
        (
            look(light, &th.accent),
            if light { "light" } else { "dark" },
            th.accent,
        )
    }

    fn mode_word(&self) -> &'static str {
        if !self.shown && !self.picking {
            return "";
        }
        if self.model.raw() {
            "raw"
        } else if self.model.settling {
            "settling"
        } else {
            "grab"
        }
    }

    fn setting_u64(&self, key: &str, default: u64) -> u64 {
        self.settings
            .get(key)
            .and_then(|v| v.as_u64())
            .unwrap_or(default)
    }

    fn setting_bool(&self, key: &str, default: bool) -> bool {
        self.settings
            .get(key)
            .and_then(|v| v.as_bool())
            .unwrap_or(default)
    }

    fn own_windows(&self) -> [Window; 2] {
        [self.win, self.banner_win]
    }

    fn active_history_vec(&self) -> Vec<Window> {
        self.active_history.iter().copied().collect()
    }

    fn banner_rect(&self) -> (i32, i32, i32, i32) {
        let (mx, my, mw, _mh) = self.model.mon;
        let w = self.model.px(900).min(mw);
        let h = self.model.px(64);
        (mx + (mw - w) / 2, my + self.model.px(24), w, h)
    }

    fn crosshair_cursor(&mut self) -> u32 {
        let mgr = self
            .cursors
            .get_or_insert_with(|| CursorManager::new(self.conn, self.screen_num, self.scale));
        mgr.cursor_id(self.conn, CursorKind::Crosshair)
    }

    fn repaint_page_opts(&mut self, initial_map: bool, full_bg_clear: bool) {
        if !self.shown || self.picking {
            return;
        }
        let (lk, _, _) = self.current_look();
        self.blitter.present_page(
            self.conn,
            self.win,
            self.gc,
            self.depth,
            &mut self.text_engine,
            &self.model,
            &lk,
            self.pointer,
            initial_map,
            full_bg_clear,
        );
        self.painted = self.painted.saturating_add(1);
    }

    fn repaint_page(&mut self) {
        self.repaint_page_opts(false, false);
    }

    fn repaint_banner(&mut self) {
        if !self.picking {
            return;
        }
        let (bx, by, bw, bh) = self.banner_rect();
        let _ = self.conn.configure_window(
            self.banner_win,
            &ConfigureWindowAux::new()
                .x(bx)
                .y(by)
                .width(bw as u32)
                .height(bh as u32)
                .stack_mode(StackMode::ABOVE),
        );
        let _ = self
            .banner_surface
            .ensure_size(self.conn, bw as u32, bh as u32);
        let (lk, _, _) = self.current_look();
        render_banner(
            &mut self.banner_surface,
            &mut self.text_engine,
            &self.model,
            &lk,
            self.model.raw_ptr,
        );
        let _ = self
            .banner_surface
            .present(self.conn, self.banner_win, self.banner_gc, self.depth);
        let _ = self.conn.flush();
    }

    fn focus_window(&self, win: Window) {
        let _ = self
            .conn
            .set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }

    fn update_grab_mode(&mut self) -> bool {
        let now = Instant::now();
        let target = if self.picking {
            self.banner_win
        } else {
            self.win
        };
        let cursor = if self.picking {
            self.crosshair_cursor()
        } else {
            x11rb::NONE
        };
        let had_k = self.grab_guard.as_ref().is_some_and(|g| g.kbd);
        if let Some(ref mut g) = self.grab_guard {
            if !g.both_held()
                && now.saturating_duration_since(self.last_grab_retry) >= Duration::from_millis(30)
            {
                self.last_grab_retry = now;
                g.retry(target, cursor);
            }
        }
        let (has_k, has_p) = self
            .grab_guard
            .as_ref()
            .map(|g| (g.kbd, g.ptr))
            .unwrap_or((false, false));
        if has_k && !had_k {
            self.focus_window(target);
        }

        if has_k && has_p {
            let changed = self.model.raw_kbd || self.model.raw_ptr || self.model.settling;
            self.model.raw_kbd = false;
            self.model.raw_ptr = false;
            self.model.settling = false;
            return changed;
        }

        let down = x11_cad::keys_down(self.conn);
        if !down.is_empty() {
            self.keys_up_at = None;
        } else if self.keys_up_at.is_none() {
            self.keys_up_at = Some(now);
        }
        let settle_ms = self.setting_u64("grab_settle_ms", 150);
        let up_elapsed_ok = self
            .keys_up_at
            .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(settle_ms));
        let shown_elapsed_ok = self
            .shown_at
            .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(1));
        let settled = up_elapsed_ok || shown_elapsed_ok;

        let rk = !has_k && settled;
        let rp = !has_p && settled;
        let settling = !settled && !(has_k && has_p);
        let was_raw = self.model.raw();
        let changed = (rk, rp, settling)
            != (self.model.raw_kbd, self.model.raw_ptr, self.model.settling);
        self.model.raw_kbd = rk;
        self.model.raw_ptr = rp;
        self.model.settling = settling;
        if self.model.raw() && !was_raw {
            self.stats.raw_shows = self.stats.raw_shows.saturating_add(1);
            if !self.model.checking {
                self.rebuild_rows();
            } else if self.model.auto {
                self.model.default_focus();
            }
        } else if !self.model.raw() && was_raw && !self.model.checking {
            self.rebuild_rows();
        }
        changed
    }

    fn show(&mut self, source: &str, mono: Option<f64>, wait: Option<f64>) -> String {
        self.show_with_page(source, mono, wait, "main")
    }

    fn show_with_page(
        &mut self,
        source: &str,
        mono: Option<f64>,
        wait: Option<f64>,
        initial_page: &str,
    ) -> String {
        *self.stats.sources.entry(source.to_string()).or_insert(0) += 1;
        if is_session_locked() {
            self.stats.blocked_locked = self.stats.blocked_locked.saturating_add(1);
            return "REFUSED locked".to_string();
        }
        if self.shown || self.picking {
            self.stats.already = self.stats.already.saturating_add(1);
            return format!("OK already {}", self.mode_word());
        }
        let t_recv = Instant::now();
        let recv_mono = monotonic_ms();
        let deadline_ms = match (mono, wait) {
            (Some(m), Some(w)) if w > 0.0 => Some(m + w - 10.0),
            _ => None,
        };
        if let Some(dl) = deadline_ms {
            if recv_mono > dl {
                self.stats.late = self.stats.late.saturating_add(1);
                return "LATE".to_string();
            }
        }

        self.generation = self.generation.saturating_add(1);
        self.model.reset();
        match initial_page {
            "troubleshoot" => {
                self.model.page = "troubleshoot";
                self.model.power_open = false;
                self.model.default_focus();
            }
            "power" => {
                self.model.page = "main";
                self.model.power_open = true;
                self.model.focus_to(POWER_ROWS[0].0, true);
            }
            _ => {}
        }
        self.model.footer = self.setting_bool("show_footer_limits", true);
        self.pointer = None;
        self.cands.clear();
        self.shown = true;
        self.picking = false;
        self.shown_at = Some(Instant::now());
        self.keys_up_at = None;
        self.last_top_check = Instant::now();
        self.last_lock_check = Instant::now();

        // Select root XI2 raw + pong events
        x11_cad::select_root_events(self.conn, self.root, self.xi2_ok, true);

        // Configure, set background_pixel + map + present compact MIT-SHM tiles (sub-5ms!)
        let _ = self.conn.configure_window(
            self.win,
            &ConfigureWindowAux::new()
                .x(0)
                .y(0)
                .width(self.scr_w as u32)
                .height(self.scr_h as u32)
                .stack_mode(StackMode::ABOVE),
        );
        self.repaint_page_opts(true, false);

        // Focus our fullscreen window right after mapping so Esc / navigation never miss.
        self.focus_window(self.win);

        // Acquire RAII grab AFTER mapping (window must be viewable for XGrabKeyboard/Pointer)
        self.grab_guard = Some(CadGrabGuard::try_acquire(self.conn, self.win, x11rb::NONE));
        self.last_grab_retry = Instant::now();
        self.update_grab_mode();

        // Re-check lock & deadline right after paint
        if is_session_locked() {
            self.stats.blocked_locked = self.stats.blocked_locked.saturating_add(1);
            self.hide();
            return "REFUSED locked".to_string();
        }
        let now_mono = monotonic_ms();
        if let Some(dl) = deadline_ms {
            if now_mono > dl {
                self.stats.late = self.stats.late.saturating_add(1);
                self.hide();
                return "LATE".to_string();
            }
        }

        // Start periodic _NET_WM_PING probe rounds
        self.ping.start_now();

        let ms = t_recv.elapsed().as_secs_f64() * 1000.0;
        self.stats.shows = self.stats.shows.saturating_add(1);
        self.stats.push_show_ms(ms);
        if let Some(m) = mono {
            self.stats.push_e2e_ms(now_mono - m);
        }
        format!("OK shown {:.1} {}", ms, self.mode_word())
    }

    fn hide(&mut self) {
        self.generation = self.generation.saturating_add(1);
        // Drop RAII grab guard FIRST — unconditionally releases keyboard + pointer grabs!
        self.grab_guard.take();
        x11_cad::select_root_events(self.conn, self.root, self.xi2_ok, false);
        if self.shown {
            let _ = self.conn.unmap_window(self.win);
            self.shown = false;
        }
        if self.picking {
            let _ = self.conn.unmap_window(self.banner_win);
            self.picking = false;
        }
        let _ = self.conn.flush();
        self.ping.reset();
        self.model.reset();
        self.cands.clear();
        self.shown_at = None;
        self.keys_up_at = None;
        self.pointer = None;
        // Drop SHM backbuffers + trim glibc heap so idle RSS stays tiny!
        self.blitter.release(self.conn);
        self.banner_surface.release(self.conn);
        shm_surface::trim_heap();
    }

    fn rebuild_rows(&mut self) {
        let hist = self.active_history_vec();
        let mut rows = hang::build_rows(
            &self.cands,
            &hist,
            self.model.raw(),
            std::process::id(),
            self.model.mon,
            40,
        );
        self.model.checking_n = self.cands.iter().filter(|c| c.checking).count();
        let old_states: HashMap<RowKey, String> = self
            .model
            .rows
            .iter()
            .filter(|r| !r.state.is_empty())
            .map(|r| (r.key(), r.state.clone()))
            .collect();
        for r in &mut rows {
            if let Some(st) = old_states.get(&r.key()) {
                r.state = st.clone();
            }
        }
        self.model.set_rows(rows);
    }

    fn say(&mut self, msg: impl Into<String>) {
        self.model.status = msg.into();
    }

    fn set_row_state(&mut self, key: RowKey, text: &str) {
        if let Some(r) = self.model.rows.iter_mut().find(|r| r.key() == key) {
            r.state = text.to_string();
        }
    }

    fn row_gone(&mut self, key: RowKey) {
        self.cands.retain(|c| c.key() != key);
        let prev_len = self.model.rows.len();
        self.model.rows.retain(|r| r.key() != key);
        if self.model.rows.len() != prev_len {
            for (i, r) in self.model.rows.iter_mut().enumerate() {
                r.culprit = i == 0 && r.kind == "hung";
            }
            self.model.default_focus();
        }
        // Re-try grabs now that a grabbing culprit may have exited!
        self.update_grab_mode();
    }

    fn run_action_cmd<F>(
        &mut self,
        name: &str,
        hide_first: bool,
        timeout_s: Option<f64>,
        on_exit: Option<F>,
    ) -> (bool, String)
    where
        F: FnOnce(Option<i32>, String) + Send + 'static,
    {
        if self.dry_run {
            self.stats.actions = self.stats.actions.saturating_add(1);
            self.stats.last_action = name.to_string();
            self.pending_power_dialog = None;
            if hide_first {
                self.hide();
            }
            return (false, "dry-run".to_string());
        }
        let overrides = read_command_overrides();
        let tbl = actions::table(overrides.as_ref());
        let argv = tbl.get(name).cloned().unwrap_or_default();
        self.stats.actions = self.stats.actions.saturating_add(1);
        self.stats.last_action = name.to_string();
        if hide_first {
            self.hide();
        }
        let (ok, detail) = actions::start(name, &argv, timeout_s, on_exit);
        if !ok {
            self.stats.last_error = format!("{name}: {detail}");
        }
        (ok, detail)
    }

    fn do_action(&mut self, act: &str) {
        match act {
            "cancel" | "pick:cancel" => {
                self.hide();
                return;
            }
            "lock" | "switch" | "password" | "taskmgr" | "power:shutdown" | "power:restart" => {
                let _ = self.run_action_cmd::<fn(Option<i32>, String)>(act, true, None, None);
                return;
            }
            "power:dialog" => {
                let tx = self.tx.clone();
                let wfd = self.wfd;
                self.pending_power_dialog = Some(Instant::now() + Duration::from_millis(2500));
                let _ = self.run_action_cmd(
                    "power:dialog",
                    true,
                    Some(2.0),
                    Some(move |code, _detail| {
                        let _ = tx.send(WorkerMsg::PowerDialogDone { code });
                        notify_wake(wfd);
                    }),
                );
                return;
            }
            "signout" => {
                let gen = self.generation;
                self.say("Signing out\u{2026}");
                let tx = self.tx.clone();
                let wfd = self.wfd;
                let (ok, detail) = self.run_action_cmd(
                    "signout",
                    false,
                    Some(3.0),
                    Some(move |code, _detail| {
                        let _ = tx.send(WorkerMsg::SignoutDone { gen, code });
                        notify_wake(wfd);
                    }),
                );
                if !ok {
                    self.say(not_started_text("Sign out could not start", &detail));
                }
            }
            "troubleshoot" => {
                self.model.page = "troubleshoot";
                self.model.power_open = false;
                self.model.default_focus();
                self.model.status.clear();
            }
            "back" => {
                self.model.page = "main";
                let fv = self.model.focus_visible;
                self.model.focus_to("troubleshoot", fv);
                self.model.status.clear();
            }
            "power" => {
                self.model.power_open = !self.model.power_open;
                if self.model.power_open {
                    self.model.focus_to(POWER_ROWS[0].0, true);
                }
            }
            "pick" => {
                self.start_pick();
                return;
            }
            a if a.starts_with("ts:") => {
                let gen = self.generation;
                let act_s = a.to_string();
                self.say(actions::done_text(a));
                let tx = self.tx.clone();
                let wfd = self.wfd;
                let (ok, detail) = self.run_action_cmd(
                    a,
                    false,
                    Some(15.0),
                    Some(move |code, detail| {
                        let _ = tx.send(WorkerMsg::TroubleshootDone {
                            gen,
                            act: act_s,
                            code,
                            detail,
                        });
                        notify_wake(wfd);
                    }),
                );
                if !ok {
                    self.say(not_started_text("Could not start", &detail));
                }
            }
            a if a.starts_with("end:") || a.starts_with("force:") || a.starts_with("game:") => {
                if let Some((verb, idx_s)) = a.split_once(':') {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(row) = self.model.rows.get(idx).cloned() {
                            self.row_action(verb, row, false);
                        }
                    }
                }
            }
            a if a.starts_with("confirm:") => {
                if let Some(what) = a.strip_prefix("confirm:") {
                    self.confirm_action(what);
                }
            }
            _ => {}
        }
        self.repaint_page();
    }

    fn row_action(&mut self, verb: &str, row: Row, confirmed: bool) {
        if row.protection == Protection::Critical {
            self.say(format!(
                "{} is part of the system and can't be ended here.",
                row.app
            ));
            return;
        }
        if verb == "game" && !confirmed {
            self.ask_confirm(row, "game");
            return;
        }
        if row.protection == Protection::Session && !confirmed {
            self.ask_confirm(row, "session");
            return;
        }
        if self.dry_run {
            self.say("Dry-run mode: no process was signalled.");
            return;
        }
        if procs::automation_blocked() {
            self.say(format!(
                "Refused in {}: no process was signalled.",
                procs::automation_label()
            ));
            return;
        }
        match verb {
            "end" => self.end_task(row),
            "force" => self.force_kill(row),
            "game" => self.kill_game(row),
            _ => {}
        }
    }

    fn ask_confirm(&mut self, row: Row, why: &'static str) {
        let mut lines = Vec::new();
        let primary;
        match why {
            "game" => {
                let mut names = Vec::new();
                let mut kept = Vec::new();
                for &p in &row.group {
                    let d = procs::describe(p);
                    let lbl = if !d.comm.is_empty() {
                        d.comm
                    } else {
                        p.to_string()
                    };
                    if procs::protection(p) == Protection::Critical {
                        kept.push(lbl);
                    } else {
                        names.push(lbl);
                    }
                }
                let shown_names = if names.len() > 8 {
                    format!("{}, \u{2026}", names[..8].join(", "))
                } else {
                    names.join(", ")
                };
                lines.push(format!(
                    "Kill game ends {} {}: {}",
                    names.len(),
                    if names.len() == 1 {
                        "process"
                    } else {
                        "processes"
                    },
                    shown_names
                ));
                if !kept.is_empty() {
                    lines.push(format!(
                        "Not ended (protected): {}",
                        kept.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
                    ));
                }
                if row.window_hidden {
                    lines.push("Window hidden: the game is still running in the background.".into());
                }
                lines.push("The game launcher itself keeps running.".into());
                primary = "confirm:game";
            }
            "session" => {
                lines.push(format!(
                    "{} is part of the session. Ending it may make the session unstable.",
                    row.app
                ));
                lines.push("It is usually started again by the session.".into());
                primary = "confirm:end";
            }
            _ => {
                lines.push(hang::row_detail(&row));
                if row.protection == Protection::Session {
                    lines.push(
                        "Part of the session: ending it may make the session unstable.".into(),
                    );
                }
                primary = "confirm:force";
            }
        }
        let title_name = if !row.title.is_empty() {
            row.title.clone()
        } else {
            row.app.clone()
        };
        let has_group = !row.group.is_empty();
        self.model.open_confirm(
            ConfirmState {
                row,
                title: format!("End {title_name}?"),
                lines,
                has_group,
                no_end: false,
            },
            primary,
        );
    }

    fn confirm_action(&mut self, what: &str) {
        let cf = self.model.confirm.take();
        self.model.page = "main";
        self.model.default_focus();
        let Some(cf) = cf else {
            return;
        };
        if what == "cancel" {
            return;
        }
        let mut row = cf.row;
        if row.protection == Protection::Critical {
            self.say("That window belongs to a part of the system and can't be ended here.");
            return;
        }
        if self.dry_run {
            self.say("Dry-run mode: no process was signalled.");
            return;
        }
        if procs::automation_blocked() {
            self.say(format!(
                "Refused in {}: no process was signalled.",
                procs::automation_label()
            ));
            return;
        }
        if !self.model.rows.iter().any(|r| r.key() == row.key()) {
            row.culprit = true;
            for r in &mut self.model.rows {
                r.culprit = false;
            }
            self.model.rows.insert(0, row.clone());
            self.model.checking = false;
        }
        match what {
            "end" => self.end_task(row),
            "force" => self.force_kill(row),
            "game" => self.kill_game(row),
            _ => {}
        }
    }

    fn end_task(&mut self, row: Row) {
        if procs::automation_blocked() {
            self.say(format!(
                "Refused in {}: no process was signalled.",
                procs::automation_label()
            ));
            return;
        }
        let key = row.key();
        self.set_row_state(key, "Closing\u{2026}");
        let wait_s = (self.setting_u64("end_wait_ms", 2000) as f64) / 1000.0;
        let gen = self.generation;
        let win = row.win;
        let pid = row.pid;
        let owner = row.owner;
        let pid_start = row.pid_start;
        let owner_start = row.owner_start;
        let hung = matches!(row.kind, "hung" | "slow");
        let tx = self.tx.clone();
        let wfd = self.wfd;
        let act_lock = Arc::clone(&self.act_lock);

        thread::spawn(move || {
            let result = if procs::automation_blocked() {
                "refused"
            } else if hung && pid != 0 {
                let mut starts = HashMap::new();
                if let Some(ps) = pid_start {
                    starts.insert(pid, ps);
                }
                procs::send_signal(pid, libc::SIGTERM, pid_start);
                procs::wait_gone(&[pid], wait_s.min(1.5), if starts.is_empty() { None } else { Some(&starts) });
                if kill_hard_worker(&act_lock, win, pid, owner, pid_start, owner_start) {
                    "ended"
                } else {
                    "still running"
                }
            } else {
                let mut closed_win = false;
                if !hung && win != 0 {
                    if let Ok((wconn, wscr)) = RustConnection::connect(None) {
                        if let Ok(watoms) = Atoms::intern(&wconn) {
                            let wroot = wconn.setup().roots[wscr].root;
                            let sent = {
                                let _g = act_lock.lock();
                                x11_cad::close_window(&wconn, &watoms, win)
                            };
                            if sent {
                                let dl = Instant::now() + procs::secs_dur(wait_s);
                                while Instant::now() < dl {
                                    let alive_w = {
                                        let _g = act_lock.lock();
                                        x11_cad::geometry(&wconn, wroot, win).is_some()
                                    };
                                    if !alive_w {
                                        closed_win = true;
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(50));
                                }
                            }
                        }
                    }
                }
                if closed_win {
                    "closed"
                } else if pid != 0 && procs::send_signal(pid, libc::SIGTERM, pid_start) {
                    let mut starts = HashMap::new();
                    if let Some(ps) = pid_start {
                        starts.insert(pid, ps);
                    }
                    if procs::wait_gone(&[pid], wait_s, if starts.is_empty() { None } else { Some(&starts) }) {
                        "ended"
                    } else {
                        "still running"
                    }
                } else {
                    "still running"
                }
            };
            let _ = tx.send(WorkerMsg::EndTaskDone { gen, key, result });
            notify_wake(wfd);
        });
    }

    fn force_kill(&mut self, row: Row) {
        if procs::automation_blocked() {
            self.say(format!(
                "Refused in {}: no process was signalled.",
                procs::automation_label()
            ));
            return;
        }
        let key = row.key();
        self.set_row_state(key, "Ending\u{2026}");
        let gen = self.generation;
        let win = row.win;
        let pid = row.pid;
        let owner = row.owner;
        let pid_start = row.pid_start;
        let owner_start = row.owner_start;
        let tx = self.tx.clone();
        let wfd = self.wfd;
        let act_lock = Arc::clone(&self.act_lock);

        thread::spawn(move || {
            let refused = procs::automation_blocked();
            if !refused {
                if pid != 0 {
                    let _ = kill_hard_worker(&act_lock, win, pid, owner, pid_start, owner_start);
                } else if win != 0 {
                    if let Ok((wconn, _)) = RustConnection::connect(None) {
                        let _g = act_lock.lock();
                        x11_cad::kill_client(&wconn, win);
                    }
                }
            }
            let _ = tx.send(WorkerMsg::ForceKillDone { gen, key, refused });
            notify_wake(wfd);
        });
    }

    fn kill_game(&mut self, row: Row) {
        if procs::automation_blocked() {
            self.say(format!(
                "Refused in {}: no process was signalled.",
                procs::automation_label()
            ));
            return;
        }
        let key = row.key();
        self.set_row_state(key, "Ending the game\u{2026}");
        let gen = self.generation;
        let win = row.win;
        let members: Vec<u32> = row
            .group
            .iter()
            .copied()
            .filter(|&p| procs::protection(p) != Protection::Critical)
            .collect();
        let starts = row.group_starts.clone();
        let root_pid = row.group_root;
        let root_start = root_pid.and_then(|r| starts.get(&r).copied());
        let tx = self.tx.clone();
        let wfd = self.wfd;
        let act_lock = Arc::clone(&self.act_lock);

        thread::spawn(move || {
            let res = procs::terminate_group(&members, &starts, root_pid, root_start, 0.5, 2.5);
            if !res.refused && win != 0 {
                if let Ok((wconn, _)) = RustConnection::connect(None) {
                    let _g = act_lock.lock();
                    x11_cad::kill_client(&wconn, win);
                }
            }
            let _ = tx.send(WorkerMsg::KillGameDone {
                gen,
                key,
                refused: res.refused,
            });
            notify_wake(wfd);
        });
    }

    fn start_pick(&mut self) {
        self.picking = true;
        self.model.page = "pick";
        // Release page grab & unmap page, map slim banner & grab pointer with HiDPI crosshair!
        self.grab_guard.take();
        let _ = self.conn.unmap_window(self.win);
        let (bx, by, bw, bh) = self.banner_rect();
        let _ = self.conn.configure_window(
            self.banner_win,
            &ConfigureWindowAux::new()
                .x(bx)
                .y(by)
                .width(bw as u32)
                .height(bh as u32)
                .stack_mode(StackMode::ABOVE),
        );
        let _ = self.conn.map_window(self.banner_win);
        self.repaint_banner();
        self.focus_window(self.banner_win);
        let cross = self.crosshair_cursor();
        self.grab_guard = Some(CadGrabGuard::try_acquire(self.conn, self.banner_win, cross));
        self.last_grab_retry = Instant::now();
        // No settling delay on pick mode (chord was already released)
        self.shown_at = Instant::now().checked_sub(Duration::from_secs(2));
        self.update_grab_mode();
        self.repaint_banner();
    }

    fn end_pick(&mut self, at: Option<(i32, i32)>) {
        let own = self.own_windows();
        let hit_win = at
            .map(|(x, y)| x11_cad::window_at(self.conn, self.root, &self.atoms, x, y, &own))
            .unwrap_or(0);
        self.picking = false;
        self.grab_guard.take();
        let _ = self.conn.unmap_window(self.banner_win);
        self.banner_surface.release(self.conn);

        self.model.page = "main";
        let _ = self.conn.map_window(self.win);
        x11_cad::raise_window(self.conn, self.win);
        self.focus_window(self.win);
        self.grab_guard = Some(CadGrabGuard::try_acquire(self.conn, self.win, x11rb::NONE));
        self.last_grab_retry = Instant::now();
        self.update_grab_mode();

        if hit_win == 0 {
            self.model.default_focus();
            if at.is_some() {
                self.say("No window there.");
            }
            self.repaint_page_opts(false, true);
            return;
        }

        let (mut pid, sure) = x11_cad::window_pid(self.conn, &self.atoms, self.xres_ok, hit_win);
        let mut owner = pid;
        let claimed = x11_cad::claimed_pid(self.conn, &self.atoms, hit_win);
        if claimed != 0 && claimed != pid {
            let (rp, ro) = procs::resolve(if sure { pid } else { 0 }, claimed);
            pid = rp;
            owner = ro;
        }
        let (title, name, mut klass) = x11_cad::window_text(self.conn, &self.atoms, hit_win);
        if pid != 0 {
            let exe = procs::exe_name(pid);
            if !exe.is_empty() {
                klass = exe;
            }
        }
        let (root_g, members) = if pid != 0 {
            procs::game_group(pid)
        } else {
            (None, Vec::new())
        };
        let prot = if pid != 0 {
            procs::protection(pid)
        } else {
            Protection::None
        };
        let row_title = if !title.is_empty() {
            title
        } else if !klass.is_empty() {
            klass.clone()
        } else {
            format!("window 0x{hit_win:x}")
        };
        let row_app = if !klass.is_empty() { klass } else { name };
        let group_starts = procs::snapshot_identities(&members);
        let row_group = if members.len() > 1 || root_g.is_some() {
            members
        } else {
            Vec::new()
        };
        let row = Row {
            win: hit_win,
            title: row_title,
            app: row_app.clone(),
            appid: if pid != 0 {
                procs::appid_of(pid)
            } else {
                String::new()
            },
            pid,
            pid_start: if pid != 0 { procs::pid_start(pid) } else { None },
            owner,
            owner_start: if owner != 0 {
                procs::pid_start(owner)
            } else {
                None
            },
            sure,
            hint: String::new(),
            kind: "picked",
            window_hidden: false,
            protection: prot,
            group: row_group,
            group_root: root_g,
            group_starts,
            culprit: true,
            state: String::new(),
            age: 0.0,
        };
        if prot == Protection::Critical {
            let comm = if pid != 0 {
                procs::describe(pid).comm
            } else {
                String::new()
            };
            let who = if !comm.is_empty() {
                comm
            } else if !row_app.is_empty() {
                row_app
            } else {
                "That window".to_string()
            };
            self.say(format!(
                "{who} is part of the system and can't be ended here."
            ));
            self.repaint_page_opts(false, true);
            return;
        }
        self.ask_confirm(row, "pick");
        self.repaint_page_opts(false, true);
    }

    fn handle_key(&mut self, keycode: u8, down: bool) {
        if is_session_locked() {
            self.hide();
            return;
        }
        let ks = self.phys_keys.group0_keysym(keycode);
        if self.picking {
            if down && ks == XK_ESCAPE {
                self.end_pick(None);
            }
            return;
        }
        let before = self.model.focus.clone();
        let act = self.model.key(ks, down);
        if down {
            self.keylog
                .push(json!([format!("0x{ks:x}"), before, self.model.focus, act]));
            if self.keylog.len() > 12 {
                self.keylog.remove(0);
            }
        }
        self.repaint_page();
        if let Some(a) = act {
            self.do_action(&a);
        }
    }

    fn handle_button(&mut self, detail: u8, _time: u32, down: bool, x: i32, y: i32) {
        if is_session_locked() {
            self.hide();
            return;
        }
        // Ignore any stray mouse-button release from a Desktop double-click launch
        // during the first 150 ms so the screen never self-dismisses or misfires.
        if !down {
            if let Some(dl) = self.ignore_release_until {
                if Instant::now() < dl {
                    if self.model.pressed.take().is_some() {
                        self.repaint_page();
                    }
                    return;
                }
                self.ignore_release_until = None;
            }
        }
        if self.picking {
            if down && detail == 1 {
                self.end_pick(Some((x, y)));
            }
            return;
        }
        if down && matches!(detail, 4 | 5) && self.model.page == "main" {
            if let Some(dir) = WheelCoalescer::dir_from_button(detail) {
                if let Some((px, py, pw, ph)) = self.model.panel_rect() {
                    if x >= px && x < px + pw && y >= py && y < py + ph {
                        let step = if dir > 0 { -1 } else { 1 };
                        if self.model.scroll(step) {
                            self.model.hover = None;
                            self.repaint_page();
                        }
                    }
                }
            }
            return;
        }
        if detail == 1 {
            if down {
                self.model.press(x, y);
                self.repaint_page();
            } else {
                let act = self.model.release(x, y);
                self.repaint_page();
                if let Some(a) = act {
                    self.do_action(&a);
                }
            }
        }
    }

    fn handle_motion(&mut self, x: i32, y: i32) {
        if self.picking {
            return;
        }
        let mut changed = self.model.motion(x, y);
        if self.model.raw_ptr {
            self.pointer = Some((x, y));
            changed = true;
        }
        if changed {
            self.repaint_page();
        }
    }

    fn handle_worker_msg(&mut self, msg: WorkerMsg) {
        match msg {
            WorkerMsg::EndTaskDone { gen, key, result } => {
                if gen != self.generation || !self.shown {
                    return;
                }
                match result {
                    "refused" => {
                        self.set_row_state(key, "");
                        self.say(format!(
                            "Refused in {}: no process was signalled.",
                            procs::automation_label()
                        ));
                    }
                    "closed" | "ended" => {
                        self.stats.kills = self.stats.kills.saturating_add(1);
                        self.row_gone(key);
                    }
                    _ => {
                        self.set_row_state(key, "didn't close: press F to force kill");
                        if let Some(pos) = self.model.rows.iter().position(|r| r.key() == key) {
                            self.model.focus_to(&format!("force:{pos}"), true);
                        }
                    }
                }
                self.repaint_page();
            }
            WorkerMsg::ForceKillDone { gen, key, refused } => {
                if gen != self.generation || !self.shown {
                    return;
                }
                if refused {
                    self.set_row_state(key, "");
                    self.say(format!(
                        "Refused in {}: no process was signalled.",
                        procs::automation_label()
                    ));
                } else {
                    self.stats.kills = self.stats.kills.saturating_add(1);
                    self.row_gone(key);
                }
                self.repaint_page();
            }
            WorkerMsg::KillGameDone { gen, key, refused } => {
                if gen != self.generation || !self.shown {
                    return;
                }
                if refused {
                    self.set_row_state(key, "");
                    self.say(format!(
                        "Refused in {}: no process was signalled.",
                        procs::automation_label()
                    ));
                } else {
                    self.stats.kills = self.stats.kills.saturating_add(1);
                    self.row_gone(key);
                }
                self.repaint_page();
            }
            WorkerMsg::SignoutDone { gen, code } => {
                if gen != self.generation || !self.shown {
                    return;
                }
                if code == Some(0) {
                    self.hide();
                } else {
                    self.say("The session didn't answer the sign-out request. Nothing was forced.");
                    self.repaint_page();
                }
            }
            WorkerMsg::PowerDialogDone { code } => {
                self.pending_power_dialog = None;
                if code != Some(0) && !is_session_locked() {
                    let r = self.show("fallback", None, None);
                    if r.starts_with("OK") {
                        self.model.power_open = true;
                        self.model.focus_to(POWER_ROWS[0].0, true);
                        self.say("The taskbar didn't answer. Use Shut down or Restart here.");
                        self.repaint_page();
                    }
                }
            }
            WorkerMsg::TroubleshootDone {
                gen,
                act,
                code,
                detail,
            } => {
                if gen != self.generation || !self.shown {
                    return;
                }
                let raw = actions::done_text(&act);
                let what = if raw.is_empty() {
                    act.as_str()
                } else {
                    raw.trim_end_matches('\u{2026}')
                };
                let msg = match code {
                    Some(0) => format!("{what}: done."),
                    None => format!("{what}: no answer yet (still running)."),
                    Some(c) => {
                        let d = if !detail.is_empty() {
                            detail
                        } else {
                            format!("exit {c}")
                        };
                        format!("{what}: failed ({d}).")
                    }
                };
                self.say(msg);
                self.repaint_page();
            }
        }
    }

    fn status_map(&self) -> Map<String, Value> {
        let (_, look_name, accent) = self.current_look();
        let rows_json: Vec<Value> = self
            .model
            .rows
            .iter()
            .map(|r| {
                json!({
                    "win": r.win,
                    "title": r.title,
                    "app": r.app,
                    "appid": r.appid,
                    "pid": r.pid,
                    "owner": r.owner,
                    "kind": r.kind,
                    "window_hidden": r.window_hidden,
                    "protection": r.protection.as_str(),
                    "state": r.state,
                    "culprit": r.culprit,
                    "age": r.age,
                    "group": r.group,
                })
            })
            .collect();
        let cands_json: Vec<Value> = self
            .cands
            .iter()
            .map(|c| {
                json!({
                    "win": c.win,
                    "title": c.title,
                    "pid": c.pid,
                    "type": c.win_type,
                    "answered": c.answered,
                    "checking": c.checking,
                    "hung": c.hung,
                    "miss_age": c.miss_age,
                    "window_hidden": c.window_hidden,
                })
            })
            .collect();
        let mut st = Map::new();
        st.insert("visible".into(), json!(self.shown));
        st.insert("picking".into(), json!(self.picking));
        st.insert("page".into(), json!(self.model.page));
        st.insert("mode".into(), json!(self.mode_word()));
        st.insert("raw_keyboard".into(), json!(self.model.raw_kbd));
        st.insert("raw_mouse".into(), json!(self.model.raw_ptr));
        st.insert("rows".into(), json!(rows_json));
        st.insert("checking".into(), json!(self.model.checking));
        st.insert("checking_windows".into(), json!(self.model.checking_n));
        st.insert("cands".into(), json!(cands_json));
        st.insert("focus".into(), json!(self.model.focus));
        st.insert("focus_visible".into(), json!(self.model.focus_visible));
        st.insert("keylog".into(), json!(self.keylog));
        st.insert("top".into(), json!(self.model.top));
        st.insert(
            "confirm_lines".into(),
            json!(self
                .model
                .confirm
                .as_ref()
                .map(|c| c.lines.clone())
                .unwrap_or_default()),
        );
        st.insert("status_line".into(), json!(self.model.status));
        st.insert("painted".into(), json!(self.painted));
        st.insert(
            "grab_keyboard".into(),
            json!(self.grab_guard.as_ref().is_some_and(|g| g.kbd)),
        );
        st.insert(
            "grab_mouse".into(),
            json!(self.grab_guard.as_ref().is_some_and(|g| g.ptr)),
        );
        st.insert("raised".into(), json!(self.stats.raised));
        st.insert("core_keys".into(), json!(self.stats.core_keys));
        st.insert("active_history".into(), json!(self.active_history_vec()));
        st.insert("xi2".into(), json!(self.xi2_ok));
        st.insert("xres".into(), json!(self.xres_ok));
        st.insert("scale".into(), json!(self.scale));
        st.insert(
            "monitor".into(),
            json!([
                self.model.mon.0,
                self.model.mon.1,
                self.model.mon.2,
                self.model.mon.3
            ]),
        );
        st.insert("socket".into(), json!(self.sock.to_string_lossy()));
        st.insert("config_file".into(), json!(config_path().to_string_lossy()));
        st.insert("window".into(), json!(self.win));
        st.insert("banner".into(), json!(self.banner_win));
        st.insert("shows".into(), json!(self.stats.shows));
        st.insert("already".into(), json!(self.stats.already));
        st.insert("late".into(), json!(self.stats.late));
        st.insert("blocked_locked".into(), json!(self.stats.blocked_locked));
        st.insert("sources".into(), json!(self.stats.sources));
        st.insert("show_ms".into(), json!(self.stats.show_ms));
        st.insert("end_to_end_ms".into(), json!(self.stats.end_to_end_ms));
        st.insert("actions".into(), json!(self.stats.actions));
        st.insert("kills".into(), json!(self.stats.kills));
        st.insert("raw_shows".into(), json!(self.stats.raw_shows));
        st.insert("ping_rounds".into(), json!(self.stats.ping_rounds));
        st.insert("last_action".into(), json!(self.stats.last_action));
        st.insert("last_error".into(), json!(self.stats.last_error));
        st.insert("look".into(), json!(look_name));
        st.insert("accent".into(), json!(accent));
        st
    }
}

fn kill_hard_worker(
    act_lock: &Arc<Mutex<()>>,
    win: Window,
    pid: u32,
    owner: u32,
    pid_start: Option<u64>,
    owner_start: Option<u64>,
) -> bool {
    if procs::automation_blocked() {
        return false;
    }
    let mut targets = Vec::new();
    for p in [pid, owner] {
        if p > 1 && !targets.contains(&p) && procs::protection(p) == Protection::None {
            targets.push(p);
        }
    }
    if targets.is_empty() && pid > 1 && procs::protection(pid) != Protection::Critical {
        targets.push(pid);
    }
    let mut starts = HashMap::new();
    if pid != 0 {
        if let Some(s) = pid_start {
            starts.insert(pid, s);
        }
    }
    if owner != 0 {
        if let Some(s) = owner_start {
            starts.insert(owner, s);
        }
    }
    for &p in &targets {
        starts
            .entry(p)
            .or_insert_with(|| procs::pid_start(p).unwrap_or(0));
    }
    let helpers = if pid != 0 && procs::same_process(pid, starts.get(&pid).copied()) {
        procs::wine_helpers(pid, &targets)
    } else {
        Vec::new()
    };
    let helper_starts = procs::snapshot_identities(&helpers);

    for &p in &targets {
        procs::send_signal(p, libc::SIGKILL, starts.get(&p).copied());
    }
    if win != 0 {
        if let Ok((wconn, _)) = RustConnection::connect(None) {
            let _g = act_lock.lock();
            x11_cad::kill_client(&wconn, win);
        }
    }
    let gone = if targets.is_empty() {
        true
    } else {
        procs::wait_gone(&targets, 2.0, Some(&starts))
    };
    if gone && pid != 0 && !helpers.is_empty() {
        let current_helpers = procs::wine_helpers(pid, &targets);
        let pid_dead = !procs::same_process(pid, starts.get(&pid).copied());
        let to_kill: Vec<u32> = helpers
            .into_iter()
            .filter(|h| pid_dead || current_helpers.contains(h))
            .collect();
        for &h in &to_kill {
            procs::send_signal(h, libc::SIGKILL, helper_starts.get(&h).copied());
        }
        procs::wait_gone(&to_kill, 1.0, Some(&helper_starts));
    }
    gone
}

// ---------------------------------------------------------------------------
// Daemon entry with display-wait retry (matching run.py:run_resident)
// ---------------------------------------------------------------------------

fn env_usize(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
}

fn env_f64(name: &str, default: f64) -> f64 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|&v| v.is_finite() && v >= 0.0)
        .unwrap_or(default)
}

fn run_daemon_with_retry(initial_show: bool) -> i32 {
    let tries = env_usize("NFUA_CAD_DISPLAY_TRIES", 5);
    let pause = env_f64("NFUA_CAD_DISPLAY_PAUSE", 2.0);
    let mut n = 0usize;
    loop {
        let rc = run_daemon_once(initial_show);
        if rc != 75 || tries == 0 {
            return rc;
        }
        let disp = env::var("DISPLAY").unwrap_or_else(|_| "(DISPLAY not set)".into());
        if n >= tries {
            eprintln!(
                "nfua-cad: display {} did not answer, {} tries in a row: giving up (exit 0, no restart)",
                disp,
                n + 1
            );
            return 0;
        }
        n += 1;
        eprintln!(
            "nfua-cad: display {} not there yet, try {} of {} in {} s",
            disp,
            n + 1,
            tries + 1,
            pause
        );
        thread::sleep(procs::secs_dur(pause));
    }
}

enum RunMode {
    Daemon {
        initial_show: bool,
    },
    Standalone {
        theme_override: Option<String>,
        page: String,
        dry_run: bool,
    },
}

fn run_daemon_once(initial_show: bool) -> i32 {
    run_interactive(RunMode::Daemon { initial_show })
}

fn run_interactive(mode: RunMode) -> i32 {
    shm_surface::configure_glibc_allocator();
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    install_signals();

    let is_daemon = matches!(mode, RunMode::Daemon { .. });
    let sock = socket_path();
    let _lock = match &mode {
        RunMode::Daemon { initial_show } => match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                if *initial_show {
                    let _ = ipc::ask(&sock, "SHOW cli", Duration::from_secs(3));
                }
                return 0;
            }
            Err(e) => {
                eprintln!("nfua-cad: lock error: {e}");
                return 1;
            }
        },
        RunMode::Standalone { .. } => None,
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-cad: X11 connect failed: {e}");
            return 75;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;

    let atoms = match Atoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nfua-cad: atoms failed: {e}");
            return 1;
        }
    };
    let xres_ok = res::query_version(&conn, 1, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    let xi2_ok = xinput::xi_query_version(&conn, 2, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();

    let scale = env::var("NFUA_CAD_SCALE")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|&v| v > 0.0 && v <= 4.0)
        .unwrap_or_else(|| detect_scale_strict(Some(&conn), screen_num));

    let keys = key_table();
    let settings = read_effective_settings(&keys);
    let mon = x11_cad::primary_monitor(&conn, screen_num);

    let (win, gc) = match create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        scr_w as u16,
        scr_h as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-cad: create window failed: {e}");
            return 1;
        }
    };
    x11_cad::set_window_title(&conn, &atoms, win, "nfua-cad");

    let bw_init = ((900.0 * scale).round() as u16).max(64);
    let bh_init = ((64.0 * scale).round() as u16).max(32);
    let (banner_win, banner_gc) = match create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        bw_init,
        bh_init,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::STRUCTURE_NOTIFY,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-cad: create banner failed: {e}");
            return 1;
        }
    };
    x11_cad::set_window_title(&conn, &atoms, banner_win, "nfua-cad pick");

    if is_daemon {
        // Idle root event mask: PropertyChange ONLY (tracks active window history with 0 wakeups!)
        x11_cad::select_root_events(&conn, root, xi2_ok, false);
    }
    let mut active_history = VecDeque::with_capacity(8);
    let initial_active = x11_cad::active_window(&conn, root, &atoms);
    if initial_active != 0 {
        active_history.push_front(initial_active);
    }

    let mut server = if is_daemon {
        match LineServer::bind(&sock) {
            Ok(Some(s)) => Some(s),
            Ok(None) => {
                eprintln!("nfua-cad: socket already active");
                return 0;
            }
            Err(e) => {
                eprintln!("nfua-cad: bind socket failed: {e}");
                return 1;
            }
        }
    } else {
        None
    };

    let mut watcher = FileWatcher::new(&[
        paths::shell_file("theme.json"),
        paths::shell_file("fonts.json"),
        config_path(),
    ])
    .ok();

    let text_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let mut text_engine = TextEngine::new(None);
    if let Some(ref mut eng) = text_engine {
        eng.set_mode(text_mode);
    }

    let Some(wake_pipe) = WakePipe::new() else {
        eprintln!("nfua-cad: pipe2 failed");
        return 1;
    };
    SIGNAL_WAKE_FD.store(wake_pipe.wfd, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel::<WorkerMsg>();

    let mut model = Model::new(scr_w, scr_h, scale, Some(mon));
    model.footer = settings
        .get("show_footer_limits")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let (theme_override, dry_run) = match &mode {
        RunMode::Standalone {
            theme_override,
            dry_run,
            ..
        } => (theme_override.clone(), *dry_run),
        RunMode::Daemon { .. } => (None, false),
    };

    let mut ctx = DaemonCtx {
        conn: &conn,
        screen_num,
        root,
        depth,
        scr_w,
        scr_h,
        atoms,
        xres_ok,
        xi2_ok,
        scale,
        win,
        gc,
        banner_win,
        banner_gc,
        blitter: TileBlitter::new(&conn),
        banner_surface: ShmSurface::new(&conn),
        text_engine,
        text_mode,
        cursors: None,
        phys_keys: PhysicalKeys::from_connection(&conn),
        model,
        ping: PingTracker::new(),
        cands: Vec::new(),
        active_history,
        settings,
        shown: false,
        picking: false,
        generation: 0,
        painted: 0,
        shown_at: None,
        keys_up_at: None,
        last_top_check: Instant::now(),
        last_lock_check: Instant::now(),
        pointer: None,
        grab_guard: None,
        keylog: Vec::new(),
        stats: Stats::new(),
        tx,
        wfd: wake_pipe.wake_fd(),
        act_lock: Arc::new(Mutex::new(())),
        test_mode: in_test_mode(),
        sock: sock.clone(),
        theme_override,
        dry_run,
        last_grab_retry: Instant::now(),
        ignore_release_until: None,
        pending_power_dialog: None,
    };

    match &mode {
        RunMode::Daemon { initial_show: true } => {
            let _ = ctx.show("cli", None, None);
        }
        RunMode::Daemon {
            initial_show: false,
        } => {}
        RunMode::Standalone { page, .. } => {
            let _ = ctx.show_with_page("standalone", None, None, page);
            if !ctx.shown {
                if let Some(ref mut cm) = ctx.cursors {
                    cm.release(&conn);
                }
                let _ = conn.destroy_window(win);
                let _ = conn.free_gc(gc);
                let _ = conn.destroy_window(banner_win);
                let _ = conn.free_gc(banner_gc);
                let _ = conn.sync();
                return 0;
            }
            ctx.ignore_release_until = Some(Instant::now() + Duration::from_millis(150));
        }
    }

    let xfd = conn.stream().as_raw_fd();
    let sfd = server.as_ref().map(|s| s.listener_fd());
    let ifd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let w_rfd = wake_pipe.rfd;

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        // 1. Drain X11 events (coalescing motion bursts!)
        let mut pending_raw_motion = false;
        let mut pending_core_motion: Option<(i32, i32)> = None;
        let mut need_expose = false;
        let mut need_banner_expose = false;
        let mut x11_lost = false;

        loop {
            match conn.poll_for_event() {
                Ok(Some(ev)) => match ev {
                    Event::MappingNotify(_) => {
                        ctx.phys_keys = PhysicalKeys::from_connection(&conn);
                    }
                    Event::PropertyNotify(e) => {
                        if e.window == root && e.atom == ctx.atoms.net_active_window {
                            let a = x11_cad::active_window(&conn, root, &ctx.atoms);
                            if a != 0 && a != win && a != banner_win {
                                ctx.active_history.retain(|&w| w != a);
                                ctx.active_history.push_front(a);
                                while ctx.active_history.len() > 8 {
                                    ctx.active_history.pop_back();
                                }
                            }
                        }
                    }
                    Event::ClientMessage(cm) => {
                        let d32 = cm.data.as_data32();
                        if cm.type_ == ctx.atoms.wm_protocols && d32[0] == ctx.atoms.net_wm_ping {
                            ctx.ping.on_pong(d32[2], d32[1]);
                        }
                    }
                    Event::Expose(e) if e.count == 0 => {
                        if e.window == win {
                            need_expose = true;
                        } else if e.window == banner_win {
                            need_banner_expose = true;
                        }
                    }
                    Event::KeyPress(e) if ctx.shown || ctx.picking => {
                        ctx.stats.core_keys = ctx.stats.core_keys.saturating_add(1);
                        if !ctx.xi2_ok {
                            ctx.handle_key(e.detail, true);
                        }
                    }
                    Event::KeyRelease(e) if (ctx.shown || ctx.picking) && !ctx.xi2_ok => {
                        ctx.handle_key(e.detail, false);
                    }
                    Event::ButtonPress(e) if (ctx.shown || ctx.picking) && !ctx.xi2_ok => {
                        ctx.handle_button(e.detail, e.time, true, e.root_x as i32, e.root_y as i32);
                    }
                    Event::ButtonRelease(e) if (ctx.shown || ctx.picking) && !ctx.xi2_ok => {
                        ctx.handle_button(e.detail, e.time, false, e.root_x as i32, e.root_y as i32);
                    }
                    // Accepted with XI2 too: a pointer warp makes no raw event, only core motion.
                    // Still one `handle_motion` per drain (raw motion wins below).
                    Event::MotionNotify(e) if ctx.shown || ctx.picking => {
                        pending_core_motion = Some((e.root_x as i32, e.root_y as i32));
                    }
                    Event::XinputRawKeyPress(e) if ctx.shown || ctx.picking => {
                        ctx.handle_key(e.detail as u8, true);
                    }
                    Event::XinputRawKeyRelease(e) if ctx.shown || ctx.picking => {
                        ctx.handle_key(e.detail as u8, false);
                    }
                    Event::XinputRawButtonPress(e) if ctx.shown || ctx.picking => {
                        let (px, py) = x11_cad::query_pointer(&conn, root);
                        ctx.handle_button(e.detail as u8, e.time, true, px, py);
                    }
                    Event::XinputRawButtonRelease(e) if ctx.shown || ctx.picking => {
                        let (px, py) = x11_cad::query_pointer(&conn, root);
                        ctx.handle_button(e.detail as u8, e.time, false, px, py);
                    }
                    Event::XinputRawMotion(_) if ctx.shown || ctx.picking => {
                        pending_raw_motion = true;
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(e) => {
                    eprintln!("nfua-cad: X11 connection lost: {e:?}");
                    x11_lost = true;
                    break;
                }
            }
        }
        if x11_lost {
            break;
        }
        if pending_raw_motion && (ctx.shown || ctx.picking) {
            let (px, py) = x11_cad::query_pointer(&conn, root);
            ctx.handle_motion(px, py);
        } else if let Some((mx, my)) = pending_core_motion {
            if ctx.shown || ctx.picking {
                ctx.handle_motion(mx, my);
            }
        }
        if need_expose && ctx.shown && !ctx.picking {
            ctx.repaint_page_opts(false, true);
        }
        if need_banner_expose && ctx.picking {
            ctx.repaint_banner();
        }

        // 2. Drain background worker messages
        wake_pipe.drain();
        while let Ok(msg) = rx.try_recv() {
            ctx.handle_worker_msg(msg);
        }

        // 3. Periodic timers while shown/picking: lock check, grab retry, keep-on-top, ping rounds
        if ctx.shown || ctx.picking {
            let now = Instant::now();
            if now.saturating_duration_since(ctx.last_lock_check) >= Duration::from_millis(150) {
                ctx.last_lock_check = now;
                if is_session_locked() {
                    ctx.hide();
                }
            }
        }
        if ctx.shown || ctx.picking {
            let grab_missing = ctx.grab_guard.as_ref().is_none_or(|g| !g.both_held());
            if grab_missing && ctx.update_grab_mode() {
                if ctx.picking {
                    ctx.repaint_banner();
                } else {
                    ctx.repaint_page();
                }
            }
            let now = Instant::now();
            if now.saturating_duration_since(ctx.last_top_check) >= Duration::from_millis(250) {
                ctx.last_top_check = now;
                let want = if ctx.picking { banner_win } else { win };
                let top = x11_cad::top_window(&conn, root);
                if top != 0 && top != want {
                    x11_cad::raise_window(&conn, want);
                    ctx.stats.raised = ctx.stats.raised.saturating_add(1);
                }
            }
            if ctx.shown && !ctx.picking {
                let ping_ms = ctx.setting_u64("ping_ms", 400);
                let hung_s = ctx.setting_u64("not_responding_s", 5) as f64;
                let own = ctx.own_windows();
                if let Some(cands) = ctx.ping.poll_step(
                    &conn,
                    root,
                    &ctx.atoms,
                    ctx.xres_ok,
                    &own,
                    ctx.model.mon,
                    ping_ms,
                    hung_s,
                ) {
                    ctx.stats.ping_rounds = ctx.ping.rounds;
                    ctx.cands = cands;
                    ctx.rebuild_rows();
                    ctx.repaint_page();
                }
            }
        }

        // 4. Socket commands (daemon mode only — standalone never touches the live daemon socket)
        let mut quit_after = false;
        let mut settings_changed = false;
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _peer| {
                let trimmed = line.trim();
                if let Some(hook_reply) = cli::serve_hook(
                    trimmed,
                    &keys,
                    || read_effective_settings(&keys),
                    |k, v| {
                        let mut obj = Map::new();
                        obj.insert(k.to_string(), v);
                        let _ = config::merge_write(&config_path(), &obj, &[], true);
                        settings_changed = true;
                        Ok(())
                    },
                    || ctx.status_map(),
                ) {
                    return Some(hook_reply);
                }

                let mut parts = trimmed.splitn(2, ' ');
                let verb = parts.next().unwrap_or("");
                let rest = parts.next().unwrap_or("").trim();
                match verb {
                    "PING" => Some(format!("OK {}", std::process::id())),
                    "SHOW" => {
                        let (source, mono, wait) = parse_show(rest);
                        Some(ctx.show(&source, mono, wait))
                    }
                    "HIDE" => {
                        ctx.hide();
                        Some("OK".into())
                    }
                    "QUIT" => {
                        ctx.hide();
                        quit_after = true;
                        Some("OK".into())
                    }
                    "SHOT" if ctx.test_mode && !rest.is_empty() => {
                        if ctx.picking {
                            match save_surface_png(&ctx.banner_surface, Path::new(rest)) {
                                Ok(()) => Some("OK".into()),
                                Err(e) => Some(format!("ERR {e}")),
                            }
                        } else {
                            let mut tmp_surf = ShmSurface::new(&conn);
                            let _ = tmp_surf.ensure_size(&conn, ctx.scr_w as u32, ctx.scr_h as u32);
                            let (lk, _, _) = ctx.current_look();
                            render_page(
                                &mut tmp_surf,
                                &mut ctx.text_engine,
                                &ctx.model,
                                &lk,
                                ctx.pointer,
                            );
                            let res = save_surface_png(&tmp_surf, Path::new(rest));
                            tmp_surf.release(&conn);
                            match res {
                                Ok(()) => Some("OK".into()),
                                Err(e) => Some(format!("ERR {e}")),
                            }
                        }
                    }
                    "KEY" if ctx.test_mode => {
                        ctx.do_action(rest);
                        Some("OK".into())
                    }
                    "TEST_STATE" if ctx.test_mode => {
                        // Test-only state injection for deterministic visual verification
                        if let Ok(v) = serde_json::from_str::<Value>(rest) {
                            apply_test_state(&mut ctx, &v);
                            Some("OK".into())
                        } else {
                            Some("ERR bad json".into())
                        }
                    }
                    _ => Some("ERR unknown command".into()),
                }
            });
        }

        if quit_after {
            break;
        }
        if settings_changed {
            ctx.settings = read_effective_settings(&keys);
            ctx.model.footer = ctx.setting_bool("show_footer_limits", true);
            if ctx.shown {
                ctx.repaint_page();
            }
        }

        // 5. Live inotify on shell theme/fonts + cad config
        if let Some(ref mut w) = watcher {
            if !w.drain_changes().is_empty() {
                ctx.settings = read_effective_settings(&keys);
                ctx.model.footer = ctx.setting_bool("show_footer_limits", true);
                let new_mode = match theme::font_smoothing() {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                };
                if new_mode != ctx.text_mode {
                    ctx.text_mode = new_mode;
                    if let Some(ref mut eng) = ctx.text_engine {
                        eng.set_mode(new_mode);
                    }
                }
                if ctx.picking {
                    ctx.repaint_banner();
                } else if ctx.shown {
                    ctx.repaint_page();
                }
            }
        }

        if ctx
            .pending_power_dialog
            .is_some_and(|dl| Instant::now() >= dl)
        {
            ctx.pending_power_dialog = None;
        }
        if !is_daemon && !ctx.shown && !ctx.picking && ctx.pending_power_dialog.is_none() {
            break;
        }

        // 6. Sleep cleanly in poll(2) — 0 idle wakeups when hidden!
        let timeout_ms: libc::c_int = if !ctx.shown && !ctx.picking {
            if ctx.pending_power_dialog.is_some() {
                50
            } else {
                -1
            }
        } else {
            let mut next_ms: i64 = 150;
            if ctx.grab_guard.as_ref().is_none_or(|g| !g.both_held()) {
                next_ms = next_ms.min(30);
            }
            if let Some(dl) = ctx.ping.next_deadline() {
                let rem = dl.saturating_duration_since(Instant::now()).as_millis() as i64;
                next_ms = next_ms.min(rem.max(5));
            }
            next_ms as libc::c_int
        };

        let mut pfds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 4];
        let mut nfds = 0usize;
        let mut push_fd = |fd: libc::c_int| {
            if fd >= 0 && nfds < pfds.len() {
                pfds[nfds] = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                nfds += 1;
            }
        };
        push_fd(xfd);
        if let Some(fd) = sfd {
            push_fd(fd);
        }
        push_fd(w_rfd);
        push_fd(ifd);
        unsafe {
            libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, timeout_ms);
        }
    }

    ctx.hide();
    if let Some(ref mut cm) = ctx.cursors {
        cm.release(&conn);
    }
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(banner_win);
    let _ = conn.free_gc(banner_gc);
    let _ = conn.sync();
    0
}

fn apply_test_state(ctx: &mut DaemonCtx<'_>, v: &Value) {
    if let Some(rk) = v.get("raw_kbd").and_then(|x| x.as_bool()) {
        ctx.model.raw_kbd = rk;
        ctx.model.settling = false;
    }
    if let Some(rp) = v.get("raw_ptr").and_then(|x| x.as_bool()) {
        ctx.model.raw_ptr = rp;
        ctx.model.settling = false;
    }
    if let Some(st) = v.get("status").and_then(|x| x.as_str()) {
        ctx.model.status = st.to_string();
    }
    if let Some(arr) = v.get("rows").and_then(|x| x.as_array()) {
        let mut rows = Vec::new();
        for item in arr {
            let kind_s = item.get("kind").and_then(|x| x.as_str()).unwrap_or("window");
            let kind: &'static str = match kind_s {
                "hung" => "hung",
                "slow" => "slow",
                "hidden_game" => "hidden_game",
                "focused" => "focused",
                "fullscreen" => "fullscreen",
                "popup" => "popup",
                _ => "window",
            };
            let prot = match item.get("protection").and_then(|x| x.as_str()) {
                Some("critical") => Protection::Critical,
                Some("session") => Protection::Session,
                _ => Protection::None,
            };
            let group: Vec<u32> = item
                .get("group")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|n| n.as_u64().map(|u| u as u32))
                        .collect()
                })
                .unwrap_or_default();
            rows.push(Row {
                win: item.get("win").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
                title: item
                    .get("title")
                    .and_then(|x| x.as_str())
                    .unwrap_or("App")
                    .to_string(),
                app: item
                    .get("app")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                appid: item
                    .get("appid")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                pid: item.get("pid").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
                pid_start: None,
                owner: item.get("pid").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
                owner_start: None,
                sure: item.get("sure").and_then(|x| x.as_bool()).unwrap_or(true),
                hint: item
                    .get("hint")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                kind,
                window_hidden: item
                    .get("window_hidden")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
                protection: prot,
                group,
                group_root: None,
                group_starts: HashMap::new(),
                culprit: item
                    .get("culprit")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
                state: item
                    .get("state")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                age: item.get("age").and_then(|x| x.as_f64()).unwrap_or(0.0),
            });
        }
        ctx.model.set_rows(rows);
    }
    if let Some(page) = v.get("page").and_then(|x| x.as_str()) {
        match page {
            "main" => {
                ctx.model.page = "main";
                ctx.model.power_open = false;
            }
            "troubleshoot" => {
                ctx.model.page = "troubleshoot";
                ctx.model.power_open = false;
                ctx.model.default_focus();
            }
            "power" => {
                ctx.model.page = "main";
                ctx.model.power_open = true;
                ctx.model.focus_to(POWER_ROWS[0].0, true);
            }
            _ => {}
        }
    }
    ctx.repaint_page();
}

// ---------------------------------------------------------------------------
// CLI subcommands
// ---------------------------------------------------------------------------

fn spawn_detached_daemon(show: bool) -> bool {
    let mut cmd = paths::self_command("nfua-cad");
    cmd.arg("--daemon");
    if show {
        cmd.arg("--show");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    paths::spawn_reaped(&mut cmd).is_ok()
}

fn cmd_show(sock: &Path) -> i32 {
    match ipc::ask(sock, "SHOW cli", Duration::from_millis(3500)) {
        AskResult::Reply(r) if r.starts_with("OK") => 0,
        AskResult::Reply(r) => {
            eprintln!("nfua-cad: {r}");
            1
        }
        AskResult::NoServer => {
            if ipc::lock_pid(APP).is_some() {
                // Daemon starting up: wait up to 5s for socket
                let dl = Instant::now() + Duration::from_secs(5);
                while Instant::now() < dl {
                    if let AskResult::Reply(r) =
                        ipc::ask(sock, "SHOW cli", Duration::from_millis(500))
                    {
                        return if r.starts_with("OK") { 0 } else { 1 };
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                1
            } else if spawn_detached_daemon(true) {
                0
            } else {
                eprintln!("nfua-cad: failed to start daemon");
                1
            }
        }
        _ => {
            eprintln!("nfua-cad: daemon did not answer in time");
            1
        }
    }
}

fn cmd_restart(sock: &Path) -> i32 {
    let _ = ipc::ask(sock, "QUIT", Duration::from_secs(2));
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(150)),
            AskResult::NoServer
        ) {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    if !spawn_detached_daemon(false) {
        eprintln!("nfua-cad: restart failed");
        return 1;
    }
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2 {
        if matches!(
            ipc::ask(sock, "PING", Duration::from_millis(200)),
            AskResult::Reply(_)
        ) {
            println!("nfua-cad: restarted");
            return 0;
        }
        thread::sleep(Duration::from_millis(25));
    }
    eprintln!("nfua-cad: restart timed out");
    1
}

fn cmd_list(as_json: bool) -> i32 {
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-cad: X11 connect failed: {e}");
            return 2;
        }
    };
    let root = conn.setup().roots[screen_num].root;
    let atoms = match Atoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nfua-cad: {e}");
            return 1;
        }
    };
    let xres_ok = res::query_version(&conn, 1, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    let xi2_ok = xinput::xi_query_version(&conn, 2, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    let keys = key_table();
    let settings = read_effective_settings(&keys);
    let ping_ms = settings
        .get("ping_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(400);
    let data = hang::list_snapshot(&conn, root, &atoms, xres_ok, xi2_ok, ping_ms);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&data).unwrap_or_default()
        );
        return 0;
    }
    if let Some(wins) = data.get("windows").and_then(|v| v.as_array()) {
        for w in wins {
            let wid = w.get("window").and_then(|v| v.as_u64()).unwrap_or(0);
            let pid = w
                .get("pid")
                .and_then(|v| v.as_u64())
                .filter(|&p| p > 0)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "?".to_string());
            let comm = w.get("comm").and_then(|v| v.as_str()).unwrap_or("");
            let comm_short: String = comm.chars().take(16).collect();
            let state = if w.get("hung").and_then(|v| v.as_bool()).unwrap_or(false) {
                "not responding"
            } else if w.get("answered").and_then(|v| v.as_bool()).unwrap_or(false) {
                "ok"
            } else {
                "no ping support"
            };
            let title: String = w
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .take(60)
                .collect();
            let prot = if w.get("protection").and_then(|v| v.as_str()) == Some("critical") {
                "  [protected]"
            } else {
                ""
            };
            println!("0x{wid:08x}  {pid:<7} {comm_short:<16} {state:<26} {title}{prot}");
        }
    }
    if let Some(games) = data.get("hidden_games").and_then(|v| v.as_array()) {
        for g in games {
            let pid = g
                .get("pid")
                .and_then(|v| v.as_u64())
                .filter(|&p| p > 0)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "?".to_string());
            let comm: String = g
                .get("comm")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .take(16)
                .collect();
            let title: String = g
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .take(60)
                .collect();
            println!("{:<10}  {pid:<7} {comm:<16} {:<26} {title}", "(hidden)", "window hidden");
        }
    }
    0
}

fn cmd_standalone(args: &[String]) -> i32 {
    shm_surface::configure_glibc_allocator();
    let t0 = Instant::now();
    let mut theme_arg: Option<String> = None;
    let mut page_arg = "main".to_string();
    let mut shot_arg: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--theme" if i + 1 < args.len() => {
                theme_arg = Some(args[i + 1].clone());
                i += 2;
            }
            "--page" if i + 1 < args.len() => {
                page_arg = args[i + 1].clone();
                i += 2;
            }
            "--shot" if i + 1 < args.len() => {
                shot_arg = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(path) = shot_arg else {
        return run_interactive(RunMode::Standalone {
            theme_override: theme_arg,
            page: page_arg,
            dry_run,
        });
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-cad: X11 connect failed: {e}");
            return 75;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    let depth = screen.root_depth;
    let scale = env::var("NFUA_CAD_SCALE")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|&v| v > 0.0 && v <= 4.0)
        .unwrap_or_else(|| detect_scale_strict(Some(&conn), screen_num));
    let mon = x11_cad::primary_monitor(&conn, screen_num);
    let (win, gc) = match create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        scr_w as u16,
        scr_h as u16,
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-cad: create window failed: {e}");
            return 1;
        }
    };

    let mut text_engine = TextEngine::new(None);
    if let Some(ref mut eng) = text_engine {
        eng.set_mode(match theme::font_smoothing() {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        });
    }
    let th = theme::current_theme();
    let light = match theme_arg.as_deref() {
        Some("light") => true,
        Some("dark") => false,
        _ => th.shell_mode == ThemeMode::Light,
    };
    let lk = look(light, &th.accent);
    let mut model = Model::new(scr_w, scr_h, scale, Some(mon));
    match page_arg.as_str() {
        "troubleshoot" => {
            model.page = "troubleshoot";
            model.default_focus();
        }
        "power" => {
            model.page = "main";
            model.power_open = true;
            model.focus_to(POWER_ROWS[0].0, true);
        }
        _ => {}
    }

    let mut surface = ShmSurface::new(&conn);
    let _ = surface.ensure_size(&conn, scr_w as u32, scr_h as u32);
    render_page(&mut surface, &mut text_engine, &model, &lk, None);
    let _ = conn.map_window(win);
    let _ = surface.present(&conn, win, gc, depth);
    let _ = conn.sync();
    let open_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if let Err(e) = save_surface_png(&surface, &path) {
        eprintln!("nfua-cad: shot error: {e}");
        return 1;
    }
    println!(
        "{}",
        json!({"open_ms": (open_ms * 100.0).round() / 100.0, "scale": scale, "page": page_arg})
    );

    let _ = conn.unmap_window(win);
    surface.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    0
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!(
            "usage: nfua-cad --show | --hide | --status | --list [--json] | --get K | --set K=V | --keys | --daemon [--show] | --quit | --restart | --standalone"
        );
        std::process::exit(if args.is_empty() { 2 } else { 0 });
    }

    let keys = key_table();
    let sock = socket_path();
    if matches!(
        args[0].as_str(),
        "--status" | "--get" | "--set" | "--keys"
    ) {
        let mut out = io::stdout();
        let mut err = io::stderr();
        let rc = cli::run_hooks(
            &args,
            APP,
            &keys,
            Some(&sock),
            &config_path(),
            true,
            || {
                let th = theme::current_theme();
                let mut m = Map::new();
                m.insert("visible".into(), json!(false));
                m.insert("socket".into(), json!(sock.to_string_lossy()));
                m.insert("config_file".into(), json!(config_path().to_string_lossy()));
                m.insert("theme_mode".into(), json!(th.shell_mode.as_str()));
                m.insert("accent".into(), json!(th.accent));
                m
            },
            || ipc::lock_pid(APP),
            &mut out,
            &mut err,
        )
        .unwrap_or(2);
        std::process::exit(rc);
    }

    let rc = match args[0].as_str() {
        "--daemon" => {
            let show = args.get(1).is_some_and(|a| a == "--show");
            run_daemon_with_retry(show)
        }
        "--show" => cmd_show(&sock),
        "--hide" => {
            match ipc::ask(&sock, "HIDE", Duration::from_secs(2)) {
                AskResult::Reply(r) if r.starts_with("OK") => 0,
                AskResult::NoServer => 0,
                _ => 1,
            }
        }
        "--quit" => {
            let rep = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
            println!(
                "nfua-cad: {}",
                if matches!(rep, AskResult::Reply(_)) {
                    "stopped"
                } else {
                    "not running"
                }
            );
            0
        }
        "--restart" => cmd_restart(&sock),
        "--list" => {
            let as_json = args.get(1).is_some_and(|a| a == "--json");
            cmd_list(as_json)
        }
        "--standalone" => cmd_standalone(&args[1..]),
        _ => {
            eprintln!("nfua-cad: unknown argument: {}", args[0]);
            2
        }
    };
    std::process::exit(rc);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_not_started_text_dry_run_wording() {
        assert_eq!(not_started_text("Could not start", "dry-run"), "Dry-run mode: nothing was started.");
        assert_eq!(not_started_text("Sign out could not start", "dry-run"), "Dry-run mode: nothing was started.");
        assert_eq!(not_started_text("Could not start", "display-fix is not installed"), "Could not start: display-fix is not installed");
    }

    #[test]
    fn test_env_f64_rejects_non_finite() {
        // Unique names so parallel tests never race on the same variable.
        let k = "NFUA_CAD_TEST_ENV_F64_W2";
        for (v, want) in [("inf", 2.0), ("NaN", 2.0), ("-1", 2.0), ("1e400", 2.0), ("0.5", 0.5), ("", 2.0)] {
            env::set_var(k, v);
            assert_eq!(env_f64(k, 2.0), want, "value {v:?}");
        }
        env::remove_var(k);
    }

    #[test]
    fn test_parse_show_and_page_bg() {
        assert_eq!(render::page_bg("#0078d7"), (0, 99, 177));
        assert_eq!(parse_show("keys mono=1234.5 wait=300"), ("keys".into(), Some(1234.5), Some(300.0)));
        assert_eq!(parse_show("cli"), ("cli".into(), None, None));
        assert_eq!(parse_show(""), ("cli".into(), None, None));
    }

    #[test]
    fn test_key_table_contract() {
        let kt = key_table();
        let eff = kt.effective(&Map::new());
        assert_eq!(eff.get("theme"), Some(&json!("follow")));
        assert_eq!(eff.get("ping_ms"), Some(&json!(400)));
        assert_eq!(eff.get("not_responding_s"), Some(&json!(5)));
        assert_eq!(eff.get("grab_settle_ms"), Some(&json!(150)));
        assert_eq!(eff.get("show_footer_limits"), Some(&json!(true)));
        assert_eq!(eff.get("end_wait_ms"), Some(&json!(2000)));
    }
}
