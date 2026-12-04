//! `nfua-settings-rs`: 1:1 pixel-perfect & behavior-perfect native Rust NFUA Settings Hub
//! + Classic Control Panel > System (`--classic-system` / `--system`) with NFUA Performance
//! Index ELO Card, Live Wallpapers, and zero-stall async native dpkg/apt Update & Security.

mod accessx;
mod adv_display;
mod assets;
mod backends;
mod catalog;
mod default_lock;
mod display_layout;
mod framepace;
pub mod mouseprops;
mod render;
mod render_live;
mod sys_backends;
mod sysdata;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::BufWriter;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::modern_ui::ModernPaletteId;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode, UiStyle};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, Connection as RandrConnection};
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask, Mapping, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::adv_display::AdvancedDisplayInfo;
use crate::assets::SettingsAssets;
use crate::catalog::{ItemAction, ItemKind, PageItem, SearchHit, COMMUNITY_LINKS, PATCH_NOTES_URL};
use crate::display_layout::{Monitor, Pending};
use crate::render::{
    FrameLayout, OpenDropdown, RenderView, ViewMode, CLASSIC_H, CLASSIC_W, FIRST_H, FIRST_W,
};
use crate::sysdata::{HardwareInfo, StorageDrive, UpdateSnapshot};

const XK_BACKSPACE: u32 = 0xff08;
const XK_RETURN: u32 = 0xff0d;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_LEFT: u32 = 0xff51;
const XK_UP: u32 = 0xff52;
const XK_DOWN: u32 = 0xff54;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }
}

struct WakePipe {
    read_fd: i32,
    write_fd: i32,
}

