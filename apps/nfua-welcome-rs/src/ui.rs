//! Full interactive native X11 Welcome Wizard using `nfua-common-rs`
//! (`ShmSurface`, `TextEngine`, `window_geom`, `CursorManager`, `WheelCoalescer`, `dialogs`).

use crate::draw::{
    blit_image_cover, draw_checkbox, draw_folder_style_tile, draw_line, draw_mode_tile,
    draw_modern_card, draw_step_hero_icon, draw_style_card, draw_swatch, draw_text_clipped,
    draw_toggle_row, draw_ui_style_card, draw_wallpaper_card, fill_rect_clipped, fill_round_rect,
    is_fully_inside, wrap_lines, DecodedImage, Palette, Rect, Rgb, WallpaperCache,
};
use crate::extras::{self, ExtrasState};
use crate::finish::{self, Choice};
use crate::gpu::{self, GpuStatus};
use crate::keyboard::{self, KeyboardChoice, KeyboardState, XkbCatalog};
use crate::marker;
use crate::network::{self, NetworkState};
use crate::restore::{self, RestoreState};
use crate::safety::{self, APP, DISPLAY_NAME, OS_NAME};
use crate::starter::{self, BrowserChoice, StarterState};
use crate::studio::{self, LookChoice, LookState, WallpaperInfo};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget, UiStyle};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const MOD_CONTROL: u16 = 1 << 2;
const MOD_ALT: u16 = 1 << 3;
const MOD_SUPER: u16 = 1 << 6;

const STEPS: &[(&str, &str)] = &[
    ("network", "Internet"),
    ("keyboard", "Keyboard"),
    ("look", "Look & Style"),
    ("extras", "Apps & Extras"),
];
const IDX_WORKING: usize = 4;
const IDX_DONE: usize = 5;

struct FlagshipTool {
    id: &'static str,
    title: &'static str,
    bin: &'static str,
    fallback_bin: Option<&'static str>,
    args: &'static [&'static str],
    badge: &'static str,
    desc: &'static str,
}

const FLAGSHIP_TOOLS: &[FlagshipTool] = &[
    FlagshipTool {
        id: "store",
        title: "NFUA Store",
        bin: "nfua-install",
        fallback_bin: None,
        args: &[],
        badge: "Apps",
        desc: "Browse apps, gaming packs, codecs & extras.",
    },
    FlagshipTool {
        id: "studio",
        title: "NFUA Studio",
        bin: "nfua-studio",
        fallback_bin: None,
        args: &[],
        badge: "Themes",
        desc: "Full desktop presets, themes & instant Roll back.",
    },
    FlagshipTool {
        id: "backup",
        title: "Backup & Restore",
        bin: "nfua-backup",
        fallback_bin: None,
        args: &[],
        badge: "Safety",
        desc: "Encrypted backups & fast recovery snapshots.",
    },
    FlagshipTool {
        id: "sound",
        title: "Audio Center",
        bin: "nfua-sound",
        fallback_bin: None,
        args: &[],
        badge: "Audio",
        desc: "Per-app mixer, devices & desktop sound cues.",
    },
    FlagshipTool {
        id: "overlay",
        title: "Overlay Panel",
        bin: "nfua-overlay",
        fallback_bin: None,
        args: &[],
        badge: "Alt+Z",
        desc: "FPS HUD, instant replay & screen capture.",
    },
    FlagshipTool {
        id: "power",
        title: "Power Options",
        bin: "nfua-power",
        fallback_bin: None,
        args: &[],
        badge: "Max Perf",
        desc: "Balanced, High & Maximum Performance plans.",
    },
    FlagshipTool {
        id: "security",
        title: "NFUA Security",
        bin: "nfua-security",
        fallback_bin: Some("nfua-firewall"),
        args: &[],
        badge: "Firewall",
        desc: "Firewall rules, updates & system protection.",
    },
    FlagshipTool {
        id: "calendar",
        title: "Clock & Calendar",
        bin: "nfua-settings",
        fallback_bin: None,
        args: &["--page", "time"],
        badge: "Agenda",
        desc: "Click the taskbar clock for your calendar agenda.",
    },
];

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b: u8 = 1;
        unsafe {
            libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
        }
    }
}

/// Background-worker sender that also wakes the event loop through a pipe, so the loop can
/// block in `poll()` with no timeout while idle (0 wakeups) and still see results at once.
#[derive(Clone)]
struct BgTx {
    tx: Sender<BgMsg>,
    /// Write end of the wake pipe; shared so it stays open (and its number is never reused)
    /// while any worker thread still holds a sender.
    wake: Option<std::sync::Arc<std::os::fd::OwnedFd>>,
}

impl BgTx {
    fn send(&self, msg: BgMsg) -> Result<(), mpsc::SendError<BgMsg>> {
        let r = self.tx.send(msg);
        if let Some(ref fd) = self.wake {
            let b: u8 = 1;
            // Non-blocking: a full pipe already guarantees a pending wakeup.
            unsafe {
                libc::write(fd.as_raw_fd(), &b as *const u8 as *const libc::c_void, 1);
            }
        }
        r
    }
}

/// Non-blocking, close-on-exec pipe; `None` when the system refuses one.
fn wake_pipe() -> Option<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [-1i32; 2];
    let ok = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } == 0;
    if !ok {
        return None;
    }
    // SAFETY: both fds were just created by pipe2 and are owned by nobody else.
    unsafe {
        Some((
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        ))
    }
}

/// Event-loop poll timeout: block forever when idle, tick only while something animates
/// (busy progress bar) or a `--shot` capture waits for its 4 s deadline.
fn loop_timeout_ms(busy: bool, shot_pending: bool, have_wake_pipe: bool) -> i32 {
    if busy || shot_pending || !have_wake_pipe {
        20
    } else {
        -1
    }
}

pub struct UiOptions {
    pub first_sign_in: bool,
    pub standalone: bool,
    pub initial_step: Option<usize>,
    pub theme_override: Option<bool>,
    pub scale_override: Option<f32>,
    pub shot_path: Option<PathBuf>,
}

enum BgMsg {
    NetLoaded(NetworkState),
    NetRefreshed(NetworkState),
    NetConnected(Value, Option<NetworkState>),
    KbLoaded(KeyboardState, XkbCatalog),
    LookLoaded(LookState),
    ExtrasLoaded(ExtrasState, StarterState),
    RestoreLoaded(RestoreState),
    RestoreCreated(Value),
    GpuLoaded(GpuStatus),
    PlanReady(Vec<String>),
    WorkNote(String),
    Finished(Value),
    WallpaperDecoded(String, u32, DecodedImage),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FocusField {
    None,
    NetPass,
    KbSearch,
    KbTest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitAction {
    StepPill(usize),
    SkipSetup,
    GpuOpenDevmgr,
    GpuShowGuide,
    NetRow(usize),
    NetPassInput,
    NetConnect,
    NetRefresh,
    NetOpenSettings,
    KbInfoToggle,
    KbPromote(usize),
    KbRemove(usize),
    KbSearchInput,
    KbSearchClear,
    KbAdd,
    KbListRow(usize),
    KbSwitchSeg(String),
    KbSwitchCombo,
    KbComboItem(usize),
    KbTestInput,
    KbSystemCheck,
    LookUiStyle(String),
    LookStyle(String),
    LookMode(String),
    LookAccent(String),
    LookAccentSurfaces,
    LookFolder(String),
    LookCorner(i32),
    LookWallpaper(String),
    LookLiveWallpaper(String),
    ExOpenWifi,
    ExOpenNetSettings,
    ExTogglePack(String),
    ExPickBrowser(String),
    ExBrowserDefaultPin,
    ExToggleApp(String),
    ExToggleExtra(String),
    ExOpenImport,
    DoneOpenEntry(String, String),
    DoneOpenTool(String),
    DoneCreateRestore,
    ShowPlan,
    ShowAtStartupCheck,
    Back,
    SkipStep,
    Next,
    ModalClose,
    BodyScrollbar,
    KbListScrollbar,
    ModalScrollbar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollDrag {
    Body(i32),
    KbList(i32),
    Modal(i32),
}

#[derive(Debug, Clone)]
struct HitRegion {
    rect: Rect,
    action: HitAction,
    cursor: CursorKind,
    enabled: bool,
}

struct ModalViewer {
    title: String,
    lines: Vec<String>,
    scroll_y: i32,
    max_scroll: i32,
}

struct WizardState {
    first_sign_in: bool,
    standalone: bool,
    gate_text: Option<String>,
    scale: f32,
    light: bool,
    step: usize,
    skipped: HashSet<String>,
    painted: bool,
    busy: bool,

    // Startup checkbox (true = show at next sign-in, i.e., marker absent or user wants reset)
    show_at_startup: bool,

    // Network
    net_state: Option<NetworkState>,
    net_auto_skipped: bool,
    net_user_opened: bool,
    net_checked_once: bool,
    net_busy: bool,
    net_selected_idx: Option<usize>,
    net_pass: String,
    net_note: Option<(String, String)>, // (text, kind: "dim"|"good"|"warn")
    net_last: Option<Value>,
    net_open_last: Option<Value>,

    // Keyboard
    kb_state: Option<KeyboardState>,
    kb_cat: XkbCatalog,
    kb_active: Vec<(String, String)>,
    kb_search: String,
    kb_filtered: Vec<(String, String, String)>, // (lay, var, display_name)
    kb_selected_row: Option<usize>,
    kb_list_scroll: i32,
    kb_list_max_scroll: i32,
    kb_list_rect: Rect,
    kb_list_scrollbar: Option<VScrollbar>,
    kb_switch_options: Vec<(String, String)>, // (value, label)
    kb_switch_idx: usize,
    kb_combo_open: bool,
    kb_combo_rect: Rect,
    kb_test_text: String,
    kb_system: bool,
    kb_note_open: bool,
    kb_note_text: String,

    // Look & Style
    look_state: Option<LookState>,
    chosen_ui_style: Option<String>,
    ui_style_note: Option<(String, String)>,
    chosen_mode: Option<String>,
    chosen_accent: Option<String>,
    chosen_accent_surfaces: bool,
    chosen_style: Option<String>,
    chosen_folder_icons: Option<String>,
    chosen_corner_radius: Option<i32>,
    chosen_wallpaper: Option<String>,
    chosen_live_wallpaper: Option<String>,
    backdrop_path: Option<String>,
    wp_list: Vec<WallpaperInfo>,
    wp_cache: WallpaperCache,

    // Apps & Extras
    extras_state: Option<ExtrasState>,
    starter_state: Option<StarterState>,
    checked_extras: HashSet<String>,
    checked_apps: HashSet<String>,
    chosen_browser: Option<String>,
    browser_default_pin: bool,
    import_available: bool,
    import_note: Option<String>,
    import_last: Option<Value>,
    entry_last: Option<Value>,

    // GPU
    gpu_state: Option<GpuStatus>,
    gpu_note: Option<(String, String)>,
    gpu_devmgr_last: Option<Value>,

    // Restore
    restore_state: Option<RestoreState>,
    restore_busy: bool,
    restore_created_id: Option<String>,
    restore_note: Option<(String, String)>,
    restore_last: Option<Value>,

    // Working / Done
    work_text: String,
    work_tick: u32,
    result: Option<Value>,
    done_apps_note: Option<(String, String)>,
    done_tool_note: Option<(String, String)>,
    done_tool_last: Option<Value>,

    // Readiness
    ready_net: bool,
    ready_kb: bool,
    ready_look: bool,
    ready_extras: bool,
    ready_gpu: bool,

    // Scroll & interaction
    body_scroll: [i32; 6],
    body_max_scroll: [i32; 6],
    body_clip: Rect,
    body_scrollbar: Option<VScrollbar>,
    modal_scrollbar: Option<VScrollbar>,
    dragging_sb: Option<ScrollDrag>,
    focus: FocusField,
    hovered: Option<HitAction>,
    last_click_time: Instant,
    last_click_action: Option<HitAction>,
    hits: Vec<HitRegion>,
    /// Control under the left button since its press: it acts on the release over the same control.
    pressed: Option<HitAction>,
    /// Last known pointer position inside the window (hover is re-checked after every repaint).
    pointer: Option<(i32, i32)>,
    /// Scroll the body to its end at the next paint (shows a note added below the fold).
    reveal_body_end: bool,
    modal: Option<ModalViewer>,
    should_quit: bool,
}

impl WizardState {
    fn new(opts: &UiOptions, scale: f32) -> Self {
        let th = theme::current_theme();
        let light = opts
            .theme_override
            .unwrap_or_else(|| th.mode(ThemeTarget::Apps) == ThemeMode::Light);
        let gate_text = safety::gate();
        let wp_list = studio::wallpapers();
        let backdrop_path = studio::default_wallpaper_path();
        let show_at_startup = !marker::exists();
        Self {
            first_sign_in: opts.first_sign_in,
            standalone: opts.standalone,
            gate_text,
            scale,
            light,
            step: opts.initial_step.unwrap_or(0).min(IDX_DONE),
            skipped: HashSet::new(),
            painted: false,
            busy: false,
            show_at_startup,

            net_state: None,
            net_auto_skipped: opts.initial_step.map(|s| s >= 1).unwrap_or(false),
            net_user_opened: opts.initial_step == Some(0),
            net_checked_once: false,
            net_busy: false,
            net_selected_idx: None,
            net_pass: String::new(),
            net_note: None,
            net_last: None,
            net_open_last: None,

            kb_state: None,
            kb_cat: XkbCatalog::default(),
            kb_active: vec![("us".to_string(), String::new())],
            kb_search: String::new(),
            kb_filtered: Vec::new(),
            kb_selected_row: None,
            kb_list_scroll: 0,
            kb_list_max_scroll: 0,
            kb_list_rect: Rect::default(),
            kb_list_scrollbar: None,
            kb_switch_options: vec![("keep".into(), "Keep (none)".into())],
            kb_switch_idx: 0,
            kb_combo_open: false,
            kb_combo_rect: Rect::default(),
            kb_test_text: String::new(),
            kb_system: false,
            kb_note_open: false,
            kb_note_text: String::new(),

            look_state: None,
            chosen_ui_style: None,
            ui_style_note: None,
            chosen_mode: None,
            chosen_accent: None,
            chosen_accent_surfaces: false,
            chosen_style: None,
            chosen_folder_icons: None,
            chosen_corner_radius: None,
            chosen_wallpaper: None,
            chosen_live_wallpaper: None,
            backdrop_path,
            wp_list,
            wp_cache: WallpaperCache::default(),

            extras_state: None,
            starter_state: None,
            checked_extras: HashSet::new(),
            checked_apps: HashSet::new(),
            chosen_browser: None,
            browser_default_pin: false,
            import_available: extras::import_available(),
            import_note: None,
            import_last: None,
            entry_last: None,

            gpu_state: None,
            gpu_note: None,
            gpu_devmgr_last: None,

            restore_state: None,
            restore_busy: false,
            restore_created_id: None,
            restore_note: None,
            restore_last: None,

            work_text: String::new(),
            work_tick: 0,
            result: None,
            done_apps_note: None,
            done_tool_note: None,
            done_tool_last: None,

            ready_net: false,
            ready_kb: false,
            ready_look: false,
            ready_extras: false,
            ready_gpu: false,

            body_scroll: [0; 6],
            body_max_scroll: [0; 6],
            body_clip: Rect::default(),
            body_scrollbar: None,
            modal_scrollbar: None,
            dragging_sb: None,
            focus: FocusField::None,
            hovered: None,
            last_click_time: Instant::now(),
            last_click_action: None,
            hits: Vec::new(),
            pressed: None,
            pointer: None,
            reveal_body_end: false,
            modal: None,
            should_quit: false,
        }
    }

    fn all_ready(&self) -> bool {
        self.ready_net && self.ready_kb && self.ready_look && self.ready_extras && self.ready_gpu
    }

    fn palette(&self) -> Palette {
        Palette::for_mode(self.light, self.chosen_accent.as_deref())
    }

    fn rebuild_kb_filter(&mut self) {
        let q = self.kb_search.trim().to_ascii_lowercase();
        let ordered = keyboard::ordered_layouts(&self.kb_cat.layouts);
        let mut rows = Vec::new();
        for (lay, name) in ordered {
            if q.is_empty() {
                rows.push((lay.clone(), String::new(), name));
            } else {
                if name.to_ascii_lowercase().contains(&q) || lay.eq_ignore_ascii_case(&q) {
                    rows.push((lay.clone(), String::new(), name));
                }
                if let Some(vars) = self.kb_cat.variants.get(&lay) {
                    for (var, vname) in vars {
                        if vname.to_ascii_lowercase().contains(&q) || lay.eq_ignore_ascii_case(&q) {
                            rows.push((lay.clone(), var.clone(), vname.clone()));
                        }
                    }
                }
            }
        }
        self.kb_filtered = rows;
        self.kb_selected_row = if self.kb_filtered.is_empty() {
            None
        } else {
            Some(0)
        };
        self.kb_list_scroll = 0;
    }

    fn current_switch_opt(&self) -> &str {
        self.kb_switch_options
            .get(self.kb_switch_idx)
            .map(|(k, _)| k.as_str())
            .unwrap_or(keyboard::KEEP)
    }

    fn current_ui_style_id(&self) -> String {
        if let Some(ref u) = self.chosen_ui_style {
            return u.clone();
        }
        if let Some(ref st) = self.look_state {
            if !st.ui_style.is_empty() {
                return st.ui_style.clone();
            }
        }
        studio::current_ui_style().as_str().to_string()
    }

    fn current_live_wallpaper_id(&self) -> String {
        if let Some(ref lw) = self.chosen_live_wallpaper {
            return lw.clone();
        }
        if let Some(ref st) = self.look_state {
            if !st.live_wallpaper.is_empty() {
                return st.live_wallpaper.clone();
            }
        }
        studio::current_live_wallpaper()
    }

    fn current_style_id(&self) -> &str {
        if let Some(ref s) = self.chosen_style {
            return s.as_str();
        }
        if let Some(ref st) = self.look_state {
            if !st.style.is_empty() {
                return st.style.as_str();
            }
        }
        "classic"
    }

    fn current_folder_id(&self) -> &str {
        if let Some(ref f) = self.chosen_folder_icons {
            return f.as_str();
        }
        if let Some(ref st) = self.look_state {
            if st.folder_icons_available && !st.folder_icons.is_empty() {
                return st.folder_icons.as_str();
            }
            if st.icon_style_available {
                return if st.icon_style == "sharp" {
                    "esports"
                } else {
                    "classic"
                };
            }
        }
        "classic"
    }

    fn current_corner_radius(&self) -> i32 {
        if let Some(r) = self.chosen_corner_radius {
            return r;
        }
        self.look_state.as_ref().map(|s| s.corner_radius).unwrap_or(0)
    }

    fn current_accent_hex(&self) -> String {
        if let Some(ref a) = self.chosen_accent {
            return a.clone();
        }
        if let Some(ref st) = self.look_state {
            if !st.accent.is_empty() {
                return st.accent.to_ascii_lowercase();
            }
        }
        theme::current_theme().accent.to_ascii_lowercase()
    }

    fn current_wallpaper_id(&self) -> &str {
        if let Some(ref wp_path) = self.chosen_wallpaper {
            if let Some(w) = self.wp_list.iter().find(|x| &x.path == wp_path) {
                return w.id.as_str();
            }
        }
        studio::DEFAULT_WALLPAPER_ID
    }

    fn kb_choice(&self) -> Option<KeyboardChoice> {
        let st = self.kb_state.as_ref()?;
        if self.skipped.contains("keyboard") {
            return None;
        }
        let sw = if !st.other_switcher.is_empty() {
            keyboard::KEEP.to_string()
        } else {
            self.current_switch_opt().to_string()
        };
        let lays: Vec<String> = self.kb_active.iter().map(|(l, _)| l.clone()).collect();
        let vars: Vec<String> = self.kb_active.iter().map(|(_, v)| v.clone()).collect();
        let same = lays == st.session.layouts && vars == st.session.variants;
        if same && sw == keyboard::KEEP && !self.kb_system {
            return None;
        }
        Some(KeyboardChoice {
            layouts: lays,
            variants: vars,
            switch: sw,
            system: self.kb_system,
        })
    }

    fn look_choice(&self) -> Option<LookChoice> {
        if self.skipped.contains("look") {
            return None;
        }
        let st = self.look_state.as_ref();
        let studio_ok = st.map(|s| s.available && s.error.is_none()).unwrap_or(false);
        let mut c = LookChoice::default();
        if studio_ok {
            let st_ref = st.unwrap();
            if let Some(ref m) = self.chosen_mode {
                if m != &st_ref.mode {
                    c.mode = Some(m.clone());
                }
            }
            if let Some(ref a) = self.chosen_accent {
                if !a.eq_ignore_ascii_case(&st_ref.accent) {
                    c.accent = Some(a.clone());
                }
            }
            if self.chosen_accent_surfaces != st_ref.accent_surfaces {
                c.accent_surfaces = Some(self.chosen_accent_surfaces);
            }
            if let Some(ref wp) = self.chosen_wallpaper {
                c.wallpaper = Some(wp.clone());
            }
        }
        if let Some(ref us) = self.chosen_ui_style {
            let cur_us = st
                .map(|s| s.ui_style.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("classic");
            if cur_us != us.as_str() {
                c.ui_style = Some(us.clone());
            }
        }
        if let Some(ref lw) = self.chosen_live_wallpaper {
            let cur_lw = st
                .map(|s| s.live_wallpaper.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("off");
            if cur_lw != lw.as_str() {
                c.live_wallpaper = Some(lw.clone());
            }
        }
        if let Some(ref sid) = self.chosen_style {
            let want_sm = studio::startmenu_layout_for_style(sid);
            let style_diff =
                studio_ok && st.map(|s| s.style.as_str() != sid.as_str()).unwrap_or(true);
            let sm_diff = st
                .map(|s| s.startmenu_layout_available && want_sm != Some(s.startmenu_layout.as_str()))
                .unwrap_or(false);
            if style_diff || sm_diff {
                c.style = Some(sid.clone());
            }
        }
        if let Some(ref fid) = self.chosen_folder_icons {
            let want_is = studio::icon_style_for_folder_style(fid);
            let fi_diff = st
                .map(|s| s.folder_icons_available && s.folder_icons != *fid)
                .unwrap_or(false);
            let is_diff = st
                .map(|s| s.icon_style_available && want_is != Some(s.icon_style.as_str()))
                .unwrap_or(false);
            if fi_diff || is_diff {
                c.folder_icons = Some(fid.clone());
            }
        }
        if let Some(cr) = self.chosen_corner_radius {
            if st
                .map(|s| s.corner_radius_available && s.corner_radius != cr)
                .unwrap_or(false)
            {
                c.corner_radius = Some(cr);
            }
        }
        if studio::is_empty(&c) {
            None
        } else {
            Some(c)
        }
    }

    fn ex_choice(&self) -> Option<Vec<String>> {
        if self.skipped.contains("extras") || self.checked_extras.is_empty() {
            return None;
        }
        let mut ids: Vec<String> = self.checked_extras.iter().cloned().collect();
        ids.sort();
        Some(ids)
    }

    fn apps_choice(&self) -> Option<Vec<String>> {
        if self.skipped.contains("extras") || self.checked_apps.is_empty() {
            return None;
        }
        let mut ids: Vec<String> = self.checked_apps.iter().cloned().collect();
        ids.sort();
        Some(ids)
    }

    fn browser_choice(&self) -> Option<BrowserChoice> {
        if self.skipped.contains("extras") {
            return None;
        }
        let bid = self.chosen_browser.as_ref()?;
        Some(BrowserChoice {
            id: bid.clone(),
            set_default: self.browser_default_pin,
            pin: self.browser_default_pin,
        })
    }

    fn choice(&self) -> Choice {
        Choice {
            keyboard: self.kb_choice(),
            look: self.look_choice(),
            extras: self.ex_choice(),
            apps: self.apps_choice(),
            browser: self.browser_choice(),
        }
    }

    fn is_pack_active(&self, pack_id: &str) -> bool {
        let Some(st) = self.starter_state.as_ref() else {
            return false;
        };
        let Some(pack) = st.packs.iter().find(|p| p.id == pack_id) else {
            return false;
        };
        let targets: Vec<&str> = pack
            .apps
            .iter()
            .filter(|aid| {
                st.categories.iter().any(|c| {
                    c.items
                        .iter()
                        .any(|it| it.id == **aid && !it.installed)
                })
            })
            .map(String::as_str)
            .collect();
        !targets.is_empty() && targets.iter().all(|aid| self.checked_apps.contains(*aid))
    }

    fn toggle_pack(&mut self, pack_id: &str) {
        let Some(st) = self.starter_state.as_ref() else {
            return;
        };
        let Some(pack) = st.packs.iter().find(|p| p.id == pack_id) else {
            return;
        };
        let targets: Vec<String> = pack
            .apps
            .iter()
            .filter(|aid| {
                st.categories
                    .iter()
                    .any(|c| c.items.iter().any(|it| it.id == **aid && !it.installed))
            })
            .cloned()
            .collect();
        let all_on = !targets.is_empty() && targets.iter().all(|a| self.checked_apps.contains(a));
        for aid in targets {
            if all_on {
                self.checked_apps.remove(&aid);
            } else {
                self.checked_apps.insert(aid);
            }
        }
    }

    fn visible_steps(&self) -> Vec<usize> {
        (0..STEPS.len())
            .filter(|&j| !(j == 0 && self.net_auto_skipped))
            .collect()
    }

    fn first_step_idx(&self) -> usize {
        if self.net_auto_skipped { 1 } else { 0 }
    }

    fn status_json(&self) -> Value {
        let step_name = if self.step < STEPS.len() {
            STEPS[self.step].0
        } else if self.step == IDX_WORKING {
            "working"
        } else {
            "done"
        };
        let mut skipped: Vec<String> = self.skipped.iter().cloned().collect();
        skipped.sort();
        let offline_banner = self
            .net_state
            .as_ref()
            .and_then(|n| n.online)
            == Some(false);
        let gpu_warn = self.gpu_state.as_ref().map(|g| g.warning).unwrap_or(false);
        let restore_offer = self
            .restore_state
            .as_ref()
            .map(|r| r.offer)
            .unwrap_or(false);
        json!({
            "visible": true,
            "step": step_name,
            "painted": self.painted,
            "gate": self.gate_text,
            "busy": self.busy,
            "ready": {
                "network": self.ready_net,
                "keyboard": self.ready_kb,
                "look": self.ready_look,
                "extras": self.ready_extras,
                "gpu": self.ready_gpu,
            },
            "skipped": skipped,
            "marker": marker::read(),
            "first_sign_in": self.first_sign_in,
            "standalone": self.standalone,
            "show_at_startup": self.show_at_startup,
            "result_ok": self.result.as_ref().and_then(|r| r.get("ok")).cloned().unwrap_or(Value::Null),
            "network": {
                "online": self.net_state.as_ref().and_then(|n| n.online),
                "auto_skipped": self.net_auto_skipped,
                "polling": false,
                "offline_banner": offline_banner,
                "last": self.net_last,
                "settings_last": self.net_open_last,
            },
            "import": {
                "shown": self.import_available,
                "last": self.import_last,
            },
            "starter": {
                "apps": self.apps_choice().unwrap_or_default(),
                "browser": self.chosen_browser,
                "entry_last": self.entry_last,
            },
            "gpu": {
                "warning": gpu_warn,
                "banner_shown": gpu_warn,
                "drivers": self.gpu_state.as_ref().map(|g| g.drivers.clone()).unwrap_or_default(),
                "devmgr_last": self.gpu_devmgr_last,
            },
            "restore": {
                "shown": restore_offer || self.restore_created_id.is_some(),
                "offer": restore_offer,
                "created": self.restore_created_id,
                "last": self.restore_last,
            },
            "mode": if self.light { "light" } else { "dark" },
            "accent": self.current_accent_hex(),
            "ui_style": self.current_ui_style_id(),
            "live_wallpaper": self.current_live_wallpaper_id(),
            "tool_last": self.done_tool_last,
        })
    }

    fn apply_bg_msg(&mut self, msg: BgMsg) {
        match msg {
            BgMsg::NetLoaded(st) => {
                let online = st.online;
                let avail = st.available;
                if !st.networks.is_empty() && self.net_selected_idx.is_none() {
                    self.net_selected_idx = Some(0);
                }
                self.net_state = Some(st);
                self.ready_net = true;
                if !self.net_checked_once {
                    self.net_checked_once = true;
                    if !self.net_user_opened && (online == Some(true) || !avail) {
                        self.net_auto_skipped = true;
                        self.skipped.insert("network".to_string());
                        if self.step == 0 {
                            self.step = 1;
                        }
                    }
                }
            }
            BgMsg::NetRefreshed(st) => {
                self.net_busy = false;
                self.net_note = None;
                // The list (and its selection) starts over: drop a password typed for the old pick.
                self.net_pass.clear();
                if self.focus == FocusField::NetPass {
                    self.focus = FocusField::None;
                }
                self.net_selected_idx = if st.networks.is_empty() { None } else { Some(0) };
                self.net_state = Some(st);
            }
            BgMsg::NetConnected(conn, st_opt) => {
                self.net_busy = false;
                self.net_pass.clear();
                let ok = conn.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                if ok {
                    let ssid = conn.get("ssid").and_then(|v| v.as_str()).unwrap_or("");
                    self.net_note = Some((format!("Connected to {ssid}."), "good".into()));
                } else {
                    let err = conn
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Could not connect.");
                    self.net_note = Some((err.to_string(), "warn".into()));
                }
                self.net_last = Some(conn);
                if let Some(st) = st_opt {
                    self.net_state = Some(st);
                }
            }
            BgMsg::KbLoaded(st, cat) => {
                let (lays, vars) = keyboard::start_layouts(&st);
                let active: Vec<(String, String)> = lays
                    .into_iter()
                    .zip(vars)
                    .filter(|(l, _)| !l.is_empty())
                    .collect();
                self.kb_active = if active.is_empty() {
                    vec![("us".to_string(), String::new())]
                } else {
                    active
                };

                let mut sw_opts = Vec::new();
                let cur_lbl = if st.switch.is_empty() {
                    "none".to_string()
                } else {
                    keyboard::switch_label(&st.switch)
                };
                sw_opts.push((keyboard::KEEP.to_string(), format!("Keep ({cur_lbl})")));
                for &(k, n) in keyboard::SWITCH_KEYS {
                    sw_opts.push((k.to_string(), n.to_string()));
                }
                sw_opts.push((keyboard::NONE.to_string(), "No switch key".to_string()));
                self.kb_switch_options = sw_opts;
                self.kb_switch_idx = 0;

                let mut notes = Vec::new();
                if !st.other_switcher.is_empty() {
                    let names = st
                        .other_switcher
                        .iter()
                        .map(|o| o.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    notes.push(format!(
                        "{names} already switches your layouts, so Welcome leaves the switch key alone."
                    ));
                }
                let tools: Vec<&str> = st
                    .others
                    .iter()
                    .filter(|o| o.kind == "tool")
                    .map(|o| o.name.as_str())
                    .collect();
                if !tools.is_empty() {
                    notes.push(format!(
                        "Also started at sign-in, and may set layouts again: {}.",
                        tools.join(", ")
                    ));
                }
                self.kb_note_text = notes.join("\n");
                self.kb_state = Some(st);
                self.kb_cat = cat;
                self.rebuild_kb_filter();
                self.ready_kb = true;
            }
            BgMsg::LookLoaded(st) => {
                self.chosen_accent_surfaces = st.accent_surfaces;
                self.look_state = Some(st);
                self.ready_look = true;
            }
            BgMsg::ExtrasLoaded(ex, st) => {
                self.extras_state = Some(ex);
                self.starter_state = Some(st);
                self.ready_extras = true;
            }
            BgMsg::RestoreLoaded(st) => {
                self.restore_state = Some(st);
            }
            BgMsg::RestoreCreated(res) => {
                self.restore_busy = false;
                let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                if ok {
                    let rid = res
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| "created".to_string());
                    let suffix = if rid == "created" {
                        String::new()
                    } else {
                        format!(" ({rid})")
                    };
                    self.restore_created_id = Some(rid);
                    self.restore_note = Some((
                        format!("Initial restore point created{suffix}."),
                        "good".into(),
                    ));
                } else {
                    let err = res
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Could not create restore point.");
                    self.restore_note = Some((err.to_string(), "warn".into()));
                }
                self.restore_last = Some(res);
            }
            BgMsg::GpuLoaded(st) => {
                self.gpu_state = Some(st);
                self.ready_gpu = true;
            }
            BgMsg::PlanReady(lines) => {
                if let Some(ref mut m) = self.modal {
                    if m.title == "What Finish will do" {
                        m.lines = lines;
                    }
                }
            }
            BgMsg::WorkNote(note) => {
                self.work_text = note;
            }
            BgMsg::Finished(res) => {
                self.busy = false;
                self.result = Some(res);
                self.show_at_startup = !marker::exists();
                self.step = IDX_DONE;
                self.body_scroll[IDX_DONE] = 0;
            }
            BgMsg::WallpaperDecoded(path, max_side, img) => {
                self.wp_cache.insert(path, max_side, img);
            }
        }
    }
}

fn spawn_initial_loads(tx: &BgTx, wp_list: &[WallpaperInfo], backdrop_path: Option<&str>, backdrop_side: u32) {
    if let Some(bp) = backdrop_path {
        let bp = bp.to_string();
        let tx = tx.clone();
        std::thread::spawn(move || {
            if let Some(img) = DecodedImage::decode_file(&bp, backdrop_side) {
                let _ = tx.send(BgMsg::WallpaperDecoded(bp, backdrop_side, img));
            }
        });
    }
    if !wp_list.is_empty() {
        let paths: Vec<String> = wp_list.iter().map(|w| w.path.clone()).collect();
        let tx = tx.clone();
        std::thread::spawn(move || {
            for p in paths {
                if let Some(img) = DecodedImage::decode_file(&p, 260) {
                    let _ = tx.send(BgMsg::WallpaperDecoded(p, 260, img));
                }
            }
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::NetLoaded(network::now(false)));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let st = keyboard::now();
            let cat = keyboard::catalog(None);
            let _ = tx.send(BgMsg::KbLoaded(st, cat));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::LookLoaded(studio::now()));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let ex = extras::now();
            let st = starter::now();
            let _ = tx.send(BgMsg::ExtrasLoaded(ex, st));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::RestoreLoaded(restore::now()));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::GpuLoaded(gpu::nvidia_driver_status(None)));
        });
    }
}

fn set_frameless_fullscreen(conn: &RustConnection, root: Window, win: Window) {
    // _MOTIF_WM_HINTS: flags=2 (decorations), decorations=0
    if let Ok(cookie) = conn.intern_atom(false, b"_MOTIF_WM_HINTS") {
        if let Ok(rep) = cookie.reply() {
            let hints: [u32; 5] = [2, 0, 0, 0, 0];
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win,
                rep.atom,
                rep.atom,
                &hints,
            );
        }
    }
    if let (Ok(c_state), Ok(c_fs)) = (
        conn.intern_atom(false, b"_NET_WM_STATE"),
        conn.intern_atom(false, b"_NET_WM_STATE_FULLSCREEN"),
    ) {
        if let (Ok(r_state), Ok(r_fs)) = (c_state.reply(), c_fs.reply()) {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win,
                r_state.atom,
                AtomEnum::ATOM,
                &[r_fs.atom],
            );
            let ev = ClientMessageEvent::new(
                32,
                win,
                r_state.atom,
                [1, r_fs.atom, 0, 1, 0],
            );
            let _ = conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            );
        }
    }
}

