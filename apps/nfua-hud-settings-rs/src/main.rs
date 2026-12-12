//! `nfua-hud-settings` — native options menu & live preview for the `nfua-hud` v4.1 Vulkan layer.
//!
//! - Live 1:1 pixel-identical HUD preview rendered with the layer's own rasterizer
//!   (`nfua_hud::hud_draw::plan_hud` + `render_hud_scaled`), zoom included.
//! - 6 presets, 6 positions, 5 themes, live zoom, 20+ metric toggles, FPS cap, VSync override,
//!   benchmark options and the six rebindable global HUD hotkeys (mirrored into the session's
//!   `hotkeys.json`).
//! - Every change is a field-level `flock`ed update of `~/.config/nfua/hud/config.conf`; running
//!   games pick it up live through their config watch.
//! - Talks to every running game through the per-process IPC of `nfua_hud::ipc`.
//! - Repaints only when something visible changed (no idle redraws).

mod folder_pick;
mod hotkeys;
mod layout;
mod strings;

use layout::{sc, R as Rect};
use strings::{label, tr, trf};
use nfua_common_rs::modern_ui::{draw_toggle_switch, ModernTokens};
use nfua_common_rs::shm_surface::{self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeTarget};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_hud::config::{
    config_mtime, default_config_path, read_regular_nofollow, GraphMode, GraphScale, HudAction,
    HudConfig, HudHotkeys, HudPosition, HudPreset, HudTheme, ScaleMode, VsyncMode,
};
use nfua_hud::hud_draw::{measure_hud_scaled, plan_hud, render_hud_scaled, HudScale, HudSnapshot, GRAPH_SAMPLES};
use nfua_hud::ipc::{self, LiveEntry, Target};
use nfua_hud::telemetry::{default_logs_dir, format_local_clock_hm, read_active_scheduler, TelemetryCollector};
use hotkeys::CapKey;
use nfua_capture_proto::config::{self as capture_config, CaptureConfig, CodecPref, Container as CapContainer};
// Capture settings: the same strict loader and `flock`ed field-level update as the daemon.
use nfua_capture_proto::config::{load_strict as load_cap, update_locked as cap_update_locked};
use nfua_session_rs::hotkeys::Hotkey;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, GrabMode, GrabStatus, NotifyDetail, NotifyMode, Visibility};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::CURRENT_TIME;

const APP_ID: &str = "nfua-hud-settings";
const TITLE: &str = "NFUA HUD Settings";
/// Heartbeat directory scan + config/hotkeys mtime check cadence.
const TICK: Duration = Duration::from_secs(1);
/// A rebind that receives no key in this time gives the keyboard back.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
/// Preview telemetry (NVML / CPU) is sampled on every Nth tick while the window is visible
/// (one shared timer: no second wakeup source drifting next to the tick).
const TELEMETRY_EVERY_TICKS: u32 = 2;
const DEMO_TOAST: &str = "AVG 340  1% 168  0.1% 138  MAX 8.7ms";
/// Wheel notch, arrow key and the "one row" a page keeps on screen (logical px).
const SCROLL_STEP: f32 = 48.0;
/// The header Reset needs a second click within this time.
const RESET_CONFIRM: Duration = Duration::from_secs(3);

// Scroll keys (main block and keypad).
const XK_HOME: u32 = 0xff50;
const XK_UP: u32 = 0xff52;
const XK_DOWN: u32 = 0xff54;
const XK_PRIOR: u32 = 0xff55;
const XK_NEXT: u32 = 0xff56;
const XK_END: u32 = 0xff57;
const XK_KP_HOME: u32 = 0xff95;
const XK_KP_UP: u32 = 0xff97;
const XK_KP_DOWN: u32 = 0xff99;
const XK_KP_PRIOR: u32 = 0xff9a;
const XK_KP_NEXT: u32 = 0xff9b;
const XK_KP_END: u32 = 0xff9c;
/// X modifier bits.
const MOD_CTRL: u16 = 0x4;
const MOD_ALT: u16 = 0x8;
const MOD_SUPER: u16 = 0x40;

static GUI_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_gui_sig(_sig: libc::c_int) {
    GUI_STOP.store(true, Ordering::SeqCst);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Layout,
    Metrics,
    LimiterBench,
    Hotkeys,
    Capture,
}