impl WakePipe {
    fn new() -> Option<Self> {
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return None;
        }
        Some(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// Rare heartbeat while idle: only a guard against a SIGTERM landing between the stop check and
/// `poll(2)` (a signal otherwise interrupts the poll at once). Everything else wakes the loop
/// through a file descriptor (X11, IPC, the async wake pipe, inotify).
pub(crate) const IDLE_HEARTBEAT_MS: i32 = 5_000;

/// `poll(2)` timeout of the main loop: a fast tick only while the "Keep these display settings?"
/// countdown runs, a stat() fallback while a watched config folder does not exist yet (or the
/// wake pipe is missing), otherwise the rare heartbeat, so an idle Settings window stays at 0 % CPU.
pub(crate) fn idle_poll_timeout_ms(display_countdown: bool, wake_pipe: bool, watcher_covers_all: bool) -> i32 {
    if display_countdown || !wake_pipe {
        500
    } else if !watcher_covers_all {
        2_000
    } else {
        IDLE_HEARTBEAT_MS
    }
}

/// Printable character a key press types into a text field: the active XKB group (Ukrainian),
/// AltGr levels and Caps Lock through the shared keymap. Ctrl / Alt chords and function keys
/// type nothing.
pub(crate) fn typed_text_char(keys: &xkb::CoreKeymap, level3_mask: u16, keycode: u8, state: u16, chord: bool) -> Option<char> {
    if chord {
        return None;
    }
    xkb::keysym_to_char(keys.lookup_with_level3(keycode, state, level3_mask)).filter(|c| !c.is_control())
}

fn wake_fd(fd: i32) {
    let b = [1u8];
    unsafe {
        libc::write(fd, b.as_ptr().cast(), 1);
    }
}

#[derive(Default, Clone)]
struct AsyncData {
    updates: Option<UpdateSnapshot>,
    update_auto: Option<sys_backends::UpdateAutoState>,
    updates_started: bool,
    apps_cache: Option<(usize, Vec<(String, String)>)>,
    apps_started: bool,
    drives: Vec<StorageDrive>,
    drives_started: bool,
    adv_display: Option<AdvancedDisplayInfo>,
    adv_display_started: bool,
    adv_display_loading: bool,
    brightness: Option<sys_backends::BrightnessState>,
    brightness_started: bool,
    gpu_power: Option<sys_backends::GpuPowerLimitState>,
    gpu_power_started: bool,
    mouse_state: Option<sys_backends::MouseState>,
    mouse_started: bool,
    sound_state: Option<sys_backends::SoundState>,
    sound_started: bool,
    vfx_state: Option<sys_backends::VisualEffectsState>,
    vfx_started: bool,
    a11y_kb_state: Option<sys_backends::A11yKeyboardState>,
    a11y_kb_started: bool,
    battery_state: Option<sys_backends::BatteryState>,
    battery_started: bool,
    mitigations: Option<sys_backends::MitigationsState>,
    mem_zram: Option<sys_backends::MemoryZramState>,
    perf_started: bool,
    accounts_state: Option<sys_backends::AccountsState>,
    accounts_started: bool,
    timelang_state: Option<sys_backends::TimeLangState>,
    timelang_started: bool,
    default_apps: Option<Vec<sys_backends::DefaultAppRow>>,
    default_apps_started: bool,
    network_state: Option<sys_backends::NetworkStatusState>,
    network_started: bool,
    steam_shader: Option<sys_backends::SteamShaderState>,
    steam_shader_started: bool,
    gaming_status: Option<sys_backends::GamingLiveStatus>,
    gaming_status_started: bool,
    framepace: Option<framepace::State>,
    framepace_started: bool,
    touchpad_state: Option<sys_backends::TouchpadState>,
    touchpad_started: bool,
    bluetooth_state: Option<sys_backends::BluetoothState>,
    bluetooth_started: bool,
    notif_senders: Option<sys_backends::NotifSendersState>,
    notif_senders_started: bool,
}

struct AppState {
    mode: ViewMode,
    history: Vec<ViewMode>,
    shell_light: bool,
    apps_light: bool,
    custom_colour_mode: bool,
    ui_style: UiStyle,
    modern_palette: ModernPaletteId,
    accent_hex: String,
    palette_target: String,
    icon_style: String,
    home_layout: String,
    show_details: bool,
    search_text: String,
    search_focused: bool,
    search_hits: Vec<SearchHit>,
    search_sel: usize,
    hover_id: Option<String>,
    scroll_y: i32,
    max_scroll: i32,
    sidebar_scroll_y: i32,
    sidebar_max_scroll: i32,
    ensure_sidebar_active_visible: bool,
    screen_height_px: u32,
    open_expanders: HashSet<String>,
    show_update_history: bool,
    show_font_details: bool,
    status_banner: String,
    open_dropdown: Option<OpenDropdown>,
    dragging_slider: Option<String>,
    dragging_scrollbar: Option<i32>,
    dragging_sidebar_scrollbar: Option<i32>,
    focused_text_key: Option<String>,
    focused_text_buf: String,
    /// Ctrl+A in a text field: the next typed character replaces the whole value.
    focused_text_all: bool,
    /// Ctrl+A in the search box: the next typed character replaces the query.
    search_all: bool,
    hw: HardwareInfo,
    hw_loaded: bool,
    bench: sysdata::BenchElo,
    randr_displays: Vec<String>,
    adv_sel_output: Option<String>,
    adv_sel_res: Option<(u32, u32)>,
    adv_sel_rate: Option<f64>,
    adv_mode_msg: String,
    /// Scales picked per output and not applied yet.
    adv_sel_scales: HashMap<String, f64>,
    /// A display change that goes away by itself unless it is kept, and the seconds last drawn.
    display_pending: Option<Pending>,
    display_secs: u64,
    gpu_pl_draft: Option<u32>,
    mit_draft: Option<bool>,
    page_items: Vec<PageItem>,
    async_data: Arc<Mutex<AsyncData>>,
    wake_w: i32,
}

impl AppState {
    fn load(
        mode: ViewMode,
        conn: &RustConnection,
        root: Window,
        screen_height_px: u32,
        wake_w: i32,
    ) -> Self {
        let th = theme::current_theme();
        let shell_light = th.shell_mode == ThemeMode::Light;
        let apps_light = th.apps_mode == ThemeMode::Light;
        let ui_style = backends::read_ui_style();
        let modern_palette = backends::read_modern_palette();
        let icon_style = backends::own_read_str("icon_style", "line");
        let home_layout = backends::own_read_str("home_layout", "stacked");
        let show_details = backends::own_read_bool("show_details", false);
        let (mut hw, hw_loaded) = if mode == ViewMode::Home {
            (HardwareInfo::default(), false)
        } else {
            (sysdata::load_hardware_info(), true)
        };
        hw.screen_height_px = screen_height_px;
        let bench = if mode == ViewMode::ClassicSystem {
            sysdata::load_bench_elo()
        } else {
            sysdata::BenchElo {
                rated: false,
                elo: 0,
                points: 0,
                is_v3: true,
                tier: sysdata::TIERS[3].clone(),
                world_percentile: 50.0,
                top_pct_label: "Not yet assessed".into(),
                date: String::new(),
            }
        };
        let randr_displays = if matches!(mode, ViewMode::Page("display" | "advanced-display" | "about")) {
            probe_randr_summary(conn, root)
        } else {
            Vec::new()
        };
        let page_items = match mode {
            ViewMode::Page(pid) => catalog::build_page_items(pid, &hw),
            _ => Vec::new(),
        };

        let async_data = Arc::new(Mutex::new(AsyncData::default()));

        let st = Self {
            mode,
            history: Vec::new(),
            shell_light,
            apps_light,
            custom_colour_mode: shell_light != apps_light,
            ui_style,
            modern_palette,
            accent_hex: th.accent,
            palette_target: "accent".into(),
            icon_style,
            home_layout,
            show_details,
            search_text: String::new(),
            search_focused: false,
            search_hits: Vec::new(),
            search_sel: 0,
            hover_id: None,
            scroll_y: 0,
            max_scroll: 0,
            sidebar_scroll_y: 0,
            sidebar_max_scroll: 0,
            ensure_sidebar_active_visible: matches!(mode, ViewMode::Page(_)),
            screen_height_px,
            open_expanders: HashSet::new(),
            show_update_history: false,
            show_font_details: false,
            status_banner: String::new(),
            open_dropdown: None,
            dragging_slider: None,
            dragging_scrollbar: None,
            dragging_sidebar_scrollbar: None,
            focused_text_key: None,
            focused_text_buf: String::new(),
            focused_text_all: false,
            search_all: false,
            hw,
            hw_loaded,
            bench,
            randr_displays,
            adv_sel_output: None,
            adv_sel_res: None,
            adv_sel_rate: None,
            adv_mode_msg: String::new(),
            adv_sel_scales: HashMap::new(),
            display_pending: None,
            display_secs: 0,
            gpu_pl_draft: None,
            mit_draft: None,
            page_items,
            async_data,
            wake_w,
        };
        st.ensure_async_for_mode(mode);
        st
    }

    fn ensure_async_for_mode(&self, mode: ViewMode) {
        let Ok(mut g) = self.async_data.lock() else {
            return;
        };
        let ad = Arc::clone(&self.async_data);
        let wake_w = self.wake_w;
        match mode {
            ViewMode::Page("update") if !g.updates_started => {
                g.updates_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let up = sysdata::load_update_status();
                    let ua = sys_backends::load_update_auto_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.updates = Some(up);
                        guard.update_auto = Some(ua);
                    }
                    shm_surface::trim_heap();
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("appsfeatures") if !g.apps_started => {
                g.apps_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let apps = sysdata::load_apps_sample();
                    if let Ok(mut guard) = ad.lock() {
                        guard.apps_cache = Some(apps);
                    }
                    shm_surface::trim_heap();
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("storage") if !g.drives_started => {
                g.drives_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let drives = sysdata::load_storage_drives();
                    if let Ok(mut guard) = ad.lock() {
                        guard.drives = drives;
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("advanced-display" | "display" | "gaming-compat") => {
                let need_adv = !g.adv_display_started;
                let need_br = mode == ViewMode::Page("display") && !g.brightness_started;
                let need_gpu = mode == ViewMode::Page("display") && !g.gpu_power_started;
                let need_steam = mode == ViewMode::Page("gaming-compat") && !g.steam_shader_started;
                if need_adv {
                    g.adv_display_started = true;
                    g.adv_display_loading = true;
                }
                if need_br {
                    g.brightness_started = true;
                }
                if need_gpu {
                    g.gpu_power_started = true;
                }
                if need_steam {
                    g.steam_shader_started = true;
                }
                drop(g);
                if need_adv {
                    let ad2 = Arc::clone(&ad);
                    std::thread::spawn(move || {
                        let info = AdvancedDisplayInfo::collect();
                        if let Ok(mut guard) = ad2.lock() {
                            guard.adv_display = Some(info);
                            guard.adv_display_loading = false;
                        }
                        wake_fd(wake_w);
                    });
                }
                if need_br || need_gpu {
                    let ad2 = Arc::clone(&ad);
                    std::thread::spawn(move || {
                        let br = if need_br { Some(sys_backends::load_brightness_state()) } else { None };
                        let gpu = if need_gpu { sys_backends::load_gpu_power_limit() } else { None };
                        if let Ok(mut guard) = ad2.lock() {
                            if let Some(b) = br {
                                guard.brightness = Some(b);
                            }
                            if need_gpu {
                                guard.gpu_power = gpu;
                            }
                        }
                        wake_fd(wake_w);
                    });
                }
                if need_steam {
                    std::thread::spawn(move || {
                        let ss = sys_backends::load_steam_shader_state();
                        if let Ok(mut guard) = ad.lock() {
                            guard.steam_shader = Some(ss);
                        }
                        wake_fd(wake_w);
                    });
                }
            }
            ViewMode::Page("mouse") if !g.mouse_started => {
                g.mouse_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ms = sys_backends::load_mouse_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.mouse_state = Some(ms);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("sound") if !g.sound_started => {
                g.sound_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ss = sys_backends::load_sound_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.sound_state = Some(ss);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("visual-effects") if !g.vfx_started => {
                g.vfx_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let vs = sys_backends::load_visual_effects();
                    if let Ok(mut guard) = ad.lock() {
                        guard.vfx_state = Some(vs);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("a11y-keyboard") if !g.a11y_kb_started => {
                g.a11y_kb_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ak = sys_backends::load_a11y_keyboard();
                    if let Ok(mut guard) = ad.lock() {
                        guard.a11y_kb_state = Some(ak);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("batterysaver") if !g.battery_started => {
                g.battery_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let bs = sys_backends::load_battery_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.battery_state = Some(bs);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("performance") if !g.perf_started => {
                g.perf_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let mit = sys_backends::load_mitigations_state();
                    let mz = sys_backends::load_memory_zram();
                    if let Ok(mut guard) = ad.lock() {
                        guard.mitigations = Some(mit);
                        guard.mem_zram = Some(mz);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("signin" | "yourinfo" | "otherusers") if !g.accounts_started => {
                g.accounts_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let acc = sys_backends::load_accounts_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.accounts_state = Some(acc);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("dateandtime" | "region" | "region-formats" | "language" | "keyboard-layouts")
                if !g.timelang_started =>
            {
                g.timelang_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let tl = sys_backends::load_timelang_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.timelang_state = Some(tl);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("defaultapps" | "defaultapps-filetype" | "defaultapps-protocol")
                if !g.default_apps_started =>
            {
                g.default_apps_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let da = sys_backends::load_default_apps();
                    if let Ok(mut guard) = ad.lock() {
                        guard.default_apps = Some(da);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("network") if !g.network_started => {
                g.network_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ns = sys_backends::load_network_status();
                    if let Ok(mut guard) = ad.lock() {
                        guard.network_state = Some(ns);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("gaming-gamemode" | "gaming-presets") if !g.gaming_status_started => {
                g.gaming_status_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let gs = sys_backends::load_gaming_live_status();
                    if let Ok(mut guard) = ad.lock() {
                        guard.gaming_status = Some(gs);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("gaming-latency") if !g.framepace_started => {
                g.framepace_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let fp = framepace::load();
                    if let Ok(mut guard) = ad.lock() {
                        guard.framepace = Some(fp);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("touchpad") if !g.touchpad_started => {
                g.touchpad_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let tp = sys_backends::load_touchpad_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.touchpad_state = Some(tp);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("bluetooth") if !g.bluetooth_started => {
                g.bluetooth_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let bt = sys_backends::load_bluetooth_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.bluetooth_state = Some(bt);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("notifications") if !g.notif_senders_started => {
                g.notif_senders_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ns = sys_backends::load_notif_senders_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.notif_senders = Some(ns);
                    }
                    wake_fd(wake_w);
                });
            }
            _ => {}
        }
    }

    fn ensure_hw(&mut self) {
        if !self.hw_loaded {
            self.hw = sysdata::load_hardware_info();
            self.hw.screen_height_px = self.screen_height_px;
            self.hw_loaded = true;
        }
    }

    fn navigate_to(&mut self, next: ViewMode, remember: bool) {
        let prev_cat = match self.mode {
            ViewMode::Page(pid) => catalog::find_page(pid).map(|p| p.cat_id),
            _ => None,
        };
        let next_cat = match next {
            ViewMode::Page(pid) => catalog::find_page(pid).map(|p| p.cat_id),
            _ => None,
        };
        if remember && next != self.mode {
            self.history.push(self.mode);
            if self.history.len() > 50 {
                self.history.remove(0);
            }
        }
        self.mode = next;
        self.scroll_y = 0;
        if prev_cat != next_cat {
            self.sidebar_scroll_y = 0;
        }
        self.ensure_sidebar_active_visible = matches!(next, ViewMode::Page(_));
        self.open_dropdown = None;
        self.focused_text_key = None;
        self.search_text.clear();
        self.search_hits.clear();
        self.search_focused = false;
        self.search_all = false;
        self.focused_text_all = false;
        self.status_banner.clear();
        if next != ViewMode::Home {
            self.ensure_hw();
        }
        if next == ViewMode::ClassicSystem && !self.bench.rated {
            self.bench = sysdata::load_bench_elo();
        }
        self.rebuild_page_items();
        self.ensure_async_for_mode(next);
    }

    fn go_back(&mut self) {
        if let Some(prev) = self.history.pop() {
            self.navigate_to(prev, false);
        } else if self.mode != ViewMode::Home {
            self.navigate_to(ViewMode::Home, false);
        }
    }

    fn rebuild_page_items(&mut self) {
        self.page_items = match self.mode {
            ViewMode::Page(pid) => catalog::build_page_items(pid, &self.hw),
            _ => Vec::new(),
        };
    }

    fn refresh_live(&mut self) {
        let th = theme::current_theme();
        self.shell_light = th.shell_mode == ThemeMode::Light;
        self.apps_light = th.apps_mode == ThemeMode::Light;
        self.custom_colour_mode = self.shell_light != self.apps_light;
        self.ui_style = backends::read_ui_style();
        self.modern_palette = backends::read_modern_palette();
        self.accent_hex = th.accent;
        self.icon_style = backends::own_read_str("icon_style", "line");
        self.home_layout = backends::own_read_str("home_layout", "stacked");
        self.show_details = backends::own_read_bool("show_details", false);
        if self.mode == ViewMode::ClassicSystem {
            self.bench = sysdata::load_bench_elo();
        }
        self.rebuild_page_items();
    }

    fn trigger_update_recheck(&mut self) {
        if backends::is_sandboxed() {
            self.status_banner = "Dry-run: would run nfua-install --updates check".into();
        } else {
            self.status_banner = "Checking for updates (nfua-install --updates check)…".into();
        }
        let ad = Arc::clone(&self.async_data);
        let wake_w = self.wake_w;
        std::thread::spawn(move || {
            let _ = sys_backends::run_update_check_now();
            let up = sysdata::load_update_status();
            let ua = sys_backends::load_update_auto_state();
            if let Ok(mut g) = ad.lock() {
                g.updates = Some(up);
                g.update_auto = Some(ua);
            }
            wake_fd(wake_w);
        });
    }

    fn refresh_live_async(&self, kind: &'static str) {
        let ad = Arc::clone(&self.async_data);
        let wake_w = self.wake_w;
        std::thread::spawn(move || {
            match kind {
                "mouse" => {
                    let ms = sys_backends::load_mouse_state();
                    if let Ok(mut g) = ad.lock() {
                        g.mouse_state = Some(ms);
                    }
                }
                "sound" => {
                    let ss = sys_backends::load_sound_state();
                    if let Ok(mut g) = ad.lock() {
                        g.sound_state = Some(ss);
                    }
                }
                "update_auto" => {
                    let ua = sys_backends::load_update_auto_state();
                    if let Ok(mut g) = ad.lock() {
                        g.update_auto = Some(ua);
                    }
                }
                "framepace" => {
                    let fp = framepace::load();
                    if let Ok(mut g) = ad.lock() {
                        g.framepace = Some(fp);
                    }
                }
                "vfx" => {
                    let vs = sys_backends::load_visual_effects();
                    if let Ok(mut g) = ad.lock() {
                        g.vfx_state = Some(vs);
                    }
                }
                "a11y_kb" => {
                    let ak = sys_backends::load_a11y_keyboard();
                    if let Ok(mut g) = ad.lock() {
                        g.a11y_kb_state = Some(ak);
                    }
                }
                "gpu_power" => {
                    let gp = sys_backends::load_gpu_power_limit();
                    if let Ok(mut g) = ad.lock() {
                        g.gpu_power = gp;
                    }
                }
                "battery" => {
                    let bs = sys_backends::load_battery_state();
                    if let Ok(mut g) = ad.lock() {
                        g.battery_state = Some(bs);
                    }
                }
                "mitigations" => {
                    let mit = sys_backends::load_mitigations_state();
                    if let Ok(mut g) = ad.lock() {
                        g.mitigations = Some(mit);
                    }
                }
                "accounts" => {
                    let acc = sys_backends::load_accounts_state();
                    if let Ok(mut g) = ad.lock() {
                        g.accounts_state = Some(acc);
                    }
                }
                "timelang" => {
                    let tl = sys_backends::load_timelang_state();
                    if let Ok(mut g) = ad.lock() {
                        g.timelang_state = Some(tl);
                    }
                }
                "defaultapps" => {
                    let da = sys_backends::load_default_apps();
                    if let Ok(mut g) = ad.lock() {
                        g.default_apps = Some(da);
                    }
                }
                "touchpad" => {
                    let tp = sys_backends::load_touchpad_state();
                    if let Ok(mut g) = ad.lock() {
                        g.touchpad_state = Some(tp);
                    }
                }
                _ => {}
            }
            wake_fd(wake_w);
        });
    }

    /// Apply the picked mode of the selected output and the picked scales.
    fn apply_display_choice(&mut self) {
        // Read afresh: the way back must lead to what is on the screen now, not when the page opened.
        let info = AdvancedDisplayInfo::collect();
        let global = display_layout::session_scale();
        let now = display_layout::active_monitors(&info.outputs, global);
        let out = self
            .adv_sel_output
            .as_deref()
            .and_then(|n| info.outputs.iter().find(|o| o.output == n))
            .or_else(|| info.outputs.iter().find(|o| o.current.is_some()))
            .or_else(|| info.outputs.first());
        let Some(o) = out else { return };
        let Some((w, h)) = self.adv_sel_res.or_else(|| o.current.as_ref().map(|c| (c.w, c.h))) else {
            return;
        };
        let rates = o.offered_rates(w, h, info.exact_xrandr_rates());
        let as_now = o.current.as_ref().filter(|c| (c.w, c.h) == (w, h)).map(|c| c.rate);
        let close = |want: Option<f64>| want.and_then(|r| rates.iter().copied().find(|c| (c - r).abs() < 0.06));
        let Some(rate) = close(self.adv_sel_rate).or_else(|| close(as_now)).or_else(|| rates.first().copied()) else {
            return;
        };

        let mut want = now.clone();
        for m in &mut want {
            if m.output == o.output {
                (m.w, m.h, m.rate) = (w, h, rate);
            }
            m.scale = self.adv_sel_scales.get(&m.output).copied().unwrap_or(m.scale);
        }
        // Duplicated displays stay on top of each other.
        let arrange = !display_layout::duplicated(&now) && (now.len() > 1 || now.iter().any(Monitor::scaled));
        let result = if arrange {
            display_layout::plan(&want).and_then(|want| {
                display_layout::apply(&info, &want, &now, &mut display_layout::live_run, Instant::now())
            })
        } else {
            // One picture: a plain mode change.
            adv_display::apply_display_mode(&info, &o.output, w, h, rate).map(|msg| {
                for m in want.iter_mut().filter(|m| m.output == o.output) {
                    m.fit_native();
                }
                self.adv_mode_msg = match display_layout::save(&display_layout::mode_file(), &info.backend, &want) {
                    Ok(()) => msg,
                    Err(e) => format!("{msg} Not saved for the next sign-in: {e}"),
                };
                None
            })
        };
        match result {
            Ok(Some(p)) => {
                self.open_dropdown = None;
                self.display_secs = p.seconds_left(Instant::now());
                self.display_pending = Some(p);
            }
            Ok(None) => self.display_choice_done(),
            Err(e) => self.adv_mode_msg = e,
        }
    }

    /// The one scale for everything was changed: keep it next to the display mode too.
    fn save_scale_with_mode(&mut self) {
        let shown = self.async_data.lock().ok().and_then(|g| g.adv_display.clone());
        let Some(info) = shown.filter(|_| display_layout::refusal().is_none()) else { return };
        let now = display_layout::active_monitors(&info.outputs, display_layout::session_scale());
        if let Err(e) = display_layout::save(&display_layout::mode_file(), &info.backend, &now) {
            self.status_banner = format!("Display settings not saved: {e}");
        }
    }

    fn display_choice_done(&mut self) {
        self.adv_sel_res = None;
        self.adv_sel_rate = None;
        self.adv_sel_scales.clear();
        self.trigger_adv_display_refresh();
    }

    /// Answer "Keep these display settings?".
    fn finish_display(&mut self, keep: bool) {
        let Some(p) = self.display_pending.take() else { return };
        self.adv_mode_msg = if keep {
            let what = display_layout::describe(&p.monitors);
            match p.keep(&display_layout::mode_file()).and_then(display_layout::set_session_scale) {
                Ok(()) => format!("Applied {what}. Sign out and back in to resize apps that are open."),
                Err(e) => format!("Applied {what}, but not saved: {e}"),
            }
        } else {
            match p.revert(&mut display_layout::live_run) {
                Ok(()) => "The previous display settings are back.".into(),
                Err(e) => format!("The previous display settings could not be restored: {e}"),
            }
        };
        self.display_choice_done();
    }

    /// Count down. `true` when something has to be drawn.
    fn tick_display(&mut self, now: Instant) -> bool {
        let Some(left) = self.display_pending.as_ref().map(|p| p.seconds_left(now)) else {
            return false;
        };
        if left == 0 {
            self.finish_display(false);
            return true;
        }
        std::mem::replace(&mut self.display_secs, left) != left
    }

    fn trigger_adv_display_refresh(&mut self) {
        // The scale choice comes back when only one monitor is left.
        self.rebuild_page_items();
        if let Ok(mut g) = self.async_data.lock() {
            g.adv_display_started = true;
            g.adv_display_loading = true;
        }
        let ad = Arc::clone(&self.async_data);
        let wake_w = self.wake_w;
        std::thread::spawn(move || {
            let info = AdvancedDisplayInfo::collect();
            if let Ok(mut g) = ad.lock() {
                g.adv_display = Some(info);
                g.adv_display_loading = false;
            }
            wake_fd(wake_w);
        });
    }

    fn update_search(&mut self) {
        self.ensure_hw();
        self.search_hits = catalog::search_catalog(&self.search_text, &self.hw, 10);
        self.search_sel = 0;
    }

    fn apply_theme_write(&mut self) {
        let sh = if self.shell_light { "light" } else { "dark" };
        let ap = if self.apps_light { "light" } else { "dark" };
        let _ = backends::write_shell_theme(sh, ap, &self.accent_hex);
    }

    fn apply_ui_style(&mut self, style: UiStyle) {
        self.ui_style = style;
        let _ = backends::write_ui_style(style);
    }

    fn apply_modern_palette(&mut self, palette: ModernPaletteId) {
        self.modern_palette = palette;
        let _ = backends::write_modern_palette(palette);
    }

    fn own_settings_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("icon_style".into(), json!(self.icon_style));
        m.insert("home_layout".into(), json!(self.home_layout));
        m.insert("show_details".into(), json!(self.show_details));
        m.insert("ui_style".into(), json!(self.ui_style.as_str()));
        m.insert("modern_palette".into(), json!(self.modern_palette.as_str()));
        m
    }

    fn apply_own_key(&mut self, key: &str, val: &Value) -> Result<(), String> {
        match key {
            "icon_style" => {
                if let Some(s) = val.as_str() {
                    self.icon_style = s.to_string();
                    backends::own_write("icon_style", json!(s))?;
                }
            }
            "home_layout" => {
                if let Some(s) = val.as_str() {
                    self.home_layout = s.to_string();
                    backends::own_write("home_layout", json!(s))?;
                }
            }
            "show_details" => {
                if let Some(b) = val.as_bool() {
                    self.show_details = b;
                    backends::own_write("show_details", json!(b))?;
                }
            }
            "ui_style" => {
                if let Some(s) = val.as_str() {
                    let parsed = UiStyle::from_str_opt(s)
                        .ok_or_else(|| format!("ui_style: invalid value {s:?}"))?;
                    self.ui_style = parsed;
                    backends::write_ui_style(parsed)?;
                }
            }
            "modern_palette" => {
                if let Some(s) = val.as_str() {
                    let parsed = ModernPaletteId::from_str_opt(s)
                        .ok_or_else(|| format!("modern_palette: invalid value {s:?}"))?;
                    self.modern_palette = parsed;
                    backends::write_modern_palette(parsed)?;
                }
            }
            _ => return Err(format!("unknown key {key}")),
        }
        Ok(())
    }

    fn current_page_id_str(&self) -> &'static str {
        match self.mode {
            ViewMode::Home => "home",
            ViewMode::Page(p) => p,
            ViewMode::ClassicSystem => "system-classic",
            ViewMode::MouseProperties(_) => "mouse-properties",
        }
    }
}

/// Collect every config/state file path bound by a view (plus global shell theme/fonts & Settings' own config).
pub fn watched_paths_for_view(mode: ViewMode, page_items: &[PageItem]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    };

    // Always watch shell-wide theme, font smoothing, and Settings' own config
    push(theme::theme_file());
    push(theme::fonts_file());
    push(backends::own_cfg_path());

    // Every SettingBinding on the active page
    for item in page_items {
        match &item.kind {
            ItemKind::Toggle { binding }
            | ItemKind::Choice { binding, .. }
            | ItemKind::Slider { binding, .. }
            | ItemKind::Number { binding, .. }
            | ItemKind::Text { binding, .. } => push(binding.path()),
            _ => {}
        }
    }

    // Custom widgets that read config files directly without a SettingBinding
    match mode {
        ViewMode::Page("background") => {
            push(sysdata::desktop_cfg_path());
        }
        ViewMode::Page("start") => {
            push(sysdata::startmenu_cfg_path());
        }
        ViewMode::Page("colours") => {
            push(sysdata::taskbar_cfg_path());
            push(backends::app_cfg_path("frames", "settings.json"));
        }
        ViewMode::ClassicSystem => {
            push(
                paths::xdg_base(XdgKind::Data)
                    .join("nfua")
                    .join("bench")
                    .join("history.json"),
            );
            push(backends::app_cfg_path("bench", "history.json"));
        }
        _ => {}
    }

    out
}

/// Live bidirectional config watcher combining Linux `inotify` (`FileWatcher`) with
/// `(mtime, size, inode)` signature snapshots so external edits from any NFUA app
/// refresh Settings immediately with zero idle CPU usage.
pub struct PageWatcher {
    mode: ViewMode,
    paths: Vec<PathBuf>,
    sigs: HashMap<PathBuf, Option<FileSig>>,
    watcher: Option<FileWatcher>,
}

impl PageWatcher {
    pub fn new(mode: ViewMode, page_items: &[PageItem]) -> Self {
        let paths = watched_paths_for_view(mode, page_items);
        let sigs = paths
            .iter()
            .map(|p| (p.clone(), config::signature(p)))
            .collect();
        // Only watch directories that already exist so we never create stray empty app dirs on browse!
        let existing_parent_paths: Vec<PathBuf> = paths
            .iter()
            .filter(|p| p.parent().is_some_and(Path::is_dir))
            .cloned()
            .collect();
        let watcher = if existing_parent_paths.is_empty() {
            None
        } else {
            FileWatcher::new(&existing_parent_paths).ok()
        };
        Self {
            mode,
            paths,
            sigs,
            watcher,
        }
    }

    pub fn fd(&self) -> i32 {
        self.watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1)
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Re-arm if the active view changed.
    pub fn sync_mode(&mut self, mode: ViewMode, page_items: &[PageItem]) {
        if self.mode != mode {
            *self = Self::new(mode, page_items);
        }
    }

    /// Record current on-disk signatures after Settings itself performs a write so we
    /// don't trigger a redundant extra repaint on our own write.
    pub fn snapshot_sigs(&mut self) {
        if let Some(ref mut w) = self.watcher {
            let _ = w.drain_changes();
        }
        for p in &self.paths {
            self.sigs.insert(p.clone(), config::signature(p));
        }
    }

    /// True when inotify sees every watched file (all parent folders exist and the watcher is up),
    /// so the stat() fallback in [`Self::poll_changed`] has nothing to catch between events.
    pub fn fully_covered(&self) -> bool {
        self.paths.is_empty()
            || (self.watcher.is_some() && self.paths.iter().all(|p| p.parent().is_some_and(Path::is_dir)))
    }

    /// Drain inotify events and check file signatures; returns `true` if any watched file changed on disk.
    pub fn poll_changed(&mut self) -> bool {
        let mut hit = false;
        if let Some(ref mut w) = self.watcher {
            if !w.drain_changes().is_empty() {
                hit = true;
            }
        }
        let mut sig_changed = false;
        let mut new_dir_appeared = false;
        for p in &self.paths {
            let now = config::signature(p);
            let prev = self.sigs.get(p).copied().flatten();
            if now != prev {
                self.sigs.insert(p.clone(), now);
                sig_changed = true;
                if prev.is_none() && now.is_some() {
                    new_dir_appeared = true;
                }
            }
        }
        if new_dir_appeared {
            let existing_parent_paths: Vec<PathBuf> = self
                .paths
                .iter()
                .filter(|p| p.parent().is_some_and(Path::is_dir))
                .cloned()
                .collect();
            if !existing_parent_paths.is_empty() {
                self.watcher = FileWatcher::new(&existing_parent_paths).ok();
            }
        }
        hit || sig_changed
    }
}

fn probe_randr_summary(conn: &RustConnection, root: Window) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(res) = randr::get_screen_resources_current(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .ok_or(())
    else {
        return vec!["Primary Display: 3840x2160 @ 160 Hz (200% scale)".into()];
    };
    let mut mode_hz = std::collections::HashMap::new();
    for m in &res.modes {
        let tot = (m.htotal as f64) * (m.vtotal as f64);
        let hz = if tot > 0.0 {
            m.dot_clock as f64 / tot
        } else {
            60.0
        };
        mode_hz.insert(m.id, hz);
    }
    for &oid in &res.outputs {
        if let Ok(info) = randr::get_output_info(conn, oid, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        {
            if info.connection == RandrConnection::CONNECTED {
                let nm = String::from_utf8_lossy(&info.name);
                if info.crtc != 0 {
                    if let Ok(c) = randr::get_crtc_info(conn, info.crtc, res.config_timestamp)
                        .ok()
                        .and_then(|ck| ck.reply().ok())
                        .ok_or(())
                    {
                        let hz = mode_hz.get(&c.mode).copied().unwrap_or(60.0);
                        out.push(format!("{nm}: {}x{} @ {:.0} Hz", c.width, c.height, hz));
                        continue;
                    }
                }
                out.push(format!("{nm}: Connected"));
            }
        }
    }
    if out.is_empty() {
        out.push("Primary Display: 3840x2160 @ 160 Hz".into());
    }
    out
}

fn save_surface_png(surf: &ShmSurface, path: &Path) -> Result<(), String> {
    let w = surf.width();
    let h = surf.height();
    if w == 0 || h == 0 {
        return Err("empty surface".into());
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let src = surf.pixels();
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for (s, d) in src.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    writer.write_image_data(&rgba).map_err(|e| e.to_string())
}

fn paint_state(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    assets: &mut SettingsAssets,
    st: &mut AppState,
    scale: f32,
) -> FrameLayout {
    let snap = st
        .async_data
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let monitors = match (st.mode, snap.adv_display.as_ref()) {
        (ViewMode::Page("display" | "advanced-display"), Some(info)) => {
            display_layout::active_monitors(&info.outputs, display_layout::session_scale())
        }
        _ => Vec::new(),
    };
    let per_monitor = monitors.len() > 1 && !display_layout::duplicated(&monitors);
    if per_monitor {
        // Every monitor has its own scale then.
        st.page_items.retain(|i| i.key != "display.scale");
    }
    let view = RenderView {
        mode: st.mode,
        shell_light: st.shell_light,
        apps_light: st.apps_light,
        custom_colour_mode: st.custom_colour_mode,
        ui_style: st.ui_style,
        modern_palette: st.modern_palette,
        accent_hex: &st.accent_hex,
        palette_target: &st.palette_target,
        icon_style: &st.icon_style,
        home_layout: &st.home_layout,
        show_details: st.show_details,
        search_text: &st.search_text,
        search_focused: st.search_focused,
        search_hits: &st.search_hits,
        search_sel: st.search_sel,
        hover_id: st.hover_id.as_deref(),
        scroll_y: st.scroll_y,
        sidebar_scroll_y: st.sidebar_scroll_y,
        ensure_sidebar_active_visible: st.ensure_sidebar_active_visible,
        dragging_scrollbar: st.dragging_scrollbar.is_some(),
        dragging_sidebar_scrollbar: st.dragging_sidebar_scrollbar.is_some(),
        open_expanders: &st.open_expanders,
        show_update_history: st.show_update_history,
        show_font_details: st.show_font_details,
        status_banner: &st.status_banner,
        open_dropdown: st.open_dropdown.as_ref(),
        focused_text_key: st.focused_text_key.as_deref(),
        focused_text_buf: &st.focused_text_buf,
        focused_text_all: st.focused_text_all,
        search_all: st.search_all,
        hw: &st.hw,
        bench: &st.bench,
        drives: &snap.drives,
        randr_displays: &st.randr_displays,
        adv_display: snap.adv_display.as_ref(),
        adv_loading: snap.adv_display_loading,
        adv_sel_output: st.adv_sel_output.as_deref(),
        adv_sel_res: st.adv_sel_res,
        adv_sel_rate: st.adv_sel_rate,
        adv_mode_msg: &st.adv_mode_msg,
        adv_sel_scales: &st.adv_sel_scales,
        monitors: if per_monitor { &monitors } else { &[] },
        display_secs: st.display_pending.as_ref().map(|_| st.display_secs),
        updates: snap.updates.as_ref(),
        update_auto: snap.update_auto.as_ref(),
        apps_cache: snap.apps_cache.as_ref(),
        mouse_state: snap.mouse_state.as_ref(),
        brightness: snap.brightness.as_ref(),
        gpu_power: snap.gpu_power.as_ref(),
        gpu_pl_draft: st.gpu_pl_draft,
        sound_state: snap.sound_state.as_ref(),
        vfx_state: snap.vfx_state.as_ref(),
        a11y_kb_state: snap.a11y_kb_state.as_ref(),
        battery_state: snap.battery_state.as_ref(),
        mitigations: snap.mitigations.as_ref(),
        mit_draft: st.mit_draft,
        mem_zram: snap.mem_zram.as_ref(),
        accounts_state: snap.accounts_state.as_ref(),
        timelang_state: snap.timelang_state.as_ref(),
        default_apps: snap.default_apps.as_deref(),
        network_state: snap.network_state.as_ref(),
        steam_shader: snap.steam_shader.as_ref(),
        gaming_status: snap.gaming_status.as_ref(),
        framepace: snap.framepace.as_ref(),
        touchpad_state: snap.touchpad_state.as_ref(),
        bluetooth_state: snap.bluetooth_state.as_ref(),
        notif_senders: snap.notif_senders.as_ref(),
        page_items: &st.page_items,
    };
    let layout = render::render_frame(surf, text, assets, &view, scale);
    st.max_scroll = layout.max_scroll;
    st.scroll_y = st.scroll_y.clamp(0, st.max_scroll);
    st.sidebar_max_scroll = layout.sidebar_max_scroll;
    st.sidebar_scroll_y = layout.sidebar_scroll_applied.clamp(0, st.sidebar_max_scroll);
    st.ensure_sidebar_active_visible = false;
    layout
}

/// Type `ins` into a one-line edit box; a Ctrl+A selection (`all`) is replaced.
pub fn text_edit_insert(buf: &mut String, all: &mut bool, ins: &str) {
    if std::mem::take(all) {
        buf.clear();
    }
    buf.push_str(ins);
}

/// Backspace in a one-line edit box: removes the Ctrl+A selection, else the last character.
pub fn text_edit_backspace(buf: &mut String, all: &mut bool) {
    if std::mem::take(all) {
        buf.clear();
    } else {
        buf.pop();
    }
}

/// Normalise a 24-hour clock value (`H:MM`, `HH:MM`, `HHMM`) to `HH:MM`; `None` when invalid.
pub fn normalize_clock_hhmm(raw: &str) -> Option<String> {
    let t = raw.trim();
    let (h, m) = match t.split_once(':') {
        Some((h, m)) => (h, m),
        None if t.len() == 4 => t.split_at(2),
        None => return None,
    };
    let ok = |p: &str, max_len: usize| !p.is_empty() && p.len() <= max_len && p.bytes().all(|b| b.is_ascii_digit());
    if !ok(h, 2) || !ok(m, 2) || m.len() != 2 {
        return None;
    }
    let (hv, mv): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (hv < 24 && mv < 60).then(|| format!("{hv:02}:{mv:02}"))
}

/// Validate a text field's value before it is stored. Fields whose placeholder is a clock
/// time (`21:00`) only accept a valid 24-hour time; everything else is stored as typed.
pub fn validate_text_value(placeholder: &str, raw: &str) -> Result<String, String> {
    let val = raw.trim();
    if normalize_clock_hhmm(placeholder).is_some() {
        return normalize_clock_hhmm(val)
            .ok_or_else(|| format!("Not saved: \"{val}\" is not a valid time. Use 24-hour HH:MM, for example {placeholder}."));
    }
    Ok(val.to_string())
}

fn commit_focused_text(st: &mut AppState) {
    let Some(key) = st.focused_text_key.take() else {
        return;
    };
    st.focused_text_all = false;
    let mut banner = None;
    for item in &st.page_items {
        if item.key == key {
            if let ItemKind::Text { binding, placeholder } = &item.kind {
                match validate_text_value(placeholder, &st.focused_text_buf) {
                    Ok(val) => {
                        if val != binding.read_str() {
                            banner = Some(match binding.write(json!(val)) {
                                Ok(()) => String::new(),
                                Err(e) => format!("Could not save {}: {e}", item.label),
                            });
                        }
                    }
                    Err(msg) => banner = Some(msg),
                }
            }
            break;
        }
    }
    if let Some(b) = banner {
        st.status_banner = b;
    }
}

fn apply_slider_at(st: &mut AppState, layout: &FrameLayout, key: &str, px: i32) {
    let Some(tr) = layout.sliders.iter().find(|s| s.key == key) else {
        return;
    };
    let frac = ((px - tr.x) as f32 / tr.w.max(1) as f32).clamp(0.0, 1.0);
    let raw = tr.min as f32 + frac * ((tr.max - tr.min) as f32);
    let stepped = if tr.step > 1 {
        ((raw / tr.step as f32).round() as i64 * tr.step).clamp(tr.min, tr.max)
    } else {
        (raw.round() as i64).clamp(tr.min, tr.max)
    };
    match key {
        "live_mouse_speed" => {
            let adaptive = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let m = g.mouse_state.as_mut()?;
                    m.notch = stepped;
                    m.speed = sys_backends::notch_to_speed(stepped);
                    Some(m.adaptive_profile)
                })
                .unwrap_or(false);
            match sys_backends::set_mouse_speed_notch(stepped, adaptive) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            return;
        }
        "live_scroll_lines" => {
            if let Ok(mut g) = st.async_data.lock() {
                if let Some(m) = g.mouse_state.as_mut() {
                    m.scroll_lines = stepped;
                }
            }
            match sys_backends::set_scroll_key("lines", &stepped.to_string()) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            return;
        }
        "live_gpu_pl" => {
            st.gpu_pl_draft = Some(stepped.max(0) as u32);
            return;
        }
        "live_disp_brightness" => {
            let br_copy = st.async_data.lock().ok().and_then(|mut g| {
                let b = g.brightness.as_mut()?;
                b.level = Some(stepped);
                Some(b.clone())
            });
            if let Some(b) = br_copy {
                match sys_backends::set_brightness(&b, stepped) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
            }
            return;
        }
        "live_sound_out_vol" | "live_sound_in_vol" => {
            let is_in = key == "live_sound_in_vol";
            let dev_name = st.async_data.lock().ok().and_then(|mut g| {
                let snd = g.sound_state.as_mut()?;
                let list = if is_in { &mut snd.inputs } else { &mut snd.outputs };
                let idx = list.iter().position(|d| d.is_default).unwrap_or(0);
                let dev = list.get_mut(idx)?;
                dev.volume = stepped;
                Some(dev.name.clone())
            });
            if let Some(name) = dev_name {
                match sys_backends::set_sound_volume(is_in, &name, stepped) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
            }
            return;
        }
        _ => {}
    }
    for item in &st.page_items {
        if item.key == key {
            if let ItemKind::Slider { binding, .. } = &item.kind {
                let _ = binding.write(json!(stepped));
            }
            break;
        }
    }
}

fn apply_scrollbar_drag(st: &mut AppState, layout: &FrameLayout, my: i32, grab_offset: i32) {
    let Some(sb) = layout.scrollbar else {
        return;
    };
    st.scroll_y = sb.drag_scroll(my, grab_offset).clamp(0, st.max_scroll);
}

fn apply_sidebar_scrollbar_drag(st: &mut AppState, layout: &FrameLayout, my: i32, grab_offset: i32) {
    let Some(ssb) = layout.sidebar_scrollbar else {
        return;
    };
    st.sidebar_scroll_y = ssb.drag_scroll(my, grab_offset).clamp(0, st.sidebar_max_scroll);
    st.ensure_sidebar_active_visible = false;
}

#[allow(clippy::too_many_arguments)]
fn handle_click(
    st: &mut AppState,
    layout: &FrameLayout,
    mx: i32,
    my: i32,
    conn: &RustConnection,
    win: Window,
    clip: &mut ClipboardManager,
    text: &mut TextEngine,
) -> bool {
    if st.display_pending.is_some() {
        // Nothing else answers while the question is open.
        let hit = layout.hits.iter().rev().find(|h| h.contains(mx, my)).map(|h| h.id.as_str());
        match hit {
            Some("display:keep") => st.finish_display(true),
            Some("display:revert") => st.finish_display(false),
            _ => return false,
        }
        return true;
    }
    commit_focused_text(st);
    st.search_all = false;

    // Search hits take top priority if visible
    let hit = layout.hits.iter().rev().find(|h| h.contains(mx, my)).cloned();

    // Clicking outside an open dropdown closes it
    let had_dd = st.open_dropdown.is_some();
    if let Some(ref h) = hit {
        if !h.id.starts_with("dd_pick:") {
            st.open_dropdown = None;
        }
    } else {
        st.open_dropdown = None;
        st.search_focused = false;
        return had_dd;
    }

    let h = hit.unwrap();
    let id = h.id.as_str();
    st.search_focused = id == "search";

    if id == "search" {
        return true;
    }
    if id == "toast:dismiss" {
        st.status_banner.clear();
        return true;
    }
    if id == "scrollbar:thumb" || id == "scrollbar:track" {
        if let Some(sb) = layout.scrollbar {
            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    st.scroll_y = ns.clamp(0, st.max_scroll);
                }
                st.dragging_scrollbar = Some(grab);
            }
        }
        return true;
    }
    if id == "sidebar_scrollbar:thumb" || id == "sidebar_scrollbar:track" {
        if let Some(ssb) = layout.sidebar_scrollbar {
            if let Some((grab, jumped)) = ssb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    st.sidebar_scroll_y = ns.clamp(0, st.sidebar_max_scroll);
                }
                st.ensure_sidebar_active_visible = false;
                st.dragging_sidebar_scrollbar = Some(grab);
            }
        }
        return true;
    }
    if let Some(idx_s) = id.strip_prefix("search_hit:") {
        if let Ok(idx) = idx_s.parse::<usize>() {
            if let Some(sh) = st.search_hits.get(idx).cloned() {
                if sh.page_id == "system-classic" {
                    st.navigate_to(ViewMode::ClassicSystem, true);
                } else {
                    st.navigate_to(ViewMode::Page(sh.page_id), true);
                    if let Some(ik) = sh.item_key {
                        for it in &st.page_items {
                            if it.key == ik {
                                if let Some(u) = it.under {
                                    st.open_expanders.insert(u.to_string());
                                }
                            }
                        }
                    }
                }
                return true;
            }
        }
    }
    if id == "nav:back" {
        st.go_back();
        return true;
    }
    if id == "nav:home" || id == "classic:home" {
        st.navigate_to(ViewMode::Home, true);
        return true;
    }
    if let Some(cid) = id.strip_prefix("cat:") {
        if let Some(p) = catalog::first_page_of_category(cid) {
            st.navigate_to(ViewMode::Page(p.id), true);
            return true;
        }
    }
    if let Some(pid) = id.strip_prefix("page:") {
        if let Some(p) = catalog::find_page(pid) {
            st.navigate_to(ViewMode::Page(p.id), true);
            return true;
        }
    }
    if let Some(exp_key) = id.strip_prefix("exp:") {
        if st.open_expanders.contains(exp_key) {
            st.open_expanders.remove(exp_key);
        } else {
            st.open_expanders.insert(exp_key.to_string());
        }
        return true;
    }
    if let Some(rest) = id.strip_prefix("dd_pick:") {
        if let Some((key, val)) = rest.split_once(':') {
            st.open_dropdown = None;
            if key == "colour_mode" {
                match val {
                    "light" => {
                        st.custom_colour_mode = false;
                        st.shell_light = true;
                        st.apps_light = true;
                        st.apply_theme_write();
                    }
                    "dark" => {
                        st.custom_colour_mode = false;
                        st.shell_light = false;
                        st.apps_light = false;
                        st.apply_theme_write();
                    }
                    "custom" => {
                        st.custom_colour_mode = true;
                    }
                    _ => {}
                }
                return true;
            }
            if key == "advdisp_output" {
                st.adv_sel_output = Some(val.to_string());
                st.adv_sel_res = None;
                st.adv_sel_rate = None;
                st.adv_mode_msg.clear();
                return true;
            }
            if key == "advdisp_res" {
                if let Some((ws, hs)) = val.split_once('x') {
                    if let (Ok(rw), Ok(rh)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                        st.adv_sel_res = Some((rw, rh));
                        st.adv_mode_msg.clear();
                        // Pick highest offered refresh rate for the newly selected resolution
                        let top_rate = st.async_data.lock().ok().and_then(|g| {
                            let info = g.adv_display.as_ref()?;
                            let out = st
                                .adv_sel_output
                                .as_deref()
                                .and_then(|n| info.outputs.iter().find(|o| o.output == n))
                                .or_else(|| info.outputs.first())?;
                            out.offered_rates(rw, rh, info.exact_xrandr_rates()).into_iter().next()
                        });
                        st.adv_sel_rate = top_rate;
                    }
                }
                return true;
            }
            if key == "advdisp_scale" {
                if let Some((out, v)) = val.rsplit_once('=') {
                    if let Ok(v) = v.parse::<f64>() {
                        st.adv_sel_scales.insert(out.to_string(), v);
                        st.adv_mode_msg.clear();
                    }
                }
                return true;
            }
            if key == "advdisp_rate" {
                if let Ok(r) = val.parse::<f64>() {
                    st.adv_sel_rate = Some(r);
                    st.adv_mode_msg.clear();
                }
                return true;
            }
            if handle_live_dd_pick(st, key, val) {
                return true;
            }
            for item in &st.page_items {
                if item.key == key {
                    if let ItemKind::Choice { binding, .. } = &item.kind {
                        let typed_val = binding.parse_choice_value(val);
                        let _ = binding.write(typed_val);
                        if key == "settings.icon_style" {
                            st.icon_style = val.to_string();
                        } else if key == "settings.home_layout" {
                            st.home_layout = val.to_string();
                        } else if key == "display.scale" {
                            if let Ok(sf) = val.parse::<f64>() {
                                match sys_backends::propagate_scale_env(sf) {
                                    Ok(msg) | Err(msg) => st.status_banner = msg,
                                }
                                st.save_scale_with_mode();
                            }
                        }
                    }
                    break;
                }
            }
            return true;
        }
    }
    if let Some(key) = id.strip_prefix("choice:") {
        if key == "colour_mode" {
            let cur = if st.custom_colour_mode || st.shell_light != st.apps_light {
                "custom"
            } else if st.apps_light {
                "light"
            } else {
                "dark"
            };
            st.open_dropdown = Some(OpenDropdown {
                key: "colour_mode".into(),
                x: h.x,
                y: h.y + h.h,
                w: h.w,
                options: vec![
                    ("light".into(), "Light".into()),
                    ("dark".into(), "Dark".into()),
                    ("custom".into(), "Custom".into()),
                ],
                current: cur.into(),
            });
            return true;
        }
        if matches!(key, "advdisp_output" | "advdisp_res" | "advdisp_rate" | "advdisp_scale") {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            if let Some(info) = info_opt {
                let target_out = st
                    .adv_sel_output
                    .as_deref()
                    .and_then(|n| info.outputs.iter().find(|o| o.output == n))
                    .or_else(|| info.outputs.iter().find(|o| o.current.is_some()))
                    .or_else(|| info.outputs.first());
                if let Some(out) = target_out {
                    let exact = info.exact_xrandr_rates();
                    if key == "advdisp_output" {
                        let options: Vec<(String, String)> = info
                            .outputs
                            .iter()
                            .filter(|o| o.current.is_some())
                            .map(|o| {
                                let lbl = if !o.name.is_empty() {
                                    format!("{} ({})", o.name, o.output)
                                } else {
                                    o.output.clone()
                                };
                                (o.output.clone(), lbl)
                            })
                            .collect();
                        st.open_dropdown = Some(OpenDropdown {
                            key: "advdisp_output".into(),
                            x: h.x,
                            y: h.y + h.h,
                            w: h.w,
                            options,
                            current: out.output.clone(),
                        });
                        return true;
                    }
                    if key == "advdisp_scale" {
                        let mons = display_layout::active_monitors(&info.outputs, display_layout::session_scale());
                        let cur = st
                            .adv_sel_scales
                            .get(&out.output)
                            .copied()
                            .or_else(|| mons.iter().find(|m| m.output == out.output).map(|m| m.scale));
                        let of = |v: f64| format!("{}={v}", out.output);
                        st.open_dropdown = Some(OpenDropdown {
                            key: "advdisp_scale".into(),
                            x: h.x,
                            y: h.y + h.h,
                            w: h.w,
                            options: display_layout::SCALES
                                .iter()
                                .map(|&v| (of(v), format!("{:.0}%", v * 100.0)))
                                .collect(),
                            current: cur.map(of).unwrap_or_default(),
                        });
                        return true;
                    }
                    let res_list = out.offered_resolutions(exact);
                    let cur_res = st
                        .adv_sel_res
                        .filter(|r| res_list.contains(r))
                        .or_else(|| out.current.as_ref().map(|c| (c.w, c.h)))
                        .or_else(|| res_list.first().copied());
                    if key == "advdisp_res" {
                        let best = res_list.first().copied();
                        let options: Vec<(String, String)> = res_list
                            .iter()
                            .map(|&(rw, rh)| {
                                let k = format!("{rw}x{rh}");
                                let lbl = if Some((rw, rh)) == best {
                                    format!("{rw} × {rh} (Recommended)")
                                } else {
                                    format!("{rw} × {rh}")
                                };
                                (k, lbl)
                            })
                            .collect();
                        let cur_k = cur_res
                            .map(|(rw, rh)| format!("{rw}x{rh}"))
                            .unwrap_or_default();
                        st.open_dropdown = Some(OpenDropdown {
                            key: "advdisp_res".into(),
                            x: h.x,
                            y: h.y + h.h,
                            w: h.w,
                            options,
                            current: cur_k,
                        });
                        return true;
                    }
                    if key == "advdisp_rate" {
                        if let Some((rw, rh)) = cur_res {
                            let rates = out.offered_rates(rw, rh, exact);
                            let cur_rate = st
                                .adv_sel_rate
                                .filter(|r| rates.iter().any(|c| (c - r).abs() < 0.06))
                                .or_else(|| {
                                    out.current.as_ref().and_then(|c| {
                                        if (c.w, c.h) == (rw, rh) {
                                            rates.iter().copied().find(|r| (r - c.rate).abs() < 0.06)
                                        } else {
                                            None
                                        }
                                    })
                                })
                                .or_else(|| rates.first().copied());
                            let options: Vec<(String, String)> = rates
                                .iter()
                                .map(|&r| (format!("{r:.2}"), adv_display::format_rate(r)))
                                .collect();
                            let cur_k = cur_rate.map(|r| format!("{r:.2}")).unwrap_or_default();
                            st.open_dropdown = Some(OpenDropdown {
                                key: "advdisp_rate".into(),
                                x: h.x,
                                y: h.y + h.h,
                                w: h.w,
                                options,
                                current: cur_k,
                            });
                            return true;
                        }
                    }
                }
            }
            return true;
        }
        if handle_live_choice_open(st, key, &h) {
            return true;
        }
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Choice { options, binding } = &item.kind {
                    st.open_dropdown = Some(OpenDropdown {
                        key: key.to_string(),
                        x: h.x,
                        y: h.y + h.h,
                        w: h.w,
                        options: options.clone(),
                        current: binding.read_choice_str(options),
                    });
                    return true;
                }
            }
        }
    }
    if let Some(rest) = id.strip_prefix("mode:") {
        if let Some((which, mode)) = rest.split_once(':') {
            let is_light = mode == "light";
            if which == "shell" {
                st.shell_light = is_light;
            } else {
                st.apps_light = is_light;
            }
            st.apply_theme_write();
            return true;
        }
    }
    if let Some(style_s) = id.strip_prefix("ui_style:") {
        if let Some(style) = UiStyle::from_str_opt(style_s) {
            st.apply_ui_style(style);
            st.status_banner = match style {
                UiStyle::Classic => "Shell & menu style set to Classic.".into(),
                UiStyle::Modern => "Shell & menu style set to Modern (Soft Fluent).".into(),
            };
            return true;
        }
    }
    if let Some(pal_s) = id.strip_prefix("modern_palette:") {
        if pal_s == "studio" {
            st.status_banner = backends::spawn_external("nfua-studio", &["--page", "presets"]);
            return true;
        }
        if let Some(palette) = ModernPaletteId::from_str_opt(pal_s) {
            st.apply_modern_palette(palette);
            st.status_banner = format!("Modern Color Palette set to {}.", palette.display_name());
            return true;
        }
    }
    if let Some(tid) = id.strip_prefix("ptarget:") {
        st.palette_target = tid.to_string();
        return true;
    }
    if let Some(hex) = id.strip_prefix("accent:") {
        if st.palette_target == "accent" {
            st.accent_hex = hex.to_string();
            st.apply_theme_write();
        } else if st.palette_target == "frames" {
            let _ = backends::write_dotted(
                &backends::app_cfg_path("frames", "settings.json"),
                "title_active",
                json!(hex),
            );
            backends::run_detached_owned(
                "nfua-frames".into(),
                vec!["--set".into(), format!("title_active={hex}")],
            );
            st.status_banner = format!("Window frames colour set to {hex}");
        } else if st.palette_target == "taskbar" {
            let _ = backends::write_dotted(&sysdata::taskbar_cfg_path(), "accent", json!(true));
            let _ = backends::write_dotted(&sysdata::taskbar_cfg_path(), "colors.accent", json!(hex));
            backends::run_detached("nfua-taskbar", &["--set", "accent=true"]);
            backends::run_detached_owned(
                "nfua-taskbar".into(),
                vec!["--set".into(), format!("colors.accent={hex}")],
            );
            st.status_banner = format!("Taskbar tint set to {hex}");
        }
        return true;
    }
    if id == "accent_reset" {
        st.accent_hex = "#0078d7".into();
        st.apply_theme_write();
        return true;
    }
    if let Some(wp) = id.strip_prefix("livewp:") {
        let _ = backends::write_dotted(&sysdata::desktop_cfg_path(), "wallpaper.live", json!(wp));
        st.status_banner = format!("Live Wallpaper set to {wp}");
        return true;
    }
    if let Some(fps_s) = id.strip_prefix("livefps:") {
        if let Ok(fps) = fps_s.parse::<i64>() {
            let _ = backends::write_dotted(&sysdata::desktop_cfg_path(), "wallpaper.live_fps", json!(fps));
        }
        return true;
    }
    if id == "livewp_pause_cov" {
        let p = sysdata::desktop_cfg_path();
        let cur = backends::read_dotted(&p, "wallpaper.pause_on_covered")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let _ = backends::write_dotted(&p, "wallpaper.pause_on_covered", json!(!cur));
        return true;
    }
    if id == "livewp_pause_bat" {
        let p = sysdata::desktop_cfg_path();
        let cur = backends::read_dotted(&p, "wallpaper.pause_on_battery")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let _ = backends::write_dotted(&p, "wallpaper.pause_on_battery", json!(!cur));
        return true;
    }
    if let Some(ly) = id.strip_prefix("start_layout:") {
        let _ = backends::write_dotted(&sysdata::startmenu_cfg_path(), "layout", json!(ly));
        backends::run_detached_owned(
            "nfua-startmenu".into(),
            vec!["--set".into(), format!("layout={ly}")],
        );
        return true;
    }
    if let Some(sz) = id.strip_prefix("start_size:") {
        let _ = backends::write_dotted(&sysdata::startmenu_cfg_path(), "size_preset", json!(sz));
        backends::run_detached_owned(
            "nfua-startmenu".into(),
            vec!["--set".into(), format!("size_preset={sz}")],
        );
        return true;
    }
    if id == "font_smoothing_toggle" {
        let next = !backends::read_font_smoothing();
        let _ = backends::write_font_smoothing(next);
        text.set_mode(if next { TextMode::Smooth } else { TextMode::HardPixel });
        return true;
    }
    if id == "font_details_toggle" {
        st.show_font_details = !st.show_font_details;
        return true;
    }
    if id == "update:check" {
        st.trigger_update_recheck();
        return true;
    }
    if let Some(sub) = id.strip_prefix("advdisp:") {
        let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
        match sub {
            "refresh" => {
                st.adv_mode_msg.clear();
                st.status_banner = "Refreshing display telemetry…".into();
                st.trigger_adv_display_refresh();
                return true;
            }
            "verify_link" => {
                st.adv_mode_msg.clear();
                let info = AdvancedDisplayInfo::collect();
                let banner = if info.link.verified {
                    format!("Link verified: {}", info.link.summary)
                } else if info.link.permission_denied {
                    info.link.verify_detail.clone()
                } else if !info.link.verify_detail.is_empty() {
                    format!("Link probe: {} ({})", info.link.verify_detail, info.link.badge)
                } else {
                    format!("Link status: {} — {}", info.link.badge, info.link.summary)
                };
                if let Ok(mut g) = st.async_data.lock() {
                    g.adv_display = Some(info);
                    g.adv_display_loading = false;
                }
                st.adv_mode_msg = banner.clone();
                st.status_banner = banner;
                return true;
            }
            "apply_mode" => {
                st.apply_display_choice();
                return true;
            }
            "toggle_vrr" => {
                if let Some(info) = info_opt {
                    match adv_display::set_vrr(&info, !info.vrr_on) {
                        Ok(msg) => {
                            st.status_banner = msg;
                            st.trigger_adv_display_refresh();
                        }
                        Err(err) => {
                            st.status_banner = err;
                        }
                    }
                }
                return true;
            }
            "toggle_vsync" => {
                if let Some(info) = info_opt {
                    let next = !info.sync_to_vblank.unwrap_or(false);
                    match adv_display::set_nv_switch("SyncToVBlank", next) {
                        Ok(msg) => {
                            st.status_banner = msg;
                            st.trigger_adv_display_refresh();
                        }
                        Err(err) => {
                            st.status_banner = err;
                        }
                    }
                }
                return true;
            }
            "toggle_flipping" => {
                if let Some(info) = info_opt {
                    let next = !info.allow_flipping.unwrap_or(true);
                    match adv_display::set_nv_switch("AllowFlipping", next) {
                        Ok(msg) => {
                            st.status_banner = msg;
                            st.trigger_adv_display_refresh();
                        }
                        Err(err) => {
                            st.status_banner = err;
                        }
                    }
                }
                return true;
            }
            "cap_dec10" | "cap_dec" | "cap_inc" | "cap_inc10" => {
                let cur = info_opt.as_ref().map(|d| d.proton_cap).unwrap_or(0);
                let next = match sub {
                    "cap_inc" => {
                        if cur == 0 {
                            30
                        } else {
                            (cur + 1).min(1000)
                        }
                    }
                    "cap_inc10" => {
                        if cur == 0 {
                            60
                        } else {
                            (cur + 10).min(1000)
                        }
                    }
                    "cap_dec" => {
                        if cur <= 30 {
                            0
                        } else {
                            cur - 1
                        }
                    }
                    "cap_dec10" => {
                        if cur <= 39 {
                            0
                        } else {
                            cur - 10
                        }
                    }
                    _ => cur,
                };
                match adv_display::write_proton_cap(next) {
                    Ok(()) => {
                        st.status_banner = if next == 0 {
                            "Proton frame cap disabled (0 fps).".into()
                        } else {
                            format!("Proton frame cap set to {next} fps (applies at next login).")
                        };
                        st.trigger_adv_display_refresh();
                    }
                    Err(err) => {
                        st.status_banner = err;
                    }
                }
                return true;
            }
            _ => {}
        }
    }
    if let Some(live_act) = id.strip_prefix("live:") {
        if handle_live_action(st, live_act) {
            return true;
        }
    }
    if id == "update:install" {
        st.status_banner = backends::spawn_external("nfua-install", &["--page", "updates"]);
        return true;
    }
    if id == "update:toggle_history" {
        st.show_update_history = !st.show_update_history;
        return true;
    }
    if id == "update:clean" {
        st.status_banner = backends::spawn_external("nfua-cleanup", &[]);
        return true;
    }
    if id == "update:open_app" {
        st.status_banner = backends::spawn_external("nfua-install", &["--page", "updates"]);
        return true;
    }
    if id == "update:patch_notes" {
        st.status_banner = backends::open_url(PATCH_NOTES_URL);
        return true;
    }
    if let Some(slug) = id.strip_prefix("community:") {
        if let Some((_, _, url, _)) = COMMUNITY_LINKS.iter().find(|(s, _, _, _)| *s == slug) {
            st.status_banner = backends::open_url(url);
            return true;
        }
    }
    if let Some(key) = id.strip_prefix("toggle:") {
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Toggle { binding } = &item.kind {
                    let next = !binding.read_bool();
                    let _ = binding.write(json!(next));
                    if key == "settings.show_details" {
                        st.show_details = next;
                    }
                    return true;
                }
            }
        }
    }
    if let Some(key) = id.strip_prefix("slider:") {
        apply_slider_at(st, layout, key, mx);
        st.dragging_slider = Some(key.to_string());
        return true;
    }
    if let Some(key) = id.strip_prefix("num_dec:") {
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Number { min, max, step, binding, .. } = &item.kind {
                    let next = (binding.read_i64() - step).clamp(*min, *max);
                    let _ = binding.write(json!(next));
                    return true;
                }
            }
        }
    }
    if let Some(key) = id.strip_prefix("num_inc:") {
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Number { min, max, step, binding, .. } = &item.kind {
                    let next = (binding.read_i64() + step).clamp(*min, *max);
                    let _ = binding.write(json!(next));
                    return true;
                }
            }
        }
    }
    if let Some(key) = id.strip_prefix("text:") {
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Text { binding, .. } = &item.kind {
                    st.focused_text_key = Some(key.to_string());
                    st.focused_text_buf = binding.read_str();
                    st.focused_text_all = false;
                    return true;
                }
            }
        }
    }
    if let Some(key) = id.strip_prefix("action:") {
        let act = st.page_items.iter().find(|it| it.key == key).and_then(|it| match &it.kind {
            ItemKind::Button { action, .. } | ItemKind::Link { action } => Some(action.clone()),
            _ => None,
        });
        if let Some(a) = act {
            match a {
                ItemAction::OpenPage(pid) => st.navigate_to(ViewMode::Page(pid), true),
                ItemAction::OpenClassicSystem => st.navigate_to(ViewMode::ClassicSystem, true),
                ItemAction::CopySpecs => {
                    let block = st.hw.specs_block(&st.randr_displays);
                    clip.set_text(conn, win, block);
                    st.status_banner = "Copied specs to clipboard.".into();
                }
                ItemAction::Spawn(prog, args) => {
                    st.status_banner = backends::spawn_external(prog, args);
                }
                ItemAction::UnhideStart => {
                    let _ = backends::write_dotted(&sysdata::startmenu_cfg_path(), "hidden", json!([]));
                    backends::run_detached("nfua-startmenu", &["--reload"]);
                    st.status_banner = "The most-used list shows every program again.".into();
                }
            }
            return true;
        }
    }
    if let Some(ck) = id.strip_prefix("classic:") {
        match ck {
            "device" => st.status_banner = backends::spawn_external("nfua-devmgr", &[]),
            "remote" => st.status_banner = backends::spawn_external("nfua-sysprop", &["--tab", "remote"]),
            "protection" => st.status_banner = backends::spawn_external("nfua-sysprop", &["--tab", "protection"]),
            "advanced" => st.status_banner = backends::spawn_external("nfua-sysprop", &["--tab", "advanced"]),
            "change" => st.status_banner = backends::spawn_external("nfua-sysprop", &["--tab", "name"]),
            "security" => st.navigate_to(ViewMode::Page("security"), true),
            "perfinfo" | "perfcard" => st.status_banner = backends::spawn_external("nfua-bench", &[]),
            "syscheck" => st.status_banner = backends::spawn_external("nfua-syscheck", &[]),
            _ => {}
        }
        return true;
    }

    false
}

fn handle_live_dd_pick(st: &mut AppState, key: &str, val: &str) -> bool {
    match key {
        "advdisp_colorspace" => {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            if let Some(info) = info_opt {
                match adv_display::set_color_space(&info, val) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.trigger_adv_display_refresh();
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "advdisp_colorrange" => {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            if let Some(info) = info_opt {
                match adv_display::set_color_range(&info, val) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.trigger_adv_display_refresh();
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "advdisp_bitdepth" => {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            if let Some(info) = info_opt {
                match adv_display::set_bit_depth(&info, val) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.trigger_adv_display_refresh();
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "live_mouse_primary" => {
            let lh = val == "right";
            if let Ok(mut g) = st.async_data.lock() {
                if let Some(m) = g.mouse_state.as_mut() {
                    m.left_handed = lh;
                }
            }
            match sys_backends::set_mouse_left_handed(lh) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            true
        }
        "live_sound_out_dev" | "live_sound_in_dev" => {
            let is_in = key == "live_sound_in_dev";
            match sys_backends::set_sound_default(is_in, val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("sound");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_upd_schedule" | "live_upd_day" | "live_upd_time" | "live_upd_what" | "live_upd_mode" => {
            let opt_k = match key {
                "live_upd_schedule" => "schedule",
                "live_upd_day" => "day",
                "live_upd_time" => "time",
                "live_upd_what" => "what",
                _ => "mode",
            };
            if let Ok(mut g) = st.async_data.lock() {
                if let Some(ua) = g.update_auto.as_mut() {
                    match opt_k {
                        "schedule" => ua.schedule = val.to_string(),
                        "day" => ua.day = val.parse().unwrap_or(0),
                        "time" => ua.time = val.to_string(),
                        "what" => ua.what = val.to_string(),
                        "mode" => ua.mode = val.to_string(),
                        _ => {}
                    }
                }
            }
            match sys_backends::set_update_auto_option(opt_k, val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("update_auto");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_bat_charge_limit" => {
            if let Ok(pct) = val.parse::<i64>() {
                match sys_backends::set_charge_limit(pct) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.refresh_live_async("battery");
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "live_dt_clock" => {
            match sys_backends::set_region_format("clock", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_dt_week" => {
            match sys_backends::set_region_format("week_start", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_reg_country" => {
            match sys_backends::set_region_format("country", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_reg_locale" => {
            match sys_backends::set_region_locale(val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_reg_date_fmt" => {
            match sys_backends::set_region_format("date_format", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_reg_units" => {
            match sys_backends::set_region_format("units", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_lang_display" => {
            match sys_backends::set_display_language(val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_xkb_layouts" => {
            match sys_backends::set_xkb_layouts(val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_xkb_switch" => {
            match sys_backends::set_xkb_switch_option(val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        other if other.starts_with("live_defapp:") => {
            let cat_id = &other["live_defapp:".len()..];
            if let Some(spec) = sys_backends::DEFAULT_APP_CATEGORIES
                .iter()
                .find(|c| c.id == cat_id)
            {
                match sys_backends::set_default_app(val, spec.mimes) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.refresh_live_async("defaultapps");
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        _ => false,
    }
}

fn handle_live_choice_open(st: &mut AppState, key: &str, h: &render::HitRect) -> bool {
    let mk_dd = |options: Vec<(String, String)>, current: String| OpenDropdown {
        key: key.to_string(),
        x: h.x,
        y: h.y + h.h,
        w: h.w,
        options,
        current,
    };
    let snap = st.async_data.lock().map(|g| g.clone()).unwrap_or_default();
    match key {
        "advdisp_colorspace" => {
            let cur = snap
                .adv_display
                .as_ref()
                .map(|i| i.link.color_space_code.clone())
                .unwrap_or_else(|| "0".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("0".into(), "RGB".into()),
                    ("2".into(), "YCbCr 4:4:4".into()),
                    ("1".into(), "YCbCr 4:2:2".into()),
                ],
                cur,
            ));
            true
        }
        "advdisp_colorrange" => {
            let cur = snap
                .adv_display
                .as_ref()
                .map(|i| i.link.color_range_code.clone())
                .unwrap_or_else(|| "0".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("0".into(), "Full (0–255)".into()),
                    ("1".into(), "Limited (16–235)".into()),
                ],
                cur,
            ));
            true
        }
        "advdisp_bitdepth" => {
            if let Some(ref info) = snap.adv_display {
                if info.nvidia_active && info.has_nvidia_settings {
                    st.open_dropdown = Some(mk_dd(
                        vec![
                            ("0".into(), "Auto".into()),
                            ("1".into(), "6-bit".into()),
                            ("2".into(), "8-bit".into()),
                            ("3".into(), "10-bit".into()),
                        ],
                        info.link.dither_depth_code.clone(),
                    ));
                } else {
                    st.open_dropdown = Some(mk_dd(
                        vec![
                            ("8".into(), "8-bit".into()),
                            ("10".into(), "10-bit".into()),
                            ("12".into(), "12-bit".into()),
                        ],
                        info.link.max_bpc_prop.unwrap_or(8).to_string(),
                    ));
                }
            }
            true
        }
        "live_mouse_primary" => {
            let cur = if snap.mouse_state.as_ref().is_some_and(|m| m.left_handed) {
                "right"
            } else {
                "left"
            };
            st.open_dropdown = Some(mk_dd(
                vec![("left".into(), "Left".into()), ("right".into(), "Right".into())],
                cur.into(),
            ));
            true
        }
        "live_sound_out_dev" => {
            if let Some(ref snd) = snap.sound_state {
                let opts: Vec<(String, String)> = snd
                    .outputs
                    .iter()
                    .map(|d| (d.name.clone(), d.title.clone()))
                    .collect();
                let cur = snd
                    .current_output()
                    .map(|d| d.name.clone())
                    .unwrap_or_default();
                if !opts.is_empty() {
                    st.open_dropdown = Some(mk_dd(opts, cur));
                }
            }
            true
        }
        "live_sound_in_dev" => {
            if let Some(ref snd) = snap.sound_state {
                let opts: Vec<(String, String)> = snd
                    .inputs
                    .iter()
                    .map(|d| (d.name.clone(), d.title.clone()))
                    .collect();
                let cur = snd
                    .current_input()
                    .map(|d| d.name.clone())
                    .unwrap_or_default();
                if !opts.is_empty() {
                    st.open_dropdown = Some(mk_dd(opts, cur));
                }
            }
            true
        }
        "live_upd_schedule" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.schedule.clone())
                .unwrap_or_else(|| "daily".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("daily".into(), "Every day".into()),
                    ("weekly".into(), "Once a week".into()),
                ],
                cur,
            ));
            true
        }
        "live_upd_day" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.day.to_string())
                .unwrap_or_else(|| "0".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("0".into(), "Monday".into()),
                    ("1".into(), "Tuesday".into()),
                    ("2".into(), "Wednesday".into()),
                    ("3".into(), "Thursday".into()),
                    ("4".into(), "Friday".into()),
                    ("5".into(), "Saturday".into()),
                    ("6".into(), "Sunday".into()),
                ],
                cur,
            ));
            true
        }
        "live_upd_time" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.time.clone())
                .unwrap_or_else(|| "03:30".into());
            let mut opts: Vec<(String, String)> = ["02:00", "03:00", "03:30", "04:00", "05:00", "12:00", "22:00"]
                .iter()
                .map(|t| ((*t).to_string(), (*t).to_string()))
                .collect();
            if !opts.iter().any(|(k, _)| k == &cur) {
                opts.insert(0, (cur.clone(), cur.clone()));
            }
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        "live_upd_what" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.what.clone())
                .unwrap_or_else(|| "security".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("security".into(), "Security updates only".into()),
                    ("all".into(), "All updates".into()),
                ],
                cur,
            ));
            true
        }
        "live_upd_mode" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.mode.clone())
                .unwrap_or_else(|| "notify".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("notify".into(), "Check and tell me".into()),
                    ("install".into(), "Check and install".into()),
                ],
                cur,
            ));
            true
        }
        "live_bat_charge_limit" => {
            if let Some(ref b) = snap.battery_state {
                let opts: Vec<(String, String)> = b
                    .charge_limit_choices
                    .iter()
                    .map(|&p| {
                        let lbl = if p == 100 {
                            "100% (no limit)".to_string()
                        } else if p == 80 {
                            "80% (recommended)".to_string()
                        } else {
                            format!("{p}%")
                        };
                        (p.to_string(), lbl)
                    })
                    .collect();
                let cur = b.charge_limit_current.unwrap_or(100).to_string();
                st.open_dropdown = Some(mk_dd(opts, cur));
            }
            true
        }
        "live_dt_clock" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.clock_mode.clone())
                .unwrap_or_else(|| "system".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("system".into(), "Follow regional format".into()),
                    ("24".into(), "24-hour".into()),
                    ("12".into(), "12-hour (AM / PM)".into()),
                ],
                cur,
            ));
            true
        }
        "live_dt_week" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.week_start.clone())
                .unwrap_or_else(|| "system".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("system".into(), "Follow regional format".into()),
                    ("monday".into(), "Monday".into()),
                    ("sunday".into(), "Sunday".into()),
                    ("saturday".into(), "Saturday".into()),
                ],
                cur,
            ));
            true
        }
        "live_reg_country" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.region_country.clone())
                .unwrap_or_else(|| "UA".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("UA".into(), "Ukraine".into()),
                    ("US".into(), "United States".into()),
                    ("GB".into(), "United Kingdom".into()),
                    ("DE".into(), "Germany".into()),
                    ("PL".into(), "Poland".into()),
                    ("CA".into(), "Canada".into()),
                    ("FR".into(), "France".into()),
                    ("JP".into(), "Japan".into()),
                    ("system".into(), "Match system locale".into()),
                ],
                cur,
            ));
            true
        }
        "live_reg_locale" => {
            let (cur, mut locs) = snap
                .timelang_state
                .as_ref()
                .map(|t| (t.region_dates.clone(), t.installed_locales.clone()))
                .unwrap_or_else(|| ("system".into(), Vec::new()));
            for common in ["en_US.UTF-8", "en_GB.UTF-8", "uk_UA.UTF-8", "de_DE.UTF-8", "pl_PL.UTF-8"] {
                if !locs.iter().any(|l| l == common) {
                    locs.push(common.to_string());
                }
            }
            let mut opts = vec![("system".into(), "Follow system locale".into())];
            for l in locs {
                opts.push((l.clone(), l));
            }
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        "live_reg_date_fmt" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.region_date_fmt.clone())
                .unwrap_or_else(|| "DD.MM.YYYY".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("DD.MM.YYYY".into(), "DD.MM.YYYY (02.12.2026)".into()),
                    ("YYYY-MM-DD".into(), "YYYY-MM-DD (2026-12-02)".into()),
                    ("MM/DD/YYYY".into(), "MM/DD/YYYY (12/02/2026)".into()),
                    ("DD/MM/YYYY".into(), "DD/MM/YYYY (02/12/2026)".into()),
                ],
                cur,
            ));
            true
        }
        "live_reg_units" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.region_units.clone())
                .unwrap_or_else(|| "metric".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("metric".into(), "Metric (km, °C, kg)".into()),
                    ("imperial".into(), "Imperial (mi, °F, lb)".into()),
                ],
                cur,
            ));
            true
        }
        "live_lang_display" => {
            let (cur, mut locs) = snap
                .timelang_state
                .as_ref()
                .map(|t| (t.display_language.clone(), t.installed_locales.clone()))
                .unwrap_or_else(|| ("en_US.UTF-8".into(), Vec::new()));
            for common in ["en_US.UTF-8", "en_GB.UTF-8", "uk_UA.UTF-8", "de_DE.UTF-8", "pl_PL.UTF-8"] {
                if !locs.iter().any(|l| l == common) {
                    locs.push(common.to_string());
                }
            }
            if !cur.is_empty() && !locs.iter().any(|l| l == &cur) {
                locs.insert(0, cur.clone());
            }
            let opts: Vec<(String, String)> = locs.into_iter().map(|l| (l.clone(), l)).collect();
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        "live_xkb_layouts" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.xkb_layout.clone())
                .unwrap_or_else(|| "us,ua".into());
            let mut opts = vec![
                ("us,ua".into(), "English (US) + Ukrainian (us,ua)".into()),
                ("us".into(), "English (US) only (us)".into()),
                ("us,de".into(), "English (US) + German (us,de)".into()),
                ("us,pl".into(), "English (US) + Polish (us,pl)".into()),
                ("us,fr".into(), "English (US) + French (us,fr)".into()),
                ("gb,ua".into(), "English (UK) + Ukrainian (gb,ua)".into()),
            ];
            if !cur.is_empty() && !opts.iter().any(|(k, _)| k == &cur) {
                opts.insert(0, (cur.clone(), cur.clone()));
            }
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        "live_xkb_switch" => {
            let cur_opt = snap
                .timelang_state
                .as_ref()
                .map(|t| t.xkb_options.as_str())
                .unwrap_or("");
            let cur = if cur_opt.contains("grp:alt_shift_toggle") {
                "grp:alt_shift_toggle"
            } else if cur_opt.contains("grp:win_space_toggle") {
                "grp:win_space_toggle"
            } else if cur_opt.contains("grp:caps_toggle") {
                "grp:caps_toggle"
            } else {
                "ctrl_shift_release"
            };
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("ctrl_shift_release".into(), "Ctrl + Shift on release (NFUA ctrl-shift-layout)".into()),
                    ("grp:alt_shift_toggle".into(), "Alt + Shift".into()),
                    ("grp:win_space_toggle".into(), "Win + Space".into()),
                    ("grp:caps_toggle".into(), "Caps Lock".into()),
                ],
                cur.into(),
            ));
            true
        }
        other if other.starts_with("live_defapp:") => {
            let cat_id = &other["live_defapp:".len()..];
            if let Some(ref rows) = snap.default_apps {
                if let Some(row) = rows.iter().find(|r| r.id == cat_id) {
                    if !row.options.is_empty() {
                        st.open_dropdown = Some(mk_dd(row.options.clone(), row.current_desktop.clone()));
                    }
                }
            }
            true
        }
        _ => false,
    }
}