/// Draw the full Wizard UI into `surf` and populate `st.hits` for interactive hit-testing.
fn render_wizard(st: &mut WizardState, surf: &mut ShmSurface, text: &mut TextEngine) {
    st.hits.clear();
    st.body_scrollbar = None;
    st.kb_list_scrollbar = None;
    st.modal_scrollbar = None;
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let pal = st.palette();

    // 1. Backdrop (dimmed 4K wallpaper or stage color — never blocks UI thread!)
    let full_rect = Rect::new(0, 0, sw, sh);
    if let Some(ref wp_path) = st.backdrop_path {
        let target_side = (sw.max(sh) as u32).clamp(640, 1920);
        if let Some(img) = st.wp_cache.get_cached(wp_path, target_side) {
            blit_image_cover(surf, img, full_rect, 0.0, Some(pal.scrim), None);
        } else {
            surf.clear(pal.stage);
        }
    } else {
        surf.clear(pal.stage);
    }

    // 2. Centered elevated Code C rounded window card (responsive across 1366x768, 1080p@150%, 4K@200%)
    let card_w = px(920.0).min((sw - px(40.0)).max(px(520.0))).min(sw);
    let card_h = px(660.0).min((sh - px(32.0)).max(px(420.0))).min(sh);
    let card_x = (sw - card_w) / 2;
    let card_y = (sh - card_h) / 2;
    let card = Rect::new(card_x, card_y, card_w, card_h);
    let r_win_px = ModernTokens::radius_px(pal.tok.r_window, card.w, card.h, s);
    let bw_1 = px(1.0).max(1);
    fill_rounded_rect(surf, card.x, card.y, card.w, card.h, r_win_px, pal.card);
    stroke_rounded_rect(surf, card.x, card.y, card.w, card.h, r_win_px, bw_1, pal.panel_line);
    if !pal.tok.is_light && card.w > r_win_px * 2 + 4 {
        let spec = mix_rgb(pal.card, (255, 255, 255), 0.12);
        surf.fill_rect(card.x + r_win_px, card.y + bw_1, card.w - r_win_px * 2, bw_1, spec);
    }

    let mut cur_y = card.y + bw_1;

    // 3. Optional Preview Banner (automation / read-only mode)
    if let Some(ref gtext) = st.gate_text.clone() {
        let msg = format!("Preview only. {gtext}");
        let lines = wrap_lines(text, &msg, 11.5, s, FontRole::UiRegular, card.w - px(48.0));
        let (_, _, lh) = text.line_metrics(11.5, s, FontRole::UiRegular);
        let bh = (lines.len() as i32) * lh + px(12.0);
        let br = Rect::new(card.x + px(16.0), cur_y + px(8.0), card.w - px(32.0), bh);
        let r_ban = ModernTokens::radius_px(pal.tok.r_input, br.w, br.h, s);
        fill_rounded_rect(surf, br.x, br.y, br.w, br.h, r_ban, pal.banner);
        let mut ly = br.y + px(6.0);
        for line in &lines {
            draw_text_clipped(
                surf,
                text,
                line,
                br.x + px(12.0),
                ly,
                11.5,
                s,
                FontRole::UiRegular,
                pal.banner_text,
                None,
            );
            ly += lh;
        }
        cur_y = br.bottom() + px(4.0);
    }

    // 4. Card Header
    let header_h = px(54.0);
    let header = Rect::new(card.x + bw_1, cur_y, card.w - bw_1 * 2, header_h);
    // Header bottom divider
    fill_rect_clipped(
        surf,
        Rect::new(card.x + bw_1, header.bottom(), card.w - bw_1 * 2, bw_1),
        pal.panel_line,
        None,
    );

    // Sharp 90° 3×3 NFUA emblem (Rule #1: strict rx=0!) + "Welcome to NFUA OS"
    let logo_sz = px(18.0);
    let logo_x = header.x + px(26.0);
    let logo_y = header.y + (header.h - logo_sz) / 2;
    dialogs::draw_nfua_logo_3x3(surf, logo_x, logo_y, logo_sz);

    let hello_str = format!("Welcome to {OS_NAME}");
    let (_, _, h0_lh) = text.line_metrics(13.0, s, FontRole::UiBold);
    let hello_x = logo_x + logo_sz + px(10.0);
    let hello_y = header.y + (header.h - h0_lh) / 2;
    let hello_w = draw_text_clipped(
        surf,
        text,
        &hello_str,
        hello_x,
        hello_y,
        13.0,
        s,
        FontRole::UiBold,
        pal.heading,
        None,
    );

    // "Skip setup" pill link on right (compute first so stepper centers cleanly without overlap)
    let vis = st.visible_steps();
    let on_step = st.step < STEPS.len();
    let right_bound = if on_step {
        let skip_lbl = "Skip setup";
        let sw_txt = text.measure_width(skip_lbl, 11.5, s, FontRole::UiRegular);
        let (_, _, slh) = text.line_metrics(11.5, s, FontRole::UiRegular);
        let sp_w = sw_txt + px(18.0);
        let sp_h = px(26.0);
        let sr = Rect::new(
            header.right() - px(24.0) - sp_w,
            header.y + (header.h - sp_h) / 2,
            sp_w,
            sp_h,
        );
        if st.hovered == Some(HitAction::SkipSetup) {
            let r_p = ModernTokens::radius_px(pal.tok.r_pill, sr.w, sr.h, s);
            fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, r_p, pal.tok.hover);
            stroke_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, r_p, bw_1, pal.tok.border_strong);
        }
        draw_text_clipped(
            surf,
            text,
            skip_lbl,
            sr.x + px(9.0),
            sr.y + (sr.h - slh) / 2,
            11.5,
            s,
            FontRole::UiRegular,
            pal.link,
            None,
        );
        st.hits.push(HitRegion {
            rect: sr,
            action: HitAction::SkipSetup,
            cursor: CursorKind::Pointer,
            enabled: !st.busy,
        });
        sr.x - px(12.0)
    } else {
        header.right() - px(24.0)
    };

    // Full-pill step indicators centered between title and Skip setup
    let left_bound = hello_x + hello_w + px(14.0);
    let avail_pills_w = (right_bound - left_bound).max(px(120.0));
    let pill_h = px(26.0);
    let mut pill_gap = px(8.0);
    let mut pill_pad_x = px(12.0);
    let pill_font = 11.5;
    let cur_step = st.step;
    let measure_pills = |text: &mut TextEngine, pad_x: i32, gap: i32| -> (Vec<(usize, String, i32)>, i32) {
        let mut specs = Vec::new();
        let mut tot = 0;
        for (num, &j) in vis.iter().enumerate() {
            let is_done = (on_step && j < cur_step) || cur_step == IDX_DONE;
            let lbl = if is_done {
                format!("\u{2713} {}", STEPS[j].1)
            } else {
                format!("{}  {}", num + 1, STEPS[j].1)
            };
            let role = if (on_step && j == cur_step) || is_done {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let w = text.measure_width(&lbl, pill_font, s, role) + pad_x * 2;
            tot += w;
            specs.push((j, lbl, w));
        }
        if !specs.is_empty() {
            tot += gap * (specs.len() as i32 - 1);
        }
        (specs, tot)
    };
    let (mut pill_specs, mut total_pills_w) = measure_pills(text, pill_pad_x, pill_gap);
    if total_pills_w > avail_pills_w {
        pill_pad_x = px(8.0);
        pill_gap = px(5.0);
        let (s2, t2) = measure_pills(text, pill_pad_x, pill_gap);
        pill_specs = s2;
        total_pills_w = t2;
    }
    let ideal_x = header.x + (header.w - total_pills_w) / 2;
    let mut px_cur = if ideal_x >= left_bound && ideal_x + total_pills_w <= right_bound {
        ideal_x
    } else {
        left_bound + ((avail_pills_w - total_pills_w) / 2).max(0)
    };
    let py_pill = header.y + (header.h - pill_h) / 2;
    for (j, lbl, pw) in pill_specs {
        let pr = Rect::new(px_cur, py_pill, pw, pill_h);
        let is_active = on_step && j == st.step;
        let is_done = (on_step && j < st.step) || st.step == IDX_DONE;
        let is_hov = st.hovered == Some(HitAction::StepPill(j));
        let (bg, fg, border, role) = if is_active {
            (pal.accent, pal.accent_fg, None, FontRole::UiBold)
        } else if is_done {
            (
                if is_hov { pal.tok.hover } else { pal.pill_bg },
                pal.good,
                Some(if is_hov { pal.good } else { pal.pill_border }),
                FontRole::UiBold,
            )
        } else {
            (
                if is_hov { pal.tok.hover } else { pal.pill_bg },
                if is_hov { pal.text } else { pal.step_off },
                Some(if is_hov { pal.tok.border_strong } else { pal.pill_border }),
                FontRole::UiRegular,
            )
        };
        let pr_rad = ModernTokens::radius_px(pal.tok.r_pill, pr.w, pr.h, s);
        fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, pr_rad, bg);
        if let Some(bc) = border {
            stroke_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, pr_rad, bw_1, bc);
        }
        let (_, _, lh) = text.line_metrics(pill_font, s, role);
        draw_text_clipped(
            surf,
            text,
            &lbl,
            pr.x + pill_pad_x,
            pr.y + (pr.h - lh) / 2,
            pill_font,
            s,
            role,
            fg,
            None,
        );
        if on_step && !st.busy {
            st.hits.push(HitRegion {
                rect: pr,
                action: HitAction::StepPill(j),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        px_cur += pw + pill_gap;
    }

    // 5. Card Footer
    let footer_h = px(56.0);
    let footer = Rect::new(card.x + bw_1, card.bottom() - footer_h - bw_1, card.w - bw_1 * 2, footer_h);
    // Fill footer background inside rounded bottom corners
    fill_round_rect(
        surf,
        Rect::new(card.x + bw_1, footer.y, card.w - bw_1 * 2, footer_h),
        (r_win_px - bw_1).max(0) as f32,
        pal.card_footer,
        None,
        Some(footer),
    );
    // Square off top corners of footer
    fill_rect_clipped(
        surf,
        Rect::new(footer.x, footer.y, footer.w, px(16.0)),
        pal.card_footer,
        None,
    );
    fill_rect_clipped(
        surf,
        Rect::new(footer.x, footer.y, footer.w, bw_1),
        pal.panel_line,
        None,
    );

    // Footer left: "What Finish will do..." + "Show on next sign-in" pill toggle switch
    let compact_footer = card.w < px(740.0);
    let mut left_x = footer.x + px(26.0);
    if on_step {
        let plan_lbl = if compact_footer { "Plan..." } else { "What Finish will do..." };
        let pw_txt = text.measure_width(plan_lbl, 11.5, s, FontRole::UiRegular);
        let (_, _, plh) = text.line_metrics(11.5, s, FontRole::UiRegular);
        let pr = Rect::new(left_x, footer.y + (footer.h - plh) / 2, pw_txt, plh);
        draw_text_clipped(
            surf,
            text,
            plan_lbl,
            pr.x,
            pr.y,
            11.5,
            s,
            FontRole::UiRegular,
            pal.link,
            None,
        );
        if st.hovered == Some(HitAction::ShowPlan) {
            fill_rect_clipped(
                surf,
                Rect::new(pr.x, pr.bottom() - px(1.0), pr.w, bw_1),
                pal.link,
                None,
            );
        }
        st.hits.push(HitRegion {
            rect: Rect::new(pr.x - px(4.0), pr.y - px(4.0), pr.w + px(8.0), pr.h + px(8.0)),
            action: HitAction::ShowPlan,
            cursor: CursorKind::Pointer,
            enabled: !st.busy,
        });
        left_x = pr.right() + px(18.0);
    }

    // "Show on next sign-in" full-pill toggle switch (`draw_toggle_switch` via `draw_toggle_row`)
    {
        let cb_lbl = if compact_footer {
            "Next sign-in"
        } else {
            "Show on next sign-in"
        };
        let cb_w = px(48.0) + text.measure_width(cb_lbl, 12.0, s, FontRole::UiRegular);
        let cb_h = px(26.0);
        let cb_r = Rect::new(left_x, footer.y + (footer.h - cb_h) / 2, cb_w, cb_h);
        let hov = st.hovered == Some(HitAction::ShowAtStartupCheck);
        let en = !st.busy && st.gate_text.is_none();
        draw_toggle_row(
            surf,
            text,
            cb_r,
            cb_lbl,
            st.show_at_startup,
            en,
            hov,
            &pal,
            s,
            None,
        );
        st.hits.push(HitRegion {
            rect: cb_r,
            action: HitAction::ShowAtStartupCheck,
            cursor: if en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: en,
        });
    }

    // Footer right full-pill buttons: Back, Skip this step, Next / Finish / Close preview / Get started
    let btn_h = px(34.0);
    let btn_y = footer.y + (footer.h - btn_h) / 2;
    let btn_gap = px(10.0);
    let mut right_x = footer.right() - px(26.0);

    let next_lbl = if !on_step {
        if st.step == IDX_DONE {
            "Get started"
        } else {
            "Next"
        }
    } else if st.step == STEPS.len() - 1 {
        if st.gate_text.is_some() {
            "Close preview"
        } else {
            "Finish"
        }
    } else {
        "Next"
    };
    let next_enabled = on_step || st.step == IDX_DONE;
    let next_w = (text.measure_width(next_lbl, 12.0, s, FontRole::UiBold) + px(42.0)).max(px(108.0));
    let next_r = Rect::new(right_x - next_w, btn_y, next_w, btn_h);
    draw_button(
        surf,
        text,
        next_r,
        next_lbl,
        true,
        next_enabled,
        st.hovered == Some(HitAction::Next),
        &pal,
        s,
        None,
    );
    st.hits.push(HitRegion {
        rect: next_r,
        action: HitAction::Next,
        cursor: if next_enabled { CursorKind::Pointer } else { CursorKind::Arrow },
        enabled: next_enabled,
    });
    right_x = next_r.x - btn_gap;

    if on_step {
        let skip_lbl = if compact_footer { "Skip" } else { "Skip this step" };
        let skip_w = (text.measure_width(skip_lbl, 12.0, s, FontRole::UiRegular) + px(34.0))
            .max(if compact_footer { px(72.0) } else { px(114.0) });
        let skip_r = Rect::new(right_x - skip_w, btn_y, skip_w, btn_h);
        draw_button(
            surf,
            text,
            skip_r,
            skip_lbl,
            false,
            !st.busy,
            st.hovered == Some(HitAction::SkipStep),
            &pal,
            s,
            None,
        );
        st.hits.push(HitRegion {
            rect: skip_r,
            action: HitAction::SkipStep,
            cursor: CursorKind::Pointer,
            enabled: !st.busy,
        });
        right_x = skip_r.x - btn_gap;

        let back_lbl = "Back";
        let back_en = !st.busy && st.step > st.first_step_idx();
        let back_w = if compact_footer { px(78.0) } else { px(96.0) };
        let back_r = Rect::new(right_x - back_w, btn_y, back_w, btn_h);
        draw_button(
            surf,
            text,
            back_r,
            back_lbl,
            false,
            back_en,
            st.hovered == Some(HitAction::Back),
            &pal,
            s,
            None,
        );
        st.hits.push(HitRegion {
            rect: back_r,
            action: HitAction::Back,
            cursor: if back_en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: back_en,
        });
    }

    // 6. Card Body Area
    let body_x = card.x + px(40.0);
    let body_w = (card.w - px(80.0)).max(px(400.0));
    let mut y = header.bottom() + px(14.0);

    // Optional GPU warning banner (fixed above hero)
    if st.gpu_state.as_ref().map(|g| g.warning).unwrap_or(false) {
        let g = st.gpu_state.as_ref().unwrap().clone();
        let msg = gpu::banner_message(&g);
        let lines = wrap_lines(text, &msg, 11.5, s, FontRole::UiRegular, body_w - px(24.0));
        let (_, _, lh) = text.line_metrics(11.5, s, FontRole::UiRegular);
        let note_h = if st.gpu_note.is_some() { lh + px(4.0) } else { 0 };
        let bh = px(16.0) + lh + px(4.0) + (lines.len() as i32) * lh + px(34.0) + note_h;
        let br = Rect::new(body_x, y, body_w, bh);
        draw_modern_card(surf, br, Some(pal.panel), Some((pal.warn, bw_1)), &pal, s, None);
        let mut gy = br.y + px(8.0);
        draw_text_clipped(
            surf,
            text,
            "NVIDIA graphics driver is not active",
            br.x + px(12.0),
            gy,
            12.0,
            s,
            FontRole::UiBold,
            pal.warn,
            None,
        );
        gy += lh + px(4.0);
        for line in &lines {
            draw_text_clipped(
                surf,
                text,
                line,
                br.x + px(12.0),
                gy,
                11.5,
                s,
                FontRole::UiRegular,
                pal.text,
                None,
            );
            gy += lh;
        }
        gy += px(6.0);
        let dm_r = Rect::new(br.x + px(12.0), gy, px(170.0), px(26.0));
        draw_button(
            surf,
            text,
            dm_r,
            "Open Device Manager...",
            false,
            g.devmgr_app,
            st.hovered == Some(HitAction::GpuOpenDevmgr),
            &pal,
            s,
            None,
        );
        st.hits.push(HitRegion {
            rect: dm_r,
            action: HitAction::GpuOpenDevmgr,
            cursor: if g.devmgr_app { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: g.devmgr_app,
        });
        let gd_r = Rect::new(dm_r.right() + px(8.0), gy, px(160.0), px(26.0));
        draw_button(
            surf,
            text,
            gd_r,
            "Driver setup guide...",
            false,
            true,
            st.hovered == Some(HitAction::GpuShowGuide),
            &pal,
            s,
            None,
        );
        st.hits.push(HitRegion {
            rect: gd_r,
            action: HitAction::GpuShowGuide,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        if let Some((ref ntxt, ref nkind)) = st.gpu_note {
            let col = if nkind == "warn" { pal.warn } else { pal.text_dim };
            draw_text_clipped(
                surf,
                text,
                ntxt,
                br.x + px(12.0),
                dm_r.bottom() + px(4.0),
                11.0,
                s,
                FontRole::UiRegular,
                col,
                None,
            );
        }
        y = br.bottom() + px(10.0);
    }

    // Hero Row (40×40 icon + H1 + subtitle)
    let (hero_icon, hero_title, hero_sub, hero_icon_col) = match st.step {
        0 => (
            "network",
            "Let's get you connected",
            "Pick a Wi-Fi network or open Network Settings. You can also skip this step.",
            pal.accent,
        ),
        1 => (
            "keyboard",
            "Language & Keyboard",
            "Choose the layouts you type with and how to switch between them.",
            pal.accent,
        ),
        2 => (
            "look",
            "Look & Style",
            "Switch between Classic and Modern (Titanium Neon), theme, accent, folder style & live wallpaper.",
            pal.accent,
        ),
        3 => (
            "extras",
            "Apps & Extras",
            "Pick a starter pack, browser, or optional apps; NFUA Store confirms before installing.",
            pal.accent,
        ),
        IDX_WORKING => (
            "",
            "Setting things up...",
            "This takes a moment. Please keep this window open.",
            pal.accent,
        ),
        _ => {
            let ok = st
                .result
                .as_ref()
                .and_then(|r| r.get("ok"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if ok {
                (
                    "done",
                    "You're all set!",
                    "Your NFUA OS desktop is ready.",
                    pal.good,
                )
            } else {
                (
                    "done",
                    "Almost there",
                    "Some items need attention \u{2014} see the summary below.",
                    pal.warn,
                )
            }
        }
    };

    let icon_r = Rect::new(body_x, y, px(40.0), px(40.0));
    if !hero_icon.is_empty() {
        draw_step_hero_icon(surf, hero_icon, icon_r, hero_icon_col, s);
    }
    let tx = body_x + px(52.0);
    let (_, _, h1_lh) = text.line_metrics(24.0, s, FontRole::UiBold);
    let (_, _, sub_lh) = text.line_metrics(13.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        hero_title,
        tx,
        y - px(2.0),
        24.0,
        s,
        FontRole::UiBold,
        pal.heading,
        None,
    );
    draw_text_clipped(
        surf,
        text,
        hero_sub,
        tx,
        y + h1_lh + px(2.0),
        13.0,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        None,
    );

    let content_top = (y + h1_lh + sub_lh + px(8.0)).max(icon_r.bottom() + px(8.0));
    let content_bottom = footer.y - px(8.0);
    let scroll_clip = Rect::new(body_x, content_top, body_w, (content_bottom - content_top).max(40));
    st.body_clip = scroll_clip;

    let sb_w = px(12.0);
    let inner_w = body_w - sb_w - px(8.0);
    let scroll_y = st.body_scroll[st.step];
    let content_start_y = content_top - scroll_y;

    let content_end_y = match st.step {
        0 => render_page_network(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        1 => render_page_keyboard(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        2 => render_page_look(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        3 => render_page_extras(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        IDX_WORKING => render_page_working(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        _ => render_page_done(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
    };

    let content_h = (content_end_y - content_start_y).max(0);
    let max_sc = (content_h - scroll_clip.h).max(0);
    st.body_max_scroll[st.step] = max_sc;
    if st.reveal_body_end {
        st.reveal_body_end = false;
        if st.body_scroll[st.step] != max_sc {
            // The page was painted at the old scroll offset: paint it again at its end.
            st.body_scroll[st.step] = max_sc;
            render_wizard(st, surf, text);
            return;
        }
    }
    if st.body_scroll[st.step] > max_sc {
        st.body_scroll[st.step] = max_sc;
    }

    // Draw vertical scrollbar if scrollable (draggable thumb + track click-jump + generous hit strip)
    let min_hit_w = px(14.0).max(14);
    st.body_scrollbar = if max_sc > 0 {
        VScrollbar::compute(
            scroll_clip.right() - sb_w,
            scroll_clip.y,
            sb_w,
            scroll_clip.h,
            scroll_clip.h,
            content_h,
            st.body_scroll[st.step],
            px(24.0),
            min_hit_w,
        )
    } else {
        None
    };
    if let Some(sb) = st.body_scrollbar {
        let track = Rect::new(sb.track_x, sb.track_y, sb.track_w, sb.track_h);
        fill_rect_clipped(surf, track, pal.card_footer, None);
        let active = st.hovered == Some(HitAction::BodyScrollbar)
            || matches!(st.dragging_sb, Some(ScrollDrag::Body(_)));
        let thumb_col = if active {
            mix_rgb(pal.field_border, pal.text, 0.35)
        } else {
            pal.field_border
        };
        fill_round_rect(
            surf,
            Rect::new(sb.track_x + px(1.0), sb.thumb_y, sb.track_w - px(2.0), sb.thumb_h),
            pxf(3.0),
            thumb_col,
            None,
            None,
        );
        st.hits.push(HitRegion {
            rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
            action: HitAction::BodyScrollbar,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }

    // Floating switch-key dropdown overlay (Step 1)
    if st.step == 1 && st.kb_combo_open {
        let row_h = px(28.0);
        let menu_h = (st.kb_switch_options.len() as i32) * row_h + px(6.0);
        let mut my = st.kb_combo_rect.bottom() + px(2.0);
        if my + menu_h > card.bottom() - px(8.0) {
            my = (st.kb_combo_rect.y - menu_h - px(2.0)).max(card.y + px(8.0));
        }
        let mr = Rect::new(st.kb_combo_rect.x, my, st.kb_combo_rect.w.max(px(210.0)), menu_h);
        fill_round_rect(
            surf,
            mr,
            pxf(6.0),
            pal.field,
            Some((pal.accent, pxf(1.0).max(1.0))),
            None,
        );
        let opts_clone = st.kb_switch_options.clone();
        for (idx, (_k, lbl)) in opts_clone.iter().enumerate() {
            let rr = Rect::new(mr.x + px(3.0), mr.y + px(3.0) + (idx as i32) * row_h, mr.w - px(6.0), row_h);
            let is_sel = idx == st.kb_switch_idx;
            let is_hov = st.hovered == Some(HitAction::KbComboItem(idx));
            if is_sel {
                fill_round_rect(surf, rr, pxf(4.0), pal.accent, None, None);
            } else if is_hov {
                fill_round_rect(surf, rr, pxf(4.0), pal.hover_list, None, None);
            }
            let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
            draw_text_clipped(
                surf,
                text,
                lbl,
                rr.x + px(8.0),
                rr.y + (rr.h - lh) / 2,
                12.0,
                s,
                FontRole::UiRegular,
                if is_sel { pal.accent_fg } else { pal.text },
                None,
            );
            st.hits.push(HitRegion {
                rect: rr,
                action: HitAction::KbComboItem(idx),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }

    // Modal viewer overlay (What Finish will do / NVIDIA driver setup guide)
    if let Some(ref mut modal) = st.modal {
        surf.blend_rect(0, 0, sw, sh, (0, 0, 0), 150);
        let mw = px(680.0).min(sw - px(48.0));
        let mh = px(460.0).min(sh - px(48.0));
        let mr = Rect::new((sw - mw) / 2, (sh - mh) / 2, mw, mh);
        draw_card(surf, mr.x, mr.y, mr.w, mr.h, s, &pal.tok);
        draw_text_clipped(
            surf,
            text,
            &modal.title,
            mr.x + px(22.0),
            mr.y + px(16.0),
            15.0,
            s,
            FontRole::UiBold,
            pal.heading,
            None,
        );
        let box_r = Rect::new(
            mr.x + px(22.0),
            mr.y + px(48.0),
            mr.w - px(44.0),
            mr.h - px(108.0),
        );
        let r_box = ModernTokens::radius_px(pal.tok.r_input, box_r.w, box_r.h, s);
        fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_box, pal.field);
        stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_box, bw_1, pal.panel_line);
        let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
        let msb_w = px(10.0);
        let mut wrapped = Vec::new();
        for l in &modal.lines {
            wrapped.extend(wrap_lines(
                text,
                l,
                12.0,
                s,
                FontRole::UiRegular,
                box_r.w - px(28.0) - msb_w,
            ));
        }
        let total_h = (wrapped.len() as i32) * (lh + px(2.0)) + px(16.0);
        modal.max_scroll = (total_h - box_r.h).max(0);
        modal.scroll_y = modal.scroll_y.clamp(0, modal.max_scroll);
        let mut ly = box_r.y + px(10.0) - modal.scroll_y;
        let inner_clip = Rect::new(box_r.x + 2, box_r.y + 2, box_r.w - msb_w - 6, box_r.h - 4);
        for l in &wrapped {
            let col = if l.trim_start().starts_with('!') {
                pal.warn
            } else {
                pal.text
            };
            draw_text_clipped(
                surf,
                text,
                l,
                box_r.x + px(12.0),
                ly,
                12.0,
                s,
                FontRole::UiRegular,
                col,
                Some(inner_clip),
            );
            ly += lh + px(2.0);
        }
        let modal_sb = if modal.max_scroll > 0 {
            VScrollbar::compute(
                box_r.right() - msb_w - px(3.0),
                box_r.y + px(4.0),
                msb_w + px(3.0),
                box_r.h - px(8.0),
                box_r.h,
                total_h,
                modal.scroll_y,
                px(24.0),
                min_hit_w,
            )
        } else {
            None
        };
        if let Some(sb) = modal_sb {
            let active = st.hovered == Some(HitAction::ModalScrollbar)
                || matches!(st.dragging_sb, Some(ScrollDrag::Modal(_)));
            let thumb_col = if active {
                mix_rgb(pal.field_border, pal.text, 0.35)
            } else {
                pal.field_border
            };
            fill_rect_clipped(
                surf,
                Rect::new(sb.track_x, sb.track_y, msb_w, sb.track_h),
                pal.card_footer,
                None,
            );
            fill_round_rect(
                surf,
                Rect::new(sb.track_x + px(1.0), sb.thumb_y, msb_w - px(2.0), sb.thumb_h),
                pxf(3.0),
                thumb_col,
                None,
                None,
            );
        }
        st.modal_scrollbar = modal_sb;
        let close_r = Rect::new(mr.right() - px(116.0), mr.bottom() - px(46.0), px(96.0), px(32.0));
        draw_button(
            surf,
            text,
            close_r,
            "Close",
            true,
            true,
            st.hovered == Some(HitAction::ModalClose),
            &pal,
            s,
            None,
        );
        // Replace hits so modal captures all clicks cleanly
        st.hits.clear();
        if let Some(sb) = st.modal_scrollbar {
            st.hits.push(HitRegion {
                rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                action: HitAction::ModalScrollbar,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        st.hits.push(HitRegion {
            rect: close_r,
            action: HitAction::ModalClose,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }

    st.painted = true;
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    primary: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let bw = (1.0 * s).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, s);
    let (bg, fg, bcol, role) = if primary {
        if !enabled {
            (pal.button, pal.text_disabled, pal.panel_line, FontRole::UiBold)
        } else if hovered {
            (pal.accent_hover, pal.accent_fg, pal.accent_hover, FontRole::UiBold)
        } else {
            (pal.accent, pal.accent_fg, pal.accent, FontRole::UiBold)
        }
    } else if !enabled {
        (pal.panel, pal.text_disabled, pal.panel_line, FontRole::UiRegular)
    } else if hovered {
        (pal.button_hover, pal.heading, pal.accent, FontRole::UiRegular)
    } else {
        (pal.button, pal.text, pal.button_border, FontRole::UiRegular)
    };
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
    }
    let elided = text.elide_right(label, (r.w - (16.0 * s) as i32).max(10), 12.0, s, role);
    let tw = text.measure_width(&elided, 12.0, s, role);
    let (_, _, lh) = text.line_metrics(12.0, s, role);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + (r.w - tw) / 2,
        r.y + (r.h - lh) / 2,
        12.0,
        s,
        role,
        fg,
        clip,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_seg_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let bw = (1.0 * s).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, s);
    let (bg, fg, bcol, role) = if !enabled {
        (pal.pill_bg, pal.text_disabled, pal.panel_line, FontRole::UiRegular)
    } else if checked {
        (pal.accent, pal.accent_fg, pal.accent, FontRole::UiBold)
    } else if hovered {
        (pal.tok.hover, pal.heading, pal.accent, FontRole::UiRegular)
    } else {
        (pal.pill_bg, pal.text, pal.tok.border_strong, FontRole::UiRegular)
    };
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
    }
    let elided = text.elide_right(label, (r.w - (14.0 * s) as i32).max(10), 11.5, s, role);
    let tw = text.measure_width(&elided, 11.5, s, role);
    let (_, _, lh) = text.line_metrics(11.5, s, role);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + (r.w - tw) / 2,
        r.y + (r.h - lh) / 2,
        11.5,
        s,
        role,
        fg,
        clip,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_line_edit(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    value: &str,
    placeholder: &str,
    masked: bool,
    focused: bool,
    enabled: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let bw = (1.0 * s).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, s);
    let bcol = if !enabled {
        pal.panel_line
    } else if focused {
        pal.accent
    } else {
        pal.field_border
    };
    let bg = if enabled { pal.field } else { pal.panel };
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
    }
    let shown: String = if value.is_empty() {
        placeholder.to_string()
    } else if masked {
        "\u{2022}".repeat(value.chars().count())
    } else {
        value.to_string()
    };
    let col = if !enabled {
        pal.text_disabled
    } else if value.is_empty() {
        pal.text_dim
    } else {
        pal.text
    };
    let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let ty = r.y + (r.h - lh) / 2;
    let max_w = (r.w - px(24.0)).max(20);
    let elided = text.elide_right(&shown, max_w, 12.0, s, FontRole::UiRegular);
    let tw = draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + px(12.0),
        ty,
        12.0,
        s,
        FontRole::UiRegular,
        col,
        clip,
    );
    if focused && enabled {
        let caret_x = if value.is_empty() {
            r.x + px(12.0)
        } else {
            (r.x + px(12.0) + tw).min(r.right() - px(8.0))
        };
        fill_rect_clipped(
            surf,
            Rect::new(caret_x, ty, px(1.5).max(1), lh),
            pal.text,
            clip,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    right_x: i32,
    center_y: i32,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    border: Option<Rgb>,
    bold: bool,
    s: f32,
    clip: Option<Rect>,
) -> i32 {
    if label.is_empty() {
        return 0;
    }
    let px = |v: f32| (v * s).round() as i32;
    let bw_px = (1.0 * s).round().max(1.0) as i32;
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text.measure_width(label, 10.5, s, role);
    let (_, _, lh) = text.line_metrics(10.5, s, role);
    let bw = tw + px(16.0);
    let bh = lh + px(5.0);
    let r = Rect::new(right_x - bw, center_y - bh / 2, bw, bh);
    let rad = ModernTokens::radius_px(999, r.w, r.h, s);
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        if let Some(bc) = border {
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw_px, bc);
        }
    } else {
        fill_round_rect(
            surf,
            r,
            rad as f32,
            bg,
            border.map(|c| (c, bw_px as f32)),
            clip,
        );
    }
    draw_text_clipped(
        surf,
        text,
        label,
        r.x + px(8.0),
        r.y + (r.h - lh) / 2,
        10.5,
        s,
        role,
        fg,
        clip,
    );
    bw
}

// ---------------------------------------------------------------------------
// Page 0: Internet / Wi-Fi
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn render_page_network(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let mut y = start_y;

    let (status_str, status_col) = match &st.net_state {
        None => ("Checking your internet connection...".to_string(), pal.text_dim),
        Some(ns) => match ns.online {
            Some(true) => ("Connected to the Internet.".to_string(), pal.good),
            Some(false) => {
                if !ns.wifi_available {
                    (
                        "You are offline. Check your network cable or open Network Settings."
                            .to_string(),
                        pal.warn,
                    )
                } else if !ns.wifi_enabled {
                    (
                        "You are offline. Wi-Fi is turned off \u{2014} open Network Settings to turn it on."
                            .to_string(),
                        pal.warn,
                    )
                } else if ns.networks.is_empty() {
                    (
                        "No Wi-Fi networks were found yet. Try Refresh or open Network Settings."
                            .to_string(),
                        pal.text_dim,
                    )
                } else {
                    (
                        "You are offline. Pick a Wi-Fi network below or open Network Settings."
                            .to_string(),
                        pal.warn,
                    )
                }
            }
            None => (
                ns.error
                    .clone()
                    .unwrap_or_else(|| "NetworkManager is not running.".to_string()),
                pal.text_dim,
            ),
        },
    };
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    draw_text_clipped(
        surf,
        text,
        &status_str,
        x,
        y,
        12.0,
        s,
        FontRole::UiRegular,
        status_col,
        Some(clip),
    );
    y += lh12 + px(10.0);

    draw_text_clipped(
        surf,
        text,
        "Wi-Fi networks:",
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    y += lh14 + px(6.0);

    let list_r = Rect::new(x, y, w, px(140.0));
    fill_round_rect(
        surf,
        list_r,
        ModernTokens::radius_px(pal.tok.r_input, list_r.w, list_r.h, s) as f32,
        pal.field,
        Some((pal.panel_line, pxf(1.0).max(1.0))),
        Some(clip),
    );
    let nets = st
        .net_state
        .as_ref()
        .map(|n| n.networks.clone())
        .unwrap_or_default();
    let row_h = px(32.0);
    if let Some(lclip) = list_r.intersect(clip) {
        for (idx, net) in nets.iter().enumerate() {
            let rr = Rect::new(list_r.x + px(4.0), list_r.y + px(4.0) + (idx as i32) * row_h, list_r.w - px(8.0), row_h);
            if rr.bottom() < lclip.y || rr.y > lclip.bottom() {
                continue;
            }
            let sel = st.net_selected_idx == Some(idx);
            let hov = st.hovered == Some(HitAction::NetRow(idx));
            if sel {
                fill_round_rect(surf, rr, pxf(4.0), pal.accent, None, Some(lclip));
            } else if hov {
                fill_round_rect(surf, rr, pxf(4.0), pal.hover_list, None, Some(lclip));
            }
            let tag = if net.in_use {
                "Connected".to_string()
            } else {
                format!("{}, {}%", net.security, net.signal)
            };
            let txt = format!("{}  ({tag})", net.ssid);
            draw_text_clipped(
                surf,
                text,
                &txt,
                rr.x + px(10.0),
                rr.y + (rr.h - lh12) / 2,
                12.0,
                s,
                FontRole::UiRegular,
                if sel { pal.accent_fg } else { pal.text },
                Some(lclip),
            );
            if let Some(hr) = rr.intersect(lclip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: HitAction::NetRow(idx),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
        }
    }
    y = list_r.bottom() + px(10.0);

    // Password row
    let sel_net = st.net_selected_idx.and_then(|i| nets.get(i));
    let can_pass = sel_net
        .map(|n| !n.in_use && network::is_secured_security(&n.security) && !st.net_busy)
        .unwrap_or(false);
    let can_connect = sel_net.map(|n| !n.in_use && !st.net_busy).unwrap_or(false);

    let pass_h = px(32.0);
    let lbl_w = text.measure_width("Password:", 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        "Password:",
        x,
        y + (pass_h - lh12) / 2,
        12.0,
        s,
        FontRole::UiRegular,
        if can_pass { pal.text } else { pal.text_disabled },
        Some(clip),
    );
    let pass_r = Rect::new(x + lbl_w + px(10.0), y, (w - lbl_w - px(10.0)).max(px(120.0)), pass_h);
    draw_line_edit(
        surf,
        text,
        pass_r,
        &st.net_pass,
        "Enter Wi-Fi password",
        true,
        st.focus == FocusField::NetPass,
        can_pass,
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = pass_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetPassInput,
            cursor: if can_pass { CursorKind::Text } else { CursorKind::Arrow },
            enabled: can_pass,
        });
    }
    y = pass_r.bottom() + px(10.0);

    // Buttons row
    let bh = px(32.0);
    let conn_r = Rect::new(x, y, px(106.0), bh);
    draw_button(
        surf,
        text,
        conn_r,
        "Connect",
        true,
        can_connect,
        st.hovered == Some(HitAction::NetConnect),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = conn_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetConnect,
            cursor: if can_connect { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: can_connect,
        });
    }

    let ref_r = Rect::new(conn_r.right() + px(8.0), y, px(96.0), bh);
    draw_button(
        surf,
        text,
        ref_r,
        "Refresh",
        false,
        !st.net_busy,
        st.hovered == Some(HitAction::NetRefresh),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = ref_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetRefresh,
            cursor: CursorKind::Pointer,
            enabled: !st.net_busy,
        });
    }

    let open_en = st.net_state.as_ref().map(|n| n.network_app).unwrap_or(true);
    let open_w = px(188.0);
    let open_r = Rect::new(x + w - open_w, y, open_w, bh);
    draw_button(
        surf,
        text,
        open_r,
        "Open Network Settings...",
        false,
        open_en,
        st.hovered == Some(HitAction::NetOpenSettings),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = open_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetOpenSettings,
            cursor: if open_en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: open_en,
        });
    }
    y = open_r.bottom() + px(10.0);

    if let Some((ref txt, ref kind)) = st.net_note {
        let col = match kind.as_str() {
            "good" => pal.good,
            "warn" => pal.warn,
            _ => pal.text_dim,
        };
        draw_text_clipped(surf, text, txt, x, y, 12.0, s, FontRole::UiRegular, col, Some(clip));
        y += lh12 + px(6.0);
    }

    y
}

// ---------------------------------------------------------------------------
// Page 1: Language & Keyboard
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn render_page_keyboard(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let mut y = start_y;

    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);

    // Header: "Active keyboard layouts (first is primary at sign-in)" + optional "i"
    let h_w = draw_text_clipped(
        surf,
        text,
        "Active keyboard layouts",
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    draw_text_clipped(
        surf,
        text,
        "(first is primary at sign-in)",
        x + h_w + px(8.0),
        y + (lh14 - lh12) / 2,
        11.5,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    if !st.kb_note_text.is_empty() {
        let ir = Rect::new(x + w - px(22.0), y, px(22.0), px(22.0));
        let hov = st.hovered == Some(HitAction::KbInfoToggle);
        fill_round_rect(
            surf,
            ir,
            pxf(11.0),
            pal.pill_bg,
            Some((if hov { pal.accent } else { pal.pill_border }, pxf(1.0).max(1.0))),
            Some(clip),
        );
        let iw = text.measure_width("i", 11.0, s, FontRole::UiBold);
        draw_text_clipped(
            surf,
            text,
            "i",
            ir.x + (ir.w - iw) / 2,
            ir.y + (ir.h - lh12) / 2,
            11.0,
            s,
            FontRole::UiBold,
            if hov { pal.text } else { pal.text_dim },
            Some(clip),
        );
        if let Some(hr) = ir.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::KbInfoToggle,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    y += lh14 + px(8.0);

    // Active layout pills
    let pill_h = px(28.0);
    let mut px_cur = x;
    let multi = st.kb_active.len() > 1;
    let active_clone = st.kb_active.clone();
    for (idx, (lay, var)) in active_clone.iter().enumerate() {
        let code = lay.to_ascii_uppercase();
        let name = keyboard::layout_name(lay, var, &st.kb_cat);
        let mut txt = if !name.eq_ignore_ascii_case(&code) {
            format!("{code} \u{00b7} {name}")
        } else {
            code
        };
        if idx == 0 {
            txt.push_str(" \u{00b7} Primary");
        }
        let tw = text.measure_width(&txt, 12.0, s, FontRole::UiRegular);
        let act_w = (if idx > 0 { px(18.0) } else { 0 }) + (if multi { px(18.0) } else { 0 });
        let pw = tw + px(22.0) + act_w;
        if px_cur + pw > x + w && px_cur > x {
            px_cur = x;
            y += pill_h + px(6.0);
        }
        let pr = Rect::new(px_cur, y, pw, pill_h);
        let bcol = if idx == 0 { pal.accent } else { pal.pill_border };
        fill_round_rect(
            surf,
            pr,
            pxf(14.0),
            pal.pill_bg,
            Some((bcol, pxf(1.0).max(1.0))),
            Some(clip),
        );
        draw_text_clipped(
            surf,
            text,
            &txt,
            pr.x + px(11.0),
            pr.y + (pr.h - lh12) / 2,
            12.0,
            s,
            FontRole::UiRegular,
            pal.text,
            Some(clip),
        );
        let mut ax = pr.x + px(14.0) + tw;
        if idx > 0 {
            let ur = Rect::new(ax, pr.y, px(16.0), pr.h);
            let hov = st.hovered == Some(HitAction::KbPromote(idx));
            draw_text_clipped(
                surf,
                text,
                "\u{2191}",
                ur.x + px(2.0),
                ur.y + (ur.h - lh12) / 2,
                11.5,
                s,
                FontRole::UiBold,
                if hov { pal.text } else { pal.text_dim },
                Some(clip),
            );
            if let Some(hr) = ur.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: HitAction::KbPromote(idx),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
            ax += px(18.0);
        }
        if multi {
            let rr = Rect::new(ax, pr.y, px(16.0), pr.h);
            let hov = st.hovered == Some(HitAction::KbRemove(idx));
            draw_text_clipped(
                surf,
                text,
                "\u{00d7}",
                rr.x + px(2.0),
                rr.y + (rr.h - lh12) / 2,
                12.0,
                s,
                FontRole::UiBold,
                if hov { pal.text } else { pal.text_dim },
                Some(clip),
            );
            if let Some(hr) = rr.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: HitAction::KbRemove(idx),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
        }
        px_cur += pw + px(8.0);
    }
    y += pill_h + px(8.0);

    if st.kb_note_open && !st.kb_note_text.is_empty() {
        let lines = wrap_lines(text, &st.kb_note_text, 11.5, s, FontRole::UiRegular, w);
        for l in &lines {
            draw_text_clipped(surf, text, l, x, y, 11.5, s, FontRole::UiRegular, pal.text_dim, Some(clip));
            y += lh12;
        }
        y += px(4.0);
    }

    // Search box + "+ Add layout" button
    let add_w = px(112.0);
    let inp_h = px(30.0);
    let sr = Rect::new(x, y, (w - add_w - px(8.0)).max(px(160.0)), inp_h);
    draw_line_edit(
        surf,
        text,
        sr,
        &st.kb_search,
        "Search language or country to add a layout...",
        false,
        st.focus == FocusField::KbSearch,
        true,
        pal,
        s,
        Some(clip),
    );
    if !st.kb_search.is_empty() {
        let clr = Rect::new(sr.right() - px(24.0), sr.y + px(4.0), px(20.0), sr.h - px(8.0));
        draw_text_clipped(
            surf,
            text,
            "\u{00d7}",
            clr.x + px(4.0),
            clr.y + (clr.h - lh12) / 2,
            12.0,
            s,
            FontRole::UiBold,
            pal.text_dim,
            Some(clip),
        );
        if let Some(hr) = clr.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::KbSearchClear,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    if let Some(hr) = sr.intersect(clip) {
        st.hits.push(HitRegion {
            rect: Rect::new(hr.x, hr.y, (hr.w - if st.kb_search.is_empty() { 0 } else { px(24.0) }).max(10), hr.h),
            action: HitAction::KbSearchInput,
            cursor: CursorKind::Text,
            enabled: true,
        });
    }

    let add_r = Rect::new(sr.right() + px(8.0), y, add_w, inp_h);
    draw_button(
        surf,
        text,
        add_r,
        "+ Add layout",
        false,
        st.kb_selected_row.is_some(),
        st.hovered == Some(HitAction::KbAdd),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = add_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::KbAdd,
            cursor: CursorKind::Pointer,
            enabled: st.kb_selected_row.is_some(),
        });
    }
    y += inp_h + px(8.0);

    // Scrollable layouts list (102px tall so all Step 1 controls fit cleanly with zero scroll)
    let list_r = Rect::new(x, y, w, px(102.0));
    st.kb_list_rect = list_r;
    fill_round_rect(
        surf,
        list_r,
        ModernTokens::radius_px(pal.tok.r_input, list_r.w, list_r.h, s) as f32,
        pal.field,
        Some((pal.panel_line, pxf(1.0).max(1.0))),
        Some(clip),
    );
    let row_h = px(32.0);
    let total_list_h = (st.kb_filtered.len() as i32) * row_h + px(8.0);
    let max_list_sc = (total_list_h - list_r.h).max(0);
    st.kb_list_max_scroll = max_list_sc;
    st.kb_list_scroll = st.kb_list_scroll.clamp(0, max_list_sc);
    let lsb_w = px(10.0);
    let kb_min_hit_w = px(14.0).max(14);
    let kb_sb = if max_list_sc > 0 {
        VScrollbar::compute(
            list_r.right() - lsb_w - px(2.0),
            list_r.y + px(4.0),
            lsb_w + px(2.0),
            list_r.h - px(8.0),
            list_r.h,
            total_list_h,
            st.kb_list_scroll,
            px(18.0),
            kb_min_hit_w,
        )
    } else {
        None
    };
    st.kb_list_scrollbar = kb_sb;
    let row_clip_w = if let Some(sb) = kb_sb {
        (sb.hit_x - (list_r.x + 2)).max(0)
    } else {
        list_r.w - lsb_w - 4
    };
    if let Some(lclip) = Rect::new(list_r.x + 2, list_r.y + 2, row_clip_w, list_r.h - 4).intersect(clip) {
        let first_vis = (st.kb_list_scroll / row_h.max(1)).max(0) as usize;
        let vis_count = (list_r.h / row_h.max(1) + 3) as usize;
        let end_vis = (first_vis + vis_count).min(st.kb_filtered.len());
        for idx in first_vis..end_vis {
            let rr = Rect::new(
                list_r.x + px(4.0),
                list_r.y + px(4.0) + (idx as i32) * row_h - st.kb_list_scroll,
                list_r.w - lsb_w - px(10.0),
                row_h,
            );
            if rr.bottom() < lclip.y || rr.y > lclip.bottom() {
                continue;
            }
            let sel = st.kb_selected_row == Some(idx);
            let hov = st.hovered == Some(HitAction::KbListRow(idx));
            if sel {
                fill_round_rect(surf, rr, pxf(4.0), pal.accent, None, Some(lclip));
            } else if hov {
                fill_round_rect(surf, rr, pxf(4.0), pal.hover_list, None, Some(lclip));
            }
            let name = &st.kb_filtered[idx].2;
            draw_text_clipped(
                surf,
                text,
                name,
                rr.x + px(10.0),
                rr.y + (rr.h - lh12) / 2,
                12.0,
                s,
                FontRole::UiRegular,
                if sel { pal.accent_fg } else { pal.text },
                Some(lclip),
            );
            if let Some(hr) = rr.intersect(lclip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: HitAction::KbListRow(idx),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
        }
    }
    if let Some(sb) = kb_sb {
        let active = st.hovered == Some(HitAction::KbListScrollbar)
            || matches!(st.dragging_sb, Some(ScrollDrag::KbList(_)));
        let thumb_col = if active {
            mix_rgb(pal.field_border, pal.text, 0.35)
        } else {
            pal.field_border
        };
        fill_rect_clipped(
            surf,
            Rect::new(sb.track_x, sb.track_y, lsb_w, sb.track_h),
            pal.card_footer,
            Some(clip),
        );
        fill_round_rect(
            surf,
            Rect::new(sb.track_x, sb.thumb_y, lsb_w, sb.thumb_h),
            pxf(3.0),
            thumb_col,
            None,
            Some(clip),
        );
        if let Some(hr) = Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h).intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::KbListScrollbar,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    y = list_r.bottom() + px(8.0);

    // Switch layouts with: [Alt+Shift] [Ctrl+Shift] [Super+Space] [Combo v]
    let sw_en = st
        .kb_state
        .as_ref()
        .map(|k| k.other_switcher.is_empty())
        .unwrap_or(true);
    let sw_h = px(28.0);
    let sw_lbl = "Switch layouts with:";
    let sw_lw = text.measure_width(sw_lbl, 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        sw_lbl,
        x,
        y + (sw_h - lh12) / 2,
        12.0,
        s,
        FontRole::UiRegular,
        pal.text,
        Some(clip),
    );
    let mut sx = x + sw_lw + px(8.0);
    let cur_sw = st.current_switch_opt().to_string();
    for &(opt_id, opt_name) in &[
        ("grp:alt_shift_toggle", "Alt+Shift"),
        ("grp:ctrl_shift_toggle", "Ctrl+Shift"),
        ("grp:win_space_toggle", "Super+Space"),
    ] {
        let bw = text.measure_width(opt_name, 11.5, s, FontRole::UiRegular) + px(24.0);
        let br = Rect::new(sx, y, bw, sw_h);
        draw_seg_button(
            surf,
            text,
            br,
            opt_name,
            cur_sw == opt_id,
            sw_en,
            st.hovered == Some(HitAction::KbSwitchSeg(opt_id.to_string())),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = br.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::KbSwitchSeg(opt_id.to_string()),
                cursor: if sw_en { CursorKind::Pointer } else { CursorKind::Arrow },
                enabled: sw_en,
            });
        }
        sx += bw + px(6.0);
    }

    // Combo dropdown
    let combo_w = px(185.0).min((x + w - sx).max(px(120.0)));
    let combo_r = Rect::new(sx, y, combo_w, sw_h);
    st.kb_combo_rect = combo_r;
    let combo_bcol = if !sw_en {
        pal.panel_line
    } else if st.kb_combo_open || st.hovered == Some(HitAction::KbSwitchCombo) {
        pal.accent
    } else {
        pal.field_border
    };
    fill_round_rect(
        surf,
        combo_r,
        ModernTokens::radius_px(pal.tok.r_input, combo_r.w, combo_r.h, s) as f32,
        if sw_en { pal.field } else { pal.panel },
        Some((combo_bcol, pxf(1.0).max(1.0))),
        Some(clip),
    );
    let cur_lbl = st
        .kb_switch_options
        .get(st.kb_switch_idx)
        .map(|(_, l)| l.as_str())
        .unwrap_or("Keep (none)");
    let elided = text.elide_right(cur_lbl, combo_r.w - px(28.0), 11.5, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &elided,
        combo_r.x + px(10.0),
        combo_r.y + (combo_r.h - lh12) / 2,
        11.5,
        s,
        FontRole::UiRegular,
        if sw_en { pal.text } else { pal.text_disabled },
        Some(clip),
    );
    // Chevron down arrow
    let acx = combo_r.right() as f32 - pxf(12.0);
    let acy = combo_r.y as f32 + combo_r.h as f32 * 0.5;
    let aw = pxf(4.0);
    let acol = if sw_en { pal.text } else { pal.text_disabled };
    draw_line(surf, acx - aw, acy - aw * 0.5, acx, acy + aw * 0.5, pxf(1.3), acol, Some(clip));
    draw_line(surf, acx, acy + aw * 0.5, acx + aw, acy - aw * 0.5, pxf(1.3), acol, Some(clip));
    if let Some(hr) = combo_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::KbSwitchCombo,
            cursor: if sw_en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: sw_en,
        });
    }
    y += sw_h + px(8.0);

    // Live keyboard typing test box
    let test_r = Rect::new(x, y, w, px(30.0));
    draw_line_edit(
        surf,
        text,
        test_r,
        &st.kb_test_text,
        "Type here to test your keyboard...",
        false,
        st.focus == FocusField::KbTest,
        true,
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = test_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::KbTestInput,
            cursor: CursorKind::Text,
            enabled: true,
        });
    }
    y = test_r.bottom() + px(8.0);

    // System default checkbox
    let cb_r = Rect::new(x, y, w, px(24.0));
    draw_checkbox(
        surf,
        text,
        cb_r,
        "Also make these the default for the sign-in screen and new users",
        st.kb_system,
        true,
        st.hovered == Some(HitAction::KbSystemCheck),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = cb_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::KbSystemCheck,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }
    y = cb_r.bottom() + px(6.0);

    if st.kb_system {
        let note = "This changes the whole computer, not only your account, and asks for the administrator password.";
        let lines = wrap_lines(text, note, 11.5, s, FontRole::UiRegular, w);
        for l in &lines {
            draw_text_clipped(surf, text, l, x, y, 11.5, s, FontRole::UiRegular, pal.warn, Some(clip));
            y += lh12;
        }
        y += px(4.0);
    }

    if !st.ready_kb {
        draw_text_clipped(
            surf,
            text,
            "Reading your keyboard settings...",
            x,
            y,
            11.5,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
        y += lh12 + px(4.0);
    }

    y
}

// ---------------------------------------------------------------------------
// Page 2: Look & Style
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn render_page_look(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let mut y = start_y;

    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);

    // 1. Prominent 1-Click Shell UI Design Switch: Classic vs Modern (Titanium Neon)
    let uw = draw_text_clipped(
        surf,
        text,
        "Shell UI design",
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    let ui_hint = text.elide_right(
        "(1-click live switch \u{2014} Search, Action Center, Flyouts & menus)",
        (w - uw - px(10.0)).max(px(80.0)),
        11.5,
        s,
        FontRole::UiRegular,
    );
    draw_text_clipped(
        surf,
        text,
        &ui_hint,
        x + uw + px(8.0),
        y + (lh14 - lh12) / 2,
        11.5,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    y += lh14 + px(6.0);

    let gap = px(10.0);
    let card_w = (w - gap) / 2;
    let ui_card_h = px(188.0);
    let cur_ui_style = st.current_ui_style_id();
    for (i, spec) in studio::UI_STYLES.iter().enumerate() {
        let r = Rect::new(x + (i as i32) * (card_w + gap), y, card_w, ui_card_h);
        let act = HitAction::LookUiStyle(spec.id.to_string());
        draw_ui_style_card(
            surf,
            text,
            r,
            spec.id,
            spec.title,
            spec.desc,
            cur_ui_style == spec.id,
            st.hovered.as_ref() == Some(&act),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    y += ui_card_h + px(6.0);

    if let Some((ref ntxt, ref nkind)) = st.ui_style_note {
        let col = match nkind.as_str() {
            "good" => pal.good,
            "warn" => pal.warn,
            _ => pal.text_dim,
        };
        let el = text.elide_right(ntxt, w, 11.5, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, &el, x, y, 11.5, s, FontRole::UiRegular, col, Some(clip));
        y += lh12 + px(6.0);
    } else {
        y += px(4.0);
    }

    // 2. Taskbar & Start menu layout
    let dw = draw_text_clipped(
        surf,
        text,
        "Taskbar & Start menu",
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    let desk_hint = text.elide_right(
        "(mix & match anytime in Settings \u{2192} Personalisation \u{2192} Start)",
        (w - dw - px(10.0)).max(px(80.0)),
        11.5,
        s,
        FontRole::UiRegular,
    );
    draw_text_clipped(
        surf,
        text,
        &desk_hint,
        x + dw + px(8.0),
        y + (lh14 - lh12) / 2,
        11.5,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    y += lh14 + px(6.0);

    let card_h = px(172.0);
    let cur_style = st.current_style_id().to_string();
    let cur_cr = st.current_corner_radius();
    for (i, spec) in studio::STYLES.iter().enumerate() {
        let r = Rect::new(x + (i as i32) * (card_w + gap), y, card_w, card_h);
        let act = HitAction::LookStyle(spec.id.to_string());
        draw_style_card(
            surf,
            text,
            r,
            spec.id,
            spec.title,
            spec.subtitle,
            cur_style == spec.id,
            st.hovered.as_ref() == Some(&act),
            cur_cr,
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    y += card_h + px(10.0);

    // 3. Appearance (left) + Accent colour (right)
    let tile_w = px(124.0).min((w - px(24.0)) / 4).max(px(96.0));
    let tile_h = px(78.0);
    let acc_x = x + tile_w * 2 + px(24.0);
    draw_text_clipped(surf, text, "Appearance", x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
    draw_text_clipped(surf, text, "Accent colour", acc_x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
    y += lh14 + px(6.0);

    for (i, (m, lbl, is_light)) in [("dark", "Dark", false), ("light", "Light", true)]
        .iter()
        .enumerate()
    {
        let r = Rect::new(x + (i as i32) * (tile_w + px(8.0)), y, tile_w, tile_h);
        let act = HitAction::LookMode((*m).to_string());
        let checked = st.light == *is_light;
        draw_mode_tile(
            surf,
            text,
            r,
            *is_light,
            lbl,
            checked,
            st.hovered.as_ref() == Some(&act),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }

    let sw_sz = px(28.0);
    let sw_gap = px(4.0);
    let cur_acc = st.current_accent_hex();
    for (i, &col_hex) in studio::ACCENTS.iter().enumerate() {
        let row = (i / 8) as i32;
        let col = (i % 8) as i32;
        let r = Rect::new(
            acc_x + col * (sw_sz + sw_gap),
            y + row * (sw_sz + sw_gap),
            sw_sz,
            sw_sz,
        );
        let act = HitAction::LookAccent(col_hex.to_string());
        draw_swatch(
            surf,
            r,
            col_hex,
            cur_acc == col_hex,
            st.hovered.as_ref() == Some(&act),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    let surf_cb_r = Rect::new(
        acc_x,
        y + 2 * (sw_sz + sw_gap) + px(4.0),
        (x + w - acc_x).max(px(200.0)),
        px(24.0),
    );
    draw_toggle_row(
        surf,
        text,
        surf_cb_r,
        "Accent colour on taskbar and title bars",
        st.chosen_accent_surfaces,
        true,
        st.hovered == Some(HitAction::LookAccentSurfaces),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = surf_cb_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::LookAccentSurfaces,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }
    y = (y + tile_h).max(surf_cb_r.bottom()) + px(10.0);

    // 4. Icon & folder style (left) + Window corners (right, wraps cleanly on narrow widths)
    let cur_fi = st.current_folder_id().to_string();
    let ft_h = px(44.0);
    let mut folder_widths = Vec::new();
    let mut total_fw = 0;
    for spec in studio::FOLDER_STYLES {
        let tw = text.measure_width(spec.title, 11.0, s, FontRole::UiBold);
        let fw = (px(42.0) + tw + px(16.0)).max(px(116.0));
        folder_widths.push(fw);
        total_fw += fw;
    }
    if folder_widths.len() > 1 {
        total_fw += px(8.0) * (folder_widths.len() as i32 - 1);
    }
    let side_by_side_corners = w >= total_fw + px(310.0);
    let corner_x = x + total_fw + px(24.0);

    draw_text_clipped(
        surf,
        text,
        "Icon & folder style",
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    if side_by_side_corners {
        draw_text_clipped(
            surf,
            text,
            "Window corners",
            corner_x,
            y,
            14.0,
            s,
            FontRole::UiBold,
            pal.heading,
            Some(clip),
        );
    }
    y += lh14 + px(6.0);

    let mut fx = x;
    for (idx, spec) in studio::FOLDER_STYLES.iter().enumerate() {
        let fw = folder_widths[idx];
        let r = Rect::new(fx, y, fw, ft_h);
        let act = HitAction::LookFolder(spec.id.to_string());
        draw_folder_style_tile(
            surf,
            text,
            r,
            spec.id,
            spec.title,
            cur_fi == spec.id,
            st.hovered.as_ref() == Some(&act),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        fx += fw + px(8.0);
    }

    let cb_h = px(30.0);
    let (mut cx, cb_y) = if side_by_side_corners {
        (corner_x, y + (ft_h - cb_h) / 2)
    } else {
        y += ft_h + px(10.0);
        draw_text_clipped(
            surf,
            text,
            "Window corners",
            x,
            y,
            14.0,
            s,
            FontRole::UiBold,
            pal.heading,
            Some(clip),
        );
        y += lh14 + px(6.0);
        (x, y)
    };
    for spec in studio::CORNER_RADII {
        let bw = text.measure_width(spec.title, 11.5, s, FontRole::UiBold) + px(22.0);
        let r = Rect::new(cx, cb_y, bw, cb_h);
        let act = HitAction::LookCorner(spec.value);
        draw_seg_button(
            surf,
            text,
            r,
            spec.title,
            cur_cr == spec.value,
            true,
            st.hovered.as_ref() == Some(&act),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        cx += bw + px(6.0);
    }
    y = if side_by_side_corners {
        y + ft_h + px(12.0)
    } else {
        cb_y + cb_h + px(12.0)
    };

    // 5. Wallpaper & Live Wallpaper (Off / Aurora Silk / Starfield)
    let cur_lw = st.current_live_wallpaper_id();
    let lw_h = px(28.0);
    let mut lw_specs = Vec::new();
    let mut total_lw_w = 0;
    for spec in studio::LIVE_WALLPAPERS {
        let bw = text.measure_width(spec.title, 11.5, s, FontRole::UiBold) + px(22.0);
        lw_specs.push((spec.id, spec.title, bw));
        total_lw_w += bw;
    }
    if lw_specs.len() > 1 {
        total_lw_w += px(6.0) * (lw_specs.len() as i32 - 1);
    }
    let lw_lbl = "Live Wallpaper:";
    let lw_lbl_w = text.measure_width(lw_lbl, 12.0, s, FontRole::UiBold);
    let inline_lw = w >= px(150.0) + lw_lbl_w + total_lw_w + px(20.0);

    draw_text_clipped(
        surf,
        text,
        "Wallpaper",
        x,
        y + (lw_h - lh14) / 2,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    if inline_lw {
        let mut lwx = x + w - total_lw_w;
        draw_text_clipped(
            surf,
            text,
            lw_lbl,
            lwx - lw_lbl_w - px(8.0),
            y + (lw_h - lh12) / 2,
            12.0,
            s,
            FontRole::UiBold,
            pal.text_dim,
            Some(clip),
        );
        for (lwid, lwtitle, bw) in lw_specs {
            let r = Rect::new(lwx, y, bw, lw_h);
            let act = HitAction::LookLiveWallpaper(lwid.to_string());
            draw_seg_button(
                surf,
                text,
                r,
                lwtitle,
                cur_lw == lwid,
                true,
                st.hovered.as_ref() == Some(&act),
                pal,
                s,
                Some(clip),
            );
            if let Some(hr) = r.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: act,
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
            lwx += bw + px(6.0);
        }
        y += lw_h + px(8.0);
    } else {
        y += lh14 + px(6.0);
        let mut lwx = x;
        draw_text_clipped(
            surf,
            text,
            lw_lbl,
            lwx,
            y + (lw_h - lh12) / 2,
            12.0,
            s,
            FontRole::UiBold,
            pal.text_dim,
            Some(clip),
        );
        lwx += lw_lbl_w + px(8.0);
        for (lwid, lwtitle, bw) in lw_specs {
            let r = Rect::new(lwx, y, bw, lw_h);
            let act = HitAction::LookLiveWallpaper(lwid.to_string());
            draw_seg_button(
                surf,
                text,
                r,
                lwtitle,
                cur_lw == lwid,
                true,
                st.hovered.as_ref() == Some(&act),
                pal,
                s,
                Some(clip),
            );
            if let Some(hr) = r.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: act,
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
            lwx += bw + px(6.0);
        }
        y += lw_h + px(8.0);
    }

    if !st.wp_list.is_empty() {
        let wp_gap = px(8.0);
        let count = st.wp_list.len().max(1) as i32;
        let wp_w = ((w - (count - 1) * wp_gap) / count).clamp(px(108.0), px(158.0));
        let wp_h = px(80.0);
        let cur_wp = st.current_wallpaper_id().to_string();
        let wps = st.wp_list.clone();
        for (i, wp) in wps.iter().enumerate() {
            let r = Rect::new(x + (i as i32) * (wp_w + wp_gap), y, wp_w, wp_h);
            let act = HitAction::LookWallpaper(wp.id.clone());
            draw_wallpaper_card(
                surf,
                text,
                &mut st.wp_cache,
                r,
                &wp.path,
                &wp.title,
                cur_wp == wp.id,
                st.hovered.as_ref() == Some(&act),
                pal,
                s,
                Some(clip),
            );
            if let Some(hr) = r.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: act,
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
        }
        y += wp_h + px(10.0);
    }

    if let Some(ref ls) = st.look_state {
        if !ls.available || ls.error.is_some() {
            let msg = format!(
                "{} The look stays as it is; you can change it later in NFUA Studio.",
                ls.error.as_deref().unwrap_or("NFUA Studio did not answer.")
            );
            for line in wrap_lines(text, &msg, 11.5, s, FontRole::UiRegular, w) {
                draw_text_clipped(surf, text, &line, x, y, 11.5, s, FontRole::UiRegular, pal.text_dim, Some(clip));
                y += lh12;
            }
            y += px(6.0);
        }
    }

    y
}

// ---------------------------------------------------------------------------
// Page 3: Apps & Extras
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn render_page_extras(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let mut y = start_y;

    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);

    // Offline banner if offline
    if st.net_state.as_ref().and_then(|n| n.online) == Some(false) {
        let msg = "Offline \u{2014} Connect to Wi-Fi. An internet connection is needed to download and install components.";
        let lines = wrap_lines(text, msg, 12.0, s, FontRole::UiRegular, w - px(24.0));
        let bh = px(18.0) + (lines.len() as i32) * lh12 + px(34.0);
        let br = Rect::new(x, y, w, bh);
        draw_modern_card(surf, br, Some(pal.panel), Some((pal.warn, bw_1)), pal, s, Some(clip));
        let mut by = br.y + px(10.0);
        for l in &lines {
            draw_text_clipped(surf, text, l, br.x + px(12.0), by, 12.0, s, FontRole::UiRegular, pal.warn, Some(clip));
            by += lh12;
        }
        by += px(6.0);
        let wbtn = Rect::new(br.x + px(12.0), by, px(134.0), px(28.0));
        draw_button(
            surf,
            text,
            wbtn,
            "Connect to Wi-Fi",
            false,
            true,
            st.hovered == Some(HitAction::ExOpenWifi),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = wbtn.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::ExOpenWifi,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        let nbtn = Rect::new(wbtn.right() + px(8.0), by, px(140.0), px(28.0));
        draw_button(
            surf,
            text,
            nbtn,
            "Network Settings...",
            false,
            true,
            st.hovered == Some(HitAction::ExOpenNetSettings),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = nbtn.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::ExOpenNetSettings,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        y = br.bottom() + px(10.0);
    }

    // Compact "Included in NFUA OS" flagship highlight card
    {
        let inc_msg = "NFUA Studio, Backup & Restore, Audio Center, Overlay Panel (Alt+Z), High & Maximum Performance Power Options, Taskbar Calendar & NFUA Security are already built in.";
        let inc_lines = wrap_lines(text, inc_msg, 11.0, s, FontRole::UiRegular, w - px(28.0));
        let inc_h = px(32.0) + (inc_lines.len() as i32) * lh11 + px(10.0);
        let inc_r = Rect::new(x, y, w, inc_h);
        draw_modern_card(surf, inc_r, Some(pal.tok.accent_soft), Some((pal.accent, bw_1)), pal, s, Some(clip));
        draw_text_clipped(
            surf,
            text,
            "Built-in Pure-Rust NFUA OS Tools",
            inc_r.x + px(14.0),
            inc_r.y + px(9.0),
            12.5,
            s,
            FontRole::UiBold,
            pal.heading,
            Some(clip),
        );
        draw_badge(
            surf,
            text,
            inc_r.right() - px(12.0),
            inc_r.y + px(17.0),
            "Ready now",
            pal.accent,
            pal.accent_fg,
            None,
            true,
            s,
            Some(clip),
        );
        let mut iy = inc_r.y + px(30.0);
        for l in &inc_lines {
            draw_text_clipped(surf, text, l, inc_r.x + px(14.0), iy, 11.0, s, FontRole::UiRegular, pal.text_dim, Some(clip));
            iy += lh11;
        }
        y = inc_r.bottom() + px(10.0);
    }

    let ex_avail = st
        .extras_state
        .as_ref()
        .map(|e| e.available && e.error.is_none())
        .unwrap_or(false);

    if !st.ready_extras {
        draw_text_clipped(
            surf,
            text,
            "Asking NFUA Store what is available...",
            x,
            y,
            12.0,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
        y += lh12 + px(10.0);
    } else if !ex_avail {
        let err = st
            .extras_state
            .as_ref()
            .and_then(|e| e.error.as_deref())
            .unwrap_or("NFUA Store did not answer.");
        let msg = format!("{err} Nothing to add here now; NFUA Store can add components later.");
        for l in wrap_lines(text, &msg, 12.0, s, FontRole::UiRegular, w) {
            draw_text_clipped(surf, text, &l, x, y, 12.0, s, FontRole::UiRegular, pal.text_dim, Some(clip));
            y += lh12;
        }
        y += px(10.0);
    } else {
        let st_cat = st.starter_state.clone().unwrap_or_default();
        let ex_cat = st.extras_state.clone().unwrap_or_default();

        // 1. Quick Starter Packs
        if !st_cat.packs.is_empty() {
            let pw = draw_text_clipped(
                surf,
                text,
                "Quick Starter Packs",
                x,
                y,
                14.0,
                s,
                FontRole::UiBold,
                pal.heading,
                Some(clip),
            );
            draw_text_clipped(
                surf,
                text,
                "(1-click select \u{2014} adjust any app below)",
                x + pw + px(8.0),
                y + (lh14 - lh11) / 2,
                11.0,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                Some(clip),
            );
            y += lh14 + px(6.0);

            let gap = px(10.0);
            let card_w = (w - gap) / 2;
            let card_h = px(90.0);
            for (i, pack) in st_cat.packs.iter().enumerate() {
                let r = Rect::new(x + (i as i32) * (card_w + gap), y, card_w, card_h);
                let active = st.is_pack_active(&pack.id);
                let bg = if active { pal.tok.accent_soft } else { pal.panel };
                let bcol = if active { pal.accent } else { pal.panel_line };
                let bw = if active { px(2.0).max(2) } else { bw_1 };
                draw_modern_card(surf, r, Some(bg), Some((bcol, bw)), pal, s, Some(clip));
                draw_text_clipped(
                    surf,
                    text,
                    &pack.title,
                    r.x + px(14.0),
                    r.y + px(10.0),
                    13.5,
                    s,
                    FontRole::UiBold,
                    pal.heading,
                    Some(clip),
                );
                let sub_lines = wrap_lines(
                    text,
                    &pack.subtitle,
                    11.0,
                    s,
                    FontRole::UiRegular,
                    r.w - px(28.0),
                );
                let mut sy = r.y + px(30.0);
                for sl in sub_lines.iter().take(2) {
                    draw_text_clipped(
                        surf,
                        text,
                        sl,
                        r.x + px(14.0),
                        sy,
                        11.0,
                        s,
                        FontRole::UiRegular,
                        pal.text_dim,
                        Some(clip),
                    );
                    sy += lh11;
                }
                let act = HitAction::ExTogglePack(pack.id.clone());
                let btn_lbl = if active { "Selected \u{2713}" } else { "Select pack" };
                let btn_w = text.measure_width(btn_lbl, 11.5, s, FontRole::UiBold) + px(26.0);
                let br = Rect::new(r.x + px(14.0), r.bottom() - px(35.0), btn_w, px(26.0));
                draw_seg_button(
                    surf,
                    text,
                    br,
                    btn_lbl,
                    active,
                    true,
                    st.hovered.as_ref() == Some(&act),
                    pal,
                    s,
                    Some(clip),
                );
                if let Some(hr) = br.intersect(clip) {
                    st.hits.push(HitRegion {
                        rect: hr,
                        action: act,
                        cursor: CursorKind::Pointer,
                        enabled: true,
                    });
                }
            }
            y += card_h + px(10.0);
        }

        // 2. Web browser picker
        if !st_cat.browsers.is_empty() {
            draw_text_clipped(
                surf,
                text,
                "Web browser",
                x,
                y,
                14.0,
                s,
                FontRole::UiBold,
                pal.heading,
                Some(clip),
            );
            y += lh14 + px(6.0);

            let rows_n = ((st_cat.browsers.len() + 2) / 3) as i32;
            let btn_h = px(28.0);
            let bgap = px(6.0);
            let card_h = px(20.0) + rows_n * (btn_h + bgap) + px(28.0) + lh12 + px(8.0);
            let bcard = Rect::new(x, y, w, card_h);
            draw_modern_card(surf, bcard, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
            let col_w = (bcard.w - px(28.0) - 2 * bgap) / 3;
            for (idx, b) in st_cat.browsers.iter().enumerate() {
                let r_i = (idx / 3) as i32;
                let c_i = (idx % 3) as i32;
                let br = Rect::new(
                    bcard.x + px(14.0) + c_i * (col_w + bgap),
                    bcard.y + px(12.0) + r_i * (btn_h + bgap),
                    col_w,
                    btn_h,
                );
                let txt = if b.installed {
                    format!("{} (installed)", b.title)
                } else {
                    b.title.clone()
                };
                let act = HitAction::ExPickBrowser(b.id.clone());
                let checked = st.chosen_browser.as_deref() == Some(b.id.as_str());
                draw_seg_button(
                    surf,
                    text,
                    br,
                    &txt,
                    checked,
                    true,
                    st.hovered.as_ref() == Some(&act),
                    pal,
                    s,
                    Some(clip),
                );
                if let Some(hr) = br.intersect(clip) {
                    st.hits.push(HitRegion {
                        rect: hr,
                        action: act,
                        cursor: CursorKind::Pointer,
                        enabled: true,
                    });
                }
            }
            let dp_y = bcard.y + px(12.0) + rows_n * (btn_h + bgap) + px(4.0);
            let dp_r = Rect::new(bcard.x + px(14.0), dp_y, bcard.w - px(28.0), px(24.0));
            let dp_en = st.chosen_browser.is_some();
            draw_toggle_row(
                surf,
                text,
                dp_r,
                "Set chosen browser as default and pin to taskbar",
                st.browser_default_pin,
                dp_en,
                st.hovered == Some(HitAction::ExBrowserDefaultPin),
                pal,
                s,
                Some(clip),
            );
            if let Some(hr) = dp_r.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: HitAction::ExBrowserDefaultPin,
                    cursor: if dp_en { CursorKind::Pointer } else { CursorKind::Arrow },
                    enabled: dp_en,
                });
            }
            let bnote = match &st.chosen_browser {
                None => "Optional \u{2014} pick a browser to install or set as default.".to_string(),
                Some(bid) => {
                    let b = st_cat.browsers.iter().find(|x| &x.id == bid);
                    let title = b.map(|x| x.title.as_str()).unwrap_or(bid.as_str());
                    let inst = b.map(|x| x.installed).unwrap_or(false);
                    if inst {
                        if st.browser_default_pin {
                            format!("{title} is installed \u{2014} will be set as default and pinned on Finish.")
                        } else {
                            format!("{title} is already installed.")
                        }
                    } else if st.browser_default_pin {
                        format!("{title} will open in NFUA Store on Finish (set default & pin from Start after install).")
                    } else {
                        format!("{title} will open in NFUA Store on Finish.")
                    }
                }
            };
            let bnote_el = text.elide_right(&bnote, bcard.w - px(28.0), 11.5, s, FontRole::UiRegular);
            draw_text_clipped(
                surf,
                text,
                &bnote_el,
                bcard.x + px(14.0),
                dp_r.bottom() + px(4.0),
                11.5,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                Some(clip),
            );
            y = bcard.bottom() + px(10.0);
        }

        // 3. Curated Categories
        let voice_comp = ex_cat.components.iter().find(|c| c.id == "voice").cloned();
        let mut used_comp_ids = HashSet::new();
        for cat in &st_cat.categories {
            draw_text_clipped(surf, text, &cat.title, x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
            y += lh14 + px(6.0);

            for it in cat.items.iter().filter(|i| i.prominent) {
                let h = render_app_card(st, surf, text, pal, Rect::new(x, y, w, px(56.0)), it, clip);
                y += h + px(8.0);
            }

            let mut grid_cards: Vec<Result<&starter::AppItem, &extras::ExtraComponent>> = cat
                .items
                .iter()
                .filter(|i| !i.prominent)
                .map(Ok)
                .collect();
            if cat.id == "work" {
                if let Some(ref vc) = voice_comp {
                    used_comp_ids.insert("voice".to_string());
                    grid_cards.push(Err(vc));
                }
            }
            let gap = px(8.0);
            let col_w = (w - gap) / 2;
            let row_card_h = px(58.0);
            for chunk in grid_cards.chunks(2) {
                for (ci, item) in chunk.iter().enumerate() {
                    let r = Rect::new(x + (ci as i32) * (col_w + gap), y, col_w, row_card_h);
                    match item {
                        Ok(app_it) => {
                            render_app_card(st, surf, text, pal, r, app_it, clip);
                        }
                        Err(comp) => {
                            render_extra_card(
                                st,
                                surf,
                                text,
                                pal,
                                r,
                                &comp.id,
                                &comp.name,
                                &comp.detail,
                                &comp.state,
                                Some("NFUA tool"),
                                clip,
                            );
                        }
                    }
                }
                y += row_card_h + gap;
            }
            y += px(6.0);
        }

        // 4. Bundles & remaining single components
        if !ex_cat.bundles.is_empty() {
            draw_text_clipped(surf, text, "Ready-made sets", x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
            y += lh14 + px(6.0);
            for b in &ex_cat.bundles {
                let parts: Vec<String> = b
                    .parts
                    .iter()
                    .map(|p| {
                        if let Some(rest) = p.strip_prefix("apt:") {
                            rest.to_string()
                        } else {
                            ex_cat
                                .components
                                .iter()
                                .find(|c| c.id == *p)
                                .map(|c| c.name.clone())
                                .unwrap_or_else(|| p.clone())
                        }
                    })
                    .collect();
                let r = Rect::new(x, y, w, px(54.0));
                render_extra_card(st, surf, text, pal, r, &b.id, &b.name, &parts.join(", "), "", None, clip);
                y += r.h + px(8.0);
            }
            y += px(4.0);
        }

        let rem_comps: Vec<&extras::ExtraComponent> = ex_cat
            .components
            .iter()
            .filter(|c| !used_comp_ids.contains(&c.id))
            .collect();
        if !rem_comps.is_empty() {
            draw_text_clipped(surf, text, "Single components", x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
            y += lh14 + px(6.0);
            for c in rem_comps {
                let r = Rect::new(x, y, w, px(54.0));
                render_extra_card(st, surf, text, pal, r, &c.id, &c.name, &c.detail, &c.state, None, clip);
                y += r.h + px(8.0);
            }
        }

        draw_text_clipped(
            surf,
            text,
            "NFUA Store opens after Finish with your picks and confirms before installing.",
            x,
            y + px(2.0),
            11.5,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
        y += lh12 + px(10.0);
    }

    // Photos and videos import card (when nfua-import is installed)
    if st.import_available {
        let bh = px(66.0) + if st.import_note.is_some() { lh11 + px(4.0) } else { 0 };
        let r = Rect::new(x, y, w, bh);
        draw_modern_card(surf, r, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
        draw_text_clipped(
            surf,
            text,
            "Photos and videos",
            r.x + px(14.0),
            r.y + px(10.0),
            13.5,
            s,
            FontRole::UiBold,
            pal.heading,
            Some(clip),
        );
        let imp_sub = text.elide_right(
            "Copy new photos and videos from a phone, camera or card into Pictures & Videos.",
            (r.w - px(214.0)).max(px(120.0)),
            11.0,
            s,
            FontRole::UiRegular,
        );
        draw_text_clipped(
            surf,
            text,
            &imp_sub,
            r.x + px(14.0),
            r.y + px(31.0),
            11.0,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
        if let Some(ref note) = st.import_note {
            draw_text_clipped(
                surf,
                text,
                note,
                r.x + px(14.0),
                r.y + px(47.0),
                11.0,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                Some(clip),
            );
        }
        let btn_w = px(184.0);
        let br = Rect::new(r.right() - btn_w - px(14.0), r.y + (r.h - px(30.0)) / 2, btn_w, px(30.0));
        draw_button(
            surf,
            text,
            br,
            "Import photos & videos...",
            false,
            true,
            st.hovered == Some(HitAction::ExOpenImport),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = br.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::ExOpenImport,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        y = r.bottom() + px(8.0);
    }

    y
}

#[allow(clippy::too_many_arguments)]
fn render_app_card(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    r: Rect,
    item: &starter::AppItem,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let checked = item.installed || st.checked_apps.contains(&item.id);
    let act = HitAction::ExToggleApp(item.id.clone());
    let hov = !item.installed && st.hovered.as_ref() == Some(&act);
    let bg = if checked && !item.installed {
        pal.tok.accent_soft
    } else if hov {
        pal.tok.hover
    } else {
        pal.panel
    };
    let bcol = if (item.prominent && !item.installed) || (checked && !item.installed) {
        pal.accent
    } else if hov {
        pal.tok.border_strong
    } else {
        pal.panel_line
    };
    draw_modern_card(surf, r, Some(bg), Some((bcol, bw_1)), pal, s, Some(clip));
    let badge_w = if item.installed {
        draw_badge(
            surf,
            text,
            r.right() - px(12.0),
            r.y + px(19.0),
            "Installed",
            pal.pill_bg,
            pal.good,
            Some(pal.pill_border),
            true,
            s,
            Some(clip),
        )
    } else if item.prominent {
        draw_badge(
            surf,
            text,
            r.right() - px(12.0),
            r.y + px(19.0),
            "Recommended",
            pal.accent,
            pal.accent_fg,
            None,
            true,
            s,
            Some(clip),
        )
    } else {
        draw_badge(
            surf,
            text,
            r.right() - px(12.0),
            r.y + px(19.0),
            &item.source,
            pal.pill_bg,
            pal.text_dim,
            Some(pal.pill_border),
            false,
            s,
            Some(clip),
        )
    };

    let cb_r = Rect::new(
        r.x + px(12.0),
        r.y + px(8.0),
        (r.w - px(28.0) - badge_w).max(px(60.0)),
        px(22.0),
    );
    draw_checkbox(
        surf,
        text,
        cb_r,
        &item.title,
        checked,
        !item.installed,
        hov,
        pal,
        s,
        Some(clip),
    );
    if !item.installed {
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }

    let sub = text.elide_right(&item.summary, r.w - px(44.0), 10.5, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &sub,
        r.x + px(34.0),
        r.y + px(32.0),
        10.5,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    r.h
}

#[allow(clippy::too_many_arguments)]
fn render_extra_card(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    r: Rect,
    eid: &str,
    title: &str,
    subtitle: &str,
    state: &str,
    badge: Option<&str>,
    clip: Rect,
) {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let enabled = state != "installed" && state != "not available";
    let checked = state == "installed" || st.checked_extras.contains(eid);
    let act = HitAction::ExToggleExtra(eid.to_string());
    let hov = enabled && st.hovered.as_ref() == Some(&act);
    let bg = if checked && enabled {
        pal.tok.accent_soft
    } else if hov {
        pal.tok.hover
    } else {
        pal.panel
    };
    let bcol = if checked && enabled {
        pal.accent
    } else if hov {
        pal.tok.border_strong
    } else {
        pal.panel_line
    };
    draw_modern_card(surf, r, Some(bg), Some((bcol, bw_1)), pal, s, Some(clip));
    let lbl = if state == "installed" {
        format!("{title} (installed)")
    } else if state == "not available" {
        format!("{title} (not available: {})", if subtitle.is_empty() { "not now" } else { subtitle })
    } else {
        title.to_string()
    };
    let bw = if enabled {
        if let Some(b) = badge {
            draw_badge(
                surf,
                text,
                r.right() - px(12.0),
                r.y + px(19.0),
                b,
                pal.pill_bg,
                pal.text_dim,
                Some(pal.pill_border),
                false,
                s,
                Some(clip),
            )
        } else {
            0
        }
    } else {
        0
    };
    let cb_r = Rect::new(
        r.x + px(12.0),
        r.y + px(8.0),
        (r.w - px(28.0) - bw).max(px(60.0)),
        px(22.0),
    );
    draw_checkbox(
        surf,
        text,
        cb_r,
        &lbl,
        checked,
        enabled,
        hov,
        pal,
        s,
        Some(clip),
    );
    if enabled {
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    if !subtitle.is_empty() && state != "not available" {
        let sub = text.elide_right(subtitle, r.w - px(44.0), 10.5, s, FontRole::UiRegular);
        draw_text_clipped(
            surf,
            text,
            &sub,
            r.x + px(34.0),
            r.y + px(32.0),
            10.5,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
    }
}

// ---------------------------------------------------------------------------
// Page 4: Working
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn render_page_working(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let y = start_y + px(12.0);
    let bar = Rect::new(x, y, w, px(6.0));
    fill_round_rect(surf, bar, pxf(3.0), pal.panel_line, None, Some(clip));
    let chunk_w = (w / 3).max(px(40.0));
    let span = (w + chunk_w).max(1);
    let off = ((st.work_tick as i32 * px(8.0)) % span) - chunk_w;
    let chunk = Rect::new(bar.x + off, bar.y, chunk_w, bar.h);
    if let Some(clipped) = chunk.intersect(bar) {
        fill_round_rect(surf, clipped, pxf(3.0), pal.accent, None, Some(clip));
    }
    draw_text_clipped(
        surf,
        text,
        &st.work_text,
        x,
        bar.bottom() + px(14.0),
        13.0,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    bar.bottom() + px(48.0)
}

// ---------------------------------------------------------------------------
// Page 5: Done ("You're all set!")
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn draw_done_summary_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    w: i32,
    s: f32,
    clip: Rect,
    title: &str,
    status: &str,
    col: Rgb,
    y_cur: &mut i32,
) {
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let row_h = px(44.0);
    let r = Rect::new(x, *y_cur, w, row_h);
    draw_modern_card(surf, r, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
    draw_text_clipped(
        surf,
        text,
        title,
        r.x + px(14.0),
        r.y + (r.h - lh14) / 2,
        13.5,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    let max_sw = (w / 2).max(px(160.0));
    let elided = text.elide_right(status, max_sw, 12.0, s, FontRole::UiRegular);
    let sw = text.measure_width(&elided, 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.right() - px(14.0) - sw,
        r.y + (r.h - lh12) / 2,
        12.0,
        s,
        FontRole::UiRegular,
        col,
        Some(clip),
    );
    *y_cur = r.bottom() + px(8.0);
}

#[allow(clippy::too_many_arguments)]
fn render_page_done(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let mut y = start_y;
    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);

    let res = st.result.clone().unwrap_or_else(|| json!({ "ok": true, "parts": {} }));
    let empty = json!({});
    let parts = res.get("parts").unwrap_or(&empty);

    for (key, name) in [
        ("keyboard", "Keyboard"),
        ("look", "Look & Style"),
        ("extras", "Apps & Extras"),
    ] {
        let Some(p) = parts.get(key) else {
            draw_done_summary_row(surf, text, pal, x, w, s, clip, name, "Left as it was", pal.text_dim, &mut y);
            continue;
        };
        let ok = p.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        match key {
            "keyboard" => {
                if ok {
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, "Layouts & switch key applied", pal.good, &mut y);
                } else {
                    let err = p
                        .get("failed")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|f| f.get("error"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("Failed");
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, err, pal.warn, &mut y);
                }
            }
            "look" => {
                if ok {
                    let msg = if p.get("file").is_some() {
                        "Applied via NFUA Studio (Roll back available)"
                    } else {
                        "Look & Style applied"
                    };
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, msg, pal.good, &mut y);
                } else {
                    let err = p.get("error").and_then(|v| v.as_str()).unwrap_or("Did not apply");
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, err, pal.warn, &mut y);
                }
            }
            _ => {
                if !ok {
                    let err = p
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("NFUA Store did not open");
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, err, pal.warn, &mut y);
                } else if p.get("ids").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false) {
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, "NFUA Store opened with your picks", pal.good, &mut y);
                } else if let Some(le) = p.get("launched_entry").and_then(|v| v.as_str()) {
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, &format!("NFUA Store opened on {le}"), pal.good, &mut y);
                } else {
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, "Selected apps are ready", pal.good, &mut y);
                }
                // Selected apps card
                if let Some(apps_arr) = p.get("apps").and_then(|v| v.as_array()) {
                    if !apps_arr.is_empty() {
                        let row_h = px(34.0);
                        let card_h = px(46.0) + (apps_arr.len() as i32) * row_h
                            + if st.done_apps_note.is_some() { lh12 + px(6.0) } else { 0 };
                        let cr = Rect::new(x, y, w, card_h);
                        draw_modern_card(surf, cr, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
                        draw_text_clipped(
                            surf,
                            text,
                            "Selected apps for NFUA Store",
                            cr.x + px(14.0),
                            cr.y + px(10.0),
                            13.5,
                            s,
                            FontRole::UiBold,
                            pal.heading,
                            Some(clip),
                        );
                        let mut ry = cr.y + px(36.0);
                        for app in apps_arr {
                            let aid = app.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            let title = app.get("title").and_then(|v| v.as_str()).unwrap_or(aid);
                            draw_text_clipped(
                                surf,
                                text,
                                title,
                                cr.x + px(14.0),
                                ry + (row_h - lh12) / 2,
                                12.0,
                                s,
                                FontRole::UiRegular,
                                pal.text,
                                Some(clip),
                            );
                            let act = HitAction::DoneOpenEntry(aid.to_string(), title.to_string());
                            let br = Rect::new(cr.right() - px(164.0), ry + px(3.0), px(150.0), px(28.0));
                            draw_button(
                                surf,
                                text,
                                br,
                                "Open in NFUA Store...",
                                false,
                                true,
                                st.hovered.as_ref() == Some(&act),
                                pal,
                                s,
                                Some(clip),
                            );
                            if let Some(hr) = br.intersect(clip) {
                                st.hits.push(HitRegion {
                                    rect: hr,
                                    action: act,
                                    cursor: CursorKind::Pointer,
                                    enabled: true,
                                });
                            }
                            ry += row_h;
                        }
                        if let Some((ref ntxt, ref nkind)) = st.done_apps_note {
                            let col = if nkind == "warn" { pal.warn } else { pal.text_dim };
                            draw_text_clipped(
                                surf,
                                text,
                                ntxt,
                                cr.x + px(14.0),
                                ry + px(2.0),
                                11.5,
                                s,
                                FontRole::UiRegular,
                                col,
                                Some(clip),
                            );
                        }
                        y = cr.bottom() + px(8.0);
                    }
                }
            }
        }
    }

    // Initial restore point card
    let show_restore = st
        .restore_state
        .as_ref()
        .map(|r| r.offer)
        .unwrap_or(false)
        || st.restore_created_id.is_some();
    if show_restore {
        let enabled_prot = st.restore_state.as_ref().map(|r| r.enabled).unwrap_or(false);
        let sub = if enabled_prot {
            "No restore points exist yet. Create your first restore point now (asks for your administrator password)."
        } else {
            "No restore points exist yet. Turns on system protection and creates your first restore point (asks for your administrator password)."
        };
        let bh = px(74.0) + if st.restore_note.is_some() { lh12 + px(6.0) } else { 0 };
        let r = Rect::new(x, y, w, bh);
        draw_modern_card(surf, r, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
        draw_text_clipped(
            surf,
            text,
            "Initial restore point",
            r.x + px(14.0),
            r.y + px(10.0),
            13.5,
            s,
            FontRole::UiBold,
            pal.heading,
            Some(clip),
        );
        let sub_lines = wrap_lines(text, sub, 11.0, s, FontRole::UiRegular, r.w - px(200.0));
        let mut sy = r.y + px(30.0);
        for l in sub_lines.iter().take(2) {
            draw_text_clipped(surf, text, l, r.x + px(14.0), sy, 11.0, s, FontRole::UiRegular, pal.text_dim, Some(clip));
            sy += lh12;
        }
        if let Some((ref nt, ref nk)) = st.restore_note {
            let col = match nk.as_str() {
                "good" => pal.good,
                "warn" => pal.warn,
                _ => pal.text_dim,
            };
            draw_text_clipped(surf, text, nt, r.x + px(14.0), sy + px(2.0), 11.5, s, FontRole::UiRegular, col, Some(clip));
        }
        let btn_lbl = if st.restore_created_id.is_some() {
            "Created"
        } else if st.restore_busy {
            "Creating..."
        } else {
            "Create restore point"
        };
        let btn_en = !st.restore_busy && st.restore_created_id.is_none();
        let br = Rect::new(r.right() - px(168.0), r.y + (r.h - px(30.0)) / 2, px(154.0), px(30.0));
        draw_button(
            surf,
            text,
            br,
            btn_lbl,
            false,
            btn_en,
            st.hovered == Some(HitAction::DoneCreateRestore),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = br.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::DoneCreateRestore,
                cursor: if btn_en { CursorKind::Pointer } else { CursorKind::Arrow },
                enabled: btn_en,
            });
        }
        y = r.bottom() + px(10.0);
    }

    // Explore NFUA OS — Flagship Pure-Rust Quick Launchers
    y += px(4.0);
    let ew = draw_text_clipped(
        surf,
        text,
        "Explore NFUA OS",
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    draw_text_clipped(
        surf,
        text,
        "(flagship Pure-Rust tools ready now)",
        x + ew + px(8.0),
        y + (lh14 - lh11) / 2,
        11.0,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    y += lh14 + px(8.0);

    let gap = px(8.0);
    let col_w = (w - gap) / 2;
    let card_h = px(68.0);
    let open_w = px(66.0);
    let open_h = px(26.0);
    for chunk in FLAGSHIP_TOOLS.chunks(2) {
        for (ci, tool) in chunk.iter().enumerate() {
            let r = Rect::new(x + (ci as i32) * (col_w + gap), y, col_w, card_h);
            let act = HitAction::DoneOpenTool(tool.id.to_string());
            let hov = st.hovered.as_ref() == Some(&act);
            let bg = if hov { pal.tok.hover } else { pal.panel };
            let bcol = if hov { pal.tok.border_strong } else { pal.panel_line };
            draw_modern_card(surf, r, Some(bg), Some((bcol, bw_1)), pal, s, Some(clip));

            // Title + pill badge
            let title_w = draw_text_clipped(
                surf,
                text,
                tool.title,
                r.x + px(12.0),
                r.y + px(10.0),
                12.5,
                s,
                FontRole::UiBold,
                pal.heading,
                Some(clip),
            );
            let badge_right = (r.x + px(12.0) + title_w + px(8.0)
                + text.measure_width(tool.badge, 10.5, s, FontRole::UiBold)
                + px(16.0))
                .min(r.right() - open_w - px(18.0));
            if badge_right > r.x + px(12.0) + title_w + px(28.0) {
                draw_badge(
                    surf,
                    text,
                    badge_right,
                    r.y + px(17.0),
                    tool.badge,
                    pal.tok.accent_soft,
                    pal.link,
                    Some(pal.panel_line),
                    true,
                    s,
                    Some(clip),
                );
            }

            let desc_el = text.elide_right(
                tool.desc,
                (r.w - open_w - px(32.0)).max(px(80.0)),
                10.5,
                s,
                FontRole::UiRegular,
            );
            draw_text_clipped(
                surf,
                text,
                &desc_el,
                r.x + px(12.0),
                r.y + px(36.0),
                10.5,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                Some(clip),
            );

            let br = Rect::new(
                r.right() - open_w - px(12.0),
                r.y + (r.h - open_h) / 2,
                open_w,
                open_h,
            );
            draw_button(
                surf,
                text,
                br,
                "Open",
                false,
                true,
                hov,
                pal,
                s,
                Some(clip),
            );
            if let Some(hr) = r.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: act,
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
        }
        y += card_h + gap;
    }

    if let Some((ref nt, ref nk)) = st.done_tool_note {
        let col = match nk.as_str() {
            "good" => pal.good,
            "warn" => pal.warn,
            _ => pal.text_dim,
        };
        draw_text_clipped(surf, text, nt, x, y + px(2.0), 11.5, s, FontRole::UiRegular, col, Some(clip));
        y += lh12 + px(6.0);
    }

    y
}

fn try_press_scrollbar(st: &mut WizardState, mx: i32, my: i32) -> bool {
    if st.modal.is_some() {
        if let Some(sb) = st.modal_scrollbar {
            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    if let Some(ref mut m) = st.modal {
                        m.scroll_y = ns.clamp(0, m.max_scroll);
                    }
                }
                st.dragging_sb = Some(ScrollDrag::Modal(grab));
                return true;
            }
        }
        return false;
    }
    if st.step == 1 && !st.kb_combo_open {
        if let Some(sb) = st.kb_list_scrollbar {
            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    st.kb_list_scroll = ns.clamp(0, st.kb_list_max_scroll);
                }
                st.dragging_sb = Some(ScrollDrag::KbList(grab));
                return true;
            }
        }
    }
    if !st.kb_combo_open {
        if let Some(sb) = st.body_scrollbar {
            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    let max_sc = st.body_max_scroll[st.step];
                    st.body_scroll[st.step] = ns.clamp(0, max_sc);
                }
                st.dragging_sb = Some(ScrollDrag::Body(grab));
                return true;
            }
        }
    }
    false
}

fn apply_scrollbar_drag(st: &mut WizardState, my: i32) -> bool {
    let Some(drag) = st.dragging_sb else {
        return false;
    };
    match drag {
        ScrollDrag::Body(grab) => {
            if let Some(sb) = st.body_scrollbar {
                let max_sc = st.body_max_scroll[st.step];
                let ns = sb.drag_scroll(my, grab).clamp(0, max_sc);
                if ns != st.body_scroll[st.step] {
                    st.body_scroll[st.step] = ns;
                    return true;
                }
            }
        }
        ScrollDrag::KbList(grab) => {
            if let Some(sb) = st.kb_list_scrollbar {
                let ns = sb.drag_scroll(my, grab).clamp(0, st.kb_list_max_scroll);
                if ns != st.kb_list_scroll {
                    st.kb_list_scroll = ns;
                    return true;
                }
            }
        }
        ScrollDrag::Modal(grab) => {
            if let (Some(sb), Some(ref mut m)) = (st.modal_scrollbar, st.modal.as_mut()) {
                let ns = sb.drag_scroll(my, grab).clamp(0, m.max_scroll);
                if ns != m.scroll_y {
                    m.scroll_y = ns;
                    return true;
                }
            }
        }
    }
    false
}

fn hit_test(st: &WizardState, mx: i32, my: i32) -> Option<(HitAction, CursorKind)> {
    // Search in reverse so overlays (combo / modal) win over underlying controls.
    // A disabled control answers nothing (no hover, no click) but still covers what lies under it.
    let h = st.hits.iter().rev().find(|h| h.rect.contains(mx, my))?;
    h.enabled.then(|| (h.action.clone(), h.cursor))
}

/// Re-check the hover after a repaint that moved controls under a still pointer (wheel scroll,
/// page change, a chip removed...). Returns the new cursor when the hovered control changed.
fn refresh_hover(st: &mut WizardState) -> Option<CursorKind> {
    if st.dragging_sb.is_some() {
        return None;
    }
    let hit = st.pointer.and_then(|(x, y)| hit_test(st, x, y));
    let new_hov = hit.as_ref().map(|(a, _)| a.clone());
    if new_hov == st.hovered {
        return None;
    }
    st.hovered = new_hov;
    Some(hit.map(|(_, c)| c).unwrap_or(CursorKind::Arrow))
}

/// Left button released at (mx, my): the control pressed earlier acts only when the button
/// comes up over that same control (moving off it before letting go cancels the click).
fn release_target(st: &mut WizardState, mx: i32, my: i32) -> Option<HitAction> {
    let pressed = st.pressed.take()?;
    let (act, _) = hit_test(st, mx, my)?;
    (act == pressed).then_some(act)
}

/// Where Tab (or Shift+Tab when `back`) moves the keyboard focus on the current page: through
/// the page's text fields and then out of them (so Enter goes back to Next).
fn next_focus(st: &WizardState, back: bool) -> FocusField {
    let mut order: Vec<FocusField> = Vec::new();
    match st.step {
        0 => {
            let secured = st
                .net_selected_idx
                .and_then(|i| st.net_state.as_ref().and_then(|n| n.networks.get(i)))
                .map(|n| !n.in_use && network::is_secured_security(&n.security))
                .unwrap_or(false);
            if secured && !st.net_busy {
                order.push(FocusField::NetPass);
            }
        }
        1 => {
            order.push(FocusField::KbSearch);
            order.push(FocusField::KbTest);
        }
        _ => {}
    }
    order.push(FocusField::None);
    let n = order.len();
    let cur = order.iter().position(|f| *f == st.focus).unwrap_or(n - 1);
    let idx = if back { (cur + n - 1) % n } else { (cur + 1) % n };
    order[idx].clone()
}

fn handle_action(
    st: &mut WizardState,
    action: HitAction,
    double_click: bool,
    tx: &BgTx,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
) {
    // Close switch combo on any click outside combo items
    if !matches!(action, HitAction::KbSwitchCombo | HitAction::KbComboItem(_)) {
        st.kb_combo_open = false;
    }

    match action {
        HitAction::BodyScrollbar | HitAction::KbListScrollbar | HitAction::ModalScrollbar => {}
        HitAction::ModalClose => {
            st.modal = None;
            st.dragging_sb = None;
        }
        HitAction::StepPill(j) => {
            if !st.busy && j < STEPS.len() {
                st.step = j;
                st.focus = FocusField::None;
            }
        }
        HitAction::SkipSetup => {
            if st.busy {
                return;
            }
            if st.gate_text.is_some() {
                st.should_quit = true;
                return;
            }
            let light = st.light;
            let scale = st.scale;
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
            };
            let confirmed = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: DISPLAY_NAME,
                    heading: "Skip the setup?",
                    body: "Nothing is changed. You can run Welcome again from Settings.",
                    confirm_label: "Yes",
                    cancel_label: "No",
                    danger: false,
                },
                &mut repaint,
            );
            if confirmed {
                let _ = finish::skip_all();
                st.should_quit = true;
            }
        }
        HitAction::GpuOpenDevmgr => {
            if let Some(ref g) = st.gate_text {
                st.gpu_note = Some((g.clone(), "warn".into()));
                return;
            }
            let r = gpu::open_devmgr();
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let msg = if ok {
                "Device Manager is open.".to_string()
            } else {
                r.get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Device Manager did not start.")
                    .to_string()
            };
            st.gpu_note = Some((msg, if ok { "dim".into() } else { "warn".into() }));
            st.gpu_devmgr_last = Some(r);
        }
        HitAction::GpuShowGuide => {
            let txt = gpu::guide_text(st.gpu_state.as_ref());
            st.modal = Some(ModalViewer {
                title: "NVIDIA driver setup guide".to_string(),
                lines: txt.lines().map(str::to_string).collect(),
                scroll_y: 0,
                max_scroll: 0,
            });
        }
        HitAction::NetRow(idx) => {
            select_net_row(st, idx);
            if double_click {
                trigger_net_connect(st, tx);
            }
        }
        HitAction::NetPassInput => {
            st.focus = FocusField::NetPass;
        }
        HitAction::NetConnect => {
            trigger_net_connect(st, tx);
        }
        HitAction::NetRefresh => {
            if st.net_busy {
                return;
            }
            st.net_busy = true;
            st.net_note = Some(("Scanning for Wi-Fi networks...".into(), "dim".into()));
            let tx = tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(BgMsg::NetRefreshed(network::now(true)));
            });
        }
        HitAction::NetOpenSettings | HitAction::ExOpenNetSettings => {
            let r = network::open_settings();
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let msg = if ok {
                "Network Settings is open.".to_string()
            } else {
                r.get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Network Settings did not start.")
                    .to_string()
            };
            st.net_note = Some((msg, if ok { "dim".into() } else { "warn".into() }));
            st.net_open_last = Some(r);
        }
        HitAction::KbInfoToggle => {
            st.kb_note_open = !st.kb_note_open;
        }
        HitAction::KbPromote(idx) => {
            if idx > 0 && idx < st.kb_active.len() {
                let row = st.kb_active.remove(idx);
                st.kb_active.insert(0, row);
            }
        }
        HitAction::KbRemove(idx) => {
            if idx < st.kb_active.len() && st.kb_active.len() > 1 {
                st.kb_active.remove(idx);
            }
        }
        HitAction::KbSearchInput => {
            st.focus = FocusField::KbSearch;
        }
        HitAction::KbSearchClear => {
            st.kb_search.clear();
            st.rebuild_kb_filter();
            st.focus = FocusField::KbSearch;
        }
        HitAction::KbAdd => {
            add_selected_kb_layout(st);
        }
        HitAction::KbListRow(idx) => {
            st.kb_selected_row = Some(idx);
            if double_click {
                add_selected_kb_layout(st);
            }
        }
        HitAction::KbSwitchSeg(opt_id) => {
            if let Some(pos) = st.kb_switch_options.iter().position(|(k, _)| k == &opt_id) {
                st.kb_switch_idx = pos;
            }
        }
        HitAction::KbSwitchCombo => {
            st.kb_combo_open = !st.kb_combo_open;
        }
        HitAction::KbComboItem(idx) => {
            if idx < st.kb_switch_options.len() {
                st.kb_switch_idx = idx;
            }
            st.kb_combo_open = false;
        }
        HitAction::KbTestInput => {
            st.focus = FocusField::KbTest;
        }
        HitAction::KbSystemCheck => {
            st.kb_system = !st.kb_system;
        }
        HitAction::LookUiStyle(us) => {
            st.chosen_ui_style = Some(us.clone());
            if let Some(parsed) = UiStyle::from_str_opt(&us) {
                let label = studio::UI_STYLES
                    .iter()
                    .find(|item| item.id == parsed.as_str())
                    .map(|item| item.title)
                    .unwrap_or(parsed.as_str());
                if st.gate_text.is_some() {
                    st.ui_style_note = Some((
                        format!("Preview: {label} selected (nothing written in read-only mode)."),
                        "dim".into(),
                    ));
                } else {
                    match studio::write_ui_style(parsed) {
                        Ok(()) => {
                            if let Some(ref mut ls) = st.look_state {
                                ls.ui_style = parsed.as_str().to_string();
                            }
                            st.ui_style_note = Some((
                                format!("Switched to {label} \u{2014} shell menus & flyouts updated live."),
                                "good".into(),
                            ));
                        }
                        Err(e) => {
                            st.ui_style_note = Some((e.0, "warn".into()));
                        }
                    }
                }
            }
        }
        HitAction::LookStyle(sid) => {
            st.chosen_style = Some(sid);
        }
        HitAction::LookMode(m) => {
            st.light = m == "light";
            st.chosen_mode = Some(m);
        }
        HitAction::LookAccent(hex) => {
            st.chosen_accent = Some(hex);
        }
        HitAction::LookAccentSurfaces => {
            st.chosen_accent_surfaces = !st.chosen_accent_surfaces;
        }
        HitAction::LookFolder(fid) => {
            st.chosen_folder_icons = Some(fid);
        }
        HitAction::LookCorner(r) => {
            st.chosen_corner_radius = Some(r);
        }
        HitAction::LookLiveWallpaper(lwid) => {
            st.chosen_live_wallpaper = Some(lwid);
        }
        HitAction::LookWallpaper(wid) => {
            if let Some(wp) = st.wp_list.iter().find(|w| w.id == wid) {
                let path = wp.path.clone();
                st.chosen_wallpaper = Some(path.clone());
                st.backdrop_path = Some(path.clone());
                let target_side = (surf.width().max(surf.height())).clamp(640, 1920);
                if st.wp_cache.get_cached(&path, target_side).is_none() {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        if let Some(img) = DecodedImage::decode_file(&path, target_side) {
                            let _ = tx.send(BgMsg::WallpaperDecoded(path, target_side, img));
                        }
                    });
                }
            }
        }
        HitAction::ExOpenWifi => {
            st.net_user_opened = true;
            st.net_auto_skipped = false;
            st.step = 0;
        }
        HitAction::ExTogglePack(pid) => {
            st.toggle_pack(&pid);
        }
        HitAction::ExPickBrowser(bid) => {
            if st.chosen_browser.as_deref() == Some(bid.as_str()) {
                st.chosen_browser = None;
            } else {
                st.chosen_browser = Some(bid);
            }
        }
        HitAction::ExBrowserDefaultPin => {
            if st.chosen_browser.is_some() {
                st.browser_default_pin = !st.browser_default_pin;
            }
        }
        HitAction::ExToggleApp(aid) => {
            if !st.checked_apps.remove(&aid) {
                st.checked_apps.insert(aid);
            }
        }
        HitAction::ExToggleExtra(eid) => {
            if !st.checked_extras.remove(&eid) {
                st.checked_extras.insert(eid);
            }
        }
        HitAction::ExOpenImport => {
            let r = extras::open_import();
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            st.import_note = Some(if ok {
                "Import photos and videos is open.".to_string()
            } else {
                r.get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Import photos and videos did not start.")
                    .to_string()
            });
            st.import_last = Some(r);
        }
        HitAction::DoneOpenEntry(eid, title) => {
            let r = match starter::launch_entry(&eid) {
                Ok(v) => v,
                Err(e) => json!({ "ok": false, "error": e.0 }),
            };
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            st.done_apps_note = Some(if ok {
                (format!("NFUA Store opened on {title}."), "dim".into())
            } else {
                (
                    r.get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("NFUA Store did not start.")
                        .to_string(),
                    "warn".into(),
                )
            });
            st.entry_last = Some(r);
        }
        HitAction::DoneOpenTool(tid) => {
            if let Some(tool) = FLAGSHIP_TOOLS.iter().find(|t| t.id == tid) {
                let r = extras::open_tool(tool.bin, tool.fallback_bin, tool.args, tool.title);
                note_tool_result(st, tool.title, r);
            }
        }
        HitAction::DoneCreateRestore => {
            if st.restore_busy || st.restore_created_id.is_some() {
                return;
            }
            if let Some(ref g) = st.gate_text {
                st.restore_note = Some((g.clone(), "warn".into()));
                return;
            }
            st.restore_busy = true;
            st.restore_note = Some(("Creating initial restore point...".into(), "dim".into()));
            let tx = tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(BgMsg::RestoreCreated(restore::create("Initial setup")));
            });
        }
        HitAction::ShowPlan => {
            st.modal = Some(ModalViewer {
                title: "What Finish will do".to_string(),
                lines: vec!["Working it out...".to_string()],
                scroll_y: 0,
                max_scroll: 0,
            });
            let c = st.choice();
            let kb_st = st.kb_state.clone();
            let gate = st.gate_text.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let lines = match finish::plan(&c, kb_st.as_ref()) {
                    Ok(p) => {
                        let mut l = finish::text(&p);
                        if let Some(g) = gate {
                            l.insert(0, String::new());
                            l.insert(0, g);
                        }
                        l
                    }
                    Err(e) => vec![e],
                };
                let _ = tx.send(BgMsg::PlanReady(lines));
            });
        }
        HitAction::ShowAtStartupCheck => {
            if st.gate_text.is_some() || st.busy {
                return;
            }
            st.show_at_startup = !st.show_at_startup;
            if st.show_at_startup {
                let _ = marker::reset();
            } else {
                let _ = marker::write("shown", None);
            }
        }
        HitAction::Back => {
            let first = st.first_step_idx();
            if st.step > first && st.step < STEPS.len() {
                st.step -= 1;
                st.focus = FocusField::None;
            }
        }
        HitAction::SkipStep => {
            if st.step < STEPS.len() {
                st.skipped.insert(STEPS[st.step].0.to_string());
                advance_step(st, tx);
            }
        }
        HitAction::Next => {
            if st.step == IDX_DONE {
                st.should_quit = true;
                return;
            }
            if st.step < STEPS.len() {
                st.skipped.remove(STEPS[st.step].0);
                advance_step(st, tx);
            }
        }
    }
}

fn add_selected_kb_layout(st: &mut WizardState) {
    let Some(idx) = st.kb_selected_row else {
        return;
    };
    let Some((lay, var, _)) = st.kb_filtered.get(idx) else {
        return;
    };
    let row = (lay.clone(), var.clone());
    if st.kb_active.contains(&row) || st.kb_active.len() >= 4 {
        return;
    }
    st.kb_active.push(row);
}

/// Show what an "Open" on the Done page did. The note sits under the tool grid, below the fold
/// on a normal window, so the page scrolls to it at the next paint.
fn note_tool_result(st: &mut WizardState, title: &str, r: Value) {
    let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    st.done_tool_note = Some(if ok {
        (format!("{title} is open."), "good".into())
    } else {
        (
            r.get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Could not open application.")
                .to_string(),
            "warn".into(),
        )
    });
    st.done_tool_last = Some(r);
    st.reveal_body_end = true;
}

/// Pick another Wi-Fi network: the password typed for the previous one is forgotten, so it is
/// never sent to a different network.
fn select_net_row(st: &mut WizardState, idx: usize) {
    if st.net_selected_idx != Some(idx) {
        st.net_pass.clear();
        if st.focus == FocusField::NetPass {
            st.focus = FocusField::None;
        }
    }
    st.net_selected_idx = Some(idx);
}

fn trigger_net_connect(st: &mut WizardState, tx: &BgTx) {
    if st.net_busy {
        return;
    }
    let Some(idx) = st.net_selected_idx else {
        return;
    };
    let Some(net) = st.net_state.as_ref().and_then(|n| n.networks.get(idx)).cloned() else {
        return;
    };
    if net.in_use {
        return;
    }
    let secured = network::is_secured_security(&net.security);
    if secured && st.net_pass.is_empty() {
        st.net_note = Some((
            format!("Please enter the Wi-Fi password for {}.", net.ssid),
            "warn".into(),
        ));
        st.focus = FocusField::NetPass;
        return;
    }
    if let Some(ref g) = st.gate_text {
        st.net_note = Some((g.clone(), "warn".into()));
        return;
    }
    st.net_busy = true;
    st.net_note = Some((format!("Connecting to {}...", net.ssid), "dim".into()));
    let ssid = net.ssid;
    let pw = if secured { Some(st.net_pass.clone()) } else { None };
    let tx = tx.clone();
    std::thread::spawn(move || {
        let conn = match network::connect(&ssid, pw.as_deref()) {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e }),
        };
        let refreshed = if conn.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            Some(network::now(false))
        } else {
            None
        };
        let _ = tx.send(BgMsg::NetConnected(conn, refreshed));
    });
}

fn advance_step(st: &mut WizardState, tx: &BgTx) {
    if st.step + 1 < STEPS.len() {
        st.step += 1;
        st.focus = FocusField::None;
    } else {
        if st.gate_text.is_some() {
            st.should_quit = true;
            return;
        }
        let c = st.choice();
        st.busy = true;
        st.step = IDX_WORKING;
        st.work_text = "Starting setup...".to_string();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let res = match finish::run(&c, |_part, note| {
                let _ = tx.send(BgMsg::WorkNote(note.to_string()));
            }) {
                Ok(v) => v,
                Err(e) => json!({ "ok": false, "error": e.0 }),
            };
            let _ = tx.send(BgMsg::Finished(res));
        });
    }
}

/// Legacy X11 Cyrillic keysyms 0x6c0..=0x6df (lower case; upper case is 0x6e0..=0x6ff) as the
/// Ukrainian layout produces them. Letters the Ukrainian alphabet does not have stay unmapped.
const CYRILLIC_LOWER: [Option<char>; 32] = [
    Some('ю'), Some('а'), Some('б'), Some('ц'), Some('д'), Some('е'), Some('ф'), Some('г'),
    Some('х'), Some('и'), Some('й'), Some('к'), Some('л'), Some('м'), Some('н'), Some('о'),
    Some('п'), Some('я'), Some('р'), Some('с'), Some('т'), Some('у'), Some('ж'), Some('в'),
    Some('ь'), None, Some('з'), Some('ш'), None, Some('щ'), Some('ч'), None,
];

/// Printable character of an X11 keysym: ASCII, Latin-1, Unicode keysyms, keypad digits and
/// operators, and the Ukrainian letters of the legacy Cyrillic block.
fn keysym_to_char(ks: u32) -> Option<char> {
    if (0x20..=0x7e).contains(&ks) || (0xa0..=0xff).contains(&ks) {
        return char::from_u32(ks);
    }
    if (0x0100_00a0..=0x0110_ffff).contains(&ks) {
        return char::from_u32(ks - 0x0100_0000).filter(|c| !c.is_control());
    }
    match ks {
        0xffb0..=0xffb9 => char::from_u32('0' as u32 + (ks - 0xffb0)),
        0xffaa => Some('*'),
        0xffab => Some('+'),
        0xffad => Some('-'),
        0xffae => Some('.'),
        0xffaf => Some('/'),
        0x06a4 => Some('є'),
        0x06a6 => Some('і'),
        0x06a7 => Some('ї'),
        0x06ad => Some('ґ'),
        0x06b0 => Some('№'),
        0x06b4 => Some('Є'),
        0x06b6 => Some('І'),
        0x06b7 => Some('Ї'),
        0x06bd => Some('Ґ'),
        0x06c0..=0x06df => CYRILLIC_LOWER[(ks - 0x06c0) as usize],
        0x06e0..=0x06ff => CYRILLIC_LOWER[(ks - 0x06e0) as usize]
            .and_then(|c| c.to_uppercase().next()),
        _ => None,
    }
}

/// The X server's keyboard table with every layout group, so the text fields type what the
/// ACTIVE layout gives (the group is in bits 13-14 of the key event state), not group 1 only.
struct TypedKeys {
    min_kc: u8,
    per: usize,
    syms: Vec<u32>,
}

impl TypedKeys {
    fn from_connection(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let count = conn.setup().max_keycode.saturating_sub(min_kc).saturating_add(1);
        let rep = conn
            .get_keyboard_mapping(min_kc, count)
            .ok()
            .and_then(|c| c.reply().ok());
        match rep {
            Some(r) => Self {
                min_kc,
                per: usize::from(r.keysyms_per_keycode),
                syms: r.keysyms,
            },
            None => Self {
                min_kc,
                per: 0,
                syms: Vec::new(),
            },
        }
    }

    fn decode(&self, keycode: u8, state: u16) -> Option<char> {
        if self.per == 0 || keycode < self.min_kc {
            return None;
        }
        let base = usize::from(keycode - self.min_kc) * self.per;
        let col = |c: usize| -> u32 {
            if c < self.per {
                self.syms.get(base + c).copied().unwrap_or(0)
            } else {
                0
            }
        };
        let group = usize::from((state >> 13) & 3);
        let (mut lo, mut hi) = (col(group * 2), col(group * 2 + 1));
        if lo == 0 && hi == 0 {
            // A key the active layout leaves empty falls back to the first group (as X does).
            lo = col(0);
            hi = col(1);
        }
        let shift = state & 1 != 0;
        let caps = state & 2 != 0;
        let sym = if shift && hi != 0 { hi } else { lo };
        let ch = keysym_to_char(sym)?;
        if caps && ch.is_alphabetic() {
            // Caps Lock flips the case of letters (Shift+Caps types lower case).
            let flipped = if shift {
                ch.to_lowercase().next()
            } else {
                ch.to_uppercase().next()
            };
            return flipped.or(Some(ch));
        }
        Some(ch)
    }
}

pub fn run_gui(opts: UiOptions) -> i32 {
    shm_surface::configure_glibc_allocator();

    // Single-instance lock (skipped for --shot offline/proof captures so parallel captures never block)
    let sock = ipc::socket_path(APP, false);
    let _lock = if opts.shot_path.is_none() {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) | Err(_) => {
                if ipc::hand_over(&sock, "SHOW", Duration::from_secs(8), Duration::from_secs(2))
                    .is_some()
                {
                    return 0;
                }
                return 1;
            }
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: cannot connect to X11 display: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let screen_w = screen.width_in_pixels as i32;
    let screen_h = screen.height_in_pixels as i32;

    let scale = opts
        .scale_override
        .unwrap_or_else(|| shm_surface::detect_scale_strict(Some(&conn), screen_num));

    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: failed to initialize FreeType/Fontconfig text engine");
        return 1;
    };

    // Signal wakeup pipe (SIGTERM / SIGINT / SIGHUP)
    let mut sig_fds = [-1i32; 2];
    unsafe {
        if libc::pipe(sig_fds.as_mut_ptr()) == 0 {
            libc::fcntl(sig_fds[0], libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(sig_fds[1], libc::F_SETFL, libc::O_NONBLOCK);
            SIGNAL_PIPE_WR.store(sig_fds[1], Ordering::Relaxed);
            libc::signal(libc::SIGTERM, handle_term_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, handle_term_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGHUP, handle_term_signal as *const () as libc::sighandler_t);
        }
    }

    // Window geometry: fullscreen by default, or persisted standalone window with window_geom
    let geom_store = WindowGeomStore::for_app(APP).ok();
    let min_w = (560.0 * scale).round().max(320.0) as u32;
    let min_h = (440.0 * scale).round().max(240.0) as u32;
    let (wx, wy, ww, wh) = if opts.standalone {
        let def_w = (900.0 * scale).round().max(560.0) as u32;
        let def_h = (640.0 * scale).round().max(440.0) as u32;
        let def_x = ((screen_w - def_w as i32) / 2).max(0);
        let def_y = ((screen_h - def_h as i32) / 2).max(0);
        let g = geom_store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(def_x, def_y, def_w, def_h, false, scale));
        window_geom::clamp_client_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h)
    } else {
        (0, 0, screen_w.max(640) as u32, screen_h.max(480) as u32)
    };

    let event_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let zwin = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        event_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: create window failed: {e}");
            return 1;
        }
    };
    let win = zwin.window;
    window_geom::set_window_title(&conn, win, DISPLAY_NAME);
    window_geom::set_wm_class(&conn, win, APP, APP);
    if !opts.standalone {
        set_frameless_fullscreen(&conn, root, win);
    }

    let wm_protocols = conn.intern_atom(false, b"WM_PROTOCOLS").ok().and_then(|c| c.reply().ok()).map(|r| r.atom).unwrap_or(0);
    let wm_delete = conn.intern_atom(false, b"WM_DELETE_WINDOW").ok().and_then(|c| c.reply().ok()).map(|r| r.atom).unwrap_or(0);
    if wm_protocols != 0 && wm_delete != 0 {
        let _ = conn.change_property32(PropMode::REPLACE, win, wm_protocols, AtomEnum::ATOM, &[wm_delete]);
    }

    let gc = conn.generate_id().unwrap_or(0);
    let _ = conn.create_gc(gc, win, &Default::default());

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww as u32, wh as u32);

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    // XKB-aware connection: the server then reports the active layout group in bits 13-14 of
    // every key event's state (a core-only client never sees it, and Ukrainian typed as Latin).
    // An XKB client gets no core MappingNotify: ask for XKB's own keymap events instead, so a
    // layout added during the session (e.g. "Use the layouts now") reaches the text fields.
    {
        use x11rb::protocol::xkb::{self as xkbp, ConnectionExt as _};
        let xkb_on = conn
            .xkb_use_extension(1, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.supported)
            .unwrap_or(false);
        if xkb_on {
            let keymap_events = xkbp::EventType::NEW_KEYBOARD_NOTIFY | xkbp::EventType::MAP_NOTIFY;
            let _ = conn.xkb_select_events(
                xkbp::ID::USE_CORE_KBD.into(),
                xkbp::EventType::from(0u16),
                keymap_events,
                xkbp::MapPart::KEY_SYMS,
                xkbp::MapPart::KEY_SYMS,
                &xkbp::SelectEventsAux::new(),
            );
        }
    }
    let mut phys_keys = PhysicalKeys::from_connection(&conn);
    let mut typed_keys = TypedKeys::from_connection(&conn);

    let mut st = WizardState::new(&opts, scale);
    let (raw_tx, rx): (Sender<BgMsg>, Receiver<BgMsg>) = mpsc::channel();
    let (wake_rd, wake_wr) = match wake_pipe() {
        Some((r, w)) => (Some(r), Some(std::sync::Arc::new(w))),
        None => (None, None),
    };
    let tx = BgTx {
        tx: raw_tx,
        wake: wake_wr,
    };
    let backdrop_side = (ww.max(wh)).clamp(640, 1920);
    spawn_initial_loads(&tx, &st.wp_list, st.backdrop_path.as_deref(), backdrop_side);

    // Mark "shown" once window first appears (non-gated & no marker yet)
    if st.gate_text.is_none() && opts.shot_path.is_none() && !marker::exists() {
        let _ = marker::write("shown", None);
        st.show_at_startup = false;
    }

    // Paint initial frame into SHM BEFORE mapping (zero flash!)
    render_wizard(&mut st, &mut surf, &mut text);
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    window_geom::raise_and_activate(&conn, root, win);
    let _ = conn.flush();

    let mut server = if opts.shot_path.is_none() {
        LineServer::bind(&sock).ok().flatten()
    } else {
        None
    };

    let mut dirty = false;
    let mut shot_saved = false;
    let shot_start = Instant::now();
    let x_fd = conn.stream().as_raw_fd();
    let empty_keys = KeyTable::new();

    loop {
        // Drain background worker messages
        while let Ok(msg) = rx.try_recv() {
            st.apply_bg_msg(msg);
            dirty = true;
        }

        // Poll IPC Unix socket commands
        if let Some(ref mut srv) = server {
            let mut should_raise = false;
            let mut should_close = false;
            srv.poll_once(|line, _pid| {
                let status_map = st
                    .status_json()
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                if let Some(reply) = cli::serve_hook(
                    line,
                    &empty_keys,
                    Map::new,
                    |_k, _v| Ok(()),
                    || status_map.clone(),
                ) {
                    return Some(reply);
                }
                if line.starts_with("SHOW") {
                    should_raise = true;
                    return Some("OK".to_string());
                }
                if line == "PING" {
                    return Some("PONG".to_string());
                }
                if line == "QUIT" {
                    should_close = true;
                    return Some("OK".to_string());
                }
                Some("ERR unknown command".to_string())
            });
            if should_raise {
                window_geom::raise_and_activate(&conn, root, win);
            }
            if should_close {
                st.busy = false;
                st.should_quit = true;
            }
        }

        // Progress bar animation tick when busy
        if st.busy {
            st.work_tick = st.work_tick.wrapping_add(1);
            dirty = true;
        }

        if dirty {
            render_wizard(&mut st, &mut surf, &mut text);
            if let Some(cur) = refresh_hover(&mut st) {
                cursors.set(&conn, win, cur);
                render_wizard(&mut st, &mut surf, &mut text);
            }
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
            dirty = false;
        }

        // Capture --shot PNG once ready (and backdrop decoded if available, or after 4s timeout)
        if let Some(ref sp) = opts.shot_path {
            let bp_ready = st
                .backdrop_path
                .as_deref()
                .map(|p| st.wp_cache.get_cached(p, backdrop_side).is_some())
                .unwrap_or(true);
            if !shot_saved
                && ((st.all_ready() && bp_ready) || shot_start.elapsed() >= Duration::from_secs(4))
            {
                render_wizard(&mut st, &mut surf, &mut text);
                let _ = surf.present(&conn, win, gc, depth);
                let _ = conn.flush();
                if let Err(e) = surf.save_png(sp) {
                    eprintln!("{APP}: failed saving screenshot: {e}");
                }
                shot_saved = true;
                st.should_quit = true;
            }
        }

        if st.should_quit {
            break;
        }

        // x11rb may already hold events read off the socket while it waited for a reply
        // (the fd then stays quiet): take one first so an infinite poll never sleeps on it.
        let mut first_ev = match conn.poll_for_event() {
            Ok(ev) => ev,
            Err(e) => {
                // The X server went away: quit instead of spinning on a dead socket.
                eprintln!("{APP}: X11 connection lost: {e}");
                break;
            }
        };

        // Wait on X11 fd + signal pipe + wake pipe + IPC listener/client fds. Idle = no timeout.
        let mut pfds = Vec::with_capacity(7);
        pfds.push(libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let sig_idx = if sig_fds[0] >= 0 {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: sig_fds[0],
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        if let Some(ref fd) = wake_rd {
            pfds.push(libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let timeout = if first_ev.is_some() {
            0
        } else {
            loop_timeout_ms(
                st.busy,
                opts.shot_path.is_some() && !shot_saved,
                wake_rd.is_some(),
            )
        };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout);
        }
        if first_ev.is_none() && (pfds[0].revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
            eprintln!("{APP}: X11 connection closed");
            break;
        }
        if let Some(ref fd) = wake_rd {
            // Drain the wakeup bytes; the messages themselves are read from `rx` at the top.
            let mut buf = [0u8; 64];
            while unsafe {
                libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            } > 0
            {}
        }
        if let Some(idx) = sig_idx {
            if (pfds[idx].revents & libc::POLLIN) != 0 {
                let mut buf = [0u8; 32];
                unsafe {
                    libc::read(sig_fds[0], buf.as_mut_ptr() as *mut libc::c_void, buf.len());
                }
                st.busy = false;
                st.should_quit = true;
                break;
            }
        }

        // Process X11 events (coalescing MotionNotify to eliminate uncomposited flicker)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Some(ev) = first_ev
            .take()
            .or_else(|| conn.poll_for_event().ok().flatten())
        {
            match ev {
                Event::Expose(e) => {
                    if e.count == 0 {
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                    }
                }
                Event::ConfigureNotify(e) => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) => {
                    last_motion = Some((e.event_x as i32, e.event_y as i32));
                    st.pointer = last_motion;
                }
                Event::MappingNotify(_)
                | Event::XkbNewKeyboardNotify(_)
                | Event::XkbMapNotify(_) => {
                    // Keyboard layouts changed (e.g. a layout added in the session): reload the tables.
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    typed_keys = TypedKeys::from_connection(&conn);
                }
                Event::LeaveNotify(_) => {
                    st.pointer = None;
                    if st.hovered.is_some() {
                        st.hovered = None;
                        cursors.set(&conn, win, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::ButtonRelease(e) if e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    st.pointer = Some((mx, my));
                    if st.dragging_sb.take().is_some() {
                        st.pressed = None;
                        dirty = true;
                    } else if let Some(act) = release_target(&mut st, mx, my) {
                        let now = Instant::now();
                        let dbl = st.last_click_action.as_ref() == Some(&act)
                            && now.duration_since(st.last_click_time)
                                < Duration::from_millis(400);
                        st.last_click_action = Some(act.clone());
                        st.last_click_time = now;
                        handle_action(
                            &mut st,
                            act,
                            dbl,
                            &tx,
                            &conn,
                            screen_num,
                            win,
                            &mut text,
                            &mut surf,
                            gc,
                            depth,
                        );
                        dirty = true;
                    }
                }
                Event::ButtonPress(e) => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    st.pointer = Some((mx, my));
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        let step_px = ((48.0 * scale).round() as i32).max(24);
                        let delta = if dir > 0 { -step_px } else { step_px };
                        if let Some(ref mut m) = st.modal {
                            let ns = (m.scroll_y + delta).clamp(0, m.max_scroll);
                            if ns != m.scroll_y {
                                m.scroll_y = ns;
                                dirty = true;
                            }
                        } else if st.step == 1
                            && st.kb_list_rect.contains(mx, my)
                            && st.kb_list_max_scroll > 0
                        {
                            let ns = (st.kb_list_scroll + delta).clamp(0, st.kb_list_max_scroll);
                            if ns != st.kb_list_scroll {
                                st.kb_list_scroll = ns;
                                dirty = true;
                            }
                        } else if st.body_max_scroll[st.step] > 0 {
                            let max_sc = st.body_max_scroll[st.step];
                            let ns = (st.body_scroll[st.step] + delta).clamp(0, max_sc);
                            if ns != st.body_scroll[st.step] {
                                st.body_scroll[st.step] = ns;
                                dirty = true;
                            }
                        }
                    } else if e.detail == 1 {
                        if try_press_scrollbar(&mut st, mx, my) {
                            st.kb_combo_open = false;
                            dirty = true;
                        } else if let Some((act, _)) = hit_test(&st, mx, my) {
                            // Acts on the release over the same control (see ButtonRelease).
                            st.pressed = Some(act);
                        } else {
                            st.pressed = None;
                            st.kb_combo_open = false;
                            st.focus = FocusField::None;
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(e) => {
                    let state = u16::from(e.state);
                    let shift = (state & 1) != 0;
                    let ks = phys_keys.shifted_keysym(e.detail, shift);
                    // The character this key types in the active layout (US, Ukrainian, ...);
                    // none while Ctrl / Alt / Super is held (shortcuts, layout switch keys).
                    let typed = if state & (MOD_CONTROL | MOD_ALT | MOD_SUPER) == 0 {
                        typed_keys.decode(e.detail, state)
                    } else {
                        None
                    };
                    if st.modal.is_some() {
                        match ks {
                            XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE => {
                                st.modal = None;
                                dirty = true;
                            }
                            XK_UP | XK_PAGE_UP => {
                                if let Some(ref mut m) = st.modal {
                                    let step_px = if ks == XK_PAGE_UP { 160.0 } else { 32.0 };
                                    m.scroll_y = (m.scroll_y - (step_px * scale).round() as i32).max(0);
                                    dirty = true;
                                }
                            }
                            XK_DOWN | XK_PAGE_DOWN => {
                                if let Some(ref mut m) = st.modal {
                                    let step_px = if ks == XK_PAGE_DOWN { 160.0 } else { 32.0 };
                                    m.scroll_y =
                                        (m.scroll_y + (step_px * scale).round() as i32).min(m.max_scroll);
                                    dirty = true;
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    // Esc NEVER closes Welcome (1:1 parity with Python keyPressEvent): it closes the
                    // dropdown, else leaves the text field (so Enter goes to Next again).
                    if ks == XK_ESCAPE {
                        if st.kb_combo_open {
                            st.kb_combo_open = false;
                            dirty = true;
                        } else if st.focus != FocusField::None {
                            st.focus = FocusField::None;
                            dirty = true;
                        }
                        continue;
                    }
                    // Tab / Shift+Tab move through the page's text fields and out of them.
                    if ks == XK_TAB || ks == XK_ISO_LEFT_TAB {
                        if !st.busy {
                            st.kb_combo_open = false;
                            st.focus = next_focus(&st, shift || ks == XK_ISO_LEFT_TAB);
                            dirty = true;
                        }
                        continue;
                    }
                    match st.focus {
                        FocusField::NetPass => match ks {
                            XK_BACKSPACE => {
                                st.net_pass.pop();
                                dirty = true;
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                trigger_net_connect(&mut st, &tx);
                                dirty = true;
                            }
                            _ => {
                                if let Some(ch) = typed {
                                    st.net_pass.push(ch);
                                    dirty = true;
                                }
                            }
                        },
                        FocusField::KbSearch => match ks {
                            XK_BACKSPACE => {
                                st.kb_search.pop();
                                st.rebuild_kb_filter();
                                dirty = true;
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                add_selected_kb_layout(&mut st);
                                dirty = true;
                            }
                            XK_DOWN => {
                                if !st.kb_filtered.is_empty() {
                                    let next = st
                                        .kb_selected_row
                                        .map(|i| (i + 1).min(st.kb_filtered.len() - 1))
                                        .unwrap_or(0);
                                    st.kb_selected_row = Some(next);
                                    dirty = true;
                                }
                            }
                            XK_UP => {
                                if let Some(i) = st.kb_selected_row {
                                    st.kb_selected_row = Some(i.saturating_sub(1));
                                    dirty = true;
                                }
                            }
                            _ => {
                                if let Some(ch) = typed {
                                    st.kb_search.push(ch);
                                    st.rebuild_kb_filter();
                                    dirty = true;
                                }
                            }
                        },
                        FocusField::KbTest => match ks {
                            XK_BACKSPACE => {
                                st.kb_test_text.pop();
                                dirty = true;
                            }
                            _ => {
                                if let Some(ch) = typed {
                                    st.kb_test_text.push(ch);
                                    dirty = true;
                                }
                            }
                        },
                        FocusField::None => match ks {
                            XK_RETURN | XK_KP_ENTER => {
                                handle_action(
                                    &mut st,
                                    HitAction::Next,
                                    false,
                                    &tx,
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text,
                                    &mut surf,
                                    gc,
                                    depth,
                                );
                                dirty = true;
                            }
                            _ => {}
                        },
                    }
                }
                Event::ClientMessage(e) => {
                    if e.type_ == wm_protocols
                        && e.data.as_data32().first().copied() == Some(wm_delete)
                        && !st.busy
                    {
                        st.should_quit = true;
                    }
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = last_motion {
            if st.dragging_sb.is_some() {
                cursors.set(&conn, win, CursorKind::Pointer);
                if apply_scrollbar_drag(&mut st, my) {
                    dirty = true;
                }
            } else {
                let hit = hit_test(&st, mx, my);
                let new_hov = hit.as_ref().map(|(a, _)| a.clone());
                let new_cur = hit.map(|(_, c)| c).unwrap_or(CursorKind::Arrow);
                cursors.set(&conn, win, new_cur);
                if new_hov != st.hovered {
                    st.hovered = new_hov;
                    dirty = true;
                }
            }
        }
    }

    // Persist standalone outer window geometry cleanly on exit
    if opts.standalone {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    if sig_fds[0] >= 0 {
        // Unhook the handler's fd first so a late signal never writes into a reused fd number.
        SIGNAL_PIPE_WR.store(-1, Ordering::Relaxed);
        unsafe {
            libc::close(sig_fds[0]);
            libc::close(sig_fds[1]);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_wizard(step: usize) -> WizardState {
        WizardState::new(
            &UiOptions {
                first_sign_in: false,
                standalone: true,
                initial_step: Some(step),
                theme_override: Some(false),
                scale_override: Some(1.0),
                shot_path: None,
            },
            1.0,
        )
    }

    #[test]
    fn test_body_scrollbar_drag_and_track_click() {
        let mut st = dummy_wizard(2); // Look & Style step
        st.body_max_scroll[2] = 600;
        let sb = VScrollbar::compute(880, 120, 12, 400, 400, 1000, 0, 24, 14).unwrap();
        st.body_scrollbar = Some(sb);
        assert!(sb.hit_w >= 14);

        // Press on thumb (within generous hit strip) begins drag without jumping
        assert!(try_press_scrollbar(&mut st, sb.hit_x + 1, sb.thumb_y + 15));
        assert_eq!(st.body_scroll[2], 0);
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::Body(15))));

        // Dragging down scrolls smoothly to bottom
        assert!(apply_scrollbar_drag(&mut st, 520));
        assert_eq!(st.body_scroll[2], 600);

        // Release stops drag
        st.dragging_sb = None;
        assert!(!apply_scrollbar_drag(&mut st, 150));

        // Reset to top and click on track below thumb -> immediate jump + drag
        st.body_scroll[2] = 0;
        st.body_scrollbar = Some(sb);
        assert!(try_press_scrollbar(&mut st, 886, 460));
        assert!(st.body_scroll[2] > 300);
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::Body(_))));
    }

    fn hit(x: i32, y: i32, w: i32, h: i32, action: HitAction, enabled: bool) -> HitRegion {
        HitRegion {
            rect: Rect::new(x, y, w, h),
            action,
            cursor: CursorKind::Pointer,
            enabled,
        }
    }

    #[test]
    fn test_disabled_controls_answer_nothing_but_cover_what_is_under_them() {
        let mut st = dummy_wizard(0);
        st.hits = vec![
            hit(0, 0, 200, 100, HitAction::NetConnect, true),
            // Greyed-out password field lying over the Connect area
            hit(0, 0, 200, 40, HitAction::NetPassInput, false),
        ];
        assert_eq!(hit_test(&st, 10, 10), None, "a disabled field must not take focus");
        assert_eq!(
            hit_test(&st, 10, 60).map(|(a, _)| a),
            Some(HitAction::NetConnect)
        );
    }

    #[test]
    fn test_hover_follows_controls_that_moved_under_a_still_pointer() {
        let mut st = dummy_wizard(2);
        st.hits = vec![hit(100, 100, 50, 50, HitAction::LookAccent("#b146c2".into()), true)];
        st.pointer = Some((120, 120));
        st.hovered = None;
        assert_eq!(refresh_hover(&mut st), Some(CursorKind::Pointer));
        assert_eq!(st.hovered, Some(HitAction::LookAccent("#b146c2".into())));

        // Wheel scroll: the swatch moved away, the pointer did not -> hover is dropped
        st.hits = vec![hit(100, 400, 50, 50, HitAction::LookAccent("#b146c2".into()), true)];
        assert_eq!(refresh_hover(&mut st), Some(CursorKind::Arrow));
        assert_eq!(st.hovered, None);
        assert_eq!(refresh_hover(&mut st), None, "no change -> no extra repaint");

        // Pointer left the window: nothing is hovered
        st.hovered = Some(HitAction::Next);
        st.pointer = None;
        assert_eq!(refresh_hover(&mut st), Some(CursorKind::Arrow));
        assert_eq!(st.hovered, None);

        // While a scrollbar is dragged the hover is left alone
        st.hovered = Some(HitAction::BodyScrollbar);
        st.dragging_sb = Some(ScrollDrag::Body(3));
        assert_eq!(refresh_hover(&mut st), None);
        assert_eq!(st.hovered, Some(HitAction::BodyScrollbar));
    }

    #[test]
    fn test_click_acts_on_release_over_the_same_control_only() {
        let mut st = dummy_wizard(1);
        st.hits = vec![
            hit(0, 0, 100, 40, HitAction::Next, true),
            hit(200, 0, 100, 40, HitAction::Back, true),
        ];
        st.pressed = Some(HitAction::Next);
        assert_eq!(release_target(&mut st, 50, 20), Some(HitAction::Next));
        assert_eq!(st.pressed, None, "the press is used up by its release");

        // Pressed Next, dragged onto Back before letting go: nothing happens
        st.pressed = Some(HitAction::Next);
        assert_eq!(release_target(&mut st, 250, 20), None);
        // ... or onto empty space
        st.pressed = Some(HitAction::Next);
        assert_eq!(release_target(&mut st, 150, 300), None);
        // A release with no press (e.g. after a scrollbar drag) does nothing
        assert_eq!(release_target(&mut st, 50, 20), None);
    }

    #[test]
    fn test_tab_moves_through_text_fields_and_out_again() {
        let mut st = dummy_wizard(1);
        st.step = 1;
        st.focus = FocusField::None;
        st.focus = next_focus(&st, false);
        assert_eq!(st.focus, FocusField::KbSearch);
        st.focus = next_focus(&st, false);
        assert_eq!(st.focus, FocusField::KbTest);
        st.focus = next_focus(&st, false);
        assert_eq!(st.focus, FocusField::None, "Tab leaves the test field (Enter = Next again)");
        st.focus = next_focus(&st, true);
        assert_eq!(st.focus, FocusField::KbTest, "Shift+Tab goes backwards");

        // Internet page: only a secured, not connected network has a password field
        st.step = 0;
        st.focus = FocusField::None;
        st.net_state = Some(NetworkState {
            available: true,
            online: Some(false),
            state: "disconnected".into(),
            connectivity: "none".into(),
            wifi_available: true,
            wifi_enabled: true,
            networks: vec![
                network::WifiNetwork {
                    in_use: false,
                    ssid: "Home".into(),
                    signal: 90,
                    security: "WPA2".into(),
                },
                network::WifiNetwork {
                    in_use: false,
                    ssid: "Cafe".into(),
                    signal: 60,
                    security: "".into(),
                },
            ],
            network_app: false,
            error: None,
        });
        st.net_selected_idx = Some(0);
        assert_eq!(next_focus(&st, false), FocusField::NetPass);
        st.net_selected_idx = Some(1);
        assert_eq!(next_focus(&st, false), FocusField::None);

        // Pages without text fields keep the focus out of them
        st.step = 2;
        st.focus = FocusField::None;
        assert_eq!(next_focus(&st, false), FocusField::None);
    }

    #[test]
    fn test_wifi_password_is_not_carried_to_another_network() {
        let mut st = dummy_wizard(0);
        st.net_selected_idx = Some(0);
        st.net_pass = "home-secret".into();
        st.focus = FocusField::NetPass;
        select_net_row(&mut st, 0);
        assert_eq!(st.net_pass, "home-secret", "same network keeps what was typed");
        select_net_row(&mut st, 2);
        assert_eq!(st.net_selected_idx, Some(2));
        assert!(st.net_pass.is_empty(), "the password must never go to another network");
        assert_eq!(st.focus, FocusField::None);
    }

    #[test]
    fn test_keysyms_type_ukrainian_latin1_and_keypad() {
        assert_eq!(keysym_to_char(0x61), Some('a'));
        assert_eq!(keysym_to_char(0xe9), Some('é'));
        assert_eq!(keysym_to_char(0x06c1), Some('а'));
        assert_eq!(keysym_to_char(0x06e1), Some('А'));
        assert_eq!(keysym_to_char(0x06d7), Some('в'));
        assert_eq!(keysym_to_char(0x06a4), Some('є'));
        assert_eq!(keysym_to_char(0x06b4), Some('Є'));
        assert_eq!(keysym_to_char(0x06a6), Some('і'));
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06ad), Some('ґ'));
        assert_eq!(keysym_to_char(0x06b0), Some('№'));
        assert_eq!(keysym_to_char(0x0100_02bc), Some('\u{2bc}'));
        assert_eq!(keysym_to_char(0xffb5), Some('5'));
        assert_eq!(keysym_to_char(0xff0d), None, "Return types nothing");
        assert_eq!(keysym_to_char(0xff08), None, "BackSpace types nothing");
        // Only the Ukrainian alphabet is mapped from the legacy Cyrillic block
        for ks in 0x06c0u32..=0x06ff {
            if let Some(c) = keysym_to_char(ks) {
                let lower = c.to_lowercase().next().unwrap();
                assert!(
                    "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя".contains(lower),
                    "{ks:#x} -> {c} is not a Ukrainian letter"
                );
            }
        }
    }

    #[test]
    fn test_typed_keys_follow_the_active_layout_group() {
        // keycode 40: d D Cyrillic_ve Cyrillic_VE ; keycode 41: f F (no second group)
        let tk = TypedKeys {
            min_kc: 40,
            per: 4,
            syms: vec![0x64, 0x44, 0x06d7, 0x06f7, 0x66, 0x46, 0, 0],
        };
        let g1: u16 = 1 << 13;
        assert_eq!(tk.decode(40, 0), Some('d'));
        assert_eq!(tk.decode(40, 1), Some('D'));
        assert_eq!(tk.decode(40, g1), Some('в'), "second layout (Ukrainian) types Cyrillic");
        assert_eq!(tk.decode(40, g1 | 1), Some('В'));
        assert_eq!(tk.decode(40, g1 | 2), Some('В'), "Caps Lock");
        assert_eq!(tk.decode(40, g1 | 2 | 1), Some('в'), "Shift + Caps Lock");
        assert_eq!(tk.decode(41, g1), Some('f'), "empty group falls back to the first one");
        assert_eq!(tk.decode(39, 0), None, "below the keymap");
        assert_eq!(tk.decode(60, 0), None, "past the keymap");
    }

    #[test]
    fn test_done_page_tool_note_is_scrolled_into_view() {
        let mut st = dummy_wizard(IDX_DONE);
        assert!(!st.reveal_body_end);
        note_tool_result(&mut st, "Audio Center", json!({ "ok": false, "error": "not installed" }));
        assert!(st.reveal_body_end);
        assert_eq!(
            st.done_tool_note,
            Some(("not installed".to_string(), "warn".to_string()))
        );
        note_tool_result(&mut st, "Audio Center", json!({ "ok": true }));
        assert_eq!(
            st.done_tool_note,
            Some(("Audio Center is open.".to_string(), "good".to_string()))
        );
    }

    #[test]
    fn test_flagship_tool_texts_carry_no_third_party_brand() {
        for t in FLAGSHIP_TOOLS {
            for txt in [t.title, t.badge, t.desc] {
                assert!(!txt.to_ascii_lowercase().contains("google"), "{txt}");
            }
        }
    }

    #[test]
    fn test_kblist_and_modal_scrollbar_drag() {
        let mut st = dummy_wizard(1);
        st.kb_list_max_scroll = 320;
        let kb_sb = VScrollbar::compute(640, 220, 12, 94, 102, 422, 0, 18, 14).unwrap();
        st.kb_list_scrollbar = Some(kb_sb);

        assert!(try_press_scrollbar(&mut st, kb_sb.hit_x + 2, 300));
        assert!(st.kb_list_scroll > 150);
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::KbList(_))));
        assert!(apply_scrollbar_drag(&mut st, 220));
        assert_eq!(st.kb_list_scroll, 0);

        // When modal is open, modal scrollbar captures presses instead of body/kblist
        st.dragging_sb = None;
        st.modal = Some(ModalViewer {
            title: "Plan".into(),
            lines: vec![],
            scroll_y: 0,
            max_scroll: 500,
        });
        let m_sb = VScrollbar::compute(700, 160, 13, 300, 300, 800, 0, 24, 14).unwrap();
        st.modal_scrollbar = Some(m_sb);
        assert!(try_press_scrollbar(&mut st, m_sb.hit_x + 1, 420));
        assert!(st.modal.as_ref().unwrap().scroll_y > 250);
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::Modal(_))));
    }

    #[test]
    fn test_idle_loop_blocks_without_timeout() {
        // Idle: block forever (0 wakeups / 0.00 % CPU).
        assert_eq!(loop_timeout_ms(false, false, true), -1);
        // Progress animation, a pending --shot deadline, or no wake pipe: keep the tick.
        assert_eq!(loop_timeout_ms(true, false, true), 20);
        assert_eq!(loop_timeout_ms(false, true, true), 20);
        assert_eq!(loop_timeout_ms(false, false, false), 20);
    }

    #[test]
    fn test_background_send_wakes_a_blocked_poll() {
        let (rd, wr) = wake_pipe().expect("pipe");
        let (raw_tx, rx) = mpsc::channel();
        let tx = BgTx {
            tx: raw_tx,
            wake: Some(std::sync::Arc::new(wr)),
        };
        let worker = tx.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let _ = worker.send(BgMsg::WorkNote("done".into()));
        });
        let mut pfd = libc::pollfd {
            fd: rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Generous upper bound; the wake must arrive long before it.
        let n = unsafe { libc::poll(&mut pfd, 1, 5000) };
        assert_eq!(n, 1);
        assert!(pfd.revents & libc::POLLIN != 0);
        assert!(matches!(rx.try_recv(), Ok(BgMsg::WorkNote(ref s)) if s == "done"));
        h.join().unwrap();

        // Many sends with nobody draining: the non-blocking pipe fills up but send never blocks.
        for _ in 0..100_000 {
            let _ = tx.send(BgMsg::WorkNote(String::new()));
        }
        drop(rx);
        assert!(tx.send(BgMsg::WorkNote(String::new())).is_err());
    }
}