impl Tab {
    const ALL: [(Tab, &'static str); 5] = [
        (Tab::Layout, "Layout & Style"),
        (Tab::Metrics, "Metrics"),
        (Tab::LimiterBench, "FPS Cap & Bench"),
        (Tab::Hotkeys, "Hotkeys"),
        (Tab::Capture, "Capture"),
    ];

    fn index(self) -> usize {
        match self {
            Tab::Layout => 0,
            Tab::Metrics => 1,
            Tab::LimiterBench => 2,
            Tab::Hotkeys => 3,
            Tab::Capture => 4,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Action {
    SelectTab(Tab),
    SelectPreset(HudPreset),
    SelectPos(HudPosition),
    SelectTheme(HudTheme),
    SetOpacity(u8),
    StepOpacity(i32),
    SetScale(ScaleMode),
    SetRefresh(u8),
    SetGraphMode(GraphMode),
    SetGraphScale(GraphScale),
    SetTextSmooth(bool),
    ToggleField(&'static str),
    SetFpsLimit(u32),
    StepFpsLimit(i32),
    SetBenchDur(u32),
    SetVsync(VsyncMode),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    TogglePreviewRec,
    TogglePreviewToast,
    CmdToggleHud,
    CmdRecordBench,
    ResetDefaults,
    StartRebind(HudAction),
    ClearBind(HudAction),
    ResetHotkeys,
    SetCodec(CodecPref),
    SetCapFps(u32),
    SetBitrate(u32),
    SetReplaySecs(u32),
    SetContainerMp4(bool),
    ToggleCap(&'static str),
    StartCapRebind(CapKey),
    ClearCapBind(CapKey),
    CapCmd(&'static str),
    OpenClips,
    /// Choose another clips folder (native folder dialog on a worker thread).
    PickClipsDir,
    /// Back to the default clips folder.
    DefaultClipsDir,
}

/// What a running rebind is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BindTarget {
    Hud(HudAction),
    Cap(CapKey),
}

impl BindTarget {
    fn label(self) -> &'static str {
        match self {
            BindTarget::Hud(a) => a.label(),
            BindTarget::Cap(k) => k.label(),
        }
    }
}

struct HitItem {
    rect: Rect,
    action: Action,
}

// ---------------------------------------------------------------------------------------------
// Live game summary (pure)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
struct LiveSummary {
    online: bool,
    label: String,
    warning: Option<String>,
    /// Most active presenting game.
    primary: Option<LiveEntry>,
}

/// Status line + warning for the header from the online heartbeats.
/// `legacy`: process name of a running pre-v4.1 layer (single `live` file), if any.
fn live_summary(
    entries: &[LiveEntry],
    own_build: &str,
    cfg_preset: &str,
    cfg_age_s: u64,
    legacy: Option<&str>,
) -> LiveSummary {
    let online: Vec<&LiveEntry> = entries.iter().filter(|e| e.online()).collect();
    let legacy_warn = legacy.map(|p| {
        trf("{0} runs the v4.0 HUD layer (old IPC) — install the new layer and restart the game", &[&p])
    });
    let Some(p) = ipc::most_active(entries).cloned() else {
        return LiveSummary {
            online: false,
            label: tr("Standby — no NFUA_HUD=1 game running").into(),
            warning: legacy_warn,
            primary: None,
        };
    };
    let mut label = trf("LIVE: {0}", &[&p.proc_name]);
    if p.hud || p.rec {
        label.push_str(&format!(" ({:.0} FPS)", p.fps));
    } else {
        label.push_str(tr(" · hidden"));
    }
    if p.rec {
        label.push_str(" [REC]");
    }
    if !p.vsync.is_empty() {
        let active = p.vsync_active.as_str();
        if active.is_empty() || active == "-" || active == "app" {
            label.push_str(&format!(" · VSync {}", p.vsync));
        } else {
            label.push_str(&format!(" · VSync {} → {}", p.vsync, active));
        }
    }
    if p.zoom > 0 && p.zoom != 100 {
        label.push_str(&trf(" · Zoom {0}%", &[&p.zoom]));
    }
    if online.len() > 1 {
        label.push_str(&trf(" · +{0} more", &[&(online.len() - 1)]));
    }
    let warning = online
        .iter()
        .find(|e| e.build != own_build)
        .map(|e| {
            if e.build.is_empty() {
                trf("{0} runs an older HUD layer (no build id) — reinstall the layer and restart the game", &[&e.proc_name])
            } else {
                trf(
                    "{0} runs HUD layer {1} but this app is {2} — reinstall the layer and restart the game",
                    &[&e.proc_name, &e.build, &own_build],
                )
            }
        })
        .or_else(|| {
            (!p.preset.is_empty() && p.preset != cfg_preset && cfg_age_s > 2).then(|| {
                trf("{0} ignored preset \"{1}\" (shows \"{2}\") — outdated layer?", &[&p.proc_name, &cfg_preset, &p.preset])
            })
        })
        .or(legacy_warn);
    LiveSummary { online: true, label, warning, primary: Some(p) }
}

/// A running v4.0 layer (single `<cache>/live` heartbeat) cannot take v4.1 commands.
fn legacy_layer(cache: &Path) -> Option<String> {
    let txt = read_regular_nofollow(&cache.join("live"), ipc::MAX_IPC_FILE)?;
    let l = ipc::parse_live(&txt);
    (l.state == "READY" && l.pid != 0 && ipc::same_process(l.pid, 0)).then_some(l.proc_name)
}

fn file_age_s(p: &Path) -> u64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|d| d.as_secs())
        .unwrap_or(999)
}

/// Text form of a scale (`2x`, `1.25x`).
fn scale_label(total_milli: u32) -> String {
    if total_milli.is_multiple_of(1000) {
        format!("{}x", total_milli / 1000)
    } else {
        let s = format!("{:.2}", total_milli as f32 / 1000.0);
        format!("{}x", s.trim_end_matches('0'))
    }
}

// ---------------------------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------------------------

struct AppState {
    cfg: HudConfig,
    cfg_path: PathBuf,
    last_cfg_mtime: Option<(i64, i64, u64, u64)>,
    tab: Tab,
    preview_rec: bool,
    preview_toast: bool,
    collector: TelemetryCollector,
    snap: HudSnapshot,
    cache: Option<PathBuf>,
    live: LiveSummary,
    /// Desktop UI scale in percent (from `detect_scale_strict`), mirrored into `desktop_scale=`.
    desktop_pct: u32,
    root_w: u32,
    root_h: u32,
    status_flash: String,
    status_flash_until: Instant,
    hits: Vec<HitItem>,
    hovered: Option<Action>,
    /// Control under a held left button: it fires on release over the same control only.
    pressed: Option<Action>,
    /// Per-tab scroll offset (physical px) and the last measured content height of each tab.
    scroll: [i32; 5],
    content_h: [i32; 5],
    body_rect: Rect,
    /// Body scrollbar of the last paint, pointer over it, and the grab offset of a thumb drag.
    scrollbar: Option<layout::ScrollBar>,
    sb_hover: bool,
    sb_drag: Option<i32>,
    /// Header Reset was clicked once and waits for the confirming second click until then.
    reset_armed_until: Option<Instant>,
    /// Hotkey row waiting for a key combination.
    capture: Option<BindTarget>,
    /// Capture settings (`~/.config/nfua/capture/config.conf`), its file stamp, the daemon's
    /// last status and the daemon requests waiting to be sent (off the UI thread).
    cap: CaptureConfig,
    cap_path: PathBuf,
    cap_mtime: Option<(i64, i64, u64, u64)>,
    cap_status: String,
    cap_requests: Vec<&'static str>,
    /// "Change…" was clicked: the event loop opens the folder dialog (off the UI thread).
    pick_clips_requested: bool,
    /// Session hotkey list (for conflicts with non-HUD keys) + its file mtime.
    session_keys: Vec<Hotkey>,
    session_keys_mtime: Option<SystemTime>,
    hotkey_status: String,
    /// Fixed labels that did not fit their control in the last paint (should stay empty).
    clipped: Vec<String>,
}

fn demo_snapshot(tel: &nfua_hud::telemetry::TelemetrySnap, bench_s: u32) -> HudSnapshot {
    let mut snap = HudSnapshot {
        api_name: "VULKAN".into(),
        gpu_temp: tel.gpu_temp,
        gpu_load: tel.gpu_load,
        gpu_mhz: tel.gpu_core_clock,
        gpu_mem_mhz: tel.gpu_mem_clock,
        gpu_watts: tel.gpu_power_w,
        gpu_vram_gib: tel.gpu_vram_gib,
        gpu_vram_total_gib: tel.gpu_vram_total_gib,
        gpu_fan_pct: tel.gpu_fan_pct,
        cpu_temp: tel.cpu_temp.round().max(0.0) as u32,
        cpu_load: tel.cpu_load.round().clamp(0.0, 100.0) as u32,
        cpu_mhz: tel.cpu_mhz,
        cpu_watts: tel.cpu_power_w,
        ram_used_gib: tel.ram_used_gib,
        ram_total_gib: tel.ram_total_gib,
        scheduler: read_active_scheduler(),
        resolution: "3840x2160".into(),
        clock_hm: format_local_clock_hm(),
        rec_elapsed_s: 14,
        rec_total_s: bench_s,
        graph_ms: [2.9; GRAPH_SAMPLES],
        ..HudSnapshot::default()
    };
    seed_demo_graph(&mut snap.graph_ms, 2.9);
    snap
}

/// Deterministic demo frametime trace (no animation: the preview only changes with real data):
/// steady frames at `ft_ms` with sub-pixel jitter (a flat line) and two real hitches (spikes).
fn seed_demo_graph(buf: &mut [f32; GRAPH_SAMPLES], ft_ms: f32) {
    let ft = if ft_ms.is_finite() && ft_ms > 0.0 { ft_ms } else { 2.9 };
    for (i, slot) in buf.iter_mut().enumerate() {
        let jitter = ((i % 5) as f32 - 2.0) * 0.03;
        let v = match i {
            47 => ft + 6.5,
            96 => ft + 11.7,
            _ => ft + jitter,
        };
        *slot = v.max(0.5);
    }
}

impl AppState {
    fn new() -> Self {
        let cfg_path = default_config_path();
        let cfg = HudConfig::load_from(&cfg_path);
        let last_cfg_mtime = config_mtime(&cfg_path);
        let mut collector = TelemetryCollector::new();
        let tel = collector.sample();
        let snap = demo_snapshot(&tel, cfg.bench_duration_s);
        let mut s = Self {
            cfg,
            cfg_path,
            last_cfg_mtime,
            tab: Tab::Layout,
            preview_rec: false,
            preview_toast: false,
            collector,
            snap,
            cache: ipc::verified_cache_dir(),
            live: LiveSummary::default(),
            desktop_pct: 100,
            root_w: 3840,
            root_h: 2160,
            status_flash: String::new(),
            status_flash_until: Instant::now(),
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            scroll: [0; 5],
            content_h: [0; 5],
            body_rect: Rect::default(),
            scrollbar: None,
            sb_hover: false,
            sb_drag: None,
            reset_armed_until: None,
            capture: None,
            cap: load_cap(&capture_config::default_path()).unwrap_or_default(),
            cap_path: capture_config::default_path(),
            cap_mtime: config_mtime(&capture_config::default_path()),
            cap_status: String::new(),
            cap_requests: Vec::new(),
            pick_clips_requested: false,
            session_keys: Vec::new(),
            session_keys_mtime: None,
            hotkey_status: String::new(),
            clipped: Vec::new(),
        };
        s.refresh_demo();
        s.reload_session_keys(true);
        s.poll_live();
        s
    }

    /// Demo FPS numbers follow the FPS cap; preview badges follow the preview toggles.
    fn refresh_demo(&mut self) {
        let fps = if self.cfg.fps_limit > 0 { self.cfg.fps_limit as f32 } else { 339.6 };
        self.snap.fps = fps;
        self.snap.avg_fps = (fps * 0.985).max(1.0);
        self.snap.ft_ms = 1000.0 / fps.max(1.0);
        self.snap.low_1_fps = (fps * 0.52).min(fps);
        self.snap.low_01_fps = (fps * 0.43).min(fps);
        // The demo graph is a steady line at this frametime with two hitches; the header's
        // min / max come from the very same samples.
        seed_demo_graph(&mut self.snap.graph_ms, self.snap.ft_ms);
        let g = &self.snap.graph_ms;
        self.snap.min_ft_ms = g.iter().copied().fold(f32::INFINITY, f32::min);
        self.snap.max_ft_ms = g.iter().copied().fold(0.0, f32::max);
        self.snap.recording = self.preview_rec;
        self.snap.rec_total_s = self.cfg.bench_duration_s;
        self.snap.toast_text = if self.preview_toast { DEMO_TOAST.into() } else { String::new() };
    }

    /// Fresh NVML / CPU numbers for the preview (only called while the window is visible).
    fn sample_telemetry(&mut self) {
        let t = self.collector.sample();
        let s = &mut self.snap;
        if t.gpu_temp > 0 {
            s.gpu_temp = t.gpu_temp;
        }
        if t.gpu_core_clock > 0 {
            s.gpu_mhz = t.gpu_core_clock;
        }
        if t.gpu_mem_clock > 0 {
            s.gpu_mem_mhz = t.gpu_mem_clock;
        }
        if t.gpu_power_w > 0.5 {
            s.gpu_watts = t.gpu_power_w;
        }
        if t.gpu_vram_gib > 0.05 {
            s.gpu_vram_gib = t.gpu_vram_gib;
        }
        if t.gpu_vram_total_gib > 0.5 {
            s.gpu_vram_total_gib = t.gpu_vram_total_gib;
        }
        if t.gpu_fan_pct > 0 {
            s.gpu_fan_pct = t.gpu_fan_pct;
        }
        if t.cpu_temp > 1.0 {
            s.cpu_temp = t.cpu_temp.round() as u32;
        }
        if t.cpu_mhz > 0 {
            s.cpu_mhz = t.cpu_mhz;
        }
        if t.cpu_power_w > 0.5 {
            s.cpu_watts = t.cpu_power_w;
        }
        if t.ram_used_gib > 0.05 {
            s.ram_used_gib = t.ram_used_gib;
        }
        s.gpu_load = t.gpu_load;
        s.cpu_load = t.cpu_load.round().clamp(0.0, 100.0) as u32;
        s.scheduler = read_active_scheduler();
        s.clock_hm = format_local_clock_hm();
    }

    /// Everything the preview stage shows, formatted (a change here = stage repaint).
    fn preview_key(&self) -> String {
        let s = &self.snap;
        format!(
            "{}|{}|{}|{}|{:.0}|{:.1}|{:.1}|{}|{}|{}|{}|{:.0}|{:.1}|{}|{}|{}|{}",
            s.gpu_temp,
            s.gpu_load,
            s.gpu_mhz,
            s.gpu_mem_mhz,
            s.gpu_watts,
            s.gpu_vram_gib,
            s.gpu_vram_total_gib,
            s.gpu_fan_pct,
            s.cpu_temp,
            s.cpu_load,
            s.cpu_mhz,
            s.cpu_watts,
            s.ram_used_gib,
            s.scheduler,
            s.clock_hm,
            s.fps,
            s.recording
        )
    }

    /// Everything else on screen that can change without user input.
    fn chrome_key(&self) -> String {
        format!(
            "{}|{:?}|{:?}|{}|{}|{}|{}|{}",
            self.live.label,
            self.live.warning,
            self.live.primary.as_ref().map(|p| (p.sw, p.sh)),
            self.cfg.to_conf_string(),
            self.hotkey_status,
            self.cap.to_conf_string(),
            self.cap_status,
            self.reset_armed()
        )
    }

    fn reset_armed(&self) -> bool {
        self.reset_armed_until.is_some_and(|t| Instant::now() < t)
    }

    /// Capture settings changed on disk (the daemon's in-game mic mute, `nfua-capture-ctl`, an
    /// editor): show them, so the next click starts from them.
    fn sync_external_cap(&mut self) {
        let cur = config_mtime(&self.cap_path);
        if cur != self.cap_mtime {
            self.cap_mtime = cur;
            if let Ok(c) = load_cap(&self.cap_path) {
                self.cap = c;
            }
        }
    }

    fn sync_external_config(&mut self) {
        let cur = config_mtime(&self.cfg_path);
        if cur != self.last_cfg_mtime {
            self.last_cfg_mtime = cur;
            if let Some(c) = HudConfig::try_load_from(&self.cfg_path) {
                self.cfg = c;
                self.refresh_demo();
            }
        }
    }

    fn reload_session_keys(&mut self, force: bool) {
        let file = nfua_session_rs::config::hotkeys_file();
        let mt = fs::metadata(&file).and_then(|m| m.modified()).ok();
        if !force && mt == self.session_keys_mtime {
            return;
        }
        self.session_keys_mtime = mt;
        self.session_keys = hotkeys::load_list(&file).unwrap_or_default();
    }

    fn poll_live(&mut self) {
        let Some(cache) = self.cache.clone() else {
            self.live = LiveSummary {
                label: tr("IPC off: cache directory is not private").into(),
                ..LiveSummary::default()
            };
            return;
        };
        let entries = ipc::list_live(&cache);
        let legacy = legacy_layer(&cache);
        self.live = live_summary(
            &entries,
            nfua_hud::BUILD_ID,
            self.cfg.preset.as_str(),
            file_age_s(&self.cfg_path),
            legacy.as_deref(),
        );
    }

    fn flash(&mut self, msg: String) {
        self.status_flash = msg;
        self.status_flash_until = Instant::now() + Duration::from_secs(3);
    }

    fn flash_active(&self) -> bool {
        !self.status_flash.is_empty() && Instant::now() < self.status_flash_until
    }

    /// Field-level locked update of the config file (fresh disk state, so a concurrent change
    /// from `nfua-hud-ctl` or the game is never lost). Running games reload it live.
    fn update(&mut self, f: impl FnOnce(&mut HudConfig)) -> bool {
        let pct = self.desktop_pct;
        match HudConfig::update_locked(&self.cfg_path, |c| {
            f(c);
            c.desktop_scale = pct;
        }) {
            Ok(c) => {
                self.cfg = c;
                self.last_cfg_mtime = config_mtime(&self.cfg_path);
                self.refresh_demo();
                true
            }
            Err(e) => {
                self.flash(trf("Save error: {0}", &[&e]));
                false
            }
        }
    }

    fn sync_session_hotkeys(&mut self) {
        self.hotkey_status = match hotkeys::sync_hotkeys(&self.cfg.hotkeys, &self.cap) {
            Ok(m) => strings::sync_status(&m),
            Err(e) => trf("Sync failed: {0}", &[&strings::sync_status(&e)]),
        };
        self.reload_session_keys(true);
    }

    /// Change one capture setting on top of the file's current state (under its lock, so a
    /// mic mute or any other outside change is never written back to its old value), then ask
    /// a running daemon to reload (off the UI thread).
    fn update_cap(&mut self, f: impl FnOnce(&mut CaptureConfig)) -> bool {
        match cap_update_locked(&self.cap_path, f) {
            Ok(c) => {
                self.cap = c;
                self.cap_mtime = config_mtime(&self.cap_path);
                self.cap_requests.push("reload");
                true
            }
            Err(e) => {
                self.flash(trf("Capture settings not saved: {0}", &[&e]));
                false
            }
        }
    }

    /// Answer of the "Change…" folder dialog: validate, save `clips_dir` under the lock and
    /// ask a running capture daemon to reload.
    fn apply_clips_pick(&mut self, out: folder_pick::PickOutcome) {
        use folder_pick::PickOutcome;
        match out {
            PickOutcome::Chosen(p) => {
                let home = capture_config::home_dir();
                let default_dir = CaptureConfig::default().clips_dir(&home);
                match folder_pick::validate(&p, &home, &default_dir) {
                    Ok(v) => {
                        if self.update_cap(|x| x.clips_dir = v) {
                            let dir = layout::tilde(&self.cap.clips_dir(&home));
                            self.flash(trf("Clips folder: {0}", &[&dir]));
                        }
                    }
                    Err(why) => self.flash(trf("Clips folder not changed: {0}", &[&why])),
                }
            }
            PickOutcome::Cancelled => {}
            PickOutcome::NoPicker => self.flash(tr("No folder dialog found (nfua-filedialog or zenity)").into()),
            PickOutcome::Failed(e) => self.flash(trf("Folder dialog failed: {0}", &[&e])),
        }
    }

    /// Why `accel` cannot become the key of `t` (`None`: it can). Checked while the rebind
    /// still waits, so a refused combination keeps the row waiting for another one.
    fn binding_refusal(&mut self, t: BindTarget, accel: &str) -> Option<String> {
        if let Some(err) = hotkeys::validate_accel(accel) {
            return Some(format!("{}: {err}", label(t.label())));
        }
        self.reload_session_keys(false);
        match t {
            // A clash would leave one of the two actions silently dead: refuse it.
            BindTarget::Hud(a) => hotkeys::binding_conflict(&self.cfg.hotkeys, a, accel, &self.session_keys)
                .map(|why| trf("{0} not changed: {1}", &[&label(a.label()), &why])),
            // Clashes with the HUD keys or other capture keys are refused; a desktop overlay
            // entry on the same key is taken over by the sync (switched off, never deleted).
            BindTarget::Cap(k) => {
                let hud_clash = HudAction::ALL.into_iter().find(|&a| hotkeys::same_combo(self.cfg.hotkeys.get(a), accel)).map(|a| a.label());
                let cap_clash = || CapKey::ALL.into_iter().filter(|&o| o != k).find(|&o| hotkeys::same_combo(o.get(&self.cap), accel)).map(|o| o.label());
                hud_clash
                    .or_else(cap_clash)
                    .map(|other| trf("{0} not changed: {1} already uses it", &[&label(k.label()), &label(other)]))
            }
        }
    }

    fn set_cap_binding(&mut self, k: CapKey, accel: &str) {
        if let Some(why) = self.binding_refusal(BindTarget::Cap(k), accel) {
            self.flash(why);
            return;
        }
        if self.update_cap(|c| k.set(c, accel)) {
            self.sync_session_hotkeys();
            self.flash(format!("{} → {}", label(k.label()), hotkeys::display_accel(accel)));
        }
    }

    fn set_binding(&mut self, a: HudAction, accel: &str) {
        if let Some(why) = self.binding_refusal(BindTarget::Hud(a), accel) {
            self.flash(why);
            return;
        }
        if self.update(|c| c.hotkeys.set(a, accel)) {
            self.sync_session_hotkeys();
            self.flash(format!("{} → {}", label(a.label()), hotkeys::display_accel(accel)));
        }
    }

    fn primary_target(&self) -> Option<(PathBuf, LiveEntry)> {
        let cache = self.cache.clone()?;
        let t = ipc::resolve_targets(&cache, &Target::Auto).into_iter().next()?;
        Some((cache, t))
    }

    fn cmd_toggle(&mut self) {
        let Some((cache, primary)) = self.primary_target() else {
            self.flash(tr("No running NFUA_HUD=1 game").into());
            return;
        };
        let show = !primary.hud;
        let verb = if show { "show" } else { "hide" };
        let mut sent = 0;
        for e in ipc::list_live(&cache).iter().filter(|e| e.online()) {
            if ipc::send_cmd(&cache, e.pid, verb, "-", "-", "-").is_ok() {
                sent += 1;
            }
        }
        let msg = match (show, sent == 1) {
            (true, true) => trf("HUD shown ({0} game)", &[&sent]),
            (true, false) => trf("HUD shown ({0} games)", &[&sent]),
            (false, true) => trf("HUD hidden ({0} game)", &[&sent]),
            (false, false) => trf("HUD hidden ({0} games)", &[&sent]),
        };
        self.flash(msg);
    }

    fn cmd_record(&mut self) {
        let Some((cache, t)) = self.primary_target() else {
            self.flash(tr("No running NFUA_HUD=1 game").into());
            return;
        };
        let res = if t.rec {
            ipc::send_cmd(&cache, t.pid, "stop", "-", "-", "-").map(|_| trf("Stopping benchmark on {0}", &[&t.proc_name]))
        } else {
            let dur = self.cfg.bench_duration_s;
            let out = if self.cfg.bench_out_dir.is_empty() {
                default_logs_dir().display().to_string()
            } else {
                self.cfg.bench_out_dir.clone()
            };
            ipc::send_cmd(&cache, t.pid, "record", &dur.to_string(), &out, "-")
                .map(|_| trf("Recording {0}s on {1}", &[&dur, &t.proc_name]))
        };
        match res {
            Ok(m) => self.flash(m),
            Err(e) => self.flash(trf("IPC error: {0}", &[&e])),
        }
    }

    fn apply_action(&mut self, act: Action) {
        self.sync_external_config();
        self.sync_external_cap();
        if act != Action::ResetDefaults {
            self.reset_armed_until = None;
        }
        match act {
            Action::SelectTab(t) => self.tab = t,
            Action::SelectPreset(p) => {
                self.update(|c| c.apply_preset(p));
                self.flash(trf("Preset: {0}", &[&label(p.label())]));
            }
            Action::SelectPos(pos) => {
                self.update(|c| c.position = pos);
                self.flash(trf("Position: {0}", &[&label(pos.as_str())]));
            }
            Action::SelectTheme(th) => {
                self.update(|c| c.theme = th);
                self.flash(trf("Theme: {0}", &[&label(th.label())]));
            }
            Action::SetOpacity(v) => {
                self.update(|c| c.opacity = v.min(100));
                self.flash(trf("Opacity: {0}%", &[&self.cfg.opacity]));
            }
            Action::StepOpacity(d) => {
                self.update(|c| c.opacity = (c.opacity as i32 + d).clamp(0, 100) as u8);
                self.flash(trf("Opacity: {0}%", &[&self.cfg.opacity]));
            }
            Action::SetScale(m) => {
                self.update(|c| c.scale_mode = m);
                self.flash(trf("Scale: {0}", &[&label(m.as_str())]));
            }
            Action::SetRefresh(hz) => {
                self.update(|c| c.refresh_hz = hz);
                self.flash(trf("Refresh: {0} Hz", &[&hz]));
            }
            Action::SetGraphMode(gm) => {
                self.update(|c| c.graph_mode = gm);
                self.flash(trf("Graph: {0}", &[&label(gm.as_str())]));
            }
            Action::SetGraphScale(gs) => {
                self.update(|c| c.graph_scale = gs);
                self.flash(trf("Graph Scale: {0}", &[&label(gs.as_str())]));
            }
            Action::SetTextSmooth(on) => {
                self.update(|c| c.text_smooth = on);
                self.flash(trf("Text: {0}", &[&if on { tr("Smooth") } else { tr("Sharp") }]));
            }
            Action::ToggleField(k) => {
                let mut on = false;
                self.update(|c| on = toggle_cfg_field(c, k));
                let name = label(field_label(k));
                self.flash(if on { trf("{0}: On", &[&name]) } else { trf("{0}: Off", &[&name]) });
            }
            Action::SetFpsLimit(lim) => {
                self.update(|c| c.fps_limit = lim);
                self.flash(if lim == 0 { tr("FPS Limit: Unlimited").into() } else { trf("FPS Limit: {0}", &[&lim]) });
            }
            Action::StepFpsLimit(delta) => {
                self.update(|c| c.fps_limit = step_fps_limit(c.fps_limit, delta));
                let l = self.cfg.fps_limit;
                self.flash(if l == 0 { tr("FPS Limit: Unlimited").into() } else { trf("FPS Limit: {0}", &[&l]) });
            }
            Action::SetVsync(m) => {
                self.update(|c| c.vsync = m);
                self.flash(format!("VSync: {}", label(m.label())));
            }
            Action::ZoomIn | Action::ZoomOut | Action::ZoomReset => {
                let mut changed = false;
                self.update(|c| {
                    changed = match act {
                        Action::ZoomIn => c.zoom_in(),
                        Action::ZoomOut => c.zoom_out(),
                        _ => c.zoom_reset(),
                    }
                });
                let z = self.cfg.zoom_pct;
                self.flash(if changed { trf("Zoom: {0}%", &[&z]) } else { trf("Zoom stays at {0}%", &[&z]) });
            }
            Action::SetBenchDur(s) => {
                self.update(|c| c.bench_duration_s = s);
                self.flash(trf("Bench duration: {0}s", &[&s]));
            }
            Action::TogglePreviewRec => {
                self.preview_rec = !self.preview_rec;
                self.refresh_demo();
            }
            Action::TogglePreviewToast => {
                self.preview_toast = !self.preview_toast;
                self.refresh_demo();
            }
            Action::CmdToggleHud => self.cmd_toggle(),
            Action::CmdRecordBench => self.cmd_record(),
            Action::ResetDefaults if !self.reset_armed() => {
                // One click on the header never wipes the look: the second click confirms.
                self.flash(tr("Click Reset again to restore the default look (hotkeys kept)").into());
                self.reset_armed_until = Some(Instant::now() + RESET_CONFIRM);
            }
            Action::ResetDefaults => {
                // The look resets; hotkeys keep their own Reset button.
                self.reset_armed_until = None;
                self.update(|c| {
                    let hk = std::mem::take(&mut c.hotkeys);
                    *c = HudConfig { hotkeys: hk, ..HudConfig::default() };
                });
                self.flash(tr("Reset to NFUA Esports defaults (hotkeys kept)").into());
            }
            Action::StartRebind(a) => self.capture = Some(BindTarget::Hud(a)),
            Action::StartCapRebind(k) => self.capture = Some(BindTarget::Cap(k)),
            Action::ClearCapBind(k) => {
                if self.update_cap(|c| k.set(c, "")) {
                    self.sync_session_hotkeys();
                    self.flash(trf("{0} unbound", &[&label(k.label())]));
                }
            }
            Action::SetCodec(c) => {
                self.update_cap(|x| x.codec = c);
            }
            Action::SetCapFps(f) => {
                self.update_cap(|x| x.fps = f);
            }
            Action::SetBitrate(b) => {
                self.update_cap(|x| x.bitrate_mbps = b);
            }
            Action::SetReplaySecs(r) => {
                self.update_cap(|x| x.replay_secs = r);
            }
            Action::SetContainerMp4(m) => {
                self.update_cap(|x| x.record_container = if m { CapContainer::Mp4 } else { CapContainer::Mkv });
            }
            Action::ToggleCap(field) => {
                let mut on = false;
                let saved = self.update_cap(|x| {
                    let slot = match field {
                        "audio" => &mut x.audio,
                        "mic" => &mut x.mic,
                        "replay_auto" => &mut x.replay_auto,
                        "full_range" => &mut x.full_range,
                        "hotkeys_enabled" => &mut x.hotkeys_enabled,
                        _ => return,
                    };
                    *slot = !*slot;
                    on = *slot;
                });
                if saved {
                    if field == "hotkeys_enabled" {
                        self.sync_session_hotkeys();
                    }
                    let name = cap_toggle_label(field);
                    self.flash(if on { trf("{0}: On", &[&name]) } else { trf("{0}: Off", &[&name]) });
                }
            }
            Action::CapCmd(cmd) => self.cap_requests.push(cmd),
            Action::PickClipsDir => self.pick_clips_requested = true,
            Action::DefaultClipsDir => {
                if self.update_cap(|x| x.clips_dir.clear()) {
                    let dir = layout::tilde(&self.cap.clips_dir(&capture_config::home_dir()));
                    self.flash(trf("Clips folder reset to the default: {0}", &[&dir]));
                }
            }
            Action::OpenClips => {
                let dir = self.cap.clips_dir(&capture_config::home_dir());
                let _ = fs::create_dir_all(&dir);
                let spawned = std::process::Command::new("nfua-explorer").arg(&dir).spawn().or_else(|_| std::process::Command::new("xdg-open").arg(&dir).spawn());
                if let Err(e) = spawned {
                    self.flash(trf("Cannot open the folder: {0}", &[&e]));
                }
            }
            Action::ClearBind(a) => {
                if self.update(|c| c.hotkeys.set(a, "")) {
                    self.sync_session_hotkeys();
                    self.flash(trf("{0} unbound", &[&label(a.label())]));
                }
            }
            Action::ResetHotkeys => {
                if self.update(|c| c.hotkeys = HudHotkeys::default()) {
                    self.sync_session_hotkeys();
                    self.flash(tr("Hotkeys reset to defaults").into());
                }
            }
        }
    }
}

/// `±1` / `±10` on the FPS cap. Steps stay within 24-1000: lowering a cap never removes it
/// (that is the "Off" button), and raising "Off" starts at 144.
fn step_fps_limit(cur: u32, delta: i32) -> u32 {
    if cur == 0 {
        return if delta > 0 { 144 } else { 0 };
    }
    (cur as i32 + delta).clamp(24, 1000) as u32
}

/// New scroll offset for a scroll key (`None`: not a scroll key).
fn key_scroll(ks: u32, cur: i32, content_h: i32, view_h: i32, step: i32) -> Option<i32> {
    let ms = layout::max_scroll(content_h, view_h);
    let page = layout::page_step(view_h, step);
    let target = match ks {
        XK_PRIOR | XK_KP_PRIOR => cur - page,
        XK_NEXT | XK_KP_NEXT => cur + page,
        XK_UP | XK_KP_UP => cur - step,
        XK_DOWN | XK_KP_DOWN => cur + step,
        XK_HOME | XK_KP_HOME => 0,
        XK_END | XK_KP_END => ms,
        _ => return None,
    };
    Some(target.clamp(0, ms))
}

/// Text of a Capture tab toggle (as its row shows it), translated.
fn cap_toggle_label(field: &str) -> &'static str {
    match field {
        "audio" => tr("Record game and desktop sound"),
        "mic" => tr("Record the microphone on its own track"),
        "replay_auto" => tr("Start Instant Replay when a game starts"),
        "full_range" => tr("Full-range colour (editors that expect it)"),
        _ => tr("Capture hotkeys (takes Alt+Z over from the desktop overlay)"),
    }
}

/// English name of a toggle (as its row shows it) for a config key.
fn field_label(key: &'static str) -> &'static str {
    match key {
        "show_rail" => "Left Neon Accent Rail",
        "show_border" => "1px Crisp Card Border",
        "show_brand" => "NFUA 3x3 Corner Logo",
        "show_fps" => "FPS Counter",
        "show_frametime" => "Frametime (ms)",
        "show_lows" => "1% & 0.1% Lows",
        "show_graph" => "Frametime Graph",
        "show_gpu_temp" => "GPU Temp (°C)",
        "show_gpu_load" => "GPU Load (%)",
        "show_gpu_clock" => "GPU Core Clock",
        "show_gpu_mem_clock" => "GPU Mem Clock",
        "show_gpu_power" => "GPU Power (W)",
        "show_gpu_vram" => "GPU VRAM (GB)",
        "show_gpu_fan" => "GPU Fan (%)",
        "show_cpu_temp" => "CPU Temp (°C)",
        "show_cpu_load" => "CPU Load (%)",
        "show_cpu_clock" => "CPU Clock (MHz)",
        "show_cpu_power" => "CPU Power (W)",
        "show_ram" => "System RAM",
        "show_scheduler" => "Active Scheduler",
        "show_resolution" => "Resolution",
        "show_clock" => "Local Clock",
        "show_bench_toast" => "Bench Toast",
        "hud_visible" => "Show HUD at Launch",
        other => other,
    }
}

fn toggle_cfg_field(c: &mut HudConfig, key: &str) -> bool {
    let slot = match key {
        "show_rail" => &mut c.show_rail,
        "show_border" => &mut c.show_border,
        "show_brand" => &mut c.show_brand,
        "show_fps" => &mut c.show_fps,
        "show_frametime" => &mut c.show_frametime,
        "show_lows" => &mut c.show_lows,
        "show_graph" => &mut c.show_graph,
        "show_gpu_temp" => &mut c.show_gpu_temp,
        "show_gpu_load" => &mut c.show_gpu_load,
        "show_gpu_clock" => &mut c.show_gpu_clock,
        "show_gpu_mem_clock" => &mut c.show_gpu_mem_clock,
        "show_gpu_power" => &mut c.show_gpu_power,
        "show_gpu_vram" => &mut c.show_gpu_vram,
        "show_gpu_fan" => &mut c.show_gpu_fan,
        "show_cpu_temp" => &mut c.show_cpu_temp,
        "show_cpu_load" => &mut c.show_cpu_load,
        "show_cpu_clock" => &mut c.show_cpu_clock,
        "show_cpu_power" => &mut c.show_cpu_power,
        "show_ram" => &mut c.show_ram,
        "show_scheduler" => &mut c.show_scheduler,
        "show_resolution" => &mut c.show_resolution,
        "show_clock" => &mut c.show_clock,
        "show_bench_toast" => &mut c.show_bench_toast,
        "hud_visible" => &mut c.hud_visible,
        _ => return false,
    };
    *slot = !*slot;
    *slot
}

// ---------------------------------------------------------------------------------------------
// Drawing helpers
// ---------------------------------------------------------------------------------------------

/// Draw `text` ellipsized to end before `max_x`. Returns the end x.
#[allow(clippy::too_many_arguments)]
fn text_fit(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    x: i32,
    baseline: i32,
    max_x: i32,
    text: &str,
    size: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) -> i32 {
    let avail = max_x - x;
    if avail <= 0 {
        return x;
    }
    let shown = layout::ellipsize(text, avail, |s| te.measure_width(s, size, scale, role));
    surf.draw_text(te, x, baseline, max_x, &shown, size, scale, role, rgb)
}

/// `text_fit` for a fixed label (header, toggle, row name): one that does not fit is noted in
/// `state.clipped`.
#[allow(clippy::too_many_arguments)]
fn label_fit(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    state: &mut AppState,
    x: i32,
    baseline: i32,
    max_x: i32,
    text: &str,
    size: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) -> i32 {
    if te.measure_width(text, size, scale, role) > max_x - x {
        state.clipped.push(text.to_string());
    }
    text_fit(surf, te, x, baseline, max_x, text, size, scale, role, rgb)
}

/// Width for a button whose label is any of `labels`: the widest one plus `pad` logical px on
/// both sides, never under `min` logical px.
fn button_w(te: &mut TextEngine, labels: &[&str], pad: f32, min: f32, scale: f32) -> i32 {
    let text = labels.iter().map(|l| te.measure_width(l, 12.0, scale, FontRole::UiRegular)).max().unwrap_or(0);
    (text + 2 * sc(pad, scale)).max(sc(min, scale))
}

/// Blend a straight-alpha RGBA8 HUD bitmap onto the BGRA surface, each texel replicated into an
/// exact `rep`x`rep` block (same nearest integer replication the layer's GPU quad does).
#[allow(clippy::too_many_arguments)]
fn blit_rgba_onto_bgra(
    surf: &mut ShmSurface,
    dst_x: i32,
    dst_y: i32,
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    rep: u32,
    clip: Rect,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let rep = rep.max(1) as i32;
    for sy in 0..src_h as i32 {
        for ry in 0..rep {
            let dy = dst_y + sy * rep + ry;
            if dy < 0 || dy >= bh || dy < clip.y || dy >= clip.y + clip.h {
                continue;
            }
            let d_row = dy as usize * bw as usize;
            let s_row = sy as usize * src_w as usize;
            for sx in 0..src_w as i32 {
                let soff = (s_row + sx as usize) * 4;
                let sa = src_rgba[soff + 3] as u32;
                if sa == 0 {
                    continue;
                }
                for rx in 0..rep {
                    let dx = dst_x + sx * rep + rx;
                    if dx < 0 || dx >= bw || dx < clip.x || dx >= clip.x + clip.w {
                        continue;
                    }
                    let doff = (d_row + dx as usize) * 4;
                    let (sr, sg, sb) = (src_rgba[soff] as u32, src_rgba[soff + 1] as u32, src_rgba[soff + 2] as u32);
                    if sa == 255 {
                        dst[doff] = sb as u8;
                        dst[doff + 1] = sg as u8;
                        dst[doff + 2] = sr as u8;
                    } else {
                        let inv = 255 - sa;
                        dst[doff] = ((sb * sa + dst[doff] as u32 * inv) / 255) as u8;
                        dst[doff + 1] = ((sg * sa + dst[doff + 1] as u32 * inv) / 255) as u8;
                        dst[doff + 2] = ((sr * sa + dst[doff + 2] as u32 * inv) / 255) as u8;
                    }
                    dst[doff + 3] = 255;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    state: &mut AppState,
    rect: Rect,
    label: &str,
    active: bool,
    accent: (u8, u8, u8),
    action: Action,
    scale: f32,
) {
    let hovered = state.hovered.as_ref() == Some(&action);
    let bg = if active {
        (16, 46, 62)
    } else if hovered {
        (34, 40, 52)
    } else {
        (22, 26, 35)
    };
    let border = if active {
        accent
    } else if hovered {
        (82, 96, 120)
    } else {
        (46, 54, 70)
    };
    let fg = if active { (245, 250, 255) } else { (208, 216, 230) };
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, sc(1.0, scale).max(1), border);
    if active {
        surf.fill_rect(rect.x, rect.y, rect.w, sc(2.0, scale).max(2), accent);
    }
    let inner = rect.w - sc(8.0, scale);
    let shown = layout::ellipsize(label, inner, |s| te.measure_width(s, 12.0, scale, FontRole::UiRegular));
    if shown != label {
        state.clipped.push(label.to_string());
    }
    let tw = te.measure_width(&shown, 12.0, scale, FontRole::UiRegular);
    let tx = rect.x + ((rect.w - tw) / 2).max(sc(4.0, scale));
    let ty = rect.y + (rect.h / 2) + sc(4.5, scale);
    surf.draw_text(te, tx, ty, rect.x + rect.w - sc(3.0, scale), &shown, 12.0, scale, FontRole::UiRegular, fg);
    state.hits.push(HitItem { rect, action });
}

#[allow(clippy::too_many_arguments)]
fn draw_toggle_row(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    state: &mut AppState,
    tok: &ModernTokens,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    on: bool,
    key: &'static str,
    scale: f32,
) {
    let rect = Rect { x, y, w, h };
    let action = Action::ToggleField(key);
    if state.hovered.as_ref() == Some(&action) {
        surf.fill_rect(x, y, w, h, (28, 34, 46));
    }
    let fg = if on { (238, 244, 252) } else { (148, 160, 180) };
    let sw = sc(32.0, scale);
    let sh = sc(16.0, scale);
    let sx = x + w - sw - sc(6.0, scale);
    let sy = y + (h - sh) / 2;
    label_fit(surf, te, state, x + sc(6.0, scale), y + (h / 2) + sc(4.5, scale), sx - sc(6.0, scale), label, 12.0, scale, FontRole::UiRegular, fg);
    draw_toggle_switch(surf, sx, sy, sw, sh, on, tok);
    state.hits.push(HitItem { rect, action });
}

const BG_MAIN: (u8, u8, u8) = (12, 15, 22);
const BG_CARD: (u8, u8, u8) = (18, 22, 31);
const BORDER: (u8, u8, u8) = (40, 48, 64);
const CYAN: (u8, u8, u8) = (0, 212, 255);
const MINT: (u8, u8, u8) = (56, 232, 152);
const AMBER: (u8, u8, u8) = (255, 196, 68);
const RED: (u8, u8, u8) = (255, 84, 104);
const TEXT_HI: (u8, u8, u8) = (244, 248, 255);
const TEXT_MUT: (u8, u8, u8) = (142, 154, 176);
const SB_TRACK: (u8, u8, u8) = (26, 31, 43);
const SB_THUMB: (u8, u8, u8) = (88, 104, 132);
const SB_THUMB_HOT: (u8, u8, u8) = (122, 140, 172);
const SB_THUMB_DRAG: (u8, u8, u8) = (156, 176, 210);
/// Capture key chips while the capture hotkeys are off.
const CHIP_DIM: (u8, u8, u8) = (64, 104, 122);

/// Full repaint. Returns the stage rect (for partial presents of preview-only changes).
fn render_ui(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, tok: &ModernTokens, scale: f32) -> Rect {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let f = layout::frame(w, h, scale);
    let b1 = sc(1.0, scale).max(1);
    state.body_rect = f.body;

    // 1. Tab body first (scrolled, may spill), then the chrome is painted over the spill.
    state.clipped.clear();
    surf.fill_rect(0, 0, w, h, BG_MAIN);
    surf.fill_rect(f.body.x, f.body.y, f.body.w, f.body.h, BG_CARD);
    state.hits.clear();
    let ti = state.tab.index();
    let mut content = render_tab_body(surf, te, state, tok, f.body, state.scroll[ti], scale);
    let clamped = layout::clamp_scroll(state.scroll[ti], content, f.body.h);
    if clamped != state.scroll[ti] {
        state.scroll[ti] = clamped;
        surf.fill_rect(0, 0, w, h, BG_MAIN);
        surf.fill_rect(f.body.x, f.body.y, f.body.w, f.body.h, BG_CARD);
        state.hits.clear();
        content = render_tab_body(surf, te, state, tok, f.body, clamped, scale);
    }
    state.content_h[ti] = content;
    // Hit boxes only where the body is visible.
    let body = f.body;
    state.hits.retain_mut(|hi| match hi.rect.intersect(body) {
        Some(r) => {
            hi.rect = r;
            true
        }
        None => false,
    });
    surf.fill_rect(0, 0, w, body.y, BG_MAIN);
    surf.fill_rect(0, body.y + body.h, w, h - body.y - body.h, BG_MAIN);
    surf.fill_rect(0, body.y, body.x, body.h, BG_MAIN);
    surf.fill_rect(body.x + body.w, body.y, w - body.x - body.w, body.h, BG_MAIN);
    surf.stroke_rect(body.x, body.y, body.w, body.h, b1, BORDER);
    state.scrollbar = layout::scrollbar(body, b1, content, state.scroll[ti], scale);
    if state.scrollbar.is_none() {
        state.sb_hover = false;
    }
    if let Some(sb) = state.scrollbar {
        // Slim at rest; under the pointer or while dragged the track shows and the thumb widens.
        let dragging = state.sb_drag.is_some();
        let hot = dragging || state.sb_hover;
        if hot {
            surf.fill_rect(sb.track.x, sb.track.y, sb.track.w, sb.track.h, SB_TRACK);
        }
        let tw = if hot { sc(8.0, scale) } else { sc(4.0, scale).max(2) };
        let color = if dragging {
            SB_THUMB_DRAG
        } else if hot {
            SB_THUMB_HOT
        } else {
            SB_THUMB
        };
        surf.fill_rect(body.x + body.w - tw - b1 * 2, sb.track.y + sb.thumb_y, tw, sb.thumb_h, color);
    }

    render_header(surf, te, state, f.hdr_h, scale);
    let stage = render_stage(surf, te, state, f.stage, scale);
    render_tab_bar(surf, te, state, &f, scale);
    stage
}

fn render_header(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, hdr_h: i32, scale: f32) {
    let w = surf.width() as i32;
    let pad = sc(layout::PAD, scale);
    let b1 = sc(1.0, scale).max(1);
    surf.fill_rect(0, 0, w, hdr_h, (15, 19, 28));
    surf.fill_rect(0, hdr_h - b1, w, b1, BORDER);
    let logo_sz = sc(20.0, scale);
    surf.draw_nfua_logo_3x3(pad, (hdr_h - logo_sz) / 2, logo_sz);
    let tx = pad + logo_sz + sc(10.0, scale);
    let title_w = surf.draw_text(te, tx, sc(28.0, scale), w, "NFUA HUD", 16.0, scale, FontRole::UiBold, TEXT_HI);

    let v_x = tx + title_w + sc(10.0, scale);
    let v_w = sc(34.0, scale);
    let v_h = sc(18.0, scale);
    let v_y = (hdr_h - v_h) / 2;
    surf.fill_rect(v_x, v_y, v_w, v_h, (14, 48, 66));
    surf.stroke_rect(v_x, v_y, v_w, v_h, b1, CYAN);
    surf.draw_text(te, v_x + sc(5.0, scale), v_y + sc(13.0, scale), v_x + v_w, "v4.1", 11.0, scale, FontRole::UiBold, CYAN);

    // Right header buttons (labels follow the configured hotkeys).
    let btn_h = sc(28.0, scale);
    let btn_y = (hdr_h - btn_h) / 2;
    let tog_lbl = match state.cfg.hotkeys.toggle.as_str() {
        "" => tr("Toggle HUD").to_string(),
        k => trf("Toggle ({0})", &[&hotkeys::display_accel(k)]),
    };
    let rec_lbl = match state.cfg.hotkeys.record.as_str() {
        "" => tr("Record").to_string(),
        k => trf("Record ({0})", &[&hotkeys::display_accel(k)]),
    };
    let reset_lbl = tr("Reset");
    // Each button is as wide as its label (EN or UK, with the bound key), never narrower than
    // the original design; the status text takes what is left.
    let (reset_w, rec_w, tog_w) = (
        button_w(te, &[reset_lbl], 10.0, 68.0, scale),
        button_w(te, &[&rec_lbl], 10.0, 124.0, scale),
        button_w(te, &[&tog_lbl], 10.0, 142.0, scale),
    );
    let gap = sc(8.0, scale);
    let r_reset = Rect { x: w - pad - reset_w, y: btn_y, w: reset_w, h: btn_h };
    let r_rec = Rect { x: r_reset.x - gap - rec_w, y: btn_y, w: rec_w, h: btn_h };
    let r_tog = Rect { x: r_rec.x - gap - tog_w, y: btn_y, w: tog_w, h: btn_h };
    draw_button(surf, te, state, r_tog, &tog_lbl, false, CYAN, Action::CmdToggleHud, scale);
    draw_button(surf, te, state, r_rec, &rec_lbl, false, (255, 76, 98), Action::CmdRecordBench, scale);
    let armed = state.reset_armed();
    draw_button(surf, te, state, r_reset, reset_lbl, armed, AMBER, Action::ResetDefaults, scale);

    // Live game / flash status.
    let st_x = v_x + v_w + sc(14.0, scale);
    let dot_sz = sc(7.0, scale);
    let online = state.live.online;
    surf.fill_rect(st_x, (hdr_h - dot_sz) / 2, dot_sz, dot_sz, if online { MINT } else { (100, 114, 138) });
    let txt = if state.flash_active() { state.status_flash.clone() } else { state.live.label.clone() };
    text_fit(
        surf,
        te,
        st_x + dot_sz + sc(7.0, scale),
        sc(27.0, scale),
        r_tog.x - sc(10.0, scale),
        &txt,
        12.0,
        scale,
        FontRole::UiRegular,
        if online { MINT } else { TEXT_MUT },
    );
}

/// The preview stage. Returns its rect.
fn render_stage(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, stage: Rect, scale: f32) -> Rect {
    let b1 = sc(1.0, scale).max(1);
    let Rect { x: stg_x, y: stg_y, w: stg_w, h: stg_h } = stage;
    surf.fill_rect(stg_x, stg_y, stg_w, stg_h, (14, 18, 26));
    let grid_step = sc(24.0, scale).max(12);
    let mut gx = stg_x + grid_step;
    while gx < stg_x + stg_w {
        surf.fill_rect(gx, stg_y, b1, stg_h, (20, 26, 38));
        gx += grid_step;
    }
    let mut gy = stg_y + grid_step;
    while gy < stg_y + stg_h {
        surf.fill_rect(stg_x, gy, stg_w, b1, (20, 26, 38));
        gy += grid_step;
    }
    surf.fill_rect(stg_x, stg_y + stg_h / 2 - sc(22.0, scale), stg_w, sc(44.0, scale), (22, 31, 46));
    surf.stroke_rect(stg_x, stg_y, stg_w, stg_h, b1, (48, 60, 82));

    // 1:1 with the game: same plan the layer makes for the running game's swapchain (or a
    // fullscreen game on this desktop), then stepped down only if the stage is too small.
    let top_bar_h = sc(24.0, scale);
    let inner = Rect { x: stg_x + b1, y: stg_y + top_bar_h, w: stg_w - b1 * 2, h: stg_h - top_bar_h - b1 };
    let mut pcfg = state.cfg.clone();
    pcfg.desktop_scale = state.desktop_pct;
    let live = state.live.primary.as_ref().filter(|p| p.sw > 0 && p.sh > 0);
    let (gw, gh) = live.map(|p| (p.sw, p.sh)).unwrap_or((state.root_w, state.root_h));
    let plan = plan_hud(&pcfg, &state.snap, gw, gh);
    let m = sc(10.0, scale);
    let (mut hs, mut rw, mut rh, mut fit) = (plan.scale, plan.w, plan.h, false);
    while (rw * hs.rep()) as i32 > inner.w - 2 * m || (rh * hs.rep()) as i32 > inner.h - 2 * m {
        let Some(smaller) = hs.step_down() else { break };
        hs = smaller;
        (rw, rh) = measure_hud_scaled(&plan.cfg, &state.snap, hs);
        fit = true;
    }
    let mut rgba = vec![0u8; (rw * rh * 4) as usize];
    render_hud_scaled(&mut rgba, hs, &state.snap, &plan.cfg);
    let (dw, dh) = ((rw * hs.rep()) as i32, (rh * hs.rep()) as i32);
    let hx = match pcfg.position {
        HudPosition::TopLeft | HudPosition::BottomLeft => inner.x + m,
        HudPosition::TopCenter | HudPosition::BottomCenter => inner.x + ((inner.w - dw) / 2).max(m),
        HudPosition::TopRight | HudPosition::BottomRight => (inner.x + inner.w - dw - m).max(inner.x + m),
    };
    let hy = match pcfg.position {
        HudPosition::TopLeft | HudPosition::TopCenter | HudPosition::TopRight => inner.y + m,
        _ => (inner.y + inner.h - dh - m).max(inner.y + m),
    };

    surf.fill_rect(stg_x + b1, stg_y + b1, stg_w - b1 * 2, top_bar_h - b1, (17, 22, 32));
    surf.fill_rect(stg_x, stg_y + top_bar_h - b1, stg_w, b1, (36, 44, 60));
    let mut scale_lbl = scale_label(hs.total_milli());
    if fit {
        scale_lbl.push_str(tr(" fit"));
    }
    if let Some(p) = live {
        scale_lbl.push_str(&format!(" · {} {}x{}", p.proc_name, p.sw, p.sh));
    }
    let info = trf(
        "LIVE 1:1 PREVIEW · {0} · {1}x{2} px ({3}) · Zoom {4}% · {5} · Opacity {6}%",
        &[&label(pcfg.preset.label()), &dw, &dh, &scale_lbl, &pcfg.zoom_pct, &label(pcfg.position.as_str()), &pcfg.opacity],
    );
    let p_btn_h = sc(19.0, scale);
    let p_btn_y = stg_y + (top_bar_h - p_btn_h) / 2;
    let (prec_lbl, ptoast_lbl) = (tr("Preview REC"), tr("Preview Toast"));
    let ptoast_w = button_w(te, &[ptoast_lbl], 8.0, 100.0, scale);
    let prec_w = button_w(te, &[prec_lbl], 8.0, 92.0, scale);
    let r_ptoast = Rect { x: stg_x + stg_w - sc(6.0, scale) - ptoast_w, y: p_btn_y, w: ptoast_w, h: p_btn_h };
    let r_prec = Rect { x: r_ptoast.x - sc(6.0, scale) - prec_w, y: p_btn_y, w: prec_w, h: p_btn_h };
    text_fit(surf, te, stg_x + sc(10.0, scale), stg_y + sc(16.0, scale), r_prec.x - sc(8.0, scale), &info, 11.0, scale, FontRole::UiRegular, TEXT_MUT);
    let (prec, ptoast) = (state.preview_rec, state.preview_toast);
    draw_button(surf, te, state, r_prec, prec_lbl, prec, (255, 68, 92), Action::TogglePreviewRec, scale);
    draw_button(surf, te, state, r_ptoast, ptoast_lbl, ptoast, MINT, Action::TogglePreviewToast, scale);

    blit_rgba_onto_bgra(surf, hx, hy, &rgba, rw, rh, hs.rep(), inner);

    if let Some(warn) = state.live.warning.clone() {
        let wh = sc(24.0, scale);
        let wy = stg_y + stg_h - wh - b1;
        surf.fill_rect(stg_x + b1, wy, stg_w - b1 * 2, wh, (120, 16, 28));
        surf.fill_rect(stg_x + b1, wy, stg_w - b1 * 2, b1, (255, 72, 92));
        text_fit(surf, te, stg_x + sc(10.0, scale), wy + sc(16.0, scale), stg_x + stg_w - sc(10.0, scale), &warn, 11.5, scale, FontRole::UiBold, (255, 236, 238));
    }
    stage
}

fn render_tab_bar(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, f: &layout::Frame, scale: f32) {
    let w = surf.width() as i32;
    let pad = sc(layout::PAD, scale);
    let spacing = sc(layout::TAB_SPACING, scale);
    for (idx, (t, lbl)) in Tab::ALL.iter().enumerate() {
        let r = Rect { x: pad + idx as i32 * (f.tab_w + spacing), y: f.tab_y, w: f.tab_w, h: f.tab_h };
        draw_button(surf, te, state, r, tr(lbl), state.tab == *t, CYAN, Action::SelectTab(*t), scale);
    }
    let lbl_x0 = pad + layout::N_TABS * (f.tab_w + spacing) + sc(8.0, scale);
    let cfg_lbl = trf("Config: {0}", &[&layout::tilde(&state.cfg_path)]);
    let shown = layout::ellipsize(&cfg_lbl, w - pad - lbl_x0, |s| te.measure_width(s, 11.0, scale, FontRole::UiRegular));
    let cw = te.measure_width(&shown, 11.0, scale, FontRole::UiRegular);
    surf.draw_text(te, (w - pad - cw).max(lbl_x0), f.tab_y + sc(19.0, scale), w - pad, &shown, 11.0, scale, FontRole::UiRegular, (106, 118, 138));
}

/// Draw the active tab into `body` scrolled by `scroll`. Returns the content height.
fn render_tab_body(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    state: &mut AppState,
    tok: &ModernTokens,
    body: Rect,
    scroll: i32,
    scale: f32,
) -> i32 {
    let vb = Rect { x: body.x, y: body.y - scroll, w: body.w, h: body.h };
    let bottom = match state.tab {
        Tab::Layout => render_tab_layout(surf, te, state, tok, vb, scale),
        Tab::Metrics => render_tab_metrics(surf, te, state, tok, vb, scale),
        Tab::LimiterBench => render_tab_limiter(surf, te, state, tok, vb, scale),
        Tab::Hotkeys => render_tab_hotkeys(surf, te, state, vb, scale),
        Tab::Capture => render_tab_capture(surf, te, state, tok, vb, scale),
    };
    bottom - vb.y
}

/// Returns the bottom y of the content (padding included).
fn render_tab_layout(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, tok: &ModernTokens, body: Rect, scale: f32) -> i32 {
    let p = sc(14.0, scale);
    let mut y = body.y + p;
    let bh = sc(28.0, scale);
    let bold = FontRole::UiBold;

    label_fit(surf, te, state, body.x + p, y + sc(12.0, scale), body.x + body.w - p, tr("PRESET LAYOUT"), 11.0, scale, bold, TEXT_MUT);
    y += sc(18.0, scale);
    let gap = sc(8.0, scale);
    let n = HudPreset::ALL.len() as i32;
    let total_w = body.w - p * 2;
    for (i, preset) in HudPreset::ALL.iter().enumerate() {
        let ii = i as i32;
        let x0 = body.x + p + (ii * (total_w + gap)) / n;
        let x1 = body.x + p + ((ii + 1) * (total_w + gap)) / n - gap;
        let r = Rect { x: x0, y, w: (x1 - x0).max(1), h: bh };
        let on = state.cfg.preset == *preset;
        draw_button(surf, te, state, r, label(preset.label()), on, CYAN, Action::SelectPreset(*preset), scale);
    }
    y += bh + sc(14.0, scale);

    let col_gap = sc(14.0, scale);
    let col1_w = sc(214.0, scale);
    let col2_w = sc(230.0, scale);
    let col3_x = body.x + p + col1_w + col_gap + col2_w + col_gap;
    // Capped, so a maximized window does not spread one row of controls across the screen.
    let col3_w = (body.x + body.w - p - col3_x).max(sc(200.0, scale)).min(sc(420.0, scale));
    let small = sc(24.0, scale);

    // Col 1: position grid, scale, refresh, zoom.
    let c1x = body.x + p;
    label_fit(surf, te, state, c1x, y + sc(12.0, scale), c1x + col1_w, tr("SCREEN POSITION"), 11.0, scale, bold, TEXT_MUT);
    let gy = y + sc(18.0, scale);
    let cell_w = (col1_w - sc(8.0, scale)) / 3;
    let cell_h = sc(30.0, scale);
    for (idx, pos) in HudPosition::ALL.iter().enumerate() {
        let r = Rect {
            x: c1x + (idx % 3) as i32 * (cell_w + sc(4.0, scale)),
            y: gy + (idx / 3) as i32 * (cell_h + sc(4.0, scale)),
            w: cell_w,
            h: cell_h,
        };
        let on = state.cfg.position == *pos;
        draw_button(surf, te, state, r, label(pos.short_label()), on, CYAN, Action::SelectPos(*pos), scale);
    }
    let sy = gy + cell_h * 2 + sc(16.0, scale);
    label_fit(surf, te, state, c1x, sy + sc(11.0, scale), c1x + col1_w, tr("SCALE & REFRESH"), 11.0, scale, bold, TEXT_MUT);
    let sby = sy + sc(16.0, scale);
    let sw = (col1_w - sc(8.0, scale)) / 3;
    for (i, (sm, lbl)) in [(ScaleMode::Auto, tr("Auto")), (ScaleMode::X1, "1x"), (ScaleMode::X2, "2x")].iter().enumerate() {
        let r = Rect { x: c1x + i as i32 * (sw + sc(4.0, scale)), y: sby, w: sw, h: small };
        let on = state.cfg.scale_mode == *sm;
        draw_button(surf, te, state, r, lbl, on, CYAN, Action::SetScale(*sm), scale);
    }
    let rby = sby + sc(28.0, scale);
    for (i, hz) in [4u8, 8, 10].into_iter().enumerate() {
        let r = Rect { x: c1x + i as i32 * (sw + sc(4.0, scale)), y: rby, w: sw, h: small };
        let on = state.cfg.refresh_hz == hz;
        draw_button(surf, te, state, r, &trf("{0} Hz", &[&hz]), on, CYAN, Action::SetRefresh(hz), scale);
    }
    let zy = rby + sc(34.0, scale);
    let ztxt = trf("LIVE ZOOM: {0}%", &[&state.cfg.zoom_pct]);
    label_fit(surf, te, state, c1x, zy + sc(11.0, scale), c1x + col1_w, &ztxt, 11.0, scale, bold, TEXT_HI);
    let zby = zy + sc(16.0, scale);
    let zw = (col1_w - sc(8.0, scale)) / 3;
    let zbtns = [("\u{2212}", Action::ZoomOut), ("+", Action::ZoomIn), (tr("Reset"), Action::ZoomReset)];
    for (i, (lbl, a)) in zbtns.into_iter().enumerate() {
        let r = Rect { x: c1x + i as i32 * (zw + sc(4.0, scale)), y: zby, w: zw, h: small };
        draw_button(surf, te, state, r, lbl, false, CYAN, a, scale);
    }
    let col1_bottom = zby + small;

    // Col 2: themes.
    let c2x = c1x + col1_w + col_gap;
    label_fit(surf, te, state, c2x, y + sc(12.0, scale), c2x + col2_w, tr("COLOR THEME"), 11.0, scale, bold, TEXT_MUT);
    let mut ty = y + sc(18.0, scale);
    let th_h = sc(28.0, scale);
    for theme in HudTheme::ALL {
        let pal = theme.palette(90);
        let acc = (pal.rail[0], pal.rail[1], pal.rail[2]);
        let r = Rect { x: c2x, y: ty, w: col2_w, h: th_h };
        let on = state.cfg.theme == theme;
        draw_button(surf, te, state, r, label(theme.label()), on, acc, Action::SelectTheme(theme), scale);
        let sw_sz = sc(10.0, scale);
        let sw_y = r.y + (r.h - sw_sz) / 2;
        if theme == HudTheme::ClassicMulti {
            // Four squares in the classic label colours (GPU, CPU, VRAM, RAM), 90° corners.
            let q = (sw_sz / 2).max(1);
            for (k, c) in [pal.gpu, pal.cpu, pal.sys, pal.ram].into_iter().enumerate() {
                let (qx, qy) = (r.x + sc(8.0, scale) + (k as i32 % 2) * q, sw_y + (k as i32 / 2) * q);
                surf.fill_rect(qx, qy, q, q, (c[0], c[1], c[2]));
            }
        } else {
            surf.fill_rect(r.x + sc(8.0, scale), sw_y, sw_sz, sw_sz, acc);
        }
        ty += th_h + sc(5.0, scale);
    }

    // Col 3: opacity, graph, card chrome.
    let otxt = trf("BACKGROUND OPACITY: {0}%", &[&state.cfg.opacity]);
    label_fit(surf, te, state, col3_x, y + sc(12.0, scale), col3_x + col3_w, &otxt, 11.0, scale, bold, TEXT_HI);
    let oy = y + sc(18.0, scale);
    let ops = [0u8, 35, 60, 82, 100];
    let ow = (col3_w - sc(24.0, scale)) / (ops.len() as i32 + 2);
    draw_button(surf, te, state, Rect { x: col3_x, y: oy, w: ow, h: small }, "-5", false, CYAN, Action::StepOpacity(-5), scale);
    for (i, &val) in ops.iter().enumerate() {
        let r = Rect { x: col3_x + (i as i32 + 1) * (ow + sc(4.0, scale)), y: oy, w: ow, h: small };
        let on = state.cfg.opacity == val;
        draw_button(surf, te, state, r, &format!("{val}%"), on, CYAN, Action::SetOpacity(val), scale);
    }
    let r_op = Rect { x: col3_x + (ops.len() as i32 + 1) * (ow + sc(4.0, scale)), y: oy, w: ow, h: small };
    draw_button(surf, te, state, r_op, "+5", false, CYAN, Action::StepOpacity(5), scale);

    let gmy = oy + sc(34.0, scale);
    label_fit(surf, te, state, col3_x, gmy + sc(11.0, scale), col3_x + col3_w, tr("FRAMETIME GRAPH"), 11.0, scale, bold, TEXT_MUT);
    let gby = gmy + sc(16.0, scale);
    let bw5 = (col3_w - sc(16.0, scale)) / 5;
    let g = (state.cfg.graph_mode, state.cfg.graph_scale);
    let gbtns: [(&str, bool, Action); 5] = [
        (tr("Line"), g.0 == GraphMode::Sparkline, Action::SetGraphMode(GraphMode::Sparkline)),
        (tr("Bars"), g.0 == GraphMode::Bar, Action::SetGraphMode(GraphMode::Bar)),
        (tr("Auto"), g.1 == GraphScale::Auto, Action::SetGraphScale(GraphScale::Auto)),
        (tr("16ms"), g.1 == GraphScale::Ms16, Action::SetGraphScale(GraphScale::Ms16)),
        (tr("33ms"), g.1 == GraphScale::Ms33, Action::SetGraphScale(GraphScale::Ms33)),
    ];
    for (i, (lbl, on, a)) in gbtns.into_iter().enumerate() {
        let r = Rect { x: col3_x + i as i32 * (bw5 + sc(4.0, scale)), y: gby, w: bw5, h: small };
        draw_button(surf, te, state, r, lbl, on, CYAN, a, scale);
    }
    // HUD text: 8-bit anti-aliased (Smooth) or the classic 1-bit hard pixels (Sharp).
    let txy = gby + small + sc(10.0, scale);
    label_fit(surf, te, state, col3_x, txy + sc(11.0, scale), col3_x + col3_w, tr("HUD TEXT"), 11.0, scale, bold, TEXT_MUT);
    let tby = txy + sc(16.0, scale);
    let bw2 = (col3_w - sc(4.0, scale)) / 2;
    for (i, (lbl, smooth)) in [(tr("Smooth"), true), (tr("Sharp"), false)].into_iter().enumerate() {
        let r = Rect { x: col3_x + i as i32 * (bw2 + sc(4.0, scale)), y: tby, w: bw2, h: small };
        draw_button(surf, te, state, r, lbl, state.cfg.text_smooth == smooth, CYAN, Action::SetTextSmooth(smooth), scale);
    }
    let mut cy = tby + sc(32.0, scale);
    let row_h = sc(24.0, scale);
    let rows = [
        (tr("Left Neon Accent Rail"), state.cfg.show_rail, "show_rail"),
        (tr("1px Crisp Card Border"), state.cfg.show_border, "show_border"),
        (tr("NFUA 3x3 Corner Logo"), state.cfg.show_brand, "show_brand"),
    ];
    for (lbl, on, key) in rows {
        draw_toggle_row(surf, te, state, tok, col3_x, cy, col3_w, row_h, lbl, on, key, scale);
        cy += row_h + sc(2.0, scale);
    }
    col1_bottom.max(ty).max(cy) + p
}

/// (title, accent, [(label, on, config key)]) for one Metrics tab column.
type MetricColumn<'a> = (&'a str, (u8, u8, u8), &'a [(&'a str, bool, &'static str)]);

fn render_tab_metrics(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, tok: &ModernTokens, body: Rect, scale: f32) -> i32 {
    let p = sc(12.0, scale);
    let gap = sc(12.0, scale);
    // Capped: a toggle switch stays next to its label in a maximized window.
    let col_w = ((body.w - p * 2 - gap * 3) / 4).min(sc(320.0, scale));
    let row_h = sc(27.0, scale);
    let b1 = sc(1.0, scale).max(1);
    let cfg = state.cfg.clone();
    let cols: [MetricColumn; 4] = [
        (tr("PERFORMANCE"), (68, 242, 162), &[
            (tr("FPS Counter"), cfg.show_fps, "show_fps"),
            (tr("Frametime (ms)"), cfg.show_frametime, "show_frametime"),
            (tr("1% & 0.1% Lows"), cfg.show_lows, "show_lows"),
            (tr("Frametime Graph"), cfg.show_graph, "show_graph"),
        ]),
        ("GPU (NVML)", CYAN, &[
            (tr("GPU Temp (°C)"), cfg.show_gpu_temp, "show_gpu_temp"),
            (tr("GPU Load (%)"), cfg.show_gpu_load, "show_gpu_load"),
            (tr("GPU Core Clock"), cfg.show_gpu_clock, "show_gpu_clock"),
            (tr("GPU Mem Clock"), cfg.show_gpu_mem_clock, "show_gpu_mem_clock"),
            (tr("GPU Power (W)"), cfg.show_gpu_power, "show_gpu_power"),
            (tr("GPU VRAM (GB)"), cfg.show_gpu_vram, "show_gpu_vram"),
            (tr("GPU Fan (%)"), cfg.show_gpu_fan, "show_gpu_fan"),
        ]),
        (tr("CPU & RAM"), (168, 130, 255), &[
            (tr("CPU Temp (°C)"), cfg.show_cpu_temp, "show_cpu_temp"),
            (tr("CPU Load (%)"), cfg.show_cpu_load, "show_cpu_load"),
            (tr("CPU Clock (MHz)"), cfg.show_cpu_clock, "show_cpu_clock"),
            (tr("CPU Power (W)"), cfg.show_cpu_power, "show_cpu_power"),
            (tr("System RAM"), cfg.show_ram, "show_ram"),
        ]),
        (tr("SYSTEM & EXTRAS"), (120, 186, 255), &[
            (tr("Active Scheduler"), cfg.show_scheduler, "show_scheduler"),
            (tr("Resolution"), cfg.show_resolution, "show_resolution"),
            (tr("Local Clock"), cfg.show_clock, "show_clock"),
            (tr("Bench Toast"), cfg.show_bench_toast, "show_bench_toast"),
            (tr("Show HUD at Launch"), cfg.hud_visible, "hud_visible"),
        ]),
    ];
    let max_rows = cols.iter().map(|c| c.2.len()).max().unwrap_or(0) as i32;
    let ch = sc(26.0, scale) + max_rows * (row_h + sc(2.0, scale)) + sc(6.0, scale);
    let cy = body.y + p;
    for (ci, (title, accent, items)) in cols.iter().enumerate() {
        let cx = body.x + p + ci as i32 * (col_w + gap);
        surf.fill_rect(cx, cy, col_w, ch, (15, 19, 27));
        surf.stroke_rect(cx, cy, col_w, ch, b1, (36, 44, 60));
        surf.fill_rect(cx, cy, col_w, sc(2.0, scale).max(2), *accent);
        label_fit(surf, te, state, cx + sc(8.0, scale), cy + sc(18.0, scale), cx + col_w - sc(6.0, scale), title, 11.0, scale, FontRole::UiBold, *accent);
        let mut ry = cy + sc(26.0, scale);
        for &(lbl, on, key) in *items {
            draw_toggle_row(surf, te, state, tok, cx + sc(4.0, scale), ry, col_w - sc(8.0, scale), row_h, lbl, on, key, scale);
            ry += row_h + sc(2.0, scale);
        }
    }
    cy + ch + p
}

fn render_tab_limiter(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, tok: &ModernTokens, body: Rect, scale: f32) -> i32 {
    let p = sc(16.0, scale);
    let mut y = body.y + p;
    let bh = sc(28.0, scale);
    let small = sc(24.0, scale);
    let right = body.x + body.w - p;
    let bold = FontRole::UiBold;

    let lim_str = if state.cfg.fps_limit == 0 {
        tr("DRIFT-FREE VULKAN FPS LIMITER: UNLIMITED").to_string()
    } else {
        let ms = format!("{:.2}", 1000.0 / state.cfg.fps_limit as f32);
        let ms = if nfua_common_rs::i18n::current_locale() == "uk" { ms.replace('.', ",") } else { ms };
        trf("DRIFT-FREE VULKAN FPS LIMITER: {0} FPS ({1} ms target)", &[&state.cfg.fps_limit, &ms])
    };
    label_fit(surf, te, state, body.x + p, y + sc(12.0, scale), right, &lim_str, 12.0, scale, bold, TEXT_HI);
    y += sc(20.0, scale);
    let presets = [0u32, 60, 120, 141, 144, 156, 160, 240, 300];
    let gap = sc(6.0, scale);
    let bw = (body.w - p * 2 - gap * (presets.len() as i32 - 1)) / presets.len() as i32;
    for (i, &val) in presets.iter().enumerate() {
        let lbl = if val == 0 { tr("Off").to_string() } else { val.to_string() };
        let r = Rect { x: body.x + p + i as i32 * (bw + gap), y, w: bw, h: bh };
        let on = state.cfg.fps_limit == val;
        draw_button(surf, te, state, r, &lbl, on, CYAN, Action::SetFpsLimit(val), scale);
    }
    y += bh + sc(8.0, scale);
    let step_w = sc(70.0, scale);
    for (i, (lbl, d)) in [("-10 FPS", -10), ("-1 FPS", -1), ("+1 FPS", 1), ("+10 FPS", 10)].iter().enumerate() {
        let r = Rect { x: body.x + p + i as i32 * (step_w + gap), y, w: step_w, h: small };
        draw_button(surf, te, state, r, lbl, false, CYAN, Action::StepFpsLimit(*d), scale);
    }

    // VSync override: own row so all five modes stay readable at every width.
    y += small + sc(16.0, scale);
    let vs_lbl = match state.live.primary.as_ref().map(|p| p.vsync_active.as_str()) {
        Some(a) if !a.is_empty() && a != "-" => trf("VSYNC OVERRIDE (game now: {0})", &[&a]),
        _ => tr("VSYNC OVERRIDE").to_string(),
    };
    label_fit(surf, te, state, body.x + p, y + sc(12.0, scale), right, &vs_lbl, 11.0, scale, bold, TEXT_MUT);
    y += sc(18.0, scale);
    let vs_n = VsyncMode::ALL.len() as i32;
    let vs_w = ((body.w - p * 2 - gap * (vs_n - 1)) / vs_n).min(sc(110.0, scale));
    for (i, m) in VsyncMode::ALL.iter().enumerate() {
        let r = Rect { x: body.x + p + i as i32 * (vs_w + gap), y, w: vs_w, h: small };
        let on = state.cfg.vsync == *m;
        draw_button(surf, te, state, r, label(m.label()), on, AMBER, Action::SetVsync(*m), scale);
    }

    y += small + sc(24.0, scale);
    surf.fill_rect(body.x + p, y - sc(10.0, scale), body.w - p * 2, sc(1.0, scale).max(1), BORDER);
    let rec_key = match state.cfg.hotkeys.record.as_str() {
        "" => String::new(),
        k => format!(" ({})", hotkeys::display_accel(k)),
    };
    let btxt = trf("BENCHMARK RECORDER{0} · DEFAULT DURATION: {1}s", &[&rec_key, &state.cfg.bench_duration_s]);
    label_fit(surf, te, state, body.x + p, y + sc(8.0, scale), right, &btxt, 12.0, scale, bold, TEXT_HI);
    y += sc(18.0, scale);
    let durs = [15u32, 20, 30, 60, 120, 300];
    let dw = ((body.w - p * 2 - gap * 5) / 6).min(sc(78.0, scale));
    for (i, &d) in durs.iter().enumerate() {
        let r = Rect { x: body.x + p + i as i32 * (dw + gap), y, w: dw, h: bh };
        let on = state.cfg.bench_duration_s == d;
        draw_button(surf, te, state, r, &trf("{0}s", &[&d]), on, MINT, Action::SetBenchDur(d), scale);
    }
    y += bh + sc(12.0, scale);
    let toast_on = state.cfg.show_bench_toast;
    let tw = (body.w - p * 2).min(sc(420.0, scale));
    draw_toggle_row(surf, te, state, tok, body.x + p, y, tw, sc(28.0, scale), tr("Flash Post-Benchmark Summary Toast on HUD (8s)"), toast_on, "show_bench_toast", scale);
    y += sc(46.0, scale);
    let out_dir = if state.cfg.bench_out_dir.is_empty() {
        layout::tilde(&default_logs_dir())
    } else {
        layout::tilde(Path::new(&state.cfg.bench_out_dir))
    };
    text_fit(surf, te, body.x + p, y, right, &trf("Logs: {0}", &[&out_dir]), 11.5, scale, FontRole::UiRegular, TEXT_MUT);
    y += sc(18.0, scale);
    label_fit(surf, te, state, body.x + p, y, right, tr("Steam Launch Option: DISABLE_MANGOHUD=1 NFUA_HUD=1 %command%"), 11.5, scale, FontRole::UiRegular, TEXT_MUT);
    y + sc(8.0, scale) + p
}

fn render_tab_capture(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, tok: &ModernTokens, body: Rect, scale: f32) -> i32 {
    let p = sc(16.0, scale);
    let mut y = body.y + p;
    let bh = sc(28.0, scale);
    let gap = sc(6.0, scale);
    let right = body.x + body.w - p;
    let bold = FontRole::UiBold;
    let reg = FontRole::UiRegular;
    let row = |surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, y: i32, t: &str| {
        label_fit(surf, te, state, body.x + p, y + sc(12.0, scale), right, t, 11.0, scale, FontRole::UiBold, TEXT_MUT);
    };

    label_fit(surf, te, state, body.x + p, y + sc(12.0, scale), right, tr("IN-GAME CAPTURE · GPU VIDEO ENGINE THROUGH VULKAN"), 12.0, scale, bold, TEXT_HI);
    y += sc(22.0, scale);
    let cmds: [(&str, &'static str); 4] = [(tr("Open Bar"), "menu"), (tr("Save Replay"), "save"), (tr("Screenshot"), "shot"), (tr("Status"), "status")];
    let cw = button_w(te, &cmds.map(|c| c.0), 10.0, 110.0, scale);
    for (i, (l, c)) in cmds.iter().enumerate() {
        let r = Rect { x: body.x + p + i as i32 * (cw + gap), y, w: cw, h: bh };
        draw_button(surf, te, state, r, l, false, CYAN, Action::CapCmd(c), scale);
    }
    y += bh + sc(16.0, scale);

    // Choice buttons share one width: the widest of all their labels (EN or UK).
    let codec_lbls: Vec<&str> = CodecPref::ALL.iter().map(|c| label(c.label())).collect();
    let fps_lbls: Vec<String> = capture_config::FPS_CHOICES.iter().map(|f| trf("{0} fps", &[f])).collect();
    let bitrates = [0u32, 10, 20, 40, 60, 100];
    let rate_lbls: Vec<String> = bitrates.iter().map(|b| if *b == 0 { tr("Auto").to_string() } else { trf("{0} Mbps", &[b]) }).collect();
    let replay_lbls: Vec<String> = capture_config::REPLAY_CHOICES
        .iter()
        .map(|r_s| if *r_s >= 60 { trf("{0} min", &[&(r_s / 60)]) } else { trf("{0} s", &[r_s]) })
        .collect();
    let all: Vec<&str> = codec_lbls
        .iter()
        .copied()
        .chain(fps_lbls.iter().map(String::as_str))
        .chain(rate_lbls.iter().map(String::as_str))
        .chain(replay_lbls.iter().map(String::as_str))
        .chain(["MKV", "MP4"])
        .collect();
    let bw = button_w(te, &all, 10.0, 92.0, scale);

    row(surf, te, state, y, tr("CODEC"));
    y += sc(18.0, scale);
    for (i, c) in CodecPref::ALL.iter().enumerate() {
        let r = Rect { x: body.x + p + i as i32 * (bw + gap), y, w: bw, h: bh };
        draw_button(surf, te, state, r, codec_lbls[i], state.cap.codec == *c, CYAN, Action::SetCodec(*c), scale);
    }
    y += bh + sc(12.0, scale);

    row(surf, te, state, y, tr("FRAME RATE"));
    y += sc(18.0, scale);
    for (i, f) in capture_config::FPS_CHOICES.iter().enumerate() {
        let r = Rect { x: body.x + p + i as i32 * (bw + gap), y, w: bw, h: bh };
        draw_button(surf, te, state, r, &fps_lbls[i], state.cap.fps == *f, CYAN, Action::SetCapFps(*f), scale);
    }
    y += bh + sc(12.0, scale);

    row(surf, te, state, y, tr("BITRATE"));
    y += sc(18.0, scale);
    for (i, b) in bitrates.iter().enumerate() {
        let r = Rect { x: body.x + p + i as i32 * (bw + gap), y, w: bw, h: bh };
        draw_button(surf, te, state, r, &rate_lbls[i], state.cap.bitrate_mbps == *b, AMBER, Action::SetBitrate(*b), scale);
    }
    y += bh + sc(12.0, scale);

    let est_bps = if state.cap.bitrate_mbps > 0 { state.cap.bitrate_mbps as u64 * 1_000_000 } else { 40_000_000 };
    row(surf, te, state, y, &trf("INSTANT REPLAY LENGTH · about {0} MB of RAM", &[&state.cap.replay_ram_mb(est_bps)]));
    y += sc(18.0, scale);
    for (i, r_s) in capture_config::REPLAY_CHOICES.iter().enumerate() {
        let r = Rect { x: body.x + p + i as i32 * (bw + gap), y, w: bw, h: bh };
        draw_button(surf, te, state, r, &replay_lbls[i], state.cap.replay_secs == *r_s, MINT, Action::SetReplaySecs(*r_s), scale);
    }
    y += bh + sc(12.0, scale);

    row(surf, te, state, y, tr("RECORDING FILE"));
    y += sc(18.0, scale);
    let mkv = state.cap.record_container == CapContainer::Mkv;
    draw_button(surf, te, state, Rect { x: body.x + p, y, w: bw, h: bh }, "MKV", mkv, CYAN, Action::SetContainerMp4(false), scale);
    draw_button(surf, te, state, Rect { x: body.x + p + bw + gap, y, w: bw, h: bh }, "MP4", !mkv, CYAN, Action::SetContainerMp4(true), scale);
    y += bh + sc(14.0, scale);

    let toggles = [
        (tr("Record game and desktop sound"), "audio", state.cap.audio),
        (tr("Record the microphone on its own track"), "mic", state.cap.mic),
        (tr("Start Instant Replay when a game starts"), "replay_auto", state.cap.replay_auto),
        (tr("Full-range colour (editors that expect it)"), "full_range", state.cap.full_range),
    ];
    let hk_lbl = tr("Capture hotkeys (takes Alt+Z over from the desktop overlay)");
    // Wide enough for the longest toggle text plus the switch (see `draw_cap_toggle`).
    let longest = toggles
        .iter()
        .map(|t| t.0)
        .chain([hk_lbl])
        .map(|l| te.measure_width(l, 12.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let tw = (longest + sc(CAP_TOGGLE_CHROME, scale)).max(sc(460.0, scale)).min(body.w - p * 2);
    let th = sc(28.0, scale);
    for (label, field, on) in toggles {
        draw_cap_toggle(surf, te, state, tok, body.x + p, y, tw, th, label, on, field, scale);
        y += th + sc(8.0, scale);
    }
    y += sc(6.0, scale);
    let clips = layout::tilde(&state.cap.clips_dir(&capture_config::home_dir()));
    let (change_lbl, default_lbl, open_lbl) = (tr("Change…"), tr("Default"), tr("Open Folder"));
    let open_h = sc(24.0, scale);
    // [Change…] [Default] (only for a custom folder) [Open Folder], right-aligned.
    let mut btns: Vec<(&str, Action, (u8, u8, u8))> = vec![(change_lbl, Action::PickClipsDir, AMBER)];
    if !state.cap.clips_dir.is_empty() {
        btns.push((default_lbl, Action::DefaultClipsDir, CYAN));
    }
    btns.push((open_lbl, Action::OpenClips, CYAN));
    let widths: Vec<i32> = btns.iter().map(|b| button_w(te, &[b.0], 10.0, if b.1 == Action::OpenClips { 120.0 } else { 92.0 }, scale)).collect();
    let row_w = widths.iter().sum::<i32>() + gap * (btns.len() as i32 - 1);
    // Same baseline as the buttons' own labels.
    text_fit(surf, te, body.x + p, y + open_h / 2 + sc(4.5, scale), right - row_w - sc(10.0, scale), &trf("Clips: {0}", &[&clips]), 11.5, scale, reg, TEXT_MUT);
    let mut bx = right - row_w;
    for ((lbl, act, acc), bw) in btns.into_iter().zip(widths) {
        draw_button(surf, te, state, Rect { x: bx, y, w: bw, h: open_h }, lbl, false, acc, act, scale);
        bx += bw + gap;
    }
    y += sc(34.0, scale);
    surf.fill_rect(body.x + p, y, body.w - p * 2, sc(1.0, scale).max(1), BORDER);
    y += sc(12.0, scale);

    // Capture hotkeys (opt-in: Alt+Z belongs to the desktop overlay until switched on here).
    draw_cap_toggle(surf, te, state, tok, body.x + p, y, tw, th, hk_lbl, state.cap.hotkeys_enabled, "hotkeys_enabled", scale);
    y += th + sc(10.0, scale);
    let row_h = sc(30.0, scale);
    let w = BindRowWidths::measure(te, CapKey::ALL.iter().map(|k| label(k.label())), 190.0, 160.0, scale);
    for k in CapKey::ALL {
        let accel = k.get(&state.cap).to_string();
        let capturing = state.capture == Some(BindTarget::Cap(k));
        let x = body.x + p;
        label_fit(surf, te, state, x, y + row_h / 2 + sc(4.5, scale), x + w.label, label(k.label()), 12.0, scale, bold, if state.cap.hotkeys_enabled { TEXT_HI } else { TEXT_MUT });
        let chip = Rect { x: x + w.label + gap, y: y + sc(3.0, scale), w: w.chip, h: row_h - sc(6.0, scale) };
        let (fg, txt) = if capturing {
            (AMBER, tr("Press keys… (Esc cancels)").to_string())
        } else if accel.is_empty() {
            (TEXT_MUT, tr("Unbound").to_string())
        } else if !state.cap.hotkeys_enabled {
            // Kept and editable, but not active until the capture hotkeys are switched on.
            (CHIP_DIM, hotkeys::display_accel(&accel))
        } else {
            (CYAN, hotkeys::display_accel(&accel))
        };
        surf.fill_rect(chip.x, chip.y, chip.w, chip.h, (14, 22, 32));
        surf.stroke_rect(chip.x, chip.y, chip.w, chip.h, sc(1.0, scale).max(1), fg);
        text_fit(surf, te, chip.x + sc(8.0, scale), chip.y + chip.h / 2 + sc(4.5, scale), chip.x + chip.w - sc(4.0, scale), &txt, 12.0, scale, bold, fg);
        let rb = Rect { x: chip.x + chip.w + gap, y: chip.y, w: w.rebind, h: chip.h };
        draw_button(surf, te, state, rb, if capturing { tr("Waiting…") } else { tr("Rebind") }, capturing, AMBER, Action::StartCapRebind(k), scale);
        let cb = Rect { x: rb.x + rb.w + gap / 2, y: chip.y, w: w.clear, h: chip.h };
        draw_button(surf, te, state, cb, tr("Clear"), false, RED, Action::ClearCapBind(k), scale);
        y += row_h + sc(4.0, scale);
    }
    if !state.cap_status.is_empty() {
        let st = state.cap_status.clone();
        y += sc(6.0, scale);
        text_fit(surf, te, body.x + p, y + sc(12.0, scale), right, &st, 11.5, scale, reg, TEXT_MUT);
        y += sc(18.0, scale);
    }
    y + sc(8.0, scale) + p
}

/// Logical px a capture toggle needs around its text: left pad, the switch and its margins.
const CAP_TOGGLE_CHROME: f32 = 10.0 + 8.0 + 34.0 + 8.0 + 4.0;

/// Column widths (physical px) of a hotkey row: name, key chip, "Rebind" and "Clear". Each is
/// as wide as its widest text in the active language, never under the design width.
#[derive(Clone, Copy, Debug)]
struct BindRowWidths {
    label: i32,
    chip: i32,
    rebind: i32,
    clear: i32,
}

impl BindRowWidths {
    fn measure<'a>(te: &mut TextEngine, names: impl Iterator<Item = &'a str>, label_min: f32, chip_min: f32, scale: f32) -> Self {
        let bold = |te: &mut TextEngine, s: &str| te.measure_width(s, 12.0, scale, FontRole::UiBold);
        let names_w = names.map(|n| bold(te, n)).max().unwrap_or(0);
        let wait_w = bold(te, tr("Press keys… (Esc cancels)")).max(bold(te, tr("Unbound")));
        Self {
            label: (names_w + sc(8.0, scale)).max(sc(label_min, scale)),
            // Text starts 8 px in and must end 4 px before the edge.
            chip: (wait_w + sc(12.0, scale)).max(sc(chip_min, scale)),
            rebind: button_w(te, &[tr("Waiting…"), tr("Rebind")], 10.0, 84.0, scale),
            clear: button_w(te, &[tr("Clear")], 10.0, 70.0, scale),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cap_toggle(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, tok: &ModernTokens, x: i32, y: i32, w: i32, h: i32, label: &str, on: bool, field: &'static str, scale: f32) {
    let _ = tok;
    let r = Rect { x, y, w, h };
    let hovered = state.hovered.as_ref() == Some(&Action::ToggleCap(field));
    surf.fill_rect(r.x, r.y, r.w, r.h, if hovered { (30, 36, 48) } else { (18, 22, 30) });
    surf.stroke_rect(r.x, r.y, r.w, r.h, sc(1.0, scale).max(1), if on { CYAN } else { BORDER });
    let bw = sc(34.0, scale);
    let bx = r.x + r.w - bw - sc(8.0, scale);
    let by = r.y + (r.h - sc(16.0, scale)) / 2;
    surf.fill_rect(bx, by, bw, sc(16.0, scale), if on { (0, 120, 150) } else { (40, 46, 58) });
    let knob = sc(12.0, scale);
    let kx = if on { bx + bw - knob - sc(2.0, scale) } else { bx + sc(2.0, scale) };
    surf.fill_rect(kx, by + sc(2.0, scale), knob, knob, if on { TEXT_HI } else { TEXT_MUT });
    label_fit(surf, te, state, r.x + sc(10.0, scale), r.y + r.h / 2 + sc(4.5, scale), bx - sc(8.0, scale), label, 12.0, scale, FontRole::UiRegular, TEXT_HI);
    state.hits.push(HitItem { rect: r, action: Action::ToggleCap(field) });
}

/// Why a capture daemon request got no reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapAskError {
    NotRunning,
    NoAnswer,
}

impl CapAskError {
    fn text(self) -> &'static str {
        match self {
            CapAskError::NotRunning => tr("Capture daemon is not running"),
            CapAskError::NoAnswer => tr("Capture daemon did not answer"),
        }
    }
}

/// One request to the capture daemon (2 s timeout). Runs on a worker thread, never on the UI
/// thread, so a hung daemon cannot freeze the window.
fn capture_ask(cmd: &str) -> Result<String, CapAskError> {
    use nfua_capture_proto::{msg::Msg, sock};
    let name = sock::abstract_name(unsafe { libc::geteuid() });
    let Ok(s) = sock::connect(&name, false) else { return Err(CapAskError::NotRunning) };
    let tv = libc::timeval { tv_sec: 2, tv_usec: 0 };
    unsafe {
        libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVTIMEO, &tv as *const _ as *const libc::c_void, std::mem::size_of::<libc::timeval>() as libc::socklen_t);
    }
    if sock::send_msg(&s, &Msg::Command(cmd.into()), &[]).is_err() {
        return Err(CapAskError::NoAnswer);
    }
    match sock::recv_msg(&s) {
        Ok(Some((Msg::Reply(r), _))) => Ok(r.trim_start_matches("OK ").trim_start_matches("ERR ").chars().take(160).collect()),
        _ => Err(CapAskError::NoAnswer),
    }
}

type CapReply = (&'static str, Result<String, CapAskError>);

/// Capture daemon requests on short-lived worker threads; each reply wakes the event loop
/// through a socket pair. At most one `reload` is in flight: clicks during it fold into one more.
struct CapAsker {
    tx: mpsc::Sender<CapReply>,
    rx: mpsc::Receiver<CapReply>,
    wake_tx: Option<UnixStream>,
    wake_rx: Option<UnixStream>,
    reload_inflight: bool,
    reload_again: bool,
}

impl CapAsker {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let (wake_rx, wake_tx) = match UnixStream::pair() {
            Ok((a, b)) if a.set_nonblocking(true).is_ok() && b.set_nonblocking(true).is_ok() => (Some(a), Some(b)),
            _ => (None, None),
        };
        Self { tx, rx, wake_tx, wake_rx, reload_inflight: false, reload_again: false }
    }

    fn wake_fd(&self) -> Option<i32> {
        self.wake_rx.as_ref().map(|s| s.as_raw_fd())
    }

    /// Another writer for the wake socket (the folder dialog worker).
    fn waker(&self) -> Option<UnixStream> {
        self.wake_tx.as_ref().and_then(|w| w.try_clone().ok())
    }

    fn send(&mut self, cmd: &'static str) {
        if cmd == "reload" {
            if self.reload_inflight {
                self.reload_again = true;
                return;
            }
            self.reload_inflight = true;
        }
        let tx = self.tx.clone();
        let wake = self.wake_tx.as_ref().and_then(|w| w.try_clone().ok());
        let spawned = std::thread::Builder::new().name("nfua-cap-ask".into()).spawn(move || {
            let r = capture_ask(cmd);
            let _ = tx.send((cmd, r));
            if let Some(mut w) = wake {
                let _ = w.write(&[1]);
            }
        });
        if spawned.is_err() {
            let _ = self.tx.send((cmd, Err(CapAskError::NoAnswer)));
        }
    }

    /// Replies that arrived (drains the wake socket too).
    fn replies(&mut self) -> Vec<CapReply> {
        if let Some(r) = self.wake_rx.as_mut() {
            let mut buf = [0u8; 64];
            while matches!(r.read(&mut buf), Ok(n) if n > 0) {}
        }
        let out: Vec<CapReply> = self.rx.try_iter().collect();
        if out.iter().any(|(c, _)| *c == "reload") {
            self.reload_inflight = false;
            if std::mem::take(&mut self.reload_again) {
                self.send("reload");
            }
        }
        out
    }
}

/// Status text for a capture daemon reply.
fn apply_cap_reply(state: &mut AppState, (cmd, r): CapReply) {
    if cmd == "reload" {
        let live = matches!(&r, Ok(t) if t.starts_with("reloaded"));
        state.cap_status = if live { tr("Capture daemon updated live").into() } else { tr("Saved (applies when the capture daemon starts)").into() };
    } else {
        state.flash(r.unwrap_or_else(|e| e.text().to_string()));
    }
}

/// What is under the pointer: the scrollbar, a control, or nothing.
fn hover_at(state: &AppState, ptr: Option<(i32, i32)>) -> (bool, Option<Action>) {
    let Some((x, y)) = ptr else { return (false, None) };
    if state.scrollbar.is_some_and(|sb| sb.zone.contains(x, y)) {
        return (true, None);
    }
    (false, state.hits.iter().rev().find(|h| h.rect.contains(x, y)).map(|h| h.action.clone()))
}

/// Re-run the hover hit test at `ptr` against the current layout. While a press is armed only
/// its own control lights up; while the thumb is dragged no control does. Returns the cursor
/// to show when anything changed.
fn update_hover(state: &mut AppState, ptr: Option<(i32, i32)>) -> Option<CursorKind> {
    let (sb, hit) = hover_at(state, ptr);
    let hit = if state.sb_drag.is_some() {
        None
    } else if let Some(p) = &state.pressed {
        hit.filter(|h| h == p)
    } else {
        hit
    };
    if sb == state.sb_hover && hit == state.hovered {
        return None;
    }
    let kind = if hit.is_some() { CursorKind::Pointer } else { CursorKind::Arrow };
    state.sb_hover = sb;
    state.hovered = hit;
    Some(kind)
}

fn render_tab_hotkeys(surf: &mut ShmSurface, te: &mut TextEngine, state: &mut AppState, body: Rect, scale: f32) -> i32 {
    let p = sc(16.0, scale);
    let right = body.x + body.w - p;
    let mut y = body.y + p;
    let bold = FontRole::UiBold;
    let reg = FontRole::UiRegular;
    label_fit(surf, te, state, body.x + p, y + sc(12.0, scale), right, tr("GLOBAL HUD HOTKEYS · work over every game (nfua-sessiond)"), 12.0, scale, bold, TEXT_HI);
    y += sc(26.0, scale);

    let row_h = sc(32.0, scale);
    let gap = sc(8.0, scale);
    let avail = body.w - p * 2;
    // Name and chip columns: the design share of the row, widened to the longest name / "Press
    // keys…" text of the active language.
    let w = BindRowWidths::measure(te, HudAction::ALL.iter().map(|a| label(a.label())), 110.0, 120.0, scale);
    let lab_w = (avail * 22 / 100).clamp(sc(110.0, scale), sc(170.0, scale)).max(w.label + sc(10.0, scale));
    let chip_w = (avail * 26 / 100).clamp(sc(120.0, scale), sc(230.0, scale)).max(w.chip);
    let (btn_w, clr_w) = (w.rebind, w.clear);
    let conflicts = state.cfg.hotkeys.conflicts();
    for a in HudAction::ALL {
        let accel = state.cfg.hotkeys.get(a).to_string();
        let capturing = state.capture == Some(BindTarget::Hud(a));
        let x = body.x + p;
        surf.fill_rect(x, y, avail, row_h, (15, 19, 27));
        surf.stroke_rect(x, y, avail, row_h, sc(1.0, scale).max(1), (32, 40, 54));
        label_fit(surf, te, state, x + sc(10.0, scale), y + row_h / 2 + sc(4.5, scale), x + lab_w, label(a.label()), 12.0, scale, bold, TEXT_HI);
        let chip = Rect { x: x + lab_w + gap, y: y + sc(4.0, scale), w: chip_w, h: row_h - sc(8.0, scale) };
        let (chip_bg, chip_fg, chip_txt) = if capturing {
            ((58, 44, 10), AMBER, tr("Press keys… (Esc cancels)").to_string())
        } else if accel.is_empty() {
            ((22, 26, 35), TEXT_MUT, tr("Unbound").to_string())
        } else {
            ((14, 40, 54), CYAN, hotkeys::display_accel(&accel))
        };
        surf.fill_rect(chip.x, chip.y, chip.w, chip.h, chip_bg);
        surf.stroke_rect(chip.x, chip.y, chip.w, chip.h, sc(1.0, scale).max(1), chip_fg);
        text_fit(surf, te, chip.x + sc(8.0, scale), chip.y + chip.h / 2 + sc(4.5, scale), chip.x + chip.w - sc(4.0, scale), &chip_txt, 12.0, scale, bold, chip_fg);
        let rb = Rect { x: chip.x + chip.w + gap, y: chip.y, w: btn_w, h: chip.h };
        draw_button(surf, te, state, rb, if capturing { tr("Waiting…") } else { tr("Rebind") }, capturing, AMBER, Action::StartRebind(a), scale);
        let cb = Rect { x: rb.x + rb.w + gap / 2, y: chip.y, w: clr_w, h: chip.h };
        draw_button(surf, te, state, cb, tr("Clear"), false, RED, Action::ClearBind(a), scale);
        // Conflict text (HUD vs HUD first, then other session keys).
        let warn = conflicts
            .iter()
            .find_map(|&(x1, x2)| {
                if x1 == a {
                    Some(trf("Same key as {0}", &[&label(x2.label())]))
                } else if x2 == a {
                    Some(trf("Same key as {0}", &[&label(x1.label())]))
                } else {
                    None
                }
            })
            .or_else(|| hotkeys::foreign_conflict(&state.session_keys, &accel).map(|h| trf("Also used by: {0}", &[&hotkeys::describe_entry(h)])));
        if let Some(wtxt) = warn {
            let wx = cb.x + cb.w + gap;
            text_fit(surf, te, wx, y + row_h / 2 + sc(4.5, scale), right - sc(6.0, scale), &format!("⚠ {wtxt}"), 11.5, scale, bold, RED);
        }
        y += row_h + sc(4.0, scale);
    }
    y += sc(8.0, scale);
    let reset_lbl = tr("Reset Defaults");
    let rr = Rect { x: body.x + p, y, w: button_w(te, &[reset_lbl], 10.0, 130.0, scale), h: sc(28.0, scale) };
    draw_button(surf, te, state, rr, reset_lbl, false, AMBER, Action::ResetHotkeys, scale);
    let st = if state.hotkey_status.is_empty() { tr("Bindings mirror into the session hotkey list on save") } else { state.hotkey_status.as_str() };
    let st = st.to_string();
    text_fit(surf, te, rr.x + rr.w + sc(12.0, scale), rr.y + sc(19.0, scale), right, &st, 11.5, scale, reg, TEXT_MUT);
    y += sc(28.0, scale) + sc(18.0, scale);
    let file = layout::tilde(&nfua_session_rs::config::hotkeys_file());
    text_fit(surf, te, body.x + p, y, right, &trf("Synced to {0} · click Rebind, press the combination, Esc cancels", &[&file]), 11.0, scale, reg, (106, 118, 138));
    y + sc(8.0, scale) + p
}

// ---------------------------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------------------------

fn sync_hotkeys_cli() -> i32 {
    let cfg = HudConfig::load_default();
    if !cfg.hotkeys.conflicts().is_empty() {
        eprintln!("{APP_ID}: warning: HUD hotkeys overlap: {:?}", cfg.hotkeys.conflicts());
    }
    match hotkeys::sync_hotkeys(&cfg.hotkeys, &CaptureConfig::load(&capture_config::default_path())) {
        Ok(m) => {
            println!("{m}");
            for a in HudAction::ALL {
                println!("  {:<16} {}", a.label(), hotkeys::display_accel(cfg.hotkeys.get(a)));
            }
            0
        }
        Err(e) => {
            eprintln!("{APP_ID}: {e}");
            1
        }
    }
}

fn dump_presets(out_dir: &Path) {
    let _ = fs::create_dir_all(out_dir);
    let state = AppState::new();
    for preset in HudPreset::ALL {
        let mut cfg = HudConfig::default();
        cfg.apply_preset(preset);
        cfg.fps_limit = 144;
        let mut snap = state.snap.clone();
        snap.toast_text = DEMO_TOAST.into();
        let (w, h) = measure_hud_scaled(&cfg, &snap, HudScale::X2);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        render_hud_scaled(&mut rgba, HudScale::X2, &snap, &cfg);
        let ppm = out_dir.join(format!("preset-{}.ppm", preset.as_str()));
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        for px in rgba.as_chunks::<4>().0 {
            let a = px[3] as u32;
            for c in &px[..3] {
                out.push(((*c as u32 * a + 18 * (255 - a)) / 255) as u8);
            }
        }
        let _ = fs::write(&ppm, out);
        println!("Wrote {} ({w}x{h})", ppm.display());
    }
}

/// Exact build marker checked by `scripts/install-hud.sh` in this very binary.
#[used]
static BUILD_MARK: &str = concat!("NFUA_HUD_BUILD=", env!("NFUA_HUD_BUILD"), "\0");

fn main() {
    shm_surface::configure_glibc_allocator();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--dump-presets") => {
            dump_presets(Path::new(args.get(1).map(String::as_str).unwrap_or("/tmp/nfua-hud-presets")));
            return;
        }
        Some("--sync-hotkeys") => std::process::exit(sync_hotkeys_cli()),
        Some("--version") => {
            println!("{APP_ID} {}", nfua_hud::BUILD_ID);
            return;
        }
        _ => {}
    }

    unsafe {
        libc::signal(libc::SIGINT, on_gui_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_gui_sig as *const () as libc::sighandler_t);
    }
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP_ID}: cannot open X11 display: {e}");
            std::process::exit(1);
        }
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let screen = conn.setup().roots[screen_num].clone();
    let (root_w, root_h) = (screen.width_in_pixels as u32, screen.height_in_pixels as u32);
    let mut te = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("{APP_ID}: no system font found");
            std::process::exit(1);
        }
    };
    te.set_mode(match theme::current_theme().font_smoothing {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let tok = ModernTokens::current(ThemeTarget::Apps);

    // Size hints never exceed the work area (1920x1080 at 200% still fits; the body scrolls).
    let wa = nfua_common_rs::x11::workarea(
        &conn,
        screen.root,
        nfua_common_rs::x11::Rect { x: 0, y: 0, width: root_w as i32, height: root_h as i32 },
    );
    let min_w = layout::bounded_min(layout::MIN_W, scale, wa.width, window_geom::WM_FRAME_MARGIN_W);
    let min_h = layout::bounded_min(layout::MIN_H, scale, wa.height, window_geom::WM_FRAME_MARGIN_H);
    let def_w = sc(layout::DEF_W, scale) as u32;
    let def_h = sc(layout::DEF_H, scale) as u32;
    let geom_store = WindowGeomStore::for_app(APP_ID).ok();
    let saved = geom_store
        .as_ref()
        .and_then(|gs| gs.load("main", scale))
        .unwrap_or(SavedGeom { x: 120, y: 80, w: def_w, h: def_h, maximized: false, scale });
    let (wx, wy, ww, wh) =
        window_geom::clamp_client_to_workarea(&conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h);

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::VISIBILITY_CHANGE
            | EventMask::KEY_PRESS
            | EventMask::FOCUS_CHANGE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) else {
        eprintln!("{APP_ID}: cannot create window");
        std::process::exit(1);
    };
    window_geom::set_window_title(&conn, win.window, tr(TITLE));
    window_geom::set_wm_class(&conn, win.window, APP_ID, APP_ID);
    let atom = |n: &[u8]| conn.intern_atom(false, n).ok().and_then(|c| c.reply().ok()).map(|r| r.atom).unwrap_or(0);
    let wm_delete = atom(b"WM_DELETE_WINDOW");
    let wm_protocols = atom(b"WM_PROTOCOLS");
    if wm_delete != 0 && wm_protocols != 0 {
        let _ = conn.change_property32(
            x11rb::protocol::xproto::PropMode::REPLACE,
            win.window,
            wm_protocols,
            x11rb::protocol::xproto::AtomEnum::ATOM,
            &[wm_delete],
        );
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut state = AppState::new();
    state.desktop_pct = ((scale * 100.0).round() as u32).clamp(100, 400);
    state.root_w = root_w;
    state.root_h = root_h;
    // Tell running/future games the real desktop scale (Steam strips NFUA_SCALE_FACTOR).
    if state.cfg.desktop_scale != state.desktop_pct {
        state.update(|_| {});
        state.flash(trf("Desktop scale {0}% synced to games", &[&state.desktop_pct]));
    }
    // Migrate/repair the session's HUD hotkeys (e.g. the old raw F9 -> Shift+F9).
    if hotkeys::needs_sync(&nfua_session_rs::config::hotkeys_file(), &state.cfg.hotkeys, &hotkeys::ctl_command(), Some(&state.cap)) {
        state.sync_session_hotkeys();
    }
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut cursor = CursorKind::Arrow;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let mut asker = CapAsker::new();
    let mut picker = folder_pick::FolderPicker::default();

    render_ui(&mut surf, &mut te, &mut state, &tok, scale);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let (mut cur_w, mut cur_h) = (ww, wh);
    let xfd = conn.stream().as_raw_fd();
    let mut next_tick = Instant::now() + TICK;
    let mut ticks: u32 = 0;
    let mut mapped = true;
    let mut obscured = false;
    let mut grabbed = false;
    let mut ptr_grabbed = false;
    let mut destroyed = false;
    // Last pointer position over (or, while a button is held, around) the window.
    let mut last_ptr: Option<(i32, i32)> = None;
    let mut capture_since: Option<Instant> = None;
    let mut flash_shown = state.flash_active();
    let mut chrome_key = state.chrome_key();
    let mut preview_key = state.preview_key();
    let step = sc(SCROLL_STEP, scale);

    'ev: loop {
        if GUI_STOP.load(Ordering::SeqCst) {
            break 'ev;
        }
        let mut full = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => break 'ev,
            };
            match ev {
                Event::Expose(e) if e.count == 0 => full = true,
                Event::ConfigureNotify(c) if c.window == win.window => {
                    let (nw, nh) = ((c.width as u32).max(1), (c.height as u32).max(1));
                    if (nw, nh) != (cur_w, cur_h) {
                        (cur_w, cur_h) = (nw, nh);
                        surf.ensure_size(&conn, cur_w, cur_h);
                        full = true;
                    }
                }
                Event::DestroyNotify(d) if d.window == win.window => {
                    destroyed = true;
                    break 'ev;
                }
                Event::MapNotify(_) => {
                    mapped = true;
                    full = true;
                }
                Event::UnmapNotify(_) => {
                    mapped = false;
                    // The server already dropped the grabs of a window that is no longer viewable.
                    grabbed = false;
                    ptr_grabbed = false;
                    state.sb_drag = None;
                    state.pressed = None;
                    if state.capture.take().is_some() {
                        state.flash(tr("Rebind cancelled").into());
                    }
                }
                // Real focus loss (not the focus events our own grab generates) ends a rebind, so
                // keys typed into another window can never become a binding, and ends a drag.
                Event::FocusOut(f)
                    if f.event == win.window
                        && !matches!(f.mode, NotifyMode::GRAB | NotifyMode::UNGRAB)
                        && !matches!(f.detail, NotifyDetail::INFERIOR | NotifyDetail::POINTER) =>
                {
                    if state.capture.take().is_some() {
                        state.flash(tr("Rebind cancelled (window lost focus)").into());
                    }
                    if state.sb_drag.take().is_some() && ptr_grabbed {
                        let _ = conn.ungrab_pointer(CURRENT_TIME);
                        ptr_grabbed = false;
                    }
                    state.pressed = None;
                    full = true;
                }
                Event::VisibilityNotify(v) => obscured = v.state == Visibility::FULLY_OBSCURED,
                Event::MotionNotify(m) => {
                    let (px, py) = (m.event_x as i32, m.event_y as i32);
                    last_ptr = Some((px, py));
                    // Thumb drag: follows the pointer anywhere on screen (pointer grab), clamped.
                    if let (Some(off), Some(sb)) = (state.sb_drag, state.scrollbar) {
                        let ti = state.tab.index();
                        let ns = layout::scroll_for_thumb(py - sb.track.y - off, state.content_h[ti], state.body_rect.h, sb.track.h, sc(layout::SB_MIN_THUMB, scale));
                        if ns != state.scroll[ti] {
                            state.scroll[ti] = ns;
                            full = true;
                        }
                    }
                    if let Some(k) = update_hover(&mut state, last_ptr) {
                        if k != cursor {
                            cursors.set(&conn, win.window, k);
                            cursor = k;
                        }
                        full = true;
                    }
                }
                Event::LeaveNotify(_) => {
                    // A held button keeps tracking outside the window.
                    if state.sb_drag.is_none() && state.pressed.is_none() {
                        last_ptr = None;
                        if update_hover(&mut state, None).is_some() {
                            cursors.set(&conn, win.window, CursorKind::Arrow);
                            cursor = CursorKind::Arrow;
                            full = true;
                        }
                    }
                }
                Event::ButtonPress(bp) => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    last_ptr = Some((px, py));
                    let on_bar = state.scrollbar.filter(|sb| sb.zone.contains(px, py));
                    match bp.detail {
                        4 | 5 if state.body_rect.contains(px, py) || on_bar.is_some() => {
                            let ti = state.tab.index();
                            let d = if bp.detail == 4 { -step } else { step };
                            let ns = layout::clamp_scroll(state.scroll[ti] + d, state.content_h[ti], state.body_rect.h);
                            if ns != state.scroll[ti] {
                                state.scroll[ti] = ns;
                                full = true;
                            }
                        }
                        1 => {
                            // Any click ends a pending capture (a Rebind click starts a new one).
                            state.capture = None;
                            state.pressed = None;
                            if let Some(sb) = on_bar {
                                let ti = state.tab.index();
                                let thumb = sb.thumb_zone();
                                if thumb.contains(px, py) {
                                    // Grab the pointer: the drag keeps tracking off the window
                                    // and the release always comes back here.
                                    state.sb_drag = Some(py - thumb.y);
                                    ptr_grabbed = conn
                                        .grab_pointer(
                                            false,
                                            win.window,
                                            EventMask::POINTER_MOTION | EventMask::BUTTON_RELEASE,
                                            GrabMode::ASYNC,
                                            GrabMode::ASYNC,
                                            x11rb::NONE,
                                            x11rb::NONE,
                                            CURRENT_TIME,
                                        )
                                        .ok()
                                        .and_then(|c| c.reply().ok())
                                        .is_some_and(|r| r.status == GrabStatus::SUCCESS);
                                } else {
                                    // Track click: one page towards the click.
                                    let page = layout::page_step(state.body_rect.h, step);
                                    let d = if py < thumb.y { -page } else { page };
                                    state.scroll[ti] = layout::clamp_scroll(state.scroll[ti] + d, state.content_h[ti], state.body_rect.h);
                                }
                            } else {
                                // Armed now, fired on release over the same control.
                                state.pressed = hover_at(&state, last_ptr).1;
                            }
                            let _ = update_hover(&mut state, last_ptr);
                            full = true;
                        }
                        _ => {}
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    let (px, py) = (br.event_x as i32, br.event_y as i32);
                    last_ptr = Some((px, py));
                    if state.sb_drag.take().is_some() {
                        if ptr_grabbed {
                            let _ = conn.ungrab_pointer(CURRENT_TIME);
                            ptr_grabbed = false;
                        }
                    } else if let Some(p) = state.pressed.take() {
                        // Dragged off before the release: cancelled, nothing changes.
                        if hover_at(&state, last_ptr).1.as_ref() == Some(&p) {
                            state.apply_action(p);
                        }
                    }
                    let _ = update_hover(&mut state, last_ptr);
                    full = true;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let plain = mods & (MOD_CTRL | MOD_ALT | MOD_SUPER) == 0;
                    if let Some(target) = state.capture {
                        if ks == XK_ESCAPE && mods & 0x4d == 0 {
                            state.capture = None;
                            state.flash(tr("Rebind cancelled").into());
                            full = true;
                        } else {
                            match hotkeys::classify_press(ks, mods) {
                                hotkeys::Press::Modifier => {}
                                hotkeys::Press::Rejected(why) => {
                                    state.flash(format!("{}: {why}", label(target.label())));
                                    full = true;
                                }
                                hotkeys::Press::Accel(accel) => {
                                    if let Some(why) = state.binding_refusal(target, &accel) {
                                        // Refused (a clash): keep waiting, as after a typing key,
                                        // so another combination or Esc follows right away.
                                        state.flash(why);
                                        capture_since = Some(Instant::now());
                                    } else {
                                        state.capture = None;
                                        // Give the keyboard back BEFORE the config lock and the
                                        // session reload (which can take seconds).
                                        if grabbed {
                                            let _ = conn.ungrab_keyboard(CURRENT_TIME);
                                            let _ = conn.flush();
                                            grabbed = false;
                                        }
                                        match target {
                                            BindTarget::Hud(a) => state.set_binding(a, &accel),
                                            BindTarget::Cap(k) => state.set_cap_binding(k, &accel),
                                        }
                                    }
                                    full = true;
                                }
                            }
                        }
                    } else if ks == u32::from(b'w') && mods & MOD_CTRL != 0 && mods & (MOD_ALT | MOD_SUPER) == 0 {
                        // Ctrl+W closes (Esc never does: it is the "cancel" key of a rebind).
                        break 'ev;
                    } else if !plain {
                        // Ctrl/Alt/Super chords are not ours.
                    } else if (u32::from(b'1')..=u32::from(b'5')).contains(&ks) {
                        state.apply_action(Action::SelectTab(Tab::ALL[(ks - u32::from(b'1')) as usize].0));
                        full = true;
                    } else {
                        let ti = state.tab.index();
                        if let Some(ns) = key_scroll(ks, state.scroll[ti], state.content_h[ti], state.body_rect.h, step) {
                            if ns != state.scroll[ti] {
                                state.scroll[ti] = ns;
                                full = true;
                            }
                        }
                    }
                }
                Event::ClientMessage(cm) if cm.type_ == wm_protocols && cm.data.as_data32()[0] == wm_delete => break 'ev,
                _ => {}
            }
        }

        // Capture daemon replies, then the requests the clicks above queued.
        for r in asker.replies() {
            apply_cap_reply(&mut state, r);
        }
        for cmd in std::mem::take(&mut state.cap_requests) {
            asker.send(cmd);
        }
        // "Change…" clips folder: the dialog runs on a worker thread, its answer wakes us.
        if std::mem::take(&mut state.pick_clips_requested) {
            let home = capture_config::home_dir();
            let start = folder_pick::start_dir(&state.cap.clips_dir(&home), &home);
            if picker.busy() {
                state.flash(tr("The folder dialog is already open").into());
            } else if !picker.start(folder_pick::candidates(&start, tr("Choose the clips folder")), asker.waker()) {
                state.flash(trf("Folder dialog failed: {0}", &[&"thread"]));
            }
            full = true;
        }
        if let Some(out) = picker.poll() {
            state.apply_clips_pick(out);
            full = true;
        }

        // Active keyboard grab only while a rebind waits, so the session's passive grabs (e.g.
        // the current Shift+F12) cannot swallow the new combination.
        if state.capture.is_some() && capture_since.is_some_and(|t| t.elapsed() >= CAPTURE_TIMEOUT) {
            state.capture = None;
            state.flash(tr("Rebind cancelled (no key pressed in 10 s)").into());
            full = true;
        }
        if state.capture.is_none() {
            capture_since = None;
        }
        if state.capture.is_some() != grabbed {
            if state.capture.is_some() {
                let ok = conn
                    .grab_keyboard(false, win.window, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|r| r.status == GrabStatus::SUCCESS);
                if ok {
                    grabbed = true;
                    capture_since = Some(Instant::now());
                } else {
                    state.capture = None;
                    state.flash(tr("Could not take the keyboard for rebinding (another grab is active)").into());
                    full = true;
                }
            } else {
                let _ = conn.ungrab_keyboard(CURRENT_TIME);
                grabbed = false;
            }
        }

        let now = Instant::now();
        let visible = mapped && !obscured;
        if now >= next_tick {
            next_tick = now + TICK;
            ticks = ticks.wrapping_add(1);
            state.sync_external_config();
            state.sync_external_cap();
            state.reload_session_keys(false);
            state.poll_live();
            if visible && ticks.is_multiple_of(TELEMETRY_EVERY_TICKS) {
                state.sample_telemetry();
            }
        }
        let ck = state.chrome_key();
        if ck != chrome_key {
            chrome_key = ck;
            full = true;
        }
        if state.flash_active() != flash_shown {
            flash_shown = state.flash_active();
            full = true;
        }
        let pk = state.preview_key();
        let preview_only = pk != preview_key && !full;
        preview_key = pk;

        if visible && (full || preview_only) {
            let mut stage = render_ui(&mut surf, &mut te, &mut state, &tok, scale);
            // Scroll, resize or a tab switch moved the controls under a still pointer: hover
            // and cursor follow the new layout.
            if full {
                if let Some(k) = update_hover(&mut state, last_ptr) {
                    if k != cursor {
                        cursors.set(&conn, win.window, k);
                        cursor = k;
                    }
                    stage = render_ui(&mut surf, &mut te, &mut state, &tok, scale);
                }
            }
            let res = if full {
                surf.present(&conn, win.window, win.gc, win.depth)
            } else {
                surf.present_rect(&conn, win.window, win.gc, win.depth, stage.x, stage.y, stage.w, stage.h)
            };
            if res.is_err() || conn.flush().is_err() {
                break 'ev;
            }
        } else if full {
            // Not visible: the next Expose/MapNotify repaints.
        }

        // Sleep until X input, a daemon reply, the next 1 Hz tick, the flash expiry or the end
        // of the Reset confirmation: no fixed redraw timer.
        let mut deadline = next_tick;
        if state.flash_active() && state.status_flash_until < deadline {
            deadline = state.status_flash_until;
        }
        if let Some(t) = state.reset_armed_until.filter(|_| state.reset_armed()) {
            deadline = deadline.min(t);
        }
        if let Some(t) = capture_since.map(|t| t + CAPTURE_TIMEOUT) {
            deadline = deadline.min(t);
        }
        // Round up: a floored timeout would wake 1 ms early and spin one extra empty poll.
        let timeout = deadline.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000).min(1000) as i32;
        let _ = conn.flush();
        let mut pfds = [
            libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: asker.wake_fd().unwrap_or(-1), events: libc::POLLIN, revents: 0 },
        ];
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout.max(1));
        }
        if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            break 'ev;
        }
    }
    // A folder dialog still open would outlive its window.
    picker.close();
    if destroyed {
        // The window is gone: no grabs or geometry left to save.
        return;
    }
    if grabbed {
        let _ = conn.ungrab_keyboard(CURRENT_TIME);
    }
    if ptr_grabbed {
        let _ = conn.ungrab_pointer(CURRENT_TIME);
    }
    if let Some(ref gs) = geom_store {
        let (sx, sy) = conn
            .translate_coordinates(win.window, win.root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.dst_x as i32, r.dst_y as i32))
            .unwrap_or((wx, wy));
        let _ = gs.save("main", SavedGeom { x: sx, y: sy, w: cur_w, h: cur_h, maximized: false, scale });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, proc_name: &str, fps: f64, hud: bool, build: &str) -> LiveEntry {
        LiveEntry {
            pid,
            proc_name: proc_name.into(),
            fps,
            hud,
            build: build.into(),
            alive: true,
            state: "READY".into(),
            preset: "esports".into(),
            vsync: "mailbox".into(),
            vsync_active: "immediate".into(),
            zoom: 150,
            ..LiveEntry::default()
        }
    }

    #[test]
    fn live_summary_picks_most_active_and_counts_others() {
        let g = strings::tests::LocaleGuard::set("en");
        let es = vec![entry(1, "Battle.net", 30.0, true, "b"), entry(2, "Overwatch", 240.0, true, "b")];
        let s = live_summary(&es, "b", "esports", 10, None);
        assert!(s.online);
        assert_eq!(s.primary.as_ref().unwrap().pid, 2);
        assert!(s.label.starts_with("LIVE: Overwatch (240 FPS)"), "{}", s.label);
        assert!(s.label.contains("VSync mailbox → immediate"), "configured vs active: {}", s.label);
        assert!(s.label.contains("Zoom 150%") && s.label.contains("+1 more"), "{}", s.label);
        assert_eq!(s.warning, None);
        let hidden = live_summary(&[entry(3, "dota2", 0.0, false, "b")], "b", "esports", 10, None);
        assert!(hidden.label.contains("hidden") && !hidden.label.contains("FPS"));
        let none = live_summary(&[], "b", "esports", 10, None);
        assert!(!none.online && none.primary.is_none());
        g.switch("uk");
        let s = live_summary(&es, "b", "esports", 10, None);
        assert!(s.label.starts_with("НАЖИВО: Overwatch (240 FPS)"), "{}", s.label);
        assert!(s.label.contains("Масштаб 150%") && s.label.contains("ще 1"), "{}", s.label);
        assert!(live_summary(&[], "b", "esports", 10, None).label.starts_with("Очікування"));
    }

    #[test]
    fn warnings_name_the_mismatching_process() {
        let _g = strings::tests::LocaleGuard::set("en");
        let es = vec![entry(1, "launcher", 30.0, true, "0.1.0-old0000"), entry(2, "game", 240.0, true, "0.1.0-new1111")];
        let w = live_summary(&es, "0.1.0-new1111", "esports", 10, None).warning.unwrap();
        assert!(w.contains("launcher") && w.contains("0.1.0-old0000"), "{w}");
        let es = vec![entry(2, "game", 240.0, true, "")];
        assert!(live_summary(&es, "x", "esports", 10, None).warning.unwrap().contains("older HUD layer"));
        // Preset mismatch only after the config is older than 2 s.
        let es = vec![entry(2, "game", 240.0, true, "b")];
        assert_eq!(live_summary(&es, "b", "full", 1, None).warning, None);
        assert!(live_summary(&es, "b", "full", 3, None).warning.unwrap().contains("full"));
        // A running v4.0 layer is reported even with no v4.1 game.
        assert!(live_summary(&[], "b", "full", 3, Some("dota2")).warning.unwrap().contains("v4.0"));
    }

    #[test]
    fn scale_labels() {
        assert_eq!(scale_label(1000), "1x");
        assert_eq!(scale_label(2000), "2x");
        assert_eq!(scale_label(1250), "1.25x");
        assert_eq!(scale_label(1500), "1.5x");
    }

    #[test]
    fn fps_step_rules() {
        assert_eq!(step_fps_limit(0, 1), 144);
        assert_eq!(step_fps_limit(0, -1), 0);
        assert_eq!(step_fps_limit(0, -10), 0);
        // Lowering a cap stops at 24 and never turns it off.
        assert_eq!(step_fps_limit(30, -10), 24);
        assert_eq!(step_fps_limit(24, -1), 24);
        assert_eq!(step_fps_limit(25, -10), 24);
        assert_eq!(step_fps_limit(995, 10), 1000);
        assert_eq!(step_fps_limit(141, 1), 142);
    }

    #[test]
    fn scroll_keys_page_step_and_clamp() {
        let (content, view, step) = (1000, 300, 48);
        let ms = 700;
        assert_eq!(key_scroll(XK_NEXT, 0, content, view, step), Some(252));
        assert_eq!(key_scroll(XK_KP_NEXT, 600, content, view, step), Some(ms));
        assert_eq!(key_scroll(XK_PRIOR, 252, content, view, step), Some(0));
        assert_eq!(key_scroll(XK_KP_PRIOR, 10, content, view, step), Some(0));
        assert_eq!(key_scroll(XK_DOWN, 0, content, view, step), Some(48));
        assert_eq!(key_scroll(XK_KP_UP, 48, content, view, step), Some(0));
        assert_eq!(key_scroll(XK_UP, 0, content, view, step), Some(0));
        assert_eq!(key_scroll(XK_END, 0, content, view, step), Some(ms));
        assert_eq!(key_scroll(XK_KP_END, 0, content, view, step), Some(ms));
        assert_eq!(key_scroll(XK_HOME, ms, content, view, step), Some(0));
        assert_eq!(key_scroll(XK_KP_HOME, ms, content, view, step), Some(0));
        // Nothing to scroll: every key stays at 0; other keys are not scroll keys.
        assert_eq!(key_scroll(XK_END, 0, 200, view, step), Some(0));
        assert_eq!(key_scroll(u32::from(b'1'), 0, content, view, step), None);
        assert_eq!(key_scroll(XK_ESCAPE, 0, content, view, step), None);
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-hud-settings-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        assert!(nfua_hud::config::ensure_private_dir(&d));
        d
    }

    /// The in-game mic mute (written by the capture daemon) and any other outside edit survive
    /// a click in an already open window that still shows the old values.
    #[test]
    fn capture_clicks_never_overwrite_outside_edits() {
        let d = tmp_dir("cap");
        let p = d.join("capture/config.conf");
        let mut st = test_state();
        st.cap_path = p.clone();
        assert!(st.update_cap(|c| c.codec = CodecPref::Hevc));
        assert_eq!(st.cap_requests, vec!["reload"], "the daemon reload is queued, not sent inline");
        // The daemon (or an editor) changes the file behind the window's back.
        let mut outside = load_cap(&p).unwrap();
        (outside.mic, outside.mic_muted, outside.fps) = (false, true, 144);
        outside.save(&p).unwrap();
        assert!(st.cap.mic && !st.cap.mic_muted, "the window still shows the old values");
        st.apply_action(Action::SetCodec(CodecPref::H264));
        let disk = load_cap(&p).unwrap();
        assert_eq!(disk.codec, CodecPref::H264);
        assert_eq!((disk.mic, disk.mic_muted, disk.fps), (false, true, 144), "outside edits kept");
        assert_eq!(st.cap, disk, "the window shows what is on disk");
        // A toggle flips the value on disk, not the stale one.
        let mut outside = disk.clone();
        outside.audio = false;
        outside.save(&p).unwrap();
        st.cap.audio = true;
        st.cap_mtime = None;
        st.apply_action(Action::ToggleCap("audio"));
        assert!(load_cap(&p).unwrap().audio);
        // The 1 Hz watch picks up an outside change without any click.
        let mut outside = load_cap(&p).unwrap();
        outside.replay_secs = 300;
        outside.save(&p).unwrap();
        st.sync_external_cap();
        assert_eq!(st.cap.replay_secs, 300);
        // Lock file only next to the settings; no temp files left behind.
        let names: Vec<String> = fs::read_dir(p.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().all(|n| n == "config.conf" || n == ".config.conf.lock"), "{names:?}");
        // An unreadable file is an error, never replaced by the defaults.
        let dir_not_file = d.join("capture2/config.conf");
        fs::create_dir_all(&dir_not_file).unwrap();
        assert!(cap_update_locked(&dir_not_file, |c| c.fps = 30).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn clips_folder_change_and_default_are_locked_saves() {
        use folder_pick::PickOutcome;
        let _g = strings::tests::LocaleGuard::set("en");
        let d = tmp_dir("clips");
        let p = d.join("capture/config.conf");
        let mut st = test_state();
        st.cap_path = p.clone();
        // An outside edit (the daemon) that the folder change must keep.
        let outside = CaptureConfig { fps: 144, ..CaptureConfig::default() };
        outside.save(&p).unwrap();
        // The click only queues the dialog: it never runs on the UI thread.
        st.apply_action(Action::PickClipsDir);
        assert!(st.pick_clips_requested && st.cap_requests.is_empty());
        let target = d.join("My Clips");
        fs::create_dir_all(&target).unwrap();
        st.apply_clips_pick(PickOutcome::Chosen(target.clone()));
        let disk = load_cap(&p).unwrap();
        assert_eq!((disk.clips_dir.as_str(), disk.fps), (target.to_str().unwrap(), 144));
        assert_eq!(st.cap, disk);
        assert_eq!(st.cap_requests, vec!["reload"], "the daemon is asked to reload");
        assert!(st.status_flash.starts_with("Clips folder: "), "{}", st.status_flash);
        // A bad answer changes nothing and says why; cancel is silent.
        st.cap_requests.clear();
        st.apply_clips_pick(PickOutcome::Chosen(d.join("missing")));
        assert_eq!(load_cap(&p).unwrap().clips_dir, target.to_str().unwrap());
        assert_eq!(st.status_flash, "Clips folder not changed: it is not a folder");
        st.status_flash.clear();
        st.apply_clips_pick(PickOutcome::Cancelled);
        assert!(st.status_flash.is_empty() && st.cap_requests.is_empty());
        st.apply_clips_pick(PickOutcome::NoPicker);
        assert!(st.status_flash.contains("zenity"));
        // Default clears the key (the daemon falls back to ~/Videos/NFUA Captures).
        st.apply_action(Action::DefaultClipsDir);
        let disk = load_cap(&p).unwrap();
        assert_eq!((disk.clips_dir.as_str(), disk.fps), ("", 144));
        assert_eq!(st.cap_requests, vec!["reload"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn text_mode_and_classic_theme_save_and_flash() {
        let _g = strings::tests::LocaleGuard::set("uk");
        let d = tmp_dir("textmode");
        let mut st = test_state();
        st.cfg_path = d.join("hud/config.conf");
        st.apply_action(Action::SetTextSmooth(false));
        assert!(!HudConfig::load_from(&st.cfg_path).text_smooth);
        assert_eq!(st.status_flash, "Текст: Чіткий");
        st.apply_action(Action::SelectTheme(HudTheme::ClassicMulti));
        assert_eq!(HudConfig::load_from(&st.cfg_path).theme, HudTheme::ClassicMulti);
        assert_eq!(st.status_flash, "Тема: Класична");
        st.apply_action(Action::SetTextSmooth(true));
        assert!(HudConfig::load_from(&st.cfg_path).text_smooth);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn refused_combinations_are_reported_before_the_rebind_ends() {
        let _g = strings::tests::LocaleGuard::set("en");
        let mut st = test_state();
        // Shift+F11 is the preset key: binding it to Toggle is refused, with the reason.
        let why = st.binding_refusal(BindTarget::Hud(HudAction::Toggle), "<Shift>F11").expect("clash");
        assert!(why.starts_with("Toggle"), "{why}");
        assert_eq!(st.binding_refusal(BindTarget::Hud(HudAction::Toggle), "<Shift>F8"), None);
        // A capture key on a HUD key is refused too.
        assert!(st.binding_refusal(BindTarget::Cap(CapKey::Shot), "<Shift>F12").is_some());
        assert_eq!(st.binding_refusal(BindTarget::Cap(CapKey::Shot), "<Alt>F7"), None);
    }

    #[test]
    fn header_reset_needs_a_second_click() {
        let d = tmp_dir("reset");
        let _g = strings::tests::LocaleGuard::set("en");
        let mut st = test_state();
        st.cfg_path = d.join("config.conf");
        st.apply_action(Action::SelectTheme(HudTheme::AmberMono));
        st.apply_action(Action::ResetDefaults);
        assert!(st.reset_armed());
        assert_eq!(HudConfig::load_from(&st.cfg_path).theme, HudTheme::AmberMono, "first click changes nothing");
        // Any other control disarms it.
        st.apply_action(Action::SelectTab(Tab::Metrics));
        assert!(!st.reset_armed());
        st.apply_action(Action::ResetDefaults);
        st.apply_action(Action::ResetDefaults);
        assert!(!st.reset_armed());
        assert_eq!(HudConfig::load_from(&st.cfg_path).theme, HudConfig::default().theme);
        let _ = fs::remove_dir_all(&d);
    }

    /// Scrolling under a still pointer moves the hover to whatever control is now there.
    #[test]
    fn hover_follows_the_layout_after_a_scroll() {
        let Some(mut te) = TextEngine::new(None) else {
            return;
        };
        let tok = ModernTokens::current(ThemeTarget::Apps);
        let _g = strings::tests::LocaleGuard::set("en");
        let mut st = test_state();
        st.tab = Tab::Capture;
        let mut surf = ShmSurface::new_offscreen(960, 700);
        render_ui(&mut surf, &mut te, &mut st, &tok, 1.0);
        let codec = st.hits.iter().find(|h| h.action == Action::SetCodec(CodecPref::H264)).unwrap().rect;
        let ptr = Some((codec.x + codec.w / 2, codec.y + codec.h / 2));
        assert_eq!(update_hover(&mut st, ptr), Some(CursorKind::Pointer));
        assert_eq!(st.hovered, Some(Action::SetCodec(CodecPref::H264)));
        st.scroll[Tab::Capture.index()] = 48;
        render_ui(&mut surf, &mut te, &mut st, &tok, 1.0);
        assert!(update_hover(&mut st, ptr).is_some(), "hover changed after the scroll");
        assert_ne!(st.hovered, Some(Action::SetCodec(CodecPref::H264)));
        // The scrollbar zone is its own target (arrow cursor, no control).
        let sb = st.scrollbar.expect("capture tab scrolls at 960x700");
        let _ = update_hover(&mut st, Some((sb.zone.x + 2, sb.track.y + sb.thumb_y + 2)));
        assert!(st.sb_hover && st.hovered.is_none());
        // An armed press lights up only its own control.
        st.pressed = Some(Action::SetCapFps(60));
        let _ = update_hover(&mut st, ptr);
        assert!(st.hovered.is_none() || st.hovered == Some(Action::SetCapFps(60)));
    }

    /// A maximized window keeps rows of controls together.
    #[test]
    fn maximized_layout_does_not_stretch_controls() {
        let Some(mut te) = TextEngine::new(None) else {
            return;
        };
        let tok = ModernTokens::current(ThemeTarget::Apps);
        let _g = strings::tests::LocaleGuard::set("en");
        let mut st = test_state();
        for scale in [1.0f32, 2.0] {
            let mut surf = ShmSurface::new_offscreen(sc(1920.0, scale) as u32, sc(1040.0, scale) as u32);
            for tab in [Tab::Layout, Tab::Metrics] {
                st.tab = tab;
                render_ui(&mut surf, &mut te, &mut st, &tok, scale);
                for h in st.hits.iter().filter(|h| matches!(h.action, Action::ToggleField(_))) {
                    assert!(h.rect.w <= sc(420.0, scale), "{tab:?} {:?} is {} px wide", h.action, h.rect.w);
                }
                let opa = st.hits.iter().find(|h| h.action == Action::SetOpacity(35));
                if let Some(o) = opa {
                    assert!(o.rect.w <= sc(60.0, scale), "opacity button {} px", o.rect.w);
                }
            }
        }
    }

    #[test]
    fn preview_replication_is_exact_blocks() {
        let mut surf = ShmSurface::new_offscreen(8, 6);
        let src = [255u8, 0, 0, 255, 0, 255, 0, 0]; // 2x1: red, transparent
        blit_rgba_onto_bgra(&mut surf, 1, 1, &src, 2, 1, 3, Rect { x: 0, y: 0, w: 8, h: 6 });
        let px = |x: usize, y: usize| {
            let o = (y * 8 + x) * 4;
            let p = surf.pixels();
            (p[o], p[o + 1], p[o + 2])
        };
        for y in 1..4 {
            for x in 1..4 {
                assert_eq!(px(x, y), (0, 0, 255), "red block texel {x},{y} (BGRA)");
            }
            assert_ne!(px(4, y), (0, 0, 255), "transparent texel stays untouched");
        }
        assert_ne!(px(1, 4), (0, 0, 255), "block is exactly 3 rows");
    }

    #[test]
    fn config_writes_are_locked_field_updates_in_a_temp_dir() {
        let dir = std::env::temp_dir().join(format!("nfua-hud-settings-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(nfua_hud::config::ensure_private_dir(&dir));
        let p = dir.join("config.conf");
        HudConfig::update_locked(&p, |c| c.fps_limit = 141).unwrap();
        // Another writer changes zoom; a later field update must not lose it.
        HudConfig::update_locked(&p, |c| {
            c.zoom_in();
        })
        .unwrap();
        let c = HudConfig::update_locked(&p, |c| c.theme = HudTheme::AmberMono).unwrap();
        assert_eq!((c.fps_limit, c.zoom_pct, c.theme), (141, 125, HudTheme::AmberMono));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A window state with default settings and no game, files or daemons behind it.
    fn test_state() -> AppState {
        let tmp = std::env::temp_dir().join("nfua-hud-settings-layout-test");
        let cfg = HudConfig::default();
        let snap = demo_snapshot(&nfua_hud::telemetry::TelemetrySnap::default(), cfg.bench_duration_s);
        AppState {
            cfg,
            cfg_path: tmp.join("config.conf"),
            last_cfg_mtime: None,
            tab: Tab::Layout,
            preview_rec: false,
            preview_toast: false,
            collector: TelemetryCollector::new(),
            snap,
            cache: None,
            live: LiveSummary::default(),
            desktop_pct: 100,
            root_w: 3840,
            root_h: 2160,
            status_flash: String::new(),
            status_flash_until: Instant::now(),
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            scroll: [0; 5],
            content_h: [0; 5],
            body_rect: Rect::default(),
            scrollbar: None,
            sb_hover: false,
            sb_drag: None,
            reset_armed_until: None,
            capture: None,
            cap: CaptureConfig::default(),
            cap_path: tmp.join("capture.conf"),
            cap_mtime: None,
            cap_status: String::new(),
            cap_requests: Vec::new(),
            pick_clips_requested: false,
            session_keys: Vec::new(),
            session_keys_mtime: None,
            hotkey_status: String::new(),
            clipped: Vec::new(),
        }
    }

    #[test]
    fn tab_and_toggle_names_are_translated() {
        let keys = [
            "show_rail", "show_border", "show_brand", "show_fps", "show_frametime", "show_lows", "show_graph",
            "show_gpu_temp", "show_gpu_load", "show_gpu_clock", "show_gpu_mem_clock", "show_gpu_power",
            "show_gpu_vram", "show_gpu_fan", "show_cpu_temp", "show_cpu_load", "show_cpu_clock",
            "show_cpu_power", "show_ram", "show_scheduler", "show_resolution", "show_clock",
            "show_bench_toast", "hud_visible",
        ];
        let names = Tab::ALL.iter().map(|(_, n)| *n).chain(keys.iter().map(|k| field_label(k)));
        for name in names {
            assert!(strings::UK.iter().any(|(e, _)| *e == name), "{name}");
        }
        // Every key is a real toggle.
        let mut c = HudConfig::default();
        for k in keys {
            let before = toggle_cfg_field(&mut c, k);
            assert_ne!(before, toggle_cfg_field(&mut c, k), "{k}");
        }
    }

    /// Every tab at 100-200 % in English and Ukrainian, at the default and the minimum window
    /// size: no fixed label (button, tab, header, toggle, hotkey name) is cut, no two click
    /// targets overlap, and every target lies inside the window.
    #[test]
    fn every_label_fits_at_every_scale_in_both_languages() {
        let Some(mut te) = TextEngine::new(None) else {
            eprintln!("no system font; skipped");
            return;
        };
        let tok = ModernTokens::current(ThemeTarget::Apps);
        let g = strings::tests::LocaleGuard::set("en");
        let mut state = test_state();
        let mut cut = std::collections::BTreeSet::new();
        // Hard pixels (the default) and smoothed text, which can be a pixel wider.
        let runs = [(TextMode::HardPixel, "en"), (TextMode::HardPixel, "uk"), (TextMode::Smooth, "en"), (TextMode::Smooth, "uk")];
        for (mode, loc) in runs {
            te.set_mode(mode);
            g.switch(loc);
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                for (lw, lh) in [(layout::DEF_W, layout::DEF_H), (layout::MIN_W, layout::MIN_H)] {
                    let (w, h) = (sc(lw, scale), sc(lh, scale));
                    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                    // Every tab, then the rebind states (longest chip text and "Waiting…").
                    let mut cases: Vec<(Tab, Option<BindTarget>, bool)> = Tab::ALL.iter().map(|(t, _)| (*t, None, false)).collect();
                    cases.push((Tab::Hotkeys, Some(BindTarget::Hud(HudAction::Record)), false));
                    cases.push((Tab::Capture, Some(BindTarget::Cap(CapKey::Replay)), false));
                    // A custom clips folder adds the "Default" button to the folder row.
                    cases.push((Tab::Capture, None, true));
                    for (tab, capture, custom_clips) in cases {
                        state.tab = tab;
                        state.capture = capture;
                        state.cap.clips_dir = if custom_clips { "/run/media/player/Game Drive/Clips".into() } else { String::new() };
                        let mut folder_row: Vec<Action> = Vec::new();
                        state.scroll = [0; 5];
                        // Scroll through the whole tab so every row is painted once.
                        loop {
                            render_ui(&mut surf, &mut te, &mut state, &tok, scale);
                            let ctx = format!("{loc} {scale} {w}x{h} {tab:?} {capture:?} custom_clips={custom_clips}");
                            for h in &state.hits {
                                if matches!(h.action, Action::PickClipsDir | Action::DefaultClipsDir | Action::OpenClips) && !folder_row.contains(&h.action) {
                                    folder_row.push(h.action.clone());
                                }
                            }
                            for c in &state.clipped {
                                cut.insert(format!("{loc} {mode:?} {scale} {w}x{h}: {c}"));
                            }
                            if let Some(sb) = state.scrollbar {
                                for a in &state.hits {
                                    assert!(a.rect.intersect(sb.zone).is_none(), "{:?} under the scrollbar ({ctx})", a.action);
                                }
                                assert!(sb.zone.x + sb.zone.w <= w, "scrollbar zone off the window ({ctx})");
                            }
                            for (i, a) in state.hits.iter().enumerate() {
                                let r = a.rect;
                                assert!(r.x >= 0 && r.y >= 0 && r.x + r.w <= w && r.y + r.h <= h, "{:?} off the window ({ctx})", a.action);
                                for b in &state.hits[i + 1..] {
                                    assert!(r.intersect(b.rect).is_none(), "{:?} overlaps {:?} ({ctx})", a.action, b.action);
                                }
                            }
                            // The header buttons leave room for the logo, title and status.
                            let tog = state.hits.iter().find(|x| x.action == Action::CmdToggleHud).expect("toggle button");
                            assert!(tog.rect.x >= sc(260.0, scale), "header buttons crowd the title ({ctx})");
                            let ti = tab.index();
                            let ms = layout::max_scroll(state.content_h[ti], state.body_rect.h);
                            if state.scroll[ti] >= ms {
                                if tab == Tab::Capture {
                                    let want = if custom_clips { 3 } else { 2 };
                                    assert_eq!(folder_row.len(), want, "folder row buttons {folder_row:?} ({ctx})");
                                }
                                break;
                            }
                            state.scroll[ti] = (state.scroll[ti] + state.body_rect.h / 2).min(ms);
                        }
                    }
                }
            }
        }
        state.capture = None;
        assert!(cut.is_empty(), "cut labels: {cut:#?}");
    }

    #[test]
    fn build_ids_of_app_and_layer_match() {
        assert_eq!(env!("NFUA_HUD_BUILD"), nfua_hud::BUILD_ID);
    }
}