fn handle_live_action(st: &mut AppState, act: &str) -> bool {
    match act {
        "defapps_lock" => {
            match default_lock::set_locked(!default_lock::is_locked()) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            true
        }
        "mouse_middle_paste" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let m = g.mouse_state.as_mut()?;
                    m.middle_paste = !m.middle_paste;
                    Some(m.middle_paste)
                })
                .unwrap_or(false);
            match sys_backends::set_mouse_middle_paste(next) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            true
        }
        "scroll_enabled" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let m = g.mouse_state.as_mut()?;
                    m.scroll_enabled = !m.scroll_enabled;
                    Some(m.scroll_enabled)
                })
                .unwrap_or(true);
            match sys_backends::set_scroll_enabled(next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("mouse");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "scroll_mod_once" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let m = g.mouse_state.as_mut()?;
                    m.scroll_modifier_once = !m.scroll_modifier_once;
                    Some(m.scroll_modifier_once)
                })
                .unwrap_or(true);
            match sys_backends::set_scroll_key("modifier_once", if next { "true" } else { "false" }) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("mouse");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "upd_auto_toggle" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let u = g.update_auto.as_mut()?;
                    u.enabled = !u.enabled;
                    Some(u.enabled)
                })
                .unwrap_or(false);
            match sys_backends::set_update_auto_enabled(next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("update_auto");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "sound_out_mute" | "sound_in_mute" => {
            let is_in = act == "sound_in_mute";
            let target = st.async_data.lock().ok().and_then(|mut g| {
                let snd = g.sound_state.as_mut()?;
                let list = if is_in { &mut snd.inputs } else { &mut snd.outputs };
                let idx = list.iter().position(|d| d.is_default).unwrap_or(0);
                let dev = list.get_mut(idx)?;
                dev.mute = !dev.mute;
                Some((dev.name.clone(), dev.mute))
            });
            if let Some((name, mute)) = target {
                match sys_backends::set_sound_mute(is_in, &name, mute) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
            }
            true
        }
        "smooth_gaming" => {
            let on = st.async_data.lock().ok().and_then(|g| g.framepace.as_ref().map(framepace::State::on));
            if let Some(on) = on {
                match framepace::set(!on) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
                st.refresh_live_async("framepace");
            }
            true
        }
        "vfx_drag" | "vfx_resize" => {
            let is_drag = act == "vfx_drag";
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let v = g.vfx_state.as_mut()?;
                    if is_drag {
                        v.show_drag = !v.show_drag;
                        Some(v.show_drag)
                    } else {
                        v.show_resize = !v.show_resize;
                        Some(v.show_resize)
                    }
                })
                .unwrap_or(true);
            let prop = if is_drag { "/general/box_move" } else { "/general/box_resize" };
            match sys_backends::set_visual_effect_box(prop, next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("vfx");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "a11y_sticky" | "a11y_slow" | "a11y_bounce" | "a11y_mouse" => {
            let prop = match act {
                "a11y_sticky" => "/StickyKeys",
                "a11y_slow" => "/SlowKeys",
                "a11y_bounce" => "/BounceKeys",
                _ => "/MouseKeys",
            };
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let a = g.a11y_kb_state.as_mut()?;
                    let slot = match act {
                        "a11y_sticky" => &mut a.sticky_keys,
                        "a11y_slow" => &mut a.slow_keys,
                        "a11y_bounce" => &mut a.bounce_keys,
                        _ => &mut a.mouse_keys,
                    };
                    *slot = !*slot;
                    Some(*slot)
                })
                .unwrap_or(false);
            match sys_backends::set_a11y_key(prop, next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("a11y_kb");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "autoplay_toggle" => {
            let tb_path = sysdata::taskbar_cfg_path();
            let cur = backends::read_dotted(&tb_path, "drives.autoplay")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "ask".into());
            let next = if cur == "nothing" { "ask" } else { "nothing" };
            let _ = backends::write_dotted(&tb_path, "drives.autoplay", json!(next));
            backends::run_detached_owned(
                "nfua-taskbar".into(),
                vec!["--set".into(), format!("drives.autoplay={next}")],
            );
            st.status_banner = format!("AutoPlay set to {next}.");
            true
        }
        "gpu_pl_dec" | "gpu_pl_inc" | "gpu_pl_apply" | "gpu_pl_reset" => {
            let gpu_opt = st.async_data.lock().ok().and_then(|g| g.gpu_power.clone());
            if let Some(gpu) = gpu_opt {
                let lo = gpu.min_w.ceil() as u32;
                let hi = (gpu.max_w.floor() as u32).max(lo);
                let cur = st.gpu_pl_draft.unwrap_or(gpu.current_w.round() as u32);
                match act {
                    "gpu_pl_dec" => st.gpu_pl_draft = Some(cur.saturating_sub(10).max(lo)),
                    "gpu_pl_inc" => st.gpu_pl_draft = Some((cur + 10).min(hi)),
                    "gpu_pl_reset" => {
                        let def = gpu.default_w.round() as u32;
                        st.gpu_pl_draft = Some(def);
                        match sys_backends::set_gpu_power_limit(def) {
                            Ok(msg) => {
                                st.status_banner = msg;
                                st.refresh_live_async("gpu_power");
                            }
                            Err(e) => st.status_banner = e,
                        }
                    }
                    "gpu_pl_apply" => {
                        let w = cur.clamp(lo, hi);
                        match sys_backends::set_gpu_power_limit(w) {
                            Ok(msg) => {
                                st.status_banner = msg;
                                st.refresh_live_async("gpu_power");
                            }
                            Err(e) => st.status_banner = e,
                        }
                    }
                    _ => {}
                }
            }
            true
        }
        "bat_saver" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let b = g.battery_state.as_mut()?;
                    let nv = !b.saver_on.unwrap_or(false);
                    b.saver_on = Some(nv);
                    Some(nv)
                })
                .unwrap_or(false);
            match sys_backends::set_battery_saver(next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("battery");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "mit_pick_on" => {
            st.mit_draft = Some(true);
            true
        }
        "mit_pick_off" => {
            st.mit_draft = Some(false);
            true
        }
        "mit_apply" => {
            let want = st.mit_draft.unwrap_or_else(|| {
                st.async_data
                    .lock()
                    .ok()
                    .and_then(|g| g.mitigations.as_ref().map(|m| m.next_boot))
                    .unwrap_or(true)
            });
            match sys_backends::set_mitigations(want) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("mitigations");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "signin_autologin" => {
            let info = st.async_data.lock().ok().and_then(|g| {
                let acc = g.accounts_state.as_ref()?;
                let uname = acc
                    .me
                    .as_ref()
                    .map(|m| m.username.clone())
                    .unwrap_or_else(|| env::var("USER").unwrap_or_default());
                Some((!acc.autologin_on_for_me(), uname))
            });
            if let Some((next_on, uname)) = info {
                match sys_backends::set_autologin(next_on, &uname) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.refresh_live_async("accounts");
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "dt_ntp" | "dt_local_rtc" => {
            let is_ntp = act == "dt_ntp";
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let t = g.timelang_state.as_mut()?;
                    if is_ntp {
                        t.ntp = !t.ntp;
                        Some(t.ntp)
                    } else {
                        t.local_rtc = !t.local_rtc;
                        Some(t.local_rtc)
                    }
                })
                .unwrap_or(false);
            let res = if is_ntp {
                sys_backends::set_ntp(next)
            } else {
                sys_backends::set_local_rtc(next)
            };
            match res {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "tp_enabled" | "tp_tap" | "tp_natural" | "tp_dwt" => {
            let prop = match act {
                "tp_enabled" => sys_backends::TP_ENABLED,
                "tp_tap" => sys_backends::TP_TAP,
                "tp_natural" => sys_backends::TP_NATURAL,
                _ => sys_backends::TP_DWT,
            };
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let tp = g.touchpad_state.as_mut()?;
                    let slot = match act {
                        "tp_enabled" => &mut tp.enabled,
                        "tp_tap" => &mut tp.tap_to_click,
                        "tp_natural" => &mut tp.natural_scroll,
                        _ => &mut tp.disable_while_typing,
                    };
                    *slot = !*slot;
                    Some(*slot)
                })
                .unwrap_or(true);
            match sys_backends::set_touchpad_prop(prop, next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("touchpad");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        other if other.starts_with("notif_sender:") => {
            let rest = &other["notif_sender:".len()..];
            let Some((idx_s, mode_s)) = rest.rsplit_once(':') else {
                return false;
            };
            let Ok(idx) = idx_s.parse::<usize>() else {
                return false;
            };
            let target_mode = match mode_s {
                "on" => sys_backends::NotifSenderMode::On,
                "quiet" => sys_backends::NotifSenderMode::Quiet,
                "off" => sys_backends::NotifSenderMode::Off,
                _ => return false,
            };
            let res = st.async_data.lock().ok().and_then(|mut g| {
                let ns = g.notif_senders.as_mut()?;
                let app = ns.senders.get(idx)?.clone();
                Some(sys_backends::apply_notif_sender_mode(&app, target_mode, ns))
            });
            match res {
                Some(Ok(msg)) => st.status_banner = msg,
                Some(Err(e)) => st.status_banner = e,
                None => return false,
            }
            true
        }
        _ => false,
    }
}

fn run_gui(
    initial_mode: ViewMode,
    standalone: bool,
    shot_path: Option<PathBuf>,
) -> i32 {
    let t_start = Instant::now();
    shm_surface::configure_glibc_allocator();
    install_signals();

    let is_classic = initial_mode == ViewMode::ClassicSystem;
    let app_id = if is_classic {
        "nfua-settings-system"
    } else {
        "nfua-settings"
    };
    let sock_path = ipc::socket_path(app_id, false);
    let keys = backends::own_key_table();

    // Single-instance lock & IPC server (skipped for --standalone / --shot)
    let _inst_lock: Option<InstanceLock>;
    let mut ipc_server: Option<LineServer>;
    if !standalone && shot_path.is_none() {
        match InstanceLock::acquire_app(app_id) {
            Ok(Some(lock)) => {
                _inst_lock = Some(lock);
                ipc_server = LineServer::bind(&sock_path).ok().flatten();
            }
            Ok(None) => {
                let req = match initial_mode {
                    ViewMode::ClassicSystem => "SHOW".to_string(),
                    ViewMode::Home => "PAGE\t".to_string(),
                    ViewMode::Page(p) => format!("PAGE\t{p}"),
                    ViewMode::MouseProperties(tab) => format!("SHOW\t{}", tab.id()),
                };
                if let AskResult::Reply(r) = ipc::ask(&sock_path, &req, Duration::from_secs(3)) {
                    return if r.starts_with("NOPAGE") { 2 } else { 0 };
                }
                _inst_lock = None;
                ipc_server = None;
            }
            Err(_) => {
                _inst_lock = None;
                ipc_server = None;
            }
        }
    } else {
        _inst_lock = None;
        ipc_server = None;
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-settings-rs: X11 connection failed: {e}");
            return 1;
        }
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    // Layout-aware text input (Ukrainian group, AltGr, Caps Lock) for the search box and text
    // fields; shortcuts keep using the physical group-0 keys above.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut text_keys = xkb::CoreKeymap::from_connection(&conn);
    let mut level3 = xkb::level3_mask(&conn, &text_keys);

    let (def_w, def_h, min_w, min_h, geom_key) = if is_classic {
        (CLASSIC_W, CLASSIC_H, 720, 420, "classic-system")
    } else {
        (FIRST_W, FIRST_H, 500, 400, "main")
    };
    let def_pw = ((def_w as f32) * scale).round() as u32;
    let def_ph = ((def_h as f32) * scale).round() as u32;
    let min_pw = ((min_w as f32) * scale).round() as u32;
    let min_ph = ((min_h as f32) * scale).round() as u32;

    let geom_store = WindowGeomStore::for_app("settings").ok();
    let saved = if shot_path.is_some() {
        SavedGeom::new(80, 60, def_pw, def_ph, false, scale)
    } else {
        geom_store
            .as_ref()
            .and_then(|gs| gs.load(geom_key, scale))
            .unwrap_or_else(|| SavedGeom::new(80, 60, def_pw, def_ph, false, scale))
    };
    let (wx, wy, mut cur_w, mut cur_h) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_pw, min_ph,
    );

    let win_res = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        cur_w,
        cur_h,
        min_pw,
        min_ph,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    );
    let Ok(win_ctx) = win_res else {
        eprintln!("nfua-settings-rs: failed to create X11 window");
        return 1;
    };
    let win = win_ctx.window;
    let root = win_ctx.root;
    let gc = win_ctx.gc;
    let depth = win_ctx.depth;
    let wm_delete = win_ctx.wm_delete_window;

    let title = if is_classic { "System" } else { "Settings" };
    window_geom::set_window_title(&conn, win, title);
    window_geom::set_wm_class(&conn, win, app_id, "NFUASettings");

    let wake = WakePipe::new();
    let wake_r = wake.as_ref().map(|w| w.read_fd).unwrap_or(-1);
    let wake_w = wake.as_ref().map(|w| w.write_fd).unwrap_or(-1);

    let screen_height_px = conn.setup().roots[screen_num].height_in_pixels as u32;
    let mut state = AppState::load(initial_mode, &conn, root, screen_height_px, wake_w);

    // For automated --shot captures of async pages, wait briefly so live data paints
    if shot_path.is_some() {
        let limit = Duration::from_millis(2000);
        let wt = Instant::now();
        while wt.elapsed() < limit {
            let ready = state.async_data.lock().ok().is_some_and(|g| match initial_mode {
                ViewMode::Page("update") => g.updates.is_some() && g.update_auto.is_some(),
                ViewMode::Page("appsfeatures") => g.apps_cache.is_some(),
                ViewMode::Page("storage") => !g.drives.is_empty(),
                ViewMode::Page("advanced-display") => g.adv_display.is_some(),
                ViewMode::Page("display") => g.adv_display.is_some() && g.brightness.is_some(),
                ViewMode::Page("mouse") => g.mouse_state.is_some(),
                ViewMode::Page("sound") => g.sound_state.is_some(),
                ViewMode::Page("visual-effects") => g.vfx_state.is_some(),
                ViewMode::Page("a11y-keyboard") => g.a11y_kb_state.is_some(),
                ViewMode::Page("batterysaver") => g.battery_state.is_some(),
                ViewMode::Page("performance") => g.mitigations.is_some() && g.mem_zram.is_some(),
                ViewMode::Page("signin" | "yourinfo" | "otherusers") => g.accounts_state.is_some(),
                ViewMode::Page("dateandtime" | "region" | "region-formats" | "language" | "keyboard-layouts") => {
                    g.timelang_state.is_some()
                }
                ViewMode::Page("defaultapps" | "defaultapps-filetype" | "defaultapps-protocol") => {
                    g.default_apps.is_some()
                }
                ViewMode::Page("network") => g.network_state.is_some(),
                ViewMode::Page("gaming-compat") => g.adv_display.is_some() && g.steam_shader.is_some(),
                ViewMode::Page("gaming-gamemode" | "gaming-presets") => g.gaming_status.is_some(),
                ViewMode::Page("gaming-latency") => g.framepace.is_some(),
                ViewMode::Page("touchpad") => g.touchpad_state.is_some(),
                ViewMode::Page("bluetooth") => g.bluetooth_state.is_some(),
                ViewMode::Page("notifications") => g.notif_senders.is_some(),
                _ => true,
            });
            if ready {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    let font_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("nfua-settings-rs: no usable font engine (FreeType / fontconfig missing)");
        return 1;
    };
    text.set_mode(font_mode);
    let mut assets = SettingsAssets::new();
    let mut surface = ShmSurface::new(&conn);
    surface.ensure_size(&conn, cur_w, cur_h);

    let mut layout = paint_state(&mut surface, &mut text, &mut assets, &mut state, scale);
    if shot_path.is_some() {
        if let Ok(sc_s) = env::var("NFUA_SETTINGS_SHOT_SCROLL") {
            if let Ok(sc_px) = sc_s.trim().parse::<i32>() {
                state.scroll_y = ((sc_px as f32) * scale).round() as i32;
                layout = paint_state(&mut surface, &mut text, &mut assets, &mut state, scale);
            }
        }
    }

    // Present BEFORE or right with map_window -> ZERO uncomposited flash!
    let _ = conn.map_window(win);
    let _ = surface.present(&conn, win, gc, depth);
    let _ = conn.flush();
    let first_paint_ms = (t_start.elapsed().as_secs_f64() * 100000.0).round() / 100.0;

    if let Some(ref sp) = shot_path {
        let _ = save_surface_png(&surface, sp);
        let up_ms = state
            .async_data
            .lock()
            .ok()
            .and_then(|g| g.updates.as_ref().map(|u| u.parse_ms))
            .unwrap_or(0.0);
        println!(
            "{}",
            json!({
                "page": state.current_page_id_str(),
                "first_paint_ms": first_paint_ms,
                "update_parse_ms": up_ms,
                "shot": sp.display().to_string(),
            })
        );
        surface.release(&conn);
        return 0;
    }

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-settings-rs: clipboard setup failed: {e}");
            return 1;
        }
    };
    let mut page_watcher = PageWatcher::new(state.mode, &state.page_items);
    let mut cur_smoothing = theme::font_smoothing();

    let xfd = conn.stream().as_raw_fd();
    let ipc_fd = ipc_server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    shm_surface::trim_heap();
    let mut queued_ev: Option<Event> = None;

    while !STOP.load(Ordering::SeqCst) {
        let mut need_repaint = state.tick_display(Instant::now());

        // 1. Drain IPC requests
        if let Some(ref mut srv) = ipc_server {
            let mut should_quit = false;
            let mut raise_win = false;
            let _ = srv.poll_once(|line, _pid| {
                if line.trim() == ipc::PING {
                    return None;
                }
                let cur_settings = std::cell::RefCell::new(state.own_settings_map());
                let mut pending_apply: Vec<(String, Value)> = Vec::new();
                let cur_page = state.current_page_id_str().to_string();
                let is_light = state.apps_light;
                let cur_ui_style = state.ui_style;
                let cur_modern_palette = state.modern_palette;
                let hook_reply = cli::serve_hook(
                    line,
                    &keys,
                    || cur_settings.borrow().clone(),
                    |k, v| {
                        cur_settings.borrow_mut().insert(k.to_string(), v.clone());
                        pending_apply.push((k.to_string(), v));
                        Ok(())
                    },
                    || {
                        let mut m = Map::new();
                        m.insert("running".into(), json!(true));
                        m.insert("visible".into(), json!(true));
                        m.insert("page".into(), json!(cur_page));
                        m.insert("theme".into(), json!(if is_light { "light" } else { "dark" }));
                        m.insert("ui_style".into(), json!(cur_ui_style.as_str()));
                        m.insert("modern_palette".into(), json!(cur_modern_palette.as_str()));
                        m.insert("has_light".into(), json!(true));
                        m
                    },
                );
                if let Some(reply) = hook_reply {
                    for (k, v) in pending_apply {
                        let _ = state.apply_own_key(&k, &v);
                        need_repaint = true;
                    }
                    return Some(reply);
                }
                let trimmed = line.trim();
                let (cmd, arg) = trimmed
                    .split_once('\t')
                    .map(|(c, a)| (c.trim(), a.trim()))
                    .unwrap_or((trimmed, ""));
                let resp = match cmd {
                    "QUIT" => {
                        should_quit = true;
                        "OK".into()
                    }
                    "SHOW" => {
                        state.refresh_live();
                        raise_win = true;
                        need_repaint = true;
                        "OK".into()
                    }
                    "PAGE" => {
                        raise_win = true;
                        if arg.is_empty() || arg.eq_ignore_ascii_case("home") {
                            state.navigate_to(ViewMode::Home, true);
                            need_repaint = true;
                            "OK".into()
                        } else if catalog::is_classic_system_arg(arg) {
                            state.navigate_to(ViewMode::ClassicSystem, true);
                            need_repaint = true;
                            "OK".into()
                        } else if let Some(p) = catalog::find_page(arg) {
                            state.navigate_to(ViewMode::Page(p.id), true);
                            need_repaint = true;
                            "OK".into()
                        } else {
                            "NOPAGE".into()
                        }
                    }
                    _ => "OK".into(),
                };
                Some(resp)
            });
            if raise_win {
                window_geom::raise_and_activate(&conn, root, win);
            }
            if should_quit {
                STOP.store(true, Ordering::SeqCst);
            }
        }

        // 2. Drain X11 events (coalescing MotionNotify to eliminate hover/drag flicker!)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Some(ev) = queued_ev.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            match ev {
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                Event::XkbNewKeyboardNotify(_) | Event::XkbMapNotify(_) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                Event::Unknown(ref raw) if xkb_event.is_some_and(|code| xkb::is_xkb_keymap_change(raw, code)) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                Event::Expose(_) => need_repaint = true,
                Event::ConfigureNotify(e) if e.window == win => {
                    let nw = (e.width as u32).max(min_pw);
                    let nh = (e.height as u32).max(min_ph);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surface.ensure_size(&conn, cur_w, cur_h);
                        need_repaint = true;
                    }
                }
                Event::ClientMessage(cm)
                    if wm_delete != 0 && cm.data.as_data32()[0] == wm_delete =>
                {
                    STOP.store(true, Ordering::SeqCst);
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(sc_ev) => {
                    clip.handle_selection_clear(&sc_ev);
                }
                Event::LeaveNotify(_) => {
                    if state.hover_id.is_some() {
                        state.hover_id = None;
                        cursors.set(&conn, win, CursorKind::Arrow);
                        need_repaint = true;
                    }
                }
                Event::MotionNotify(mn) => {
                    last_motion = Some((mn.event_x as i32, mn.event_y as i32));
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    let was_sb = state.dragging_scrollbar.is_some()
                        || state.dragging_sidebar_scrollbar.is_some();
                    state.dragging_slider = None;
                    state.dragging_scrollbar = None;
                    state.dragging_sidebar_scrollbar = None;
                    if was_sb {
                        need_repaint = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        // Inherit global nfua-scroll 3x bursts directly without coalescing
                        let step = ((48.0 * scale).round() as i32).max(24);
                        let over_sidebar = matches!(state.mode, ViewMode::Page(_))
                            && (bp.event_x as i32) < layout.sidebar_nav_w
                            && state.sidebar_max_scroll > 0;
                        if over_sidebar {
                            state.ensure_sidebar_active_visible = false;
                            if dir > 0 {
                                let ns = (state.sidebar_scroll_y - step).max(0);
                                if ns != state.sidebar_scroll_y {
                                    state.sidebar_scroll_y = ns;
                                    need_repaint = true;
                                }
                            } else if dir < 0 {
                                let ns = (state.sidebar_scroll_y + step).min(state.sidebar_max_scroll);
                                if ns != state.sidebar_scroll_y {
                                    state.sidebar_scroll_y = ns;
                                    need_repaint = true;
                                }
                            }
                        } else if dir > 0 {
                            let ns = (state.scroll_y - step).max(0);
                            if ns != state.scroll_y {
                                state.scroll_y = ns;
                                need_repaint = true;
                            }
                        } else if dir < 0 {
                            let ns = (state.scroll_y + step).min(state.max_scroll);
                            if ns != state.scroll_y {
                                state.scroll_y = ns;
                                need_repaint = true;
                            }
                        }
                    } else if bp.detail == 1 {
                        if handle_click(
                            &mut state,
                            &layout,
                            bp.event_x as i32,
                            bp.event_y as i32,
                            &conn,
                            win,
                            &mut clip,
                            &mut text,
                        ) {
                            need_repaint = true;
                        }
                    } else if bp.detail == 8 {
                        // Mouse Back button
                        state.go_back();
                        need_repaint = true;
                    }
                }
                Event::KeyPress(e) => {
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    let ks = pkeys.group0_keysym(e.detail);
                    let typed = typed_text_char(&text_keys, level3, e.detail, u16::from(e.state), ctrl || alt);

                    if state.display_pending.is_some() {
                        if ks == XK_ESCAPE {
                            state.finish_display(false);
                            need_repaint = true;
                        }
                    } else if ks == XK_F1 {
                        let light_now = state.apps_light;
                        let mut repaint_cb = || {
                            let _ = surface.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        dialogs::show_about_dialog(
                            &conn,
                            screen_num,
                            win,
                            &mut text,
                            scale,
                            light_now,
                            &AboutInfo {
                                app_name: "NFUA Settings",
                                version: "1.0.0 (Native Rust)",
                                summary: "Fast native X11 Settings Hub & Classic Control Panel > System.",
                                bullets: &[
                                    "12 categories & 66 sub-pages matching SETTINGS-MAP.md",
                                    "Sub-millisecond search & zero-stall async system probes",
                                    "Live Wallpapers Phase 2 & Classic System ELO Card",
                                ],
                                shortcuts: &[
                                    ("Ctrl+F", "Find a setting"),
                                    ("Alt+Left / Backspace", "Go back"),
                                    ("F5", "Refresh live settings"),
                                    ("F1", "About NFUA Settings"),
                                    ("Esc", "Close search / Exit"),
                                ],
                                footer: "NFUA OS — Public Domain (Unlicense / CC0 1.0)",
                            },
                            &mut repaint_cb,
                        );
                        need_repaint = true;
                    } else if ks == XK_F5 {
                        state.refresh_live();
                        need_repaint = true;
                    } else if ctrl && (ks == b'f' as u32 || ks == b'F' as u32) {
                        state.search_focused = true;
                        state.focused_text_key = None;
                        need_repaint = true;
                    } else if alt && ks == XK_LEFT {
                        state.go_back();
                        need_repaint = true;
                    } else if ks == XK_ESCAPE {
                        if state.open_dropdown.is_some() {
                            state.open_dropdown = None;
                            need_repaint = true;
                        } else if !state.search_text.is_empty() {
                            state.search_text.clear();
                            state.search_hits.clear();
                            need_repaint = true;
                        } else if state.focused_text_key.is_some() {
                            state.focused_text_key = None;
                            need_repaint = true;
                        } else {
                            STOP.store(true, Ordering::SeqCst);
                        }
                    } else if state.search_focused {
                        if ctrl && (ks == b'a' as u32 || ks == b'A' as u32) {
                            state.search_all = !state.search_text.is_empty();
                            need_repaint = true;
                        } else if ks == XK_BACKSPACE {
                            text_edit_backspace(&mut state.search_text, &mut state.search_all);
                            state.update_search();
                            need_repaint = true;
                        } else if ks == XK_DOWN && !state.search_hits.is_empty() {
                            state.search_sel = (state.search_sel + 1).min(state.search_hits.len() - 1);
                            need_repaint = true;
                        } else if ks == XK_UP {
                            state.search_sel = state.search_sel.saturating_sub(1);
                            need_repaint = true;
                        } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                            if let Some(sh) = state.search_hits.get(state.search_sel).cloned() {
                                if sh.page_id == "system-classic" {
                                    state.navigate_to(ViewMode::ClassicSystem, true);
                                } else {
                                    state.navigate_to(ViewMode::Page(sh.page_id), true);
                                }
                                need_repaint = true;
                            }
                        } else if ctrl && (ks == b'v' as u32 || ks == b'V' as u32) {
                            if let Some(pasted) =
                                clip.read_text(&conn, win, false, Duration::from_millis(150))
                            {
                                let clean: String = pasted.chars().filter(|c| *c >= ' ').take(80).collect();
                                text_edit_insert(&mut state.search_text, &mut state.search_all, &clean);
                                state.update_search();
                                need_repaint = true;
                            }
                        } else if let Some(ch) = typed {
                            text_edit_insert(&mut state.search_text, &mut state.search_all, ch.encode_utf8(&mut [0; 4]));
                            state.update_search();
                            need_repaint = true;
                        }
                    } else if state.focused_text_key.is_some() {
                        if ctrl && (ks == b'a' as u32 || ks == b'A' as u32) {
                            state.focused_text_all = !state.focused_text_buf.is_empty();
                            need_repaint = true;
                        } else if ks == XK_BACKSPACE {
                            text_edit_backspace(&mut state.focused_text_buf, &mut state.focused_text_all);
                            need_repaint = true;
                        } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                            commit_focused_text(&mut state);
                            need_repaint = true;
                        } else if ctrl && (ks == b'v' as u32 || ks == b'V' as u32) {
                            if let Some(pasted) =
                                clip.read_text(&conn, win, false, Duration::from_millis(150))
                            {
                                let clean: String = pasted.chars().filter(|c| *c >= ' ').take(200).collect();
                                text_edit_insert(&mut state.focused_text_buf, &mut state.focused_text_all, &clean);
                                need_repaint = true;
                            }
                        } else if let Some(ch) = typed {
                            text_edit_insert(&mut state.focused_text_buf, &mut state.focused_text_all, ch.encode_utf8(&mut [0; 4]));
                            need_repaint = true;
                        }
                    } else if ks == XK_BACKSPACE {
                        state.go_back();
                        need_repaint = true;
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced MotionNotify once per frame (zero hover/drag flicker!)
        if let Some((mx, my)) = last_motion {
            if let Some(grab_off) = state.dragging_sidebar_scrollbar {
                let prev = state.sidebar_scroll_y;
                apply_sidebar_scrollbar_drag(&mut state, &layout, my, grab_off);
                if state.sidebar_scroll_y != prev {
                    need_repaint = true;
                }
            } else if let Some(grab_off) = state.dragging_scrollbar {
                let prev = state.scroll_y;
                apply_scrollbar_drag(&mut state, &layout, my, grab_off);
                if state.scroll_y != prev {
                    need_repaint = true;
                }
            } else if let Some(ref skey) = state.dragging_slider.clone() {
                apply_slider_at(&mut state, &layout, skey, mx);
                need_repaint = true;
            } else {
                let top_hit = layout.hits.iter().rev().find(|h| h.contains(mx, my));
                let new_hover = top_hit.map(|h| h.id.clone());
                let want_cursor = top_hit.map(|h| h.cursor).unwrap_or(CursorKind::Arrow);
                cursors.set(&conn, win, want_cursor);
                if new_hover != state.hover_id {
                    state.hover_id = new_hover;
                    need_repaint = true;
                }
            }
        }

        // Keep live PageWatcher synced with the active page's bound config files
        page_watcher.sync_mode(state.mode, &state.page_items);

        if need_repaint {
            if state.randr_displays.is_empty()
                && matches!(
                    state.mode,
                    ViewMode::Page("display" | "advanced-display" | "about")
                )
            {
                state.randr_displays = probe_randr_summary(&conn, root);
            }
            page_watcher.snapshot_sigs();
            layout = paint_state(&mut surface, &mut text, &mut assets, &mut state, scale);
            let _ = surface.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }

        // Never sleep in poll(2) if x11rb already buffered an event in userspace!
        if let Ok(Some(ev)) = conn.poll_for_event() {
            queued_ev = Some(ev);
            continue;
        }

        // 3. Poll X11 + IPC + async wake pipe + inotify PageWatcher cleanly (0% idle CPU!)
        let mut pfds = Vec::with_capacity(4);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if ipc_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: ipc_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            if let Some(ref srv) = ipc_server {
                for cfd in srv.client_fds() {
                    pfds.push(libc::pollfd {
                        fd: cfd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }
        }
        if wake_r >= 0 {
            pfds.push(libc::pollfd {
                fd: wake_r,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let watch_fd = page_watcher.fd();
        if watch_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: watch_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let timeout = idle_poll_timeout_ms(
            state.display_pending.is_some(),
            wake_r >= 0,
            page_watcher.fully_covered(),
        );
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        let mut async_or_ext_changed = false;
        if n > 0 {
            if let Some(ref wp) = wake {
                if pfds.iter().any(|p| p.fd == wp.read_fd && (p.revents & libc::POLLIN) != 0) {
                    wp.drain();
                    async_or_ext_changed = true;
                }
            }
        }
        // Check for any external config/theme/font changes (instant via inotify + mtime fallback)
        if page_watcher.poll_changed() {
            state.refresh_live();
            let sm = theme::font_smoothing();
            if sm != cur_smoothing {
                cur_smoothing = sm;
                text.set_mode(match sm {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
            }
            async_or_ext_changed = true;
        }
        if async_or_ext_changed {
            layout = paint_state(&mut surface, &mut text, &mut assets, &mut state, scale);
            let _ = surface.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }
    }

    // Closing is no "Keep changes".
    state.finish_display(false);

    // Save exact outer window geometry on close (drift-free at 200% HiDPI!)
    if let Some(ref gs) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
            let maxd = window_geom::is_maximized(&conn, win);
            let _ = gs.save(geom_key, SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }

    cursors.release(&conn);
    surface.release(&conn);
    0
}

fn handle_cli_hooks(args: &[String], is_classic: bool) -> Option<i32> {
    let app_id = if is_classic {
        "nfua-settings-system"
    } else {
        "nfua-settings"
    };
    let sock = ipc::socket_path(app_id, false);
    let cfg = backends::own_cfg_path();
    let keys: KeyTable = backends::own_key_table();

    if args.iter().any(|a| a == "--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return Some(0);
    }

    // Route `ui_style` and `modern_palette` reads/writes to `~/.config/nfua/shell/theme.json`
    // (preserving `apps`, `shell`, `accent`, `modern_colors`, and sibling keys) when Settings
    // is stopped, and forward via IPC when running.
    if let Some(idx) = args.iter().position(|a| cli::HOOKS.contains(&a.as_str())) {
        let op = args[idx].as_str();
        let rest = &args[idx + 1..];
        match op {
            "--status" => {
                let mut st = cli::query_status(
                    &keys,
                    Some(&sock),
                    &cfg,
                    || {
                        let th = theme::current_theme();
                        let style = backends::read_ui_style();
                        let palette = backends::read_modern_palette();
                        let mut m = Map::new();
                        m.insert("running".into(), json!(false));
                        m.insert("visible".into(), json!(false));
                        m.insert("page".into(), Value::Null);
                        m.insert("resident".into(), json!(false));
                        m.insert("idle_rss_mb".into(), json!(0.0));
                        m.insert(
                            "theme".into(),
                            json!(if th.apps_mode == ThemeMode::Light {
                                "light"
                            } else {
                                "dark"
                            }),
                        );
                        m.insert("ui_style".into(), json!(style.as_str()));
                        m.insert("modern_palette".into(), json!(palette.as_str()));
                        m.insert("has_light".into(), json!(true));
                        m
                    },
                    || ipc::lock_pid(app_id),
                );
                if let Some(Value::Object(settings)) = st.get_mut("settings") {
                    settings.insert(
                        "ui_style".into(),
                        json!(backends::read_ui_style().as_str()),
                    );
                    settings.insert(
                        "modern_palette".into(),
                        json!(backends::read_modern_palette().as_str()),
                    );
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&Value::Object(st))
                        .unwrap_or_else(|_| "{}".into())
                );
                return Some(cli::OK);
            }
            "--get" if rest.len() == 1 && matches!(rest[0].as_str(), "ui_style" | "modern_palette") => {
                let key = rest[0].as_str();
                let fallback = || match key {
                    "ui_style" => backends::read_ui_style().as_str(),
                    _ => backends::read_modern_palette().as_str(),
                };
                match ipc::ask(&sock, &format!("GET {key}"), Duration::from_millis(800)) {
                    AskResult::Reply(r) if r.starts_with("OK") => {
                        let tail = r[2..].trim();
                        if tail.is_empty() {
                            println!("\"{}\"", fallback());
                        } else {
                            println!("{tail}");
                        }
                    }
                    _ => {
                        println!("\"{}\"", fallback());
                    }
                }
                return Some(cli::OK);
            }
            "--set" => {
                let multi = rest.len() >= 2 && rest.iter().all(|a| a.contains('='));
                if multi
                    && rest
                        .iter()
                        .any(|a| a.starts_with("ui_style=") || a.starts_with("modern_palette="))
                {
                    let mut pairs = Map::new();
                    for arg in rest {
                        let (k, v) = arg.split_once('=').unwrap();
                        if pairs.contains_key(k) {
                            eprintln!("{app_id}: --set: a key is given twice");
                            return Some(cli::USAGE);
                        }
                        pairs.insert(k.to_string(), Value::String(v.to_string()));
                    }
                    let values = match keys.parse_many(&pairs) {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("{app_id}: {e} (nothing was changed)");
                            return Some(cli::REFUSED);
                        }
                    };
                    let wire = format!(
                        "SETMANY {}",
                        serde_json::to_string(&Value::Object(pairs))
                            .unwrap_or_else(|_| "{}".into())
                    );
                    match ipc::ask(&sock, &wire, Duration::from_secs(5)) {
                        AskResult::NoServer => {
                            let mut other = Map::new();
                            for (k, v) in &values {
                                if k == "ui_style" {
                                    if let Some(s) = v.as_str().and_then(UiStyle::from_str_opt) {
                                        if let Err(e) = backends::write_ui_style(s) {
                                            eprintln!("{app_id}: cannot write ui_style: {e}");
                                            return Some(cli::REFUSED);
                                        }
                                    }
                                } else if k == "modern_palette" {
                                    if let Some(p) =
                                        v.as_str().and_then(ModernPaletteId::from_str_opt)
                                    {
                                        if let Err(e) = backends::write_modern_palette(p) {
                                            eprintln!(
                                                "{app_id}: cannot write modern_palette: {e}"
                                            );
                                            return Some(cli::REFUSED);
                                        }
                                    }
                                } else {
                                    other.insert(k.clone(), v.clone());
                                }
                            }
                            if !other.is_empty() {
                                if let Err(e) = config::merge_write(&cfg, &other, &[], false) {
                                    eprintln!("{app_id}: cannot write the settings: {e}");
                                    return Some(cli::REFUSED);
                                }
                            }
                            println!(
                                "{}",
                                serde_json::to_string(&Value::Object(values))
                                    .unwrap_or_else(|_| "{}".into())
                            );
                            return Some(cli::OK);
                        }
                        AskResult::Reply(r) if r.starts_with("OK") => {
                            let tail = r[2..].trim();
                            if tail.is_empty() {
                                println!(
                                    "{}",
                                    serde_json::to_string(&Value::Object(values))
                                        .unwrap_or_else(|_| "{}".into())
                                );
                            } else {
                                println!("{tail}");
                            }
                            return Some(cli::OK);
                        }
                        AskResult::Reply(r) => {
                            let msg = r.trim().strip_prefix("ERR ").unwrap_or(r.trim());
                            eprintln!("{app_id}: {msg} (nothing was changed)");
                            return Some(cli::REFUSED);
                        }
                        AskResult::NoReply => {
                            eprintln!(
                                "{app_id}: the running app did not answer (nothing was changed)"
                            );
                            return Some(cli::REFUSED);
                        }
                    }
                }
                let single_theme: Option<(&str, &str)> = if rest.len() == 1 {
                    rest[0]
                        .strip_prefix("ui_style=")
                        .map(|v| ("ui_style", v))
                        .or_else(|| {
                            rest[0]
                                .strip_prefix("modern_palette=")
                                .map(|v| ("modern_palette", v))
                        })
                } else if rest.len() == 2
                    && matches!(rest[0].as_str(), "ui_style" | "modern_palette")
                {
                    Some((rest[0].as_str(), rest[1].as_str()))
                } else {
                    None
                };
                if let Some((theme_key, raw_val)) = single_theme {
                    let parsed =
                        match keys.parse(theme_key, &Value::String(raw_val.to_string())) {
                            Ok(v) => v,
                            Err(e) => {
                                eprintln!("{app_id}: {e}");
                                return Some(cli::REFUSED);
                            }
                        };
                    let parsed_str = parsed.as_str().unwrap_or("");
                    let wire = format!(
                        "SET {theme_key} {}",
                        serde_json::to_string(parsed_str).unwrap_or_else(|_| "\"\"".into())
                    );
                    match ipc::ask(&sock, &wire, Duration::from_secs(5)) {
                        AskResult::NoServer => {
                            let wr = if theme_key == "ui_style" {
                                let style =
                                    UiStyle::from_str_opt(parsed_str).unwrap_or(UiStyle::Classic);
                                backends::write_ui_style(style)
                            } else {
                                let palette = ModernPaletteId::from_str_opt(parsed_str)
                                    .unwrap_or(ModernPaletteId::TitaniumNeon);
                                backends::write_modern_palette(palette)
                            };
                            if let Err(e) = wr {
                                eprintln!("{app_id}: cannot write {theme_key}: {e}");
                                return Some(cli::REFUSED);
                            }
                            println!(
                                "{}",
                                serde_json::to_string(&parsed).unwrap_or_else(|_| "\"\"".into())
                            );
                            return Some(cli::OK);
                        }
                        AskResult::Reply(r) if r.starts_with("OK") => {
                            let tail = r[2..].trim();
                            if tail.is_empty() {
                                println!(
                                    "{}",
                                    serde_json::to_string(&parsed)
                                        .unwrap_or_else(|_| "\"\"".into())
                                );
                            } else {
                                println!("{tail}");
                            }
                            return Some(cli::OK);
                        }
                        AskResult::Reply(r) => {
                            let msg = r.trim().strip_prefix("ERR ").unwrap_or(r.trim());
                            eprintln!("{app_id}: {msg}");
                            return Some(cli::REFUSED);
                        }
                        AskResult::NoReply => {
                            eprintln!("{app_id}: the running app did not answer");
                            return Some(cli::REFUSED);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    cli::run_hooks(
        args,
        app_id,
        &keys,
        Some(&sock),
        &cfg,
        false,
        || {
            let th = theme::current_theme();
            let style = backends::read_ui_style();
            let palette = backends::read_modern_palette();
            let mut m = Map::new();
            m.insert("running".into(), json!(false));
            m.insert("visible".into(), json!(false));
            m.insert("page".into(), Value::Null);
            m.insert("resident".into(), json!(false));
            m.insert("idle_rss_mb".into(), json!(0.0));
            m.insert(
                "theme".into(),
                json!(if th.apps_mode == ThemeMode::Light {
                    "light"
                } else {
                    "dark"
                }),
            );
            m.insert("ui_style".into(), json!(style.as_str()));
            m.insert("modern_palette".into(), json!(palette.as_str()));
            m.insert("has_light".into(), json!(true));
            m
        },
        || ipc::lock_pid(app_id),
        &mut out,
        &mut err,
    )
}

/// Parse CLI launch arguments into an initial `ViewMode` (or error exit code 2).
pub fn resolve_initial_mode(args: &[String]) -> Result<ViewMode, String> {
    if args.iter().any(|a| a == "--mouse") {
        let mut tab = mouseprops::MouseTab::Buttons;
        let mut i = 0;
        while i < args.len() {
            if args[i] == "--tab" {
                let Some(val) = args.get(i + 1) else {
                    return Err(
                        "nfua-settings: --tab needs a tab name (buttons, pointers, options, wheel, hardware)"
                            .into(),
                    );
                };
                tab = mouseprops::MouseTab::parse(val).ok_or_else(|| {
                    format!(
                        "nfua-settings: unknown mouse tab {val:?} (expected: buttons, pointers, options, wheel, hardware)"
                    )
                })?;
                i += 2;
                continue;
            } else if let Some(val) = args[i].strip_prefix("--tab=") {
                tab = mouseprops::MouseTab::parse(val).ok_or_else(|| {
                    format!(
                        "nfua-settings: unknown mouse tab {val:?} (expected: buttons, pointers, options, wheel, hardware)"
                    )
                })?;
            }
            i += 1;
        }
        return Ok(ViewMode::MouseProperties(tab));
    }

    if let Some(pos) = args.iter().position(|a| a == "--control") {
        let sub = args
            .get(pos + 1)
            .map(String::as_str)
            .filter(|s| !s.starts_with("--"));
        return match sub {
            Some("appearance") => Ok(ViewMode::Page("colours")),
            _ => Ok(ViewMode::ClassicSystem),
        };
    }

    let is_classic_flag = args
        .iter()
        .any(|a| matches!(a.as_str(), "--classic-system" | "--system" | "--control-panel"));
    if is_classic_flag {
        return Ok(ViewMode::ClassicSystem);
    }

    let mut page_arg: Option<String> = None;
    if let Some(pos) = args.iter().position(|a| a == "--page") {
        if let Some(val) = args.get(pos + 1) {
            page_arg = Some(val.clone());
        } else {
            return Err("nfua-settings: --page needs a name (see --list-pages)".into());
        }
    } else {
        // Positional [PAGE] argument (ignoring values belonging to --shot / --page / --control / --tab)
        let mut skip_next = false;
        for a in args {
            if skip_next {
                skip_next = false;
                continue;
            }
            if a == "--shot" || a == "--page" || a == "--control" || a == "--tab" {
                skip_next = true;
                continue;
            }
            if !a.starts_with("--") {
                page_arg = Some(a.clone());
                break;
            }
        }
    }

    if let Some(ref pa) = page_arg {
        if pa.eq_ignore_ascii_case("home") || pa.eq_ignore_ascii_case("ms-settings:home") {
            Ok(ViewMode::Home)
        } else if pa.eq_ignore_ascii_case("main.cpl") {
            Ok(ViewMode::MouseProperties(mouseprops::MouseTab::Buttons))
        } else if catalog::is_classic_system_arg(pa) {
            Ok(ViewMode::ClassicSystem)
        } else if let Some(p) = catalog::find_page(pa) {
            Ok(ViewMode::Page(p.id))
        } else {
            eprintln!("nfua-settings: unknown page {pa:?} (see --list-pages)");
            Ok(ViewMode::Home)
        }
    } else {
        Ok(ViewMode::Home)
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-settings-rs 1.0.0");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: nfua-settings-rs [PAGE | --page NAME | --classic-system | --system | \
             --control [SUB] | --control-panel | --mouse [--tab buttons|pointers|options|wheel|hardware] | \
             --project | --list-pages [--json] | --status | --get KEY | --set KEY=VAL | --keys [--json] | \
             --quit | --standalone | --bench-update | --shot PATH | --version | --help]"
        );
        return;
    }
    if args.iter().any(|a| a == "--apply-display-mode") {
        let dry_run = args.iter().any(|a| a == "--dry-run");
        println!("{}", display_layout::apply_saved(dry_run));
        return;
    }
    if args.iter().any(|a| a == "--project") {
        let _ = backends::spawn_external("nfua-project", &[]);
        return;
    }
    if args.iter().any(|a| a == "--bench-update") {
        let up = sysdata::load_update_status();
        println!(
            "{}",
            json!({
                "installed_packages": up.installed_packages,
                "pending_updates": up.pending_updates,
                "history_entries": up.history.len(),
                "parse_ms": up.parse_ms,
            })
        );
        return;
    }
    if args.iter().any(|a| a == "--list-pages") {
        if args.iter().any(|a| a == "--json") {
            println!(
                "{}",
                serde_json::to_string_pretty(&catalog::list_pages_json()).unwrap_or_default()
            );
        } else {
            for c in &catalog::CATEGORIES {
                println!("{}", c.title);
                for p in catalog::pages_in_category(c.id) {
                    if p.aliases.is_empty() {
                        println!("  {:24} {}", p.id, p.title);
                    } else {
                        println!("  {:24} {}   (also: {})", p.id, p.title, p.aliases.join(", "));
                    }
                }
            }
        }
        return;
    }

    let is_mouse_flag = args.iter().any(|a| a == "--mouse");
    let is_classic_flag = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--classic-system" | "--system" | "--control-panel" | "--control"
        )
    });
    let standalone = args.iter().any(|a| a == "--standalone");

    if !standalone {
        if is_mouse_flag {
            if let Some(rc) = mouseprops::handle_mouse_cli_hooks(&args) {
                std::process::exit(rc);
            }
        } else if let Some(rc) = handle_cli_hooks(&args, is_classic_flag) {
            std::process::exit(rc);
        }
    }

    let shot = args
        .iter()
        .position(|a| a == "--shot")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    let initial_mode = match resolve_initial_mode(&args) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    let _ = paths::home_dir();
    if let ViewMode::MouseProperties(tab) = initial_mode {
        std::process::exit(mouseprops::run_mouseprops_gui(tab, standalone, shot));
    }
    std::process::exit(run_gui(initial_mode, standalone, shot));
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use crate::backends::{SettingHook, StorageRoot};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TempEnv {
        root: PathBuf,
        prev_cfg: Option<String>,
        prev_rt: Option<String>,
        prev_data: Option<String>,
        prev_dry: Option<String>,
        prev_ui_style: Option<String>,
        prev_theme_file: Option<String>,
    }

    impl TempEnv {
        fn new(tag: &str) -> Self {
            let root = env::temp_dir().join(format!(
                "nfua-rust-lab-settings-audit-{tag}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            let cfg = root.join("cfg");
            let rt = root.join("run");
            let data = root.join("data");
            fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
            fs::create_dir_all(cfg.join("nfua/settings")).unwrap();
            fs::create_dir_all(&rt).unwrap();
            fs::create_dir_all(&data).unwrap();
            let prev_cfg = env::var("XDG_CONFIG_HOME").ok();
            let prev_rt = env::var("XDG_RUNTIME_DIR").ok();
            let prev_data = env::var("XDG_DATA_HOME").ok();
            let prev_dry = env::var("NFUA_SETTINGS_DRY_RUN").ok();
            let prev_ui_style = env::var("NFUA_SHELL_UI_STYLE").ok();
            let prev_theme_file = env::var("NFUA_SHELL_THEME_FILE").ok();
            env::set_var("XDG_CONFIG_HOME", &cfg);
            env::set_var("XDG_RUNTIME_DIR", &rt);
            env::set_var("XDG_DATA_HOME", &data);
            env::set_var("NFUA_SETTINGS_DRY_RUN", "1");
            env::remove_var("NFUA_SHELL_UI_STYLE");
            env::remove_var("NFUA_SHELL_THEME_FILE");
            Self {
                root,
                prev_cfg,
                prev_rt,
                prev_data,
                prev_dry,
                prev_ui_style,
                prev_theme_file,
            }
        }
    }

    impl Drop for TempEnv {
        fn drop(&mut self) {
            let restore = |k: &str, v: &Option<String>| match v {
                Some(s) => env::set_var(k, s),
                None => env::remove_var(k),
            };
            restore("XDG_CONFIG_HOME", &self.prev_cfg);
            restore("XDG_RUNTIME_DIR", &self.prev_rt);
            restore("XDG_DATA_HOME", &self.prev_data);
            restore("NFUA_SETTINGS_DRY_RUN", &self.prev_dry);
            restore("NFUA_SHELL_UI_STYLE", &self.prev_ui_style);
            restore("NFUA_SHELL_THEME_FILE", &self.prev_theme_file);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn test_cli_control_mouse_and_cpl_aliases() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(resolve_initial_mode(&s(&["--control"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--control", "home"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--control", "all"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--control", "hardware"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--control", "appearance"])).unwrap(), ViewMode::Page("colours"));
        assert_eq!(resolve_initial_mode(&s(&["--page", "control"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--classic-system"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--system"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Buttons)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse", "--tab", "pointers"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Pointers)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse", "--tab=wheel"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Wheel)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse", "--tab", "options"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Options)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse", "--tab", "hardware"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Hardware)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--page", "main.cpl"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Buttons)
        );
        assert!(resolve_initial_mode(&s(&["--mouse", "--tab"])).is_err());
        assert!(resolve_initial_mode(&s(&["--mouse", "--tab", "bogus"])).is_err());
        assert_eq!(resolve_initial_mode(&s(&["--page", "nusrmgr.cpl"])).unwrap(), ViewMode::Page("yourinfo"));
        assert_eq!(resolve_initial_mode(&s(&["--page", "netplwiz"])).unwrap(), ViewMode::Page("otherusers"));
        assert_eq!(resolve_initial_mode(&s(&["--page", "ncpa.cpl"])).unwrap(), ViewMode::Page("network"));
        assert_eq!(resolve_initial_mode(&s(&["--page", "sdclt"])).unwrap(), ViewMode::Page("backup"));
    }

    #[test]
    fn test_all_bindings_roundtrip_with_exact_json_types_and_preserve_siblings() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("bindings");
        let hw = HardwareInfo::default();
        let mut binding_count = 0usize;

        for p in catalog::PAGES {
            for item in catalog::build_page_items(p.id, &hw) {
                match &item.kind {
                    ItemKind::Toggle { binding } => {
                        binding_count += 1;
                        let target = !binding.default_val.as_bool().unwrap_or(false);
                        let pth = binding.path();
                        backends::write_dotted(&pth, "__sibling_sentinel__", json!("keep-me")).unwrap();
                        binding.write(json!(target)).unwrap();
                        let got = backends::read_dotted(&pth, binding.key).unwrap();
                        assert!(got.is_boolean(), "toggle {} must write JSON bool, got {got:?}", item.key);
                        assert_eq!(got, json!(target), "toggle {} round-trip mismatch", item.key);
                        assert_eq!(
                            backends::read_dotted(&pth, "__sibling_sentinel__"),
                            Some(json!("keep-me")),
                            "toggle {} clobbered sibling key",
                            item.key
                        );
                    }
                    ItemKind::Choice { options, binding } => {
                        binding_count += 1;
                        assert!(!options.is_empty(), "choice {} has no options", item.key);
                        let (pick_k, _) = &options[options.len() - 1];
                        let typed = binding.parse_choice_value(pick_k);
                        if binding.default_val.is_i64() {
                            assert!(typed.is_i64(), "int choice {} must write JSON int, got {typed:?}", item.key);
                        } else if binding.default_val.is_f64() {
                            assert!(typed.is_f64(), "float choice {} must write JSON float, got {typed:?}", item.key);
                        } else {
                            assert!(typed.is_string(), "string choice {} must write JSON string, got {typed:?}", item.key);
                        }
                        binding.write(typed.clone()).unwrap();
                        assert_eq!(binding.read(), typed, "choice {} round-trip mismatch", item.key);
                        assert_eq!(binding.read_choice_str(options), *pick_k, "choice {} read_choice_str mismatch", item.key);
                    }
                    ItemKind::Slider { min, max, binding, .. }
                    | ItemKind::Number { min, max, binding, .. } => {
                        binding_count += 1;
                        let mid = (*min + *max) / 2;
                        binding.write(json!(mid)).unwrap();
                        let got = backends::read_dotted(&binding.path(), binding.key).unwrap();
                        assert!(got.is_i64(), "numeric {} must write JSON int, got {got:?}", item.key);
                        assert_eq!(binding.read_i64(), mid, "numeric {} round-trip mismatch", item.key);
                    }
                    ItemKind::Text { binding, .. } => {
                        binding_count += 1;
                        binding.write(json!("22:15")).unwrap();
                        assert_eq!(binding.read_str(), "22:15", "text {} round-trip mismatch", item.key);
                    }
                    _ => {}
                }
            }
        }
        assert!(binding_count >= 90, "expected >= 90 audited bindings, got {binding_count}");

        // Verify nested sibling preservation (e.g. wallpaper.live must not wipe wallpaper.mode)
        let desk = sysdata::desktop_cfg_path();
        backends::write_dotted(&desk, "wallpaper.mode", json!("picture")).unwrap();
        backends::write_dotted(&desk, "wallpaper.style", json!("fit")).unwrap();
        backends::write_dotted(&desk, "wallpaper.live", json!("aurora-silk")).unwrap();
        assert_eq!(backends::read_dotted(&desk, "wallpaper.mode"), Some(json!("picture")));
        assert_eq!(backends::read_dotted(&desk, "wallpaper.style"), Some(json!("fit")));
        assert_eq!(backends::read_dotted(&desk, "wallpaper.live"), Some(json!("aurora-silk")));
    }

    #[test]
    fn test_audited_contracts_and_spawn_flags() {
        let hw = HardwareInfo::default();
        let known_bins: HashSet<&str> = [
            "nfua-accounts", "nfua-actioncenter", "nfua-alttab", "nfua-backup", "nfua-bench",
            "nfua-cleanup", "nfua-clipboard", "nfua-copydialog", "nfua-desktop", "nfua-devices",
            "nfua-devmgr", "nfua-eventviewer", "nfua-explorer", "nfua-firewall", "nfua-fontmgr",
            "nfua-gamemode", "nfua-games", "nfua-import", "nfua-install", "nfua-lockscreen",
            "nfua-network", "nfua-notepad", "nfua-overlay", "nfua-paint", "nfua-phonelink",
            "nfua-photoviewer", "nfua-power", "nfua-presets", "nfua-programs", "nfua-project",
            "nfua-resmon", "nfua-restore", "nfua-security", "nfua-settings", "nfua-sharing",
            "nfua-snip", "nfua-sound", "nfua-startup", "nfua-studio", "nfua-syscheck",
            "nfua-sysprop", "nfua-taskbar", "nfua-taskmgr", "nfua-tray", "nfua-welcome",
            "nvidia-settings", "xfce4-display-settings", "xfce4-keyboard-settings",
            "xfce4-mime-settings",
        ]
        .into_iter()
        .collect();

        let mut found_checks = 0usize;
        for p in catalog::PAGES {
            for item in catalog::build_page_items(p.id, &hw) {
                match (&item.key, &item.kind) {
                    (&"desktop.icon_size", ItemKind::Choice { binding, .. }) => {
                        assert!(binding.default_val.is_i64());
                        found_checks += 1;
                    }
                    (&"tm.themeMode", ItemKind::Choice { options, .. }) => {
                        assert!(options.iter().any(|(k, _)| k == "white"));
                        assert!(!options.iter().any(|(k, _)| k == "light"));
                        found_checks += 1;
                    }
                    (&"np.theme", ItemKind::Choice { binding, .. }) => {
                        assert_eq!(binding.file, "settings.json");
                        found_checks += 1;
                    }
                    (&"ao.np_wrap", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.file, binding.key), ("settings.json", "wrap"));
                        found_checks += 1;
                    }
                    (&"ao.np_bar", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.file, binding.key), ("settings.json", "statusbar"));
                        found_checks += 1;
                    }
                    (&"ao.snip_bar", _) => {
                        panic!("bogus ao.snip_bar (post_capture_bar) must stay removed");
                    }
                    (&"sound.mixer", ItemKind::Link { action: ItemAction::Spawn(prog, args) }) => {
                        assert_eq!(*prog, "nfua-taskbar");
                        assert_eq!(*args, &["--mixer"]);
                        found_checks += 1;
                    }
                    (&"autoplay.tray_icon", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.app, binding.key), ("taskbar", "drives.enabled"));
                        found_checks += 1;
                    }
                    (&"exp.ext", ItemKind::Toggle { binding }) => {
                        assert_eq!(binding.key, "show_ext");
                        found_checks += 1;
                    }
                    (&"display.scale", ItemKind::Choice { binding, .. }) => {
                        assert!(binding.default_val.is_f64());
                        found_checks += 1;
                    }
                    (&"display.nightlight" | &"nightlight.on", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.app, binding.file, binding.key), ("osd", "nightlight-state.json", "on"));
                        assert!(matches!(binding.hook, SettingHook::OnOff { cmd: "nfua-osd", .. }));
                        found_checks += 1;
                    }
                    (&"power.display_off" | &"power.sleep_after", ItemKind::Choice { binding, .. }) => {
                        assert!(binding.default_val.is_i64());
                        found_checks += 1;
                    }
                    (&"clock.week_start", ItemKind::Choice { binding, .. }) => {
                        assert!(binding.default_val.is_i64());
                        found_checks += 1;
                    }
                    (&"gaming.gamemode", ItemKind::Toggle { binding }) => {
                        assert_eq!(binding.root, StorageRoot::Runtime);
                        assert_eq!((binding.app, binding.file, binding.key), ("gamemode", "state.json", "on"));
                        assert!(matches!(binding.hook, SettingHook::OnOff { cmd: "nfua-gamemode", .. }));
                        found_checks += 1;
                    }
                    (&"gaming.cpu_mode", ItemKind::Choice { binding, .. }) => {
                        assert_eq!((binding.app, binding.file), ("gamemode", "settings.json"));
                        found_checks += 1;
                    }
                    (&"gaming.ov.quality", ItemKind::Choice { options, .. }) => {
                        assert!(!options.iter().any(|(k, _)| k == "lossless"));
                        assert!(options.iter().any(|(k, _)| k == "low"));
                        found_checks += 1;
                    }
                    (&"gaming.pre.osd" | &"gaming.auto_fps_sync" | &"display.auto_fps_sync", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.app, binding.file), ("presets", "settings.json"));
                        found_checks += 1;
                    }
                    (&"voice.model" | &"dictate.model", ItemKind::Choice { binding, .. }) => {
                        assert_eq!(binding.file, "settings.json");
                        found_checks += 1;
                    }
                    (&"frames.corners", ItemKind::Choice { binding, .. }) => {
                        assert_eq!(binding.file, "settings.json");
                        assert!(binding.default_val.is_i64());
                        found_checks += 1;
                    }
                    (_, ItemKind::Button { action: ItemAction::Spawn(prog, args), .. })
                    | (_, ItemKind::Link { action: ItemAction::Spawn(prog, args) }) => {
                        assert!(known_bins.contains(prog), "unknown spawned binary {prog} on page {}", p.id);
                        if *prog == "nfua-accounts" {
                            assert_ne!(*args, &["--password"], "nfua-accounts requires --dialog password");
                        }
                    }
                    _ => {}
                }
            }
        }
        assert!(found_checks >= 22, "expected >= 22 explicit contract checks, got {found_checks}");
    }

    #[test]
    fn test_page_watcher_detects_external_config_theme_and_font_changes() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("watcher");
        let hw = HardwareInfo::default();

        // Seed taskbar config + shell theme + fonts
        let tb_path = sysdata::taskbar_cfg_path();
        backends::write_dotted(&tb_path, "style", json!("classic")).unwrap();
        backends::write_shell_theme("dark", "dark", "#0078d7").unwrap();
        backends::write_font_smoothing(false).unwrap();

        let items = catalog::build_page_items("taskbar", &hw);
        let mut watcher = PageWatcher::new(ViewMode::Page("taskbar"), &items);
        assert!(watcher.paths().contains(&tb_path));
        assert!(watcher.paths().contains(&theme::theme_file()));
        assert!(watcher.paths().contains(&theme::fonts_file()));
        assert!(watcher.paths().contains(&backends::own_cfg_path()));
        assert!(!watcher.poll_changed(), "no change yet");

        // External app edits taskbar/config.json atomically -> PageWatcher fires immediately
        backends::write_dotted(&tb_path, "style", json!("modern")).unwrap();
        assert!(watcher.poll_changed(), "external taskbar/config.json edit must trigger live refresh");
        assert_eq!(backends::read_dotted(&tb_path, "style"), Some(json!("modern")));
        assert!(!watcher.poll_changed(), "second poll without changes must be quiet");

        // External app edits theme.json -> PageWatcher fires immediately
        backends::write_shell_theme("light", "light", "#107c10").unwrap();
        assert!(watcher.poll_changed(), "external theme.json edit must trigger live refresh");

        // Navigate to display page -> PageWatcher re-arms for osd/nightlight-state.json & shell/scale.json
        let disp_items = catalog::build_page_items("display", &hw);
        watcher.sync_mode(ViewMode::Page("display"), &disp_items);
        let nl_path = backends::app_cfg_path("osd", "nightlight-state.json");
        assert!(watcher.paths().contains(&nl_path));
        backends::write_dotted(&nl_path, "on", json!(true)).unwrap();
        assert!(watcher.poll_changed(), "external nightlight-state.json edit must trigger live refresh");
    }

    #[test]
    fn test_ui_style_roundtrip_preserves_theme_keys_and_triggers_watcher() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("uistyle");
        let hw = HardwareInfo::default();

        let tf = theme::theme_file();
        fs::write(
            &tf,
            r##"{"shell":"light","apps":"dark","accent":"#107c10","custom_keep":42}"##,
        )
        .unwrap();

        // Missing ui_style defaults to Classic
        assert_eq!(backends::read_ui_style(), UiStyle::Classic);
        assert_eq!(theme::ui_style(), UiStyle::Classic);

        let items = catalog::build_page_items("colours", &hw);
        let mut watcher = PageWatcher::new(ViewMode::Page("colours"), &items);
        assert!(!watcher.poll_changed());

        // Switch to Modern -> atomically updates ui_style while preserving all sibling keys
        backends::write_ui_style(UiStyle::Modern).unwrap();
        assert_eq!(backends::read_ui_style(), UiStyle::Modern);
        assert_eq!(theme::ui_style(), UiStyle::Modern);
        assert!(watcher.poll_changed(), "ui_style change must trigger live theme watcher");

        let raw = config::read(&tf);
        assert_eq!(raw.get("ui_style"), Some(&json!("modern")));
        assert_eq!(raw.get("shell"), Some(&json!("light")));
        assert_eq!(raw.get("apps"), Some(&json!("dark")));
        assert_eq!(raw.get("accent"), Some(&json!("#107c10")));
        assert_eq!(raw.get("custom_keep"), Some(&json!(42)));

        // Switching dark/light/accent must preserve ui_style
        backends::write_shell_theme("dark", "light", "#e81123").unwrap();
        assert_eq!(backends::read_ui_style(), UiStyle::Modern);

        // Switch back to Classic -> preserves updated theme keys & extra keys
        backends::write_ui_style(UiStyle::Classic).unwrap();
        assert_eq!(backends::read_ui_style(), UiStyle::Classic);
        let raw2 = config::read(&tf);
        assert_eq!(raw2.get("ui_style"), Some(&json!("classic")));
        assert_eq!(raw2.get("shell"), Some(&json!("dark")));
        assert_eq!(raw2.get("apps"), Some(&json!("light")));
        assert_eq!(raw2.get("accent"), Some(&json!("#e81123")));
        assert_eq!(raw2.get("custom_keep"), Some(&json!(42)));
    }

    #[test]
    fn test_modern_palette_roundtrip_preserves_theme_keys_and_triggers_watcher() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("modernpalette");
        let hw = HardwareInfo::default();

        let tf = theme::theme_file();
        fs::write(
            &tf,
            r##"{"shell":"dark","apps":"dark","accent":"#3898ff","ui_style":"modern","modern_colors":{"card":"#1a1b26"},"custom_keep":99}"##,
        )
        .unwrap();

        // Missing modern_palette defaults to TitaniumNeon
        assert_eq!(backends::read_modern_palette(), ModernPaletteId::TitaniumNeon);
        assert_eq!(
            nfua_common_rs::modern_ui::current_palette_id(),
            ModernPaletteId::TitaniumNeon
        );

        let items = catalog::build_page_items("colours", &hw);
        let mut watcher = PageWatcher::new(ViewMode::Page("colours"), &items);
        assert!(!watcher.poll_changed());

        // Switch palette -> atomically updates modern_palette while preserving all sibling keys
        backends::write_modern_palette(ModernPaletteId::OledObsidian).unwrap();
        assert_eq!(backends::read_modern_palette(), ModernPaletteId::OledObsidian);
        assert_eq!(
            nfua_common_rs::modern_ui::current_palette_id(),
            ModernPaletteId::OledObsidian
        );
        assert!(watcher.poll_changed(), "modern_palette change must trigger live theme watcher");

        let raw = config::read(&tf);
        assert_eq!(raw.get("modern_palette"), Some(&json!("oled_obsidian")));
        assert_eq!(raw.get("shell"), Some(&json!("dark")));
        assert_eq!(raw.get("apps"), Some(&json!("dark")));
        assert_eq!(raw.get("accent"), Some(&json!("#3898ff")));
        assert_eq!(raw.get("ui_style"), Some(&json!("modern")));
        assert_eq!(raw.get("modern_colors"), Some(&json!({"card": "#1a1b26"})));
        assert_eq!(raw.get("custom_keep"), Some(&json!(99)));

        // Switching theme & ui_style must preserve modern_palette
        backends::write_shell_theme("light", "dark", "#107c10").unwrap();
        backends::write_ui_style(UiStyle::Classic).unwrap();
        assert_eq!(backends::read_modern_palette(), ModernPaletteId::OledObsidian);

        // Round-trip every built-in ModernPaletteId
        for pid in ModernPaletteId::ALL {
            backends::write_modern_palette(pid).unwrap();
            assert_eq!(backends::read_modern_palette(), pid);
            let snap = config::read(&tf);
            assert_eq!(snap.get("modern_palette"), Some(&json!(pid.as_str())));
            assert_eq!(snap.get("modern_colors"), Some(&json!({"card": "#1a1b26"})));
            assert_eq!(snap.get("custom_keep"), Some(&json!(99)));
        }
    }

    #[test]
    fn test_dynamic_recommended_scale_and_sidebar_scroll() {
        // 4K / HiDPI (>= 2000px height) recommends 200%
        let opts_4k = catalog::scale_options_for_height(2160);
        assert!(opts_4k.iter().any(|(k, v)| k == "2.0" && v == "200% (Recommended)"));
        assert!(opts_4k.iter().any(|(k, v)| k == "1.0" && v == "100%"));

        // 1366x768 / 1080p (< 2000px height) recommends 100%
        let opts_laptop = catalog::scale_options_for_height(768);
        assert!(opts_laptop.iter().any(|(k, v)| k == "1.0" && v == "100% (Recommended)"));
        assert!(opts_laptop.iter().any(|(k, v)| k == "2.0" && v == "200%"));

        // Scrollable sidebar brings bottom page ("Performance") into view at 1366x768 (728px usable)
        let sys_pages = catalog::pages_in_category("system");
        let perf_idx = sys_pages
            .iter()
            .position(|p| p.id == "performance")
            .expect("performance page in system category");
        let row_h = 40;
        let viewport_h = 440; // ~728 - ~288 sidebar header height
        let total_h = (sys_pages.len() as i32) * row_h;
        let max_scroll = (total_h - viewport_h).max(0);
        let applied = render::scroll_offset_to_show_row(0, perf_idx, row_h, viewport_h, max_scroll);
        let perf_top = (perf_idx as i32) * row_h - applied;
        let perf_bot = perf_top + row_h;
        assert!(perf_top >= 0 && perf_bot <= viewport_h, "Performance row must fit inside sidebar viewport");
    }

    #[test]
    fn test_sidebar_scrollbar_drag_and_track_click() {
        use nfua_common_rs::scrollbar::VScrollbar;

        // Simulate 1366x768 System category sidebar (13 pages * 40px = 520px in 360px viewport)
        let nav_w = 320;
        let list_top = 180;
        let list_h = 360;
        let total_list_h = 13 * 40;
        let sb = VScrollbar::compute(
            nav_w - 8,
            list_top,
            8,
            list_h,
            list_h,
            total_list_h,
            0,
            24,
            14,
        )
        .expect("overflowing sidebar must produce VScrollbar");
        assert_eq!(sb.max_scroll, 160);
        assert!(sb.hit_w >= 14, "generous hit strip must be >= 14px");
        assert_eq!(sb.hit_x + sb.hit_w, nav_w, "hit strip extends flush to nav right edge");

        // Click on thumb (inside hit strip, to the left of the 5px visual track) starts drag without jump
        let (grab, jumped) = sb.on_press(sb.hit_x + 1, sb.thumb_y + 10).unwrap();
        assert_eq!(grab, 10);
        assert_eq!(jumped, None);
        // Drag thumb to bottom reaches max_scroll
        assert_eq!(sb.drag_scroll(list_top + list_h, grab), 160);
        // Drag above top clamps to 0
        assert_eq!(sb.drag_scroll(list_top - 40, grab), 0);

        // Click on track below thumb jumps immediately and returns a valid drag grab offset
        let (grab2, jumped2) = sb.on_press(nav_w - 2, list_top + list_h - 10).unwrap();
        assert_eq!(grab2, sb.thumb_h / 2);
        assert!(jumped2.unwrap() > 100);
    }

    #[test]
    fn test_default_apps_lock_and_scale_are_found() {
        let hw = HardwareInfo::default();
        let has = |page: &str, key: &str| catalog::build_page_items(page, &hw).iter().any(|i| i.key == key);
        assert!(has("defaultapps", "def.lock") && has("display", "display.scale"));
        assert!(catalog::search_catalog("lock default apps", &hw, 5).iter().any(|h| h.page_id.starts_with("defaultapps")));
    }

    #[test]
    fn test_about_advanced_system_settings_link_and_search() {
        let hw = HardwareInfo::default();
        let items = catalog::build_page_items("about", &hw);
        let item = items
            .iter()
            .find(|it| it.key == "about.sysprop_adv")
            .expect("about.sysprop_adv link must exist on About page");
        match &item.kind {
            catalog::ItemKind::Link {
                action: catalog::ItemAction::Spawn(bin, args),
            } => {
                assert_eq!(*bin, "nfua-sysprop");
                assert_eq!(*args, &["--tab", "advanced"]);
            }
            other => panic!("expected Spawn link for about.sysprop_adv, got {:?}", other),
        }

        let hits = catalog::search_catalog("advanced system settings", &hw, 10);
        assert!(
            hits.iter()
                .any(|h| h.page_id == "about" && h.item_key == Some("about.sysprop_adv")),
            "searching 'advanced system settings' must find about.sysprop_adv, got: {:?}",
            hits.iter().map(|h| (&h.display, h.page_id, h.item_key)).collect::<Vec<_>>()
        );
    }


    fn test_bench() -> sysdata::BenchElo {
        sysdata::BenchElo {
            rated: false,
            elo: 0,
            points: 0,
            is_v3: false,
            tier: sysdata::tier_for_elo(0),
            world_percentile: 99.0,
            top_pct_label: String::new(),
            date: String::new(),
        }
    }

    /// A dark, idle `RenderView` for `mode` with `'static` fixtures (leaked; tests only).
    fn test_view(mode: ViewMode, page_items: &'static [PageItem]) -> RenderView<'static> {
        RenderView {
            mode,
            shell_light: false,
            apps_light: false,
            custom_colour_mode: false,
            ui_style: theme::UiStyle::Classic,
            modern_palette: ModernPaletteId::from_str_opt("obsidian").unwrap(),
            accent_hex: "#0078d7",
            palette_target: "accent",
            icon_style: "line",
            home_layout: "stacked",
            show_details: false,
            search_text: "",
            search_focused: false,
            search_hits: &[],
            search_sel: 0,
            hover_id: None,
            scroll_y: 0,
            sidebar_scroll_y: 0,
            ensure_sidebar_active_visible: false,
            dragging_scrollbar: false,
            dragging_sidebar_scrollbar: false,
            open_expanders: Box::leak(Box::new(HashSet::new())),
            show_update_history: false,
            show_font_details: false,
            status_banner: "",
            open_dropdown: None,
            focused_text_key: None,
            focused_text_buf: "",
            focused_text_all: false,
            search_all: false,
            hw: Box::leak(Box::new(HardwareInfo::default())),
            bench: Box::leak(Box::new(test_bench())),
            drives: &[],
            randr_displays: &[],
            adv_display: None,
            adv_loading: false,
            adv_sel_output: None,
            adv_sel_res: None,
            adv_sel_rate: None,
            adv_mode_msg: "",
            adv_sel_scales: Box::leak(Box::new(HashMap::new())),
            monitors: &[],
            display_secs: None,
            updates: None,
            update_auto: None,
            apps_cache: None,
            mouse_state: None,
            brightness: None,
            gpu_power: None,
            gpu_pl_draft: None,
            sound_state: None,
            vfx_state: None,
            a11y_kb_state: None,
            battery_state: None,
            mitigations: None,
            mit_draft: None,
            mem_zram: None,
            accounts_state: None,
            timelang_state: None,
            default_apps: None,
            network_state: None,
            steam_shader: None,
            gaming_status: None,
            framepace: None,
            touchpad_state: None,
            bluetooth_state: None,
            notif_senders: None,
            page_items,
        }
    }

    #[test]
    fn test_classic_system_top_bar_hit_rects() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let hw = HardwareInfo::default();
        let bench = sysdata::BenchElo {
            rated: false,
            elo: 0,
            points: 0,
            is_v3: false,
            tier: sysdata::tier_for_elo(0),
            world_percentile: 99.0,
            top_pct_label: String::new(),
            date: String::new(),
        };
        let open_exp = HashSet::new();
        let view = RenderView {
            mode: ViewMode::ClassicSystem,
            shell_light: false,
            apps_light: false,
            custom_colour_mode: false,
            ui_style: theme::UiStyle::Classic,
            modern_palette: ModernPaletteId::from_str_opt("obsidian").unwrap(),
            accent_hex: "#0078d7",
            palette_target: "accent",
            icon_style: "line",
            home_layout: "stacked",
            show_details: false,
            search_text: "",
            search_focused: false,
            search_hits: &[],
            search_sel: 0,
            hover_id: None,
            scroll_y: 0,
            sidebar_scroll_y: 0,
            ensure_sidebar_active_visible: false,
            dragging_scrollbar: false,
            dragging_sidebar_scrollbar: false,
            open_expanders: &open_exp,
            show_update_history: false,
            show_font_details: false,
            status_banner: "",
            open_dropdown: None,
            focused_text_key: None,
            focused_text_buf: "",
            focused_text_all: false,
            search_all: false,
            hw: &hw,
            bench: &bench,
            drives: &[],
            randr_displays: &[],
            adv_display: None,
            adv_loading: false,
            adv_sel_output: None,
            adv_sel_res: None,
            adv_sel_rate: None,
            adv_mode_msg: "",
            adv_sel_scales: &HashMap::new(),
            monitors: &[],
            display_secs: None,
            updates: None,
            update_auto: None,
            apps_cache: None,
            mouse_state: None,
            brightness: None,
            gpu_power: None,
            gpu_pl_draft: None,
            sound_state: None,
            vfx_state: None,
            a11y_kb_state: None,
            battery_state: None,
            mitigations: None,
            mit_draft: None,
            mem_zram: None,
            accounts_state: None,
            timelang_state: None,
            default_apps: None,
            network_state: None,
            steam_shader: None,
            gaming_status: None,
            framepace: None,
            touchpad_state: None,
            bluetooth_state: None,
            notif_senders: None,
            page_items: &[],
        };
        let mut surf = ShmSurface::new_offscreen(1090, 600);
        let mut assets = SettingsAssets::new();
        let layout = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);

        let top_hits: Vec<&render::HitRect> = layout.hits.iter().filter(|h| h.y < 38).collect();
        assert!(
            top_hits.iter().any(|h| h.id == "nav:back" && h.cursor == CursorKind::Pointer),
            "Back arrow hit rect missing: {:?}",
            top_hits
        );
        // Up arrow (x < 104) + Control Panel breadcrumb (x >= 104) both target classic:home
        assert!(
            top_hits
                .iter()
                .any(|h| h.id == "classic:home" && h.x < 104 && h.cursor == CursorKind::Pointer),
            "Up arrow hit rect missing: {:?}",
            top_hits
        );
        assert!(
            top_hits
                .iter()
                .any(|h| h.id == "classic:home" && h.x >= 104 && h.cursor == CursorKind::Pointer),
            "Control Panel breadcrumb hit rect missing: {:?}",
            top_hits
        );
        assert!(
            top_hits
                .iter()
                .any(|h| h.id == "cat:system" && h.x >= 104 && h.cursor == CursorKind::Pointer),
            "System and Security breadcrumb hit rect missing: {:?}",
            top_hits
        );

        // "Keep these display settings?" covers everything, whatever the window size.
        let view = RenderView { display_secs: Some(9), ..view };
        for (w, h) in [(1090, 600), (500, 400)] {
            let mut surf = ShmSurface::new_offscreen(w, h);
            let hits = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0).hits;
            let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
            assert_eq!(ids, ["display:question", "display:keep", "display:revert"]);
            assert_eq!((hits[0].w, hits[0].h), (w as i32, h as i32));
            for b in &hits[1..] {
                assert!(b.x >= 0 && b.y >= 0 && b.x + b.w <= w as i32 && b.y + b.h <= h as i32);
            }
        }
    }

    #[test]
    fn test_clock_text_fields_validate_and_normalise() {
        // Regression: "21:0025:99" was stored as the Night light start time.
        assert_eq!(normalize_clock_hhmm("21:00").as_deref(), Some("21:00"));
        assert_eq!(normalize_clock_hhmm("6:30").as_deref(), Some("06:30"));
        assert_eq!(normalize_clock_hhmm(" 0730 ").as_deref(), Some("07:30"));
        assert_eq!(normalize_clock_hhmm("23:59").as_deref(), Some("23:59"));
        for bad in ["25:99", "21:0025:99", "24:00", "12:60", "7:5", "abc", "", "1:2:3", "-1:00", "123:00"] {
            assert!(normalize_clock_hhmm(bad).is_none(), "{bad:?} must be refused");
        }
        assert_eq!(validate_text_value("21:00", " 6:30 "), Ok("06:30".to_string()));
        let err = validate_text_value("21:00", "21:0025:99").unwrap_err();
        assert!(render::status_is_error(&err), "{err}");
        // Fields without a clock placeholder keep the trimmed text.
        assert_eq!(validate_text_value("", "  any text "), Ok("any text".to_string()));

        // Both Night light schedule fields are clock fields.
        let items = catalog::build_page_items("nightlight", &HardwareInfo::default());
        for key in ["nightlight.from", "nightlight.to"] {
            let item = items.iter().find(|i| i.key == key).expect(key);
            let ItemKind::Text { placeholder, .. } = &item.kind else {
                panic!("{key} is not a text field");
            };
            assert!(normalize_clock_hhmm(placeholder).is_some(), "{key}: {placeholder}");
        }
    }

    #[test]
    fn test_text_edit_select_all_replaces_and_clears() {
        // Regression: Ctrl+A did nothing, so typing appended to the old value.
        let mut buf = String::from("21:00");
        let mut all = true;
        text_edit_insert(&mut buf, &mut all, "0");
        assert_eq!((buf.as_str(), all), ("0", false));
        text_edit_insert(&mut buf, &mut all, "6:30");
        assert_eq!(buf, "06:30");
        text_edit_backspace(&mut buf, &mut all);
        assert_eq!(buf, "06:3");
        all = true;
        text_edit_backspace(&mut buf, &mut all);
        assert_eq!((buf.as_str(), all), ("", false));
        text_edit_backspace(&mut buf, &mut all);
        assert_eq!(buf, "");
    }

    #[test]
    fn test_status_message_is_a_toast_inside_the_viewport_on_long_pages() {
        // Regression: the message was drawn under the last row, off-screen on long pages.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("about", &HardwareInfo::default()).into_boxed_slice());
        let (w, h) = (1090u32, 600u32);
        let plain = test_view(ViewMode::Page("about"), items);
        let mut surf = ShmSurface::new_offscreen(w, h);
        let base = render::render_frame(&mut surf, &mut text, &mut assets, &plain, 1.0);
        assert!(base.max_scroll > 0, "About must be taller than the window for this test");
        assert!(!base.hits.iter().any(|h| h.id == "toast:dismiss"));

        let msg = "Dry-run: would open nfua-settings --mouse";
        for scroll_y in [0, base.max_scroll] {
            let view = RenderView { status_banner: msg, scroll_y, ..test_view(ViewMode::Page("about"), items) };
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
            let t = lay.hits.iter().find(|h| h.id == "toast:dismiss").expect("toast hit");
            assert!(t.y >= 0 && t.y + t.h <= h as i32, "toast off-screen at scroll {scroll_y}: {t:?}");
            assert!(t.x >= lay.sidebar_nav_w && t.x + t.w <= w as i32, "toast outside the content pane: {t:?}");
            // Room is reserved so the last rows can scroll clear of the toast.
            assert!(lay.max_scroll > base.max_scroll);
        }
        assert!(!render::status_is_error(msg));
        assert!(render::status_is_error("Could not start nfua-network: No such file"));
        assert!(render::status_is_error("Display settings not saved: busy"));
    }

    #[test]
    fn test_long_status_toast_wraps_inside_the_viewport_at_200_percent() {
        // Regression: a 160-character link-probe message was cut to "... (using E..." on one line.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("about", &HardwareInfo::default()).into_boxed_slice());
        let (w, h, scale) = (2180u32, 1200u32, 2.0);
        let mut surf = ShmSurface::new_offscreen(w, h);
        let short = RenderView { status_banner: "Saved", ..test_view(ViewMode::Page("about"), items) };
        let one = render::render_frame(&mut surf, &mut text, &mut assets, &short, scale);
        let one_t = one.hits.iter().find(|h| h.id == "toast:dismiss").expect("toast hit").clone();
        let msg = render::toast_tests::PROBE;
        let view = RenderView { status_banner: msg, ..test_view(ViewMode::Page("about"), items) };
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
        let t = lay.hits.iter().find(|h| h.id == "toast:dismiss").expect("toast hit");
        assert!(t.h > one_t.h, "the long message gets more lines: {t:?} vs {one_t:?}");
        assert!(t.y >= 0 && t.y + t.h <= h as i32, "toast off-screen: {t:?}");
        assert!(t.x >= lay.sidebar_nav_w && t.x + t.w <= w as i32, "toast outside the content pane: {t:?}");
        assert!(lay.max_scroll > one.max_scroll, "taller toast, more room reserved");
    }

    #[test]
    fn test_dropdown_grows_to_fit_its_longest_option() {
        // Regression: "Automatic (Compact on a small screen, else Full)" was cut to "...small s…".
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("search-index", &HardwareInfo::default()).into_boxed_slice());
        let view = test_view(ViewMode::Page("search-index"), items);
        let scale = 2.0;
        let mut surf = ShmSurface::new_offscreen(2260, 1600);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
        let hit = lay.hits.iter().find(|h| h.id == "choice:search.flyout_layout").expect("combo");
        let longest = text.measure_width("Automatic (Compact on a small screen, else Full)", 14.0, scale, nfua_common_rs::text::FontRole::UiRegular);
        assert!(hit.w >= longest + (38.0 * scale) as i32, "combo {} px < label {} px + padding", hit.w, longest);
        assert!(hit.x + hit.w <= 2260);
        // Short option lists keep the standard 260 px width.
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("mouse", &HardwareInfo::default()).into_boxed_slice());
        let view = test_view(ViewMode::Page("mouse"), items);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
        if let Some(h) = lay.hits.iter().find(|h| h.id.starts_with("choice:")) {
            assert_eq!(h.w, 520, "{}", h.id);
        }
    }

    #[test]
    fn test_nav_pane_gives_way_in_narrow_windows() {
        // Regression: at the 500 px minimum width the 320 px nav pane pushed page text past
        // the right edge.
        assert_eq!(render::responsive_nav_w(2260, 2.0), 640);
        assert_eq!(render::responsive_nav_w(628, 1.0), 320);
        for (pw, scale) in [(1000, 2.0), (500, 1.0), (560, 1.0)] {
            let nav = render::responsive_nav_w(pw, scale);
            assert!(nav < (320.0 * scale) as i32 && nav >= (180.0 * scale) as i32);
            assert!(pw - nav >= (308.0 * scale) as i32, "content gets its minimum at {pw}");
        }
        assert_eq!(render::responsive_nav_w(300, 1.0), 180, "never thinner than 180 px");

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("about", &HardwareInfo::default()).into_boxed_slice());
        let view = test_view(ViewMode::Page("about"), items);
        let mut surf = ShmSurface::new_offscreen(500, 400);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        assert_eq!(lay.sidebar_nav_w, 192);
    }

    #[test]
    fn idle_loop_sleeps_instead_of_polling_twice_a_second() {
        // Idle with inotify covering everything: only the rare heartbeat.
        assert_eq!(idle_poll_timeout_ms(false, true, true), IDLE_HEARTBEAT_MS);
        assert!(IDLE_HEARTBEAT_MS >= 5_000);
        // The display "Keep changes?" countdown needs its tick.
        assert_eq!(idle_poll_timeout_ms(true, true, true), 500);
        // No wake pipe: async results are only seen by polling.
        assert_eq!(idle_poll_timeout_ms(false, false, true), 500);
        // A watched config folder does not exist yet: slow stat() fallback.
        assert_eq!(idle_poll_timeout_ms(false, true, false), 2_000);
    }

    #[test]
    fn text_fields_type_ukrainian_altgr_and_caps_through_the_shared_keymap() {
        const G2: u16 = 1 << 13;
        // keycode 10: a A ф Ф ; keycode 11: g G г Г with AltGr ґ Ґ in the second group.
        let keys = xkb::CoreKeymap::from_parts(
            10,
            8,
            vec![
                0x61, 0x41, 0x06c6, 0x06e6, 0, 0, 0, 0, //
                0x67, 0x47, 0x06c7, 0x06e7, 0, 0, 0x06ad, 0x06bd,
            ],
        );
        let l3 = xkb::DEFAULT_LEVEL3_MASK;
        assert_eq!(typed_text_char(&keys, l3, 10, 0, false), Some('a'));
        assert_eq!(typed_text_char(&keys, l3, 10, 1, false), Some('A'));
        assert_eq!(typed_text_char(&keys, l3, 10, G2, false), Some('ф'));
        assert_eq!(typed_text_char(&keys, l3, 10, G2 | 2, false), Some('Ф'), "Caps Lock");
        assert_eq!(typed_text_char(&keys, l3, 11, G2 | l3, false), Some('ґ'), "AltGr");
        // Ctrl / Alt chords and unknown keys type nothing.
        assert_eq!(typed_text_char(&keys, l3, 10, 0, true), None);
        assert_eq!(typed_text_char(&keys, l3, 200, 0, false), None);
        assert_eq!(typed_text_char(&xkb::CoreKeymap::default(), l3, 10, 0, false), None);
    }

    #[test]
    fn page_watcher_reports_full_inotify_coverage_only_when_folders_exist() {
        let tmp = env::temp_dir().join(format!("nfua-settings-pw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut pw = PageWatcher {
            mode: ViewMode::Home,
            paths: Vec::new(),
            sigs: HashMap::new(),
            watcher: None,
        };
        assert!(pw.fully_covered(), "nothing to watch");
        // Like `PageWatcher::new`: only existing folders get an inotify watch.
        pw.watcher = FileWatcher::new(&[tmp.join("other.json")]).ok();
        pw.paths = vec![tmp.join("other.json"), tmp.join("missing-dir").join("config.json")];
        assert!(!pw.fully_covered(), "parent folder missing: keep the stat() fallback");
        pw.paths = vec![tmp.join("config.json")];
        pw.watcher = FileWatcher::new(&pw.paths).ok();
        assert_eq!(pw.fully_covered(), pw.watcher.is_some());
        let _ = fs::remove_dir_all(&tmp);
    }
}
