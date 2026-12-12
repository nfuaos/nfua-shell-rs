//! 1:1 native X11 MIT-SHM UI for "Select which icons appear on the taskbar"
//! (`nfua-tray-rs`), matching `nfua-tray/app.py`.

use crate::icons::{
    self, blit_icon_scaled, draw_chevron_down, fill_circle_aa, fill_round_rect_aa,
    resolve_item_icon, stroke_round_rect_aa,
};
use crate::theme::{TrayPalette, THEME_TARGET};
use crate::traycore::{
    self, apply_optimistic, choice_of, collect, load_config, record_sni, reload_xfce_panel,
    save_config, set_choice, tray_write, BackendKind, Choice, Loader, LoaderEvent, SniProps,
    TrayConfig, TrayItem, TrayState, TrayWriteReq,
};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::shm_surface::{
    self, create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END,
    XK_ESCAPE, XK_HOME, XK_RETURN, XK_SPACE, XK_UP,
};
use nfua_common_rs::scrollbar;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::x11::{self, KeyboardGrabGuard, PointerGrabGuard, Rect};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;

pub const DEFAULT_LOGICAL_W: i32 = 720;
pub const DEFAULT_LOGICAL_H: i32 = 860;
const MIN_LOGICAL_W: u32 = 320;
const MIN_LOGICAL_H: u32 = 240;

const PAD_L: i32 = 32;
const PAD_T: i32 = 24;
const PAD_R: i32 = 32;
const PAD_B: i32 = 32;
const VSPACE: i32 = 8;
const SECTION_SPACER: i32 = 12;
const SCROLLBAR_W: i32 = 17;

const TITLE_H: i32 = 40;
const NOTE_H: i32 = 20;
const TOGGLE_H: i32 = 64;
const HEAD_H: i32 = 34;
const SUB_H: i32 = 20;
const STRIP_CELL: i32 = 36;
const ITEM_ROW_H: i32 = 56;
const COMBO_W: i32 = 250;
const POPUP_ROW_H: i32 = 36;

const F_TITLE: f32 = 22.0;
const F_HEAD: f32 = 15.0;
const F_TEXT: f32 = 12.0;
const F_SMALL: f32 = 11.0;

pub const APP_CHOICES: &[(Choice, &str)] = &[
    (Choice::Show, "Show on the taskbar"),
    (Choice::Notify, "Show in the overflow ^"),
];
pub const TASKBAR_SYS_CHOICES: &[(Choice, &str)] = &[(Choice::Show, "On"), (Choice::Off, "Off")];
pub const XFCE_SYS_CHOICES: &[(Choice, &str)] = &[
    (Choice::Show, "On (the taskbar reloads)"),
    (Choice::Off, "Off (the taskbar reloads)"),
];

/// Logical rectangle helper.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl LRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Fit default `(w, h)` logical px into `share` (0.9) of screen workarea (`app.py:fit_size`).
pub fn fit_size(w: i32, h: i32, area_w: i32, area_h: i32, share: f32) -> (i32, i32) {
    let fw = w.min(((area_w as f32) * share) as i32).max(320);
    let fh = h.min(((area_h as f32) * share) as i32).max(240);
    (fw, fh)
}

/// Compute top-left `(x, y)` of a dropdown popup of `(pw, ph)` anchored to `field`,
/// opening below when room permits, above otherwise, always clamped inside `area` (`app.py:popup_spot`).
pub fn popup_spot(field: LRect, pop_w: i32, pop_h: i32, area: LRect) -> (i32, i32) {
    let max_x = area.right() - pop_w;
    let x = field.x.min(max_x).max(area.x);
    let y = if field.bottom() + pop_h <= area.bottom() {
        field.bottom()
    } else if field.y - pop_h >= area.y {
        field.y - pop_h
    } else {
        (area.bottom() - pop_h).max(area.y)
    };
    (x, y)
}

/// Pure layout computation in logical pixels (identical geometry to `app.py`'s Qt layout).
#[derive(Debug, Clone)]
pub struct Layout {
    pub viewport_w: i32,
    pub viewport_h: i32,
    pub content_w: i32,
    pub content_h: i32,
    pub scrollbar_visible: bool,
    pub title_y: i32,
    pub note_y: Option<i32>,
    pub toggle_y: i32,
    pub drag_head_y: i32,
    pub strips_y: i32,
    pub strips_per_row: usize,
    pub tb_box: LRect,
    pub ov_box: LRect,
    pub app_head_y: i32,
    pub app_sub_y: i32,
    pub app_list_y: i32,
    pub app_list_h: i32,
    pub sys_head_y: i32,
    pub sys_list_y: i32,
}

impl Layout {
    pub fn compute(
        viewport_w: i32,
        viewport_h: i32,
        has_note: bool,
        strip_bar_count: usize,
        strip_ov_count: usize,
        app_count: usize,
        sys_count: usize,
    ) -> Self {
        // Two-pass layout: compute without scrollbar first, then with scrollbar if content overflows.
        let first = Self::compute_for_width(
            viewport_w,
            viewport_h,
            false,
            has_note,
            strip_bar_count,
            strip_ov_count,
            app_count,
            sys_count,
        );
        if first.content_h > viewport_h {
            Self::compute_for_width(
                viewport_w,
                viewport_h,
                true,
                has_note,
                strip_bar_count,
                strip_ov_count,
                app_count,
                sys_count,
            )
        } else {
            first
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_for_width(
        viewport_w: i32,
        viewport_h: i32,
        sb: bool,
        has_note: bool,
        strip_bar_count: usize,
        strip_ov_count: usize,
        app_count: usize,
        sys_count: usize,
    ) -> Self {
        let body_w = (viewport_w - if sb { SCROLLBAR_W } else { 0 }).max(120);
        let content_w = (body_w - PAD_L - PAD_R).max(120);

        let mut y = PAD_T;
        let title_y = y;
        y += TITLE_H + VSPACE;

        let note_y = if has_note {
            let ny = y;
            y += NOTE_H + VSPACE;
            Some(ny)
        } else {
            None
        };

        let toggle_y = y;
        y += TOGGLE_H + VSPACE;

        let drag_head_y = y;
        y += HEAD_H + VSPACE;

        let strips_y = y;
        let half = (content_w - 16) / 2;
        let per_row = (((half - 12) / STRIP_CELL).max(1)) as usize;
        let n_max = strip_bar_count.max(strip_ov_count).max(1);
        let rows = n_max.div_ceil(per_row) as i32;
        let box_h = 12 + rows * STRIP_CELL;
        let strips_h = 24 + box_h + 4;
        let tb_box = LRect::new(PAD_L, strips_y + 24, half, box_h);
        let ov_box = LRect::new(PAD_L + half + 16, strips_y + 24, content_w - half - 16, box_h);
        y += strips_h + VSPACE + SECTION_SPACER;

        let app_head_y = y;
        y += HEAD_H + VSPACE;
        let app_sub_y = y;
        y += SUB_H + VSPACE;
        let app_list_y = y;
        let app_list_h = (app_count.max(1) as i32) * ITEM_ROW_H;
        y += app_list_h + VSPACE + SECTION_SPACER;

        let sys_head_y = y;
        y += HEAD_H + VSPACE;
        let sys_list_y = y;
        let sys_list_h = (sys_count.max(1) as i32) * ITEM_ROW_H;
        y += sys_list_h + PAD_B;

        Self {
            viewport_w,
            viewport_h,
            content_w,
            content_h: y,
            scrollbar_visible: sb,
            title_y,
            note_y,
            toggle_y,
            drag_head_y,
            strips_y,
            strips_per_row: per_row,
            tb_box,
            ov_box,
            app_head_y,
            app_sub_y,
            app_list_y,
            app_list_h,
            sys_head_y,
            sys_list_y,
        }
    }

    pub fn max_scroll(&self) -> i32 {
        (self.content_h - self.viewport_h).max(0)
    }

    pub fn combo_rect(&self, list_y: i32, idx: usize) -> LRect {
        let row_y = list_y + (idx as i32) * ITEM_ROW_H;
        LRect::new(
            PAD_L + self.content_w - COMBO_W,
            row_y + 10,
            COMBO_W,
            ITEM_ROW_H - 20,
        )
    }

    pub fn scrollbar_track(&self) -> LRect {
        LRect::new(self.viewport_w - SCROLLBAR_W, 0, SCROLLBAR_W, self.viewport_h)
    }

    pub fn scrollbar_thumb(&self, scroll_y: i32) -> LRect {
        let track = self.scrollbar_track();
        let max_s = self.max_scroll();
        if max_s <= 0 || self.content_h <= 0 {
            return LRect::new(track.x + 1, 0, track.w - 2, track.h);
        }
        let thumb_h = ((self.viewport_h as f32 / self.content_h as f32) * self.viewport_h as f32)
            .round() as i32;
        // `clamp(24, vh)` panicked when a WM ignored the min-size hint and shrank the window
        // below 24 logical px while the content still scrolled.
        let thumb_h = scrollbar::clamp_len(thumb_h, 24, self.viewport_h);
        let travel = (self.viewport_h - thumb_h).max(1);
        let ty = ((scroll_y as f32 / max_s as f32) * travel as f32).round() as i32;
        LRect::new(track.x + 1, ty.clamp(0, travel), track.w - 2, thumb_h)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverTarget {
    None,
    Toggle,
    StripItem(usize),
    AppCombo(usize),
    SysCombo(usize),
    ScrollThumb,
}

#[derive(Debug, Clone)]
struct DragState {
    item_id: String,
    press_lx: i32,
    press_ly: i32,
    cur_lx: i32,
    cur_ly: i32,
    active: bool,
}

#[derive(Debug, Clone, Copy)]
struct ScrollDrag {
    grab_offset_ly: i32,
}

/// Interactive options for `run_window`.
#[derive(Debug, Clone, Default)]
pub struct RunOpts {
    /// Load stand-in demo data instead of querying D-Bus (for offline/proof screenshots).
    pub demo: bool,
    /// Save a PNG proof of the rendered window immediately after initial layout and exit.
    pub shot_path: Option<String>,
    /// Override initial theme mode (e.g. from `--theme dark|light`).
    pub force_mode: Option<ThemeMode>,
}

/// Deterministic stand-in data matching our Python reference screenshot (`shot_py_dark.png`).
pub fn demo_state() -> (TrayState, Vec<TrayItem>, Vec<TrayItem>) {
    let st = TrayState {
        backend: BackendKind::Taskbar,
        live: true,
        known: vec!["alpha".into(), "gamma".into(), "beta".into()],
        shown: vec!["alpha".into(), "gamma".into()],
        hidden: vec!["beta".into()],
        extra: vec![
            "bar:network".into(),
            "bar:volume".into(),
            "bar:layout".into(),
            "bar:clock".into(),
            "bar:actioncenter".into(),
        ],
        running: vec!["alpha".into(), "gamma".into()],
        xembed: HashMap::new(),
        hide_new: true,
        items: vec![
            "start".into(),
            "tasks".into(),
            "tray".into(),
            "network".into(),
            "volume".into(),
            "layout".into(),
            "clock".into(),
            "actioncenter".into(),
            "peek".into(),
        ],
        available: traycore::TASKBAR_ORDER
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        xfce_tray_id: None,
        xfce_panel_key: None,
        xfce_plugin_ids: Vec::new(),
        xfce_plugins: HashMap::new(),
    };
    let apps = vec![
        TrayItem {
            id: "alpha".into(),
            title: "Alpha Terminal".into(),
            sub: "alpha.desktop".into(),
            icon: None,
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: true,
            active: true,
            choice: Choice::Show,
            system: false,
            locked: false,
        },
        TrayItem {
            id: "gamma".into(),
            title: "Gamma Monitor".into(),
            sub: "gamma.desktop".into(),
            icon: None,
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: true,
            active: true,
            choice: Choice::Show,
            system: false,
            locked: false,
        },
        TrayItem {
            id: "beta".into(),
            title: "Beta Calculator".into(),
            sub: "beta.desktop".into(),
            icon: None,
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: false,
            active: true,
            choice: Choice::Notify,
            system: false,
            locked: false,
        },
    ];
    let sysi = vec![
        TrayItem {
            id: "bar:network".into(),
            title: "Network".into(),
            sub: String::new(),
            icon: Some("symbol.ethernet".into()),
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: true,
            active: true,
            choice: Choice::Show,
            system: true,
            locked: false,
        },
        TrayItem {
            id: "bar:volume".into(),
            title: "Volume".into(),
            sub: String::new(),
            icon: Some("symbol.volume-3".into()),
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: true,
            active: true,
            choice: Choice::Show,
            system: true,
            locked: false,
        },
        TrayItem {
            id: "bar:layout".into(),
            title: "Input indicator".into(),
            sub: String::new(),
            icon: Some("symbol.keyboard".into()),
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: true,
            active: true,
            choice: Choice::Show,
            system: true,
            locked: false,
        },
        TrayItem {
            id: "bar:clock".into(),
            title: "Clock (time and date)".into(),
            sub: String::new(),
            icon: Some("symbol.date-time".into()),
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: true,
            active: true,
            choice: Choice::Show,
            system: true,
            locked: false,
        },
        TrayItem {
            id: "bar:actioncenter".into(),
            title: "Action Center".into(),
            sub: String::new(),
            icon: Some("nfua:actioncenter".into()),
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: true,
            active: true,
            choice: Choice::Show,
            system: true,
            locked: false,
        },
        TrayItem {
            id: "bar:solarclock".into(),
            title: "Sunrise / sunset clock".into(),
            sub: String::new(),
            icon: Some("symbol.brightness".into()),
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: false,
            active: true,
            choice: Choice::Off,
            system: true,
            locked: false,
        },
    ];
    (st, apps, sysi)
}

/// Core UI state separated from the X11 event loop so it is cleanly testable and reusable.
pub struct TrayApp {
    pub state: Option<TrayState>,
    pub live: HashMap<String, SniProps>,
    pub entry_id: HashMap<String, String>,
    pub cfg: TrayConfig,
    pub apps: Vec<TrayItem>,
    pub sysi: Vec<TrayItem>,
    pub pix: HashMap<(String, bool), IconPixmap>,
    pub icon_loader: IconLoader,
    pub mode: ThemeMode,
    pub force_mode: Option<ThemeMode>,
    pub palette: TrayPalette,
    pub scale: f32,
    pub demo: bool,
    pub asked: bool,
    pub writing: usize,
    pub stale: bool,
    pub error_write: String,
    pub scroll_y: i32,
    pub win_w_px: u32,
    pub win_h_px: u32,
    hover: HoverTarget,
    drag: Option<DragState>,
    scroll_drag: Option<ScrollDrag>,
    loader: Option<Loader>,
}

impl TrayApp {
    pub fn new(scale: f32, demo: bool, force_mode: Option<ThemeMode>) -> Self {
        let mode = force_mode.unwrap_or_else(|| theme::current_theme().mode(THEME_TARGET));
        let palette = TrayPalette::for_mode(mode);
        let loader = if demo { None } else { Loader::new().ok() };
        let cfg = if demo {
            TrayConfig::default()
        } else {
            load_config()
        };

        let mut app = Self {
            state: None,
            live: HashMap::new(),
            entry_id: HashMap::new(),
            cfg,
            apps: Vec::new(),
            sysi: Vec::new(),
            pix: HashMap::new(),
            icon_loader: IconLoader::new(),
            mode,
            force_mode,
            palette,
            scale: scale.max(0.5),
            demo,
            asked: false,
            writing: 0,
            stale: false,
            error_write: String::new(),
            scroll_y: 0,
            win_w_px: (DEFAULT_LOGICAL_W as f32 * scale.max(0.5)).round() as u32,
            win_h_px: (DEFAULT_LOGICAL_H as f32 * scale.max(0.5)).round() as u32,
            hover: HoverTarget::None,
            drag: None,
            scroll_drag: None,
            loader,
        };
        if demo {
            let (st, apps, sysi) = demo_state();
            app.state = Some(st);
            app.apps = apps;
            app.sysi = sysi;
            app.asked = true;
            app.ensure_icons();
        } else {
            app.rebuild_lists();
            if let Some(ref l) = app.loader {
                l.refresh();
            }
        }
        app
    }

    pub fn set_mode(&mut self, mode: ThemeMode) -> bool {
        let eff = self.force_mode.unwrap_or(mode);
        if self.mode == eff {
            return false;
        }
        self.mode = eff;
        self.palette = TrayPalette::for_mode(eff);
        self.pix.clear();
        self.ensure_icons();
        true
    }

    pub fn note_text(&self) -> String {
        if !self.error_write.is_empty() {
            return self.error_write.clone();
        }
        if !self.demo && self.asked && !self.state.as_ref().map(|s| s.live).unwrap_or(false) {
            return i18n::tr("The panel isn't running: showing the saved settings, changes are off until it is back.")
                .to_string();
        }
        String::new()
    }

    pub fn strip_items(&self) -> Vec<&TrayItem> {
        self.apps
            .iter()
            .filter(|i| i.running || i.choice != Choice::Auto)
            .collect()
    }

    pub fn layout(&self) -> Layout {
        let vw = ((self.win_w_px as f32) / self.scale).round() as i32;
        let vh = ((self.win_h_px as f32) / self.scale).round() as i32;
        let strips = self.strip_items();
        let bar_cnt = strips.iter().filter(|i| i.on_bar()).count();
        let ov_cnt = strips.len() - bar_cnt;
        Layout::compute(
            vw,
            vh,
            !self.note_text().is_empty(),
            bar_cnt,
            ov_cnt,
            self.apps.len(),
            self.sysi.len(),
        )
    }

    pub fn clamp_scroll(&mut self) {
        let max_s = self.layout().max_scroll();
        self.scroll_y = self.scroll_y.clamp(0, max_s);
    }

    pub fn rebuild_lists(&mut self) {
        if self.demo {
            // Recompute choices from state on demo mutations
            if let Some(ref st) = self.state {
                for a in &mut self.apps {
                    a.choice = choice_of(Some(st), &a.id, false);
                }
                let pos: HashMap<&str, usize> = st
                    .known
                    .iter()
                    .enumerate()
                    .map(|(i, k)| (k.as_str(), i))
                    .collect();
                self.apps.sort_by(|a, b| {
                    let ka = (
                        !a.running && !pos.contains_key(a.id.as_str()),
                        pos.get(a.id.as_str()).copied().unwrap_or(usize::MAX),
                        a.title.to_lowercase(),
                    );
                    let kb = (
                        !b.running && !pos.contains_key(b.id.as_str()),
                        pos.get(b.id.as_str()).copied().unwrap_or(usize::MAX),
                        b.title.to_lowercase(),
                    );
                    ka.cmp(&kb)
                });
                for s in &mut self.sysi {
                    s.choice = choice_of(Some(st), &s.id, true);
                    s.running = s.choice == Choice::Show;
                }
                let order: HashMap<&str, usize> = traycore::TASKBAR_SYSTEM_ICONS
                    .iter()
                    .enumerate()
                    .map(|(i, (k, _, _))| (*k, i))
                    .collect();
                self.sysi.sort_by_key(|x| {
                    (
                        x.choice == Choice::Off,
                        order.get(x.id.as_str()).copied().unwrap_or(usize::MAX),
                    )
                });
            }
        } else {
            self.cfg = load_config();
            let (apps, sysi) = collect(self.state.as_ref(), &self.live, &self.cfg);
            self.apps = apps;
            self.sysi = sysi;
        }
        self.ensure_icons();
        self.clamp_scroll();
    }

    fn ensure_icons(&mut self) {
        let dev_px = (32.0 * self.scale).round().clamp(16.0, 128.0) as u32;
        let text_rgb = self.palette.text;
        for it in self.apps.iter().chain(self.sysi.iter()) {
            let key = (it.id.clone(), it.pixmap.is_some());
            if !self.pix.contains_key(&key) {
                let pm = resolve_item_icon(
                    &mut self.icon_loader,
                    &it.id,
                    it.system,
                    it.pixmap.as_ref(),
                    it.icon.as_deref(),
                    it.icon_path.as_deref(),
                    it.desktop_icon.as_deref(),
                    dev_px,
                    text_rgb,
                );
                self.pix.insert(key, pm);
            }
        }
    }

    fn item_pixmap(&self, it: &TrayItem) -> Option<&IconPixmap> {
        self.pix.get(&(it.id.clone(), it.pixmap.is_some()))
    }

    pub fn sys_choices(&self) -> &'static [(Choice, &'static str)] {
        match self.state.as_ref().map(|s| s.backend) {
            Some(BackendKind::Xfce) => XFCE_SYS_CHOICES,
            _ => TASKBAR_SYS_CHOICES,
        }
    }

    fn label_for(choices: &[(Choice, &str)], ch: Choice) -> String {
        if ch == Choice::Auto {
            return i18n::tr("Not set").to_string();
        }
        choices
            .iter()
            .find(|(k, _)| *k == ch)
            .map(|(_, t)| i18n::tr_dyn(t).into_owned())
            .unwrap_or_else(|| i18n::tr("Not set").to_string())
    }

    fn is_live(&self) -> bool {
        self.state.as_ref().map(|s| s.live).unwrap_or(false)
    }

    fn apply_change(&mut self, req: TrayWriteReq) {
        if req.is_empty() || !self.is_live() {
            self.rebuild_lists();
            return;
        }
        self.error_write.clear();
        let Some(mut st_copy) = self.state.clone() else {
            return;
        };
        let old_st = st_copy.clone();
        apply_optimistic(&mut st_copy, &req);
        self.state = Some(st_copy);

        if let Some(ref loader) = self.loader {
            self.writing += 1;
            let req_owned = req;
            loader.write(Box::new(move || {
                let needs_reload = tray_write(&old_st, &req_owned)?;
                if needs_reload {
                    reload_xfce_panel();
                }
                Ok(())
            }));
        }
        self.rebuild_lists();
    }

    pub fn on_toggle_hide_new(&mut self) {
        if !self.is_live() {
            return;
        }
        let next = !self.state.as_ref().map(|s| s.hide_new).unwrap_or(false);
        self.apply_change(TrayWriteReq {
            hide_new: Some(next),
            ..Default::default()
        });
    }

    pub fn on_choose(&mut self, id: &str, choice: Choice, system: bool) {
        let Some(ref st) = self.state else {
            return;
        };
        if !st.live {
            return;
        }
        let req = set_choice(st, id, choice, system);
        self.apply_change(req);
    }

    pub fn on_place(&mut self, id: &str, bar_order: Vec<String>) {
        let Some(ref st) = self.state else {
            return;
        };
        if !st.live {
            return;
        }
        let mut req = set_choice(st, id, Choice::Show, false);
        req.order = Some(bar_order);
        self.apply_change(req);
    }

    pub fn on_forget(&mut self, id: &str) {
        if self.demo {
            self.apps.retain(|a| a.id != id);
        } else {
            let mut cfg = load_config();
            cfg.apps.remove(id);
            let _ = save_config(&cfg);
        }
        if let Some(ref st) = self.state {
            if st.live {
                let mut req = TrayWriteReq::default();
                if st.shown.iter().any(|x| x == id) {
                    req.shown = Some(st.shown.iter().filter(|x| x.as_str() != id).cloned().collect());
                }
                if st.hidden.iter().any(|x| x == id) {
                    req.hidden = Some(st.hidden.iter().filter(|x| x.as_str() != id).cloned().collect());
                }
                if !req.is_empty() {
                    self.apply_change(req);
                    return;
                }
            }
        }
        self.rebuild_lists();
    }

    /// Process all pending events from the background D-Bus `Loader`. Returns `true` if UI changed.
    pub fn drain_loader(&mut self) -> bool {
        let mut changed = false;
        let mut events = Vec::new();
        if let Some(ref loader) = self.loader {
            loader.drain_wake();
            while let Some(ev) = loader.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            match ev {
                LoaderEvent::State(st) => {
                    if let Some(ref loader) = self.loader {
                        loader.clear_busy("state");
                    }
                    if self.stale || self.writing > 0 {
                        self.stale = false;
                        if self.writing == 0 {
                            if let Some(ref loader) = self.loader {
                                loader.refresh();
                            }
                        }
                        continue;
                    }
                    self.asked = true;
                    if st != self.state {
                        self.state = st;
                        self.rebuild_lists();
                        changed = true;
                    } else if !self.note_text().is_empty() {
                        changed = true;
                    }
                }
                LoaderEvent::Entries(entries) => {
                    if let Some(ref loader) = self.loader {
                        loader.clear_busy("entries");
                    }
                    let gone: Vec<String> = self
                        .entry_id
                        .keys()
                        .filter(|e| !entries.contains(e))
                        .cloned()
                        .collect();
                    for g in gone {
                        if let Some(sid) = self.entry_id.remove(&g) {
                            self.live.remove(&sid);
                            self.rebuild_lists();
                            changed = true;
                        }
                    }
                    if let Some(ref loader) = self.loader {
                        for e in entries {
                            loader.ask_item(e);
                        }
                    }
                }
                LoaderEvent::Item(entry, props_opt) => {
                    if let Some(ref loader) = self.loader {
                        loader.clear_busy(&entry);
                    }
                    let Some(props) = props_opt.filter(|p| !p.id.is_empty()) else {
                        continue;
                    };
                    let sid = props.id.clone();
                    let prev_fp = self.live.get(&sid).map(SniProps::visual_fingerprint);
                    let next_fp = props.visual_fingerprint();
                    self.entry_id.insert(entry, sid.clone());
                    self.live.insert(sid.clone(), props.clone());
                    if prev_fp.as_ref() != Some(&next_fp) {
                        let mut cfg = load_config();
                        record_sni(&mut cfg, &props);
                        let _ = save_config(&cfg);
                        self.pix.remove(&(sid, true));
                        self.rebuild_lists();
                        changed = true;
                    }
                }
                LoaderEvent::Wrote(err_opt) => {
                    if let Some(err) = err_opt {
                        self.error_write = err;
                    }
                    self.writing = self.writing.saturating_sub(1);
                    if let Some(ref loader) = self.loader {
                        self.stale = loader.is_busy("state");
                        loader.refresh();
                    }
                    self.rebuild_lists();
                    changed = true;
                }
            }
        }
        changed
    }

    // -----------------------------------------------------------------------
    // Strip cell geometry & drag-drop index helpers
    // -----------------------------------------------------------------------

    fn strip_cells(&self, lay: &Layout) -> Vec<(usize, LRect, bool)> {
        let strips = self.strip_items();
        let mut out = Vec::with_capacity(strips.len());
        let mut bar_n = 0usize;
        let mut ov_n = 0usize;
        for (idx, it) in strips.iter().enumerate() {
            if it.on_bar() {
                let r = (bar_n / lay.strips_per_row) as i32;
                let c = (bar_n % lay.strips_per_row) as i32;
                out.push((
                    idx,
                    LRect::new(
                        lay.tb_box.x + 6 + c * STRIP_CELL,
                        lay.tb_box.y + 6 + r * STRIP_CELL,
                        STRIP_CELL,
                        STRIP_CELL,
                    ),
                    true,
                ));
                bar_n += 1;
            } else {
                let r = (ov_n / lay.strips_per_row) as i32;
                let c = (ov_n % lay.strips_per_row) as i32;
                out.push((
                    idx,
                    LRect::new(
                        lay.ov_box.x + 6 + c * STRIP_CELL,
                        lay.ov_box.y + 6 + r * STRIP_CELL,
                        STRIP_CELL,
                        STRIP_CELL,
                    ),
                    false,
                ));
                ov_n += 1;
            }
        }
        out
    }

    fn drop_index_on_bar(&self, lay: &Layout, dragged_id: &str, lx: i32, ly: i32) -> usize {
        let strips = self.strip_items();
        let bar_cells: Vec<LRect> = self
            .strip_cells(lay)
            .into_iter()
            .filter(|(idx, _, is_bar)| *is_bar && strips[*idx].id != dragged_id)
            .map(|(_, rc, _)| rc)
            .collect();
        for (n, rc) in bar_cells.iter().enumerate() {
            let cx = rc.x + rc.w / 2;
            if ly < rc.y || (ly < rc.bottom() && lx < cx) {
                return n;
            }
        }
        bar_cells.len()
    }

    // -----------------------------------------------------------------------
    // Full-frame atomic MIT-SHM rendering (zero flicker!)
    // -----------------------------------------------------------------------

    pub fn render(&self, surf: &mut ShmSurface, text: &mut TextEngine) {
        let sc = self.scale;
        let s = |v: i32| ((v as f32) * sc).round() as i32;
        let p = self.palette;
        let lay = self.layout();
        let sy = self.scroll_y;
        let clip_y0 = 0i32;
        let clip_y1 = surf.height() as i32;
        let content_max_x = s(PAD_L + lay.content_w);

        surf.clear(p.bg);

        let draw_centered_text = |surf: &mut ShmSurface,
                                  text: &mut TextEngine,
                                  lx: i32,
                                  ly: i32,
                                  max_lw: i32,
                                  lh: i32,
                                  txt: &str,
                                  lpx: f32,
                                  role: FontRole,
                                  rgb: (u8, u8, u8)| {
            if txt.is_empty() || max_lw <= 0 {
                return;
            }
            let py = s(ly - sy);
            let ph = s(lh);
            if py + ph < clip_y0 || py > clip_y1 {
                return;
            }
            let (asc, desc, _) = text.line_metrics(lpx, sc, role);
            let baseline = py + (ph + asc - desc) / 2;
            let px = s(lx);
            let clip_x = (px + s(max_lw)).min(content_max_x);
            surf.draw_text(text, px, baseline, clip_x, txt, lpx, sc, role, rgb);
        };

        // 1. Window Title
        draw_centered_text(
            surf,
            text,
            PAD_L,
            lay.title_y,
            lay.content_w,
            TITLE_H,
            i18n::tr("Select which icons appear on the taskbar"),
            F_TITLE,
            FontRole::UiRegular,
            p.text,
        );

        // 2. Optional status note
        let note = self.note_text();
        if let Some(ny) = lay.note_y {
            draw_centered_text(
                surf,
                text,
                PAD_L,
                ny,
                lay.content_w,
                NOTE_H,
                &note,
                F_SMALL,
                FontRole::UiRegular,
                p.dim,
            );
        }

        // 3. Toggle: "Put new icons in the overflow ^"
        let hide_new = self.state.as_ref().map(|st| st.hide_new).unwrap_or(false);
        let toggle_hov = self.hover == HoverTarget::Toggle;
        draw_centered_text(
            surf,
            text,
            PAD_L,
            lay.toggle_y,
            lay.content_w,
            26,
            i18n::tr("Put new icons in the overflow ^"),
            F_TEXT,
            FontRole::UiRegular,
            p.text,
        );
        {
            let rx = (PAD_L as f32 + 0.5) * sc;
            let ry = ((lay.toggle_y - sy) as f32 + 32.5) * sc;
            let rw = 40.0 * sc;
            let rh = 19.0 * sc;
            let rr = 9.5 * sc;
            let cy = ry + rh * 0.5;
            let kr = 5.0 * sc;
            if hide_new {
                fill_round_rect_aa(
                    surf,
                    rx,
                    ry,
                    rw,
                    rh,
                    rr,
                    if toggle_hov { p.accent_hover } else { p.accent },
                    clip_y0,
                    clip_y1,
                );
                fill_circle_aa(
                    surf,
                    rx + rw - 9.5 * sc,
                    cy,
                    kr,
                    p.on_accent,
                    clip_y0,
                    clip_y1,
                );
            } else {
                let col = if toggle_hov { p.text } else { p.knob };
                stroke_round_rect_aa(
                    surf,
                    rx + 0.5 * sc,
                    ry + 0.5 * sc,
                    rw - 1.0 * sc,
                    rh - 1.0 * sc,
                    9.0 * sc,
                    2.0 * sc,
                    col,
                    clip_y0,
                    clip_y1,
                );
                fill_circle_aa(surf, rx + 9.5 * sc, cy, kr, col, clip_y0, clip_y1);
            }
            draw_centered_text(
                surf,
                text,
                PAD_L + 52,
                lay.toggle_y + 30,
                80,
                24,
                if hide_new { i18n::tr("On") } else { i18n::tr("Off") },
                F_TEXT,
                FontRole::UiRegular,
                p.text,
            );
        }

        // 4. Drag section heading
        draw_centered_text(
            surf,
            text,
            PAD_L,
            lay.drag_head_y,
            lay.content_w,
            HEAD_H,
            i18n::tr("Drag icons between the taskbar and the overflow (and along the taskbar to reorder them)"),
            F_HEAD,
            FontRole::UiBold,
            p.text,
        );

        // 5. Drag Strips: Taskbar & Overflow ^
        draw_centered_text(
            surf,
            text,
            lay.tb_box.x,
            lay.strips_y,
            lay.tb_box.w,
            20,
            i18n::tr("Taskbar"),
            F_SMALL,
            FontRole::UiRegular,
            p.dim,
        );
        draw_centered_text(
            surf,
            text,
            lay.ov_box.x,
            lay.strips_y,
            lay.ov_box.w,
            20,
            i18n::tr("Overflow ^"),
            F_SMALL,
            FontRole::UiRegular,
            p.dim,
        );

        let active_drag = self.drag.as_ref().filter(|d| d.active);
        let tb_drop = active_drag
            .map(|d| lay.tb_box.contains(d.cur_lx, d.cur_ly))
            .unwrap_or(false);
        let ov_drop = active_drag
            .map(|d| lay.ov_box.contains(d.cur_lx, d.cur_ly))
            .unwrap_or(false);

        surf.fill_rect(
            s(lay.tb_box.x),
            s(lay.tb_box.y - sy),
            s(lay.tb_box.w),
            s(lay.tb_box.h),
            if tb_drop { p.drop } else { p.card },
        );
        surf.fill_rect(
            s(lay.ov_box.x),
            s(lay.ov_box.y - sy),
            s(lay.ov_box.w),
            s(lay.ov_box.h),
            if ov_drop { p.drop } else { p.card },
        );

        let strips = self.strip_items();
        let cells = self.strip_cells(&lay);
        let mut tooltip: Option<(i32, i32, &str)> = None;
        for (idx, rc, _is_bar) in &cells {
            let it = strips[*idx];
            if active_drag.map(|d| d.item_id == it.id).unwrap_or(false) {
                continue;
            }
            if self.hover == HoverTarget::StripItem(*idx) && active_drag.is_none() {
                surf.fill_rect(
                    s(rc.x + 2),
                    s(rc.y + 2 - sy),
                    s(rc.w - 4),
                    s(rc.h - 4),
                    p.hover,
                );
                tooltip = Some((rc.x + rc.w / 2, rc.bottom() + 4, it.title.as_str()));
            }
            if let Some(pm) = self.item_pixmap(it) {
                let ic_sz = s(24).max(1) as u32;
                let ix = s(rc.x + (rc.w - 24) / 2);
                let iy = s(rc.y + (rc.h - 24) / 2 - sy);
                let op = if it.running { 1.0 } else { 0.45 };
                blit_icon_scaled(surf, pm, ix, iy, ic_sz, ic_sz, op, clip_y0, clip_y1);
            }
        }

        // Insertion bar when dragging over Taskbar box
        if let Some(d) = active_drag {
            if tb_drop && self.state.is_some() {
                let ins = self.drop_index_on_bar(&lay, &d.item_id, d.cur_lx, d.cur_ly);
                let r = (ins / lay.strips_per_row) as i32;
                let c = (ins % lay.strips_per_row) as i32;
                let bx = lay.tb_box.x + 6 + c * STRIP_CELL - 1;
                let by = lay.tb_box.y + 6 + r * STRIP_CELL + 4;
                surf.fill_rect(s(bx), s(by - sy), s(2).max(2), s(STRIP_CELL - 8), p.accent);
            }
        }

        // 6. App icons section
        draw_centered_text(
            surf,
            text,
            PAD_L,
            lay.app_head_y,
            lay.content_w,
            HEAD_H,
            i18n::tr("App icons"),
            F_HEAD,
            FontRole::UiBold,
            p.text,
        );
        draw_centered_text(
            surf,
            text,
            PAD_L,
            lay.app_sub_y,
            lay.content_w,
            SUB_H,
            i18n::tr("New apps go to the overflow ^.  Right-click an app that isn't running to forget it."),
            F_SMALL,
            FontRole::UiRegular,
            p.dim,
        );

        self.render_item_list(
            surf,
            text,
            &lay,
            lay.app_list_y,
            &self.apps,
            APP_CHOICES,
            false,
            clip_y0,
            clip_y1,
        );

        // 7. System icons section
        draw_centered_text(
            surf,
            text,
            PAD_L,
            lay.sys_head_y,
            lay.content_w,
            HEAD_H,
            i18n::tr("System icons"),
            F_HEAD,
            FontRole::UiBold,
            p.text,
        );

        self.render_item_list(
            surf,
            text,
            &lay,
            lay.sys_list_y,
            &self.sysi,
            self.sys_choices(),
            true,
            clip_y0,
            clip_y1,
        );

        // 8. Vertical scrollbar (if needed)
        if lay.scrollbar_visible {
            let track = lay.scrollbar_track();
            let thumb = lay.scrollbar_thumb(sy);
            surf.fill_rect(s(track.x), s(track.y), s(track.w), s(track.h), p.scroll_bg);
            let th_col = if self.hover == HoverTarget::ScrollThumb || self.scroll_drag.is_some() {
                p.scroll_hover
            } else {
                p.scroll_handle
            };
            surf.fill_rect(s(thumb.x), s(thumb.y), s(thumb.w), s(thumb.h), th_col);
        }

        // 9. Floating dragged icon on top of everything
        if let Some(d) = active_drag {
            if let Some(it) = self.apps.iter().find(|a| a.id == d.item_id) {
                if let Some(pm) = self.item_pixmap(it) {
                    let ic_sz = s(24).max(1) as u32;
                    let ix = s(d.cur_lx - 12);
                    let iy = s(d.cur_ly - 12 - sy);
                    let op = if it.running { 1.0 } else { 0.55 };
                    blit_icon_scaled(surf, pm, ix, iy, ic_sz, ic_sz, op, clip_y0, clip_y1);
                }
            }
        }

        // 10. Crisp hover tooltip for strip items
        if let Some((tx_l, ty_l, tip_str)) = tooltip {
            let tw_px = text.measure_width(tip_str, F_SMALL, sc, FontRole::UiRegular);
            let pad_x = s(8);
            let bw = tw_px + pad_x * 2;
            let bh = s(24);
            let mut bx = s(tx_l) - bw / 2;
            let max_bx = (surf.width() as i32) - bw - s(8);
            bx = bx.clamp(s(8), max_bx.max(s(8)));
            let by = s(ty_l - sy).clamp(s(4), (surf.height() as i32 - bh - s(4)).max(s(4)));
            surf.fill_rect(bx, by, bw, bh, p.card);
            surf.stroke_rect(bx, by, bw, bh, 1, p.popup_edge);
            let (asc, desc, _) = text.line_metrics(F_SMALL, sc, FontRole::UiRegular);
            let baseline = by + (bh + asc - desc) / 2;
            surf.draw_text(
                text,
                bx + pad_x,
                baseline,
                bx + bw - pad_x,
                tip_str,
                F_SMALL,
                sc,
                FontRole::UiRegular,
                p.text,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_item_list(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        lay: &Layout,
        list_y: i32,
        items: &[TrayItem],
        choices: &[(Choice, &str)],
        is_system: bool,
        clip_y0: i32,
        clip_y1: i32,
    ) {
        let sc = self.scale;
        let s = |v: i32| ((v as f32) * sc).round() as i32;
        let p = self.palette;
        let sy = self.scroll_y;

        if items.is_empty() {
            let py = s(list_y - sy);
            let ph = s(ITEM_ROW_H);
            if py + ph >= clip_y0 && py <= clip_y1 {
                let (asc, desc, _) = text.line_metrics(F_TEXT, sc, FontRole::UiRegular);
                let baseline = py + (ph + asc - desc) / 2;
                surf.draw_text(
                    text,
                    s(PAD_L),
                    baseline,
                    s(PAD_L + lay.content_w),
                    i18n::tr("Nothing here yet."),
                    F_TEXT,
                    sc,
                    FontRole::UiRegular,
                    p.dim,
                );
            }
            return;
        }

        let tw = (lay.content_w - COMBO_W - 56).max(40);
        for (i, it) in items.iter().enumerate() {
            let row_ly = list_y + (i as i32) * ITEM_ROW_H;
            let row_py = s(row_ly - sy);
            let row_ph = s(ITEM_ROW_H);
            if row_py + row_ph < clip_y0 || row_py > clip_y1 {
                continue;
            }

            // Icon 32x32 at (PAD_L, row_ly + 12)
            if let Some(pm) = self.item_pixmap(it) {
                let ic_sz = s(32).max(1) as u32;
                let op = if !it.running && !it.system { 0.5 } else { 1.0 };
                blit_icon_scaled(
                    surf,
                    pm,
                    s(PAD_L),
                    s(row_ly + 12 - sy),
                    ic_sz,
                    ic_sz,
                    op,
                    clip_y0,
                    clip_y1,
                );
            }

            // Title at (PAD_L + 48, row_ly + 9, tw, 20)
            {
                let (asc, desc, _) = text.line_metrics(F_TEXT, sc, FontRole::UiRegular);
                let ty = s(row_ly + 9 - sy);
                let th = s(20);
                let baseline = ty + (th + asc - desc) / 2;
                surf.draw_text(
                    text,
                    s(PAD_L + 48),
                    baseline,
                    s(PAD_L + 48 + tw),
                    &it.title,
                    F_TEXT,
                    sc,
                    FontRole::UiRegular,
                    p.text,
                );
            }

            // Subtitle at (PAD_L + 48, row_ly + 29, tw, 18)
            let sub = if it.locked {
                i18n::tr("Managed by another setting").to_string()
            } else if !it.system && !it.running {
                if it.sub.is_empty() {
                    i18n::tr("not running").to_string()
                } else {
                    format!("{} — {}", it.sub, i18n::tr("not running"))
                }
            } else {
                it.sub.clone()
            };
            if !sub.is_empty() {
                let (asc, desc, _) = text.line_metrics(F_SMALL, sc, FontRole::UiRegular);
                let ty = s(row_ly + 29 - sy);
                let th = s(18);
                let baseline = ty + (th + asc - desc) / 2;
                surf.draw_text(
                    text,
                    s(PAD_L + 48),
                    baseline,
                    s(PAD_L + 48 + tw),
                    &sub,
                    F_SMALL,
                    sc,
                    FontRole::UiRegular,
                    p.dim,
                );
            }

            // Choice dropdown field
            let cr = lay.combo_rect(list_y, i);
            let hov = !it.locked
                && if is_system {
                    self.hover == HoverTarget::SysCombo(i)
                } else {
                    self.hover == HoverTarget::AppCombo(i)
                };
            let cx = s(cr.x);
            let cy = s(cr.y - sy);
            let cw = s(cr.w);
            let ch = s(cr.h);
            surf.fill_rect(cx, cy, cw, ch, if hov { p.field_hover } else { p.card });
            surf.stroke_rect(
                cx,
                cy,
                cw,
                ch,
                s(1).max(1),
                if hov { p.field_edge_hover } else { p.field_edge },
            );

            let lbl = Self::label_for(choices, it.choice);
            let (asc, desc, _) = text.line_metrics(F_TEXT, sc, FontRole::UiRegular);
            let baseline = cy + (ch + asc - desc) / 2;
            surf.draw_text(
                text,
                cx + s(10),
                baseline,
                cx + cw - s(28),
                &lbl,
                F_TEXT,
                sc,
                FontRole::UiRegular,
                if it.locked { p.dim2 } else { p.text },
            );

            // Downward chevron
            draw_chevron_down(
                surf,
                (cr.right() as f32 - 15.0) * sc,
                ((cr.y - sy) as f32 + cr.h as f32 * 0.5) * sc,
                sc,
                p.dim,
                clip_y0,
                clip_y1,
            );
        }
    }

    // -----------------------------------------------------------------------
    // Pointer hit-testing & cursor selection
    // -----------------------------------------------------------------------

    fn hit_test(&self, lx: i32, ly_view: i32) -> HoverTarget {
        let lay = self.layout();
        if lay.scrollbar_visible && lay.scrollbar_track().contains(lx, ly_view) {
            return HoverTarget::ScrollThumb;
        }
        let ly = ly_view + self.scroll_y;
        let toggle_rect = LRect::new(PAD_L, lay.toggle_y, lay.content_w, TOGGLE_H);
        if toggle_rect.contains(lx, ly) {
            return HoverTarget::Toggle;
        }
        for (idx, rc, _) in self.strip_cells(&lay) {
            if rc.contains(lx, ly) {
                return HoverTarget::StripItem(idx);
            }
        }
        for (i, it) in self.apps.iter().enumerate() {
            if !it.locked && lay.combo_rect(lay.app_list_y, i).contains(lx, ly) {
                return HoverTarget::AppCombo(i);
            }
        }
        for (i, it) in self.sysi.iter().enumerate() {
            if !it.locked && lay.combo_rect(lay.sys_list_y, i).contains(lx, ly) {
                return HoverTarget::SysCombo(i);
            }
        }
        HoverTarget::None
    }

    fn desired_cursor(&self) -> CursorKind {
        if let Some(ref d) = self.drag {
            if d.active {
                return CursorKind::Grabbing;
            }
        }
        match self.hover {
            HoverTarget::Toggle | HoverTarget::AppCombo(_) | HoverTarget::SysCombo(_) => {
                CursorKind::Pointer
            }
            HoverTarget::StripItem(_) => CursorKind::Grab,
            HoverTarget::None | HoverTarget::ScrollThumb => CursorKind::Arrow,
        }
    }
}

// ---------------------------------------------------------------------------
// Clean SIGTERM / SIGINT: leave the event loop, save geometry, free X11 + SHM
// ---------------------------------------------------------------------------

static TERM_REQUESTED: AtomicBool = AtomicBool::new(false);
static TERM_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// Async-signal-safe: one atomic swap + one `write(2)` on an eventfd. A second signal while the
/// first is still being handled ends the process at once (a stuck exit can always be forced).
extern "C" fn on_term_signal(_sig: libc::c_int) {
    if TERM_REQUESTED.swap(true, Ordering::SeqCst) {
        unsafe { libc::_exit(130) };
    }
    let fd = TERM_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let one: u64 = 1;
        unsafe {
            let _ = libc::write(fd, (&one as *const u64).cast(), 8);
        }
    }
}

fn term_requested() -> bool {
    TERM_REQUESTED.load(Ordering::SeqCst)
}

/// Installs the SIGTERM / SIGINT handler and owns the eventfd the handler pokes so a blocking
/// `poll(2)` wakes at once. The shared confirm dialog chains in front of this handler
/// (`dialogs::ensure_term_chain`), so a pending "Forget this icon?" dialog closes too.
struct TermSignals {
    fd: Option<OwnedFd>,
}

impl TermSignals {
    fn install() -> Self {
        TERM_REQUESTED.store(false, Ordering::SeqCst);
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        let fd = (raw >= 0).then(|| unsafe { OwnedFd::from_raw_fd(raw) });
        TERM_WAKE_FD.store(raw, Ordering::SeqCst);
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_term_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        }
        Self { fd }
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.fd.as_ref().map(AsRawFd::as_raw_fd)
    }
}

impl Drop for TermSignals {
    fn drop(&mut self) {
        // Detach the fd before it closes so a late signal never writes to a recycled fd number.
        TERM_WAKE_FD.store(-1, Ordering::SeqCst);
    }
}

/// Wait in `poll(2)` on the X11 socket plus optional extra fds; `timeout_ms < 0` blocks until
/// one of them is readable (no idle wakeups at all).
fn wait_readable(x_fd: RawFd, extra: &[Option<RawFd>], timeout_ms: i32) {
    let mut fds: Vec<libc::pollfd> = std::iter::once(x_fd)
        .chain(extra.iter().flatten().copied())
        .map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    unsafe {
        libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms);
    }
}

/// Poll timeout for the main loop: sleep exactly until the next 2.5 s D-Bus refresh is due
/// (instead of waking every 500 ms for nothing); demo / screenshot data never changes, so
/// demo mode blocks until an X11 event or a signal arrives.
pub fn main_loop_timeout_ms(demo: bool, since_refresh: Duration) -> i32 {
    if demo {
        return -1;
    }
    let rem = REFRESH_EVERY.saturating_sub(since_refresh);
    // Round up so we never wake a hair early and spin once more with a 0 ms timeout.
    let ms = rem.as_micros().div_ceil(1000);
    (ms as i32).clamp(1, REFRESH_EVERY.as_millis() as i32)
}

const REFRESH_EVERY: Duration = Duration::from_millis(2500);

// ---------------------------------------------------------------------------
// Override-redirect ChoicePopup with RAII keyboard + pointer grab guards
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn show_choice_popup(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    palette: TrayPalette,
    scale: f32,
    choices: &[(Choice, &str)],
    current: Choice,
    field_screen: LRect,
    term_fd: Option<RawFd>,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<Choice> {
    if choices.is_empty() {
        return None;
    }
    let sc = scale.max(0.5);
    let s = |v: i32| ((v as f32) * sc).round() as i32;

    let max_text_px = choices
        .iter()
        .map(|(_, label)| text.measure_width(label, F_TEXT, sc, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let pop_w = (max_text_px + s(44)).max(s(220));
    let row_h = s(POPUP_ROW_H);
    let pop_h = row_h * (choices.len() as i32) + s(2);

    let screen = &conn.setup().roots[screen_num];
    let fallback = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let wa = x11::workarea(conn, screen.root, fallback);
    let area = LRect::new(wa.x, wa.y, wa.width, wa.height);
    let (px, py) = popup_spot(field_screen, pop_w, pop_h, area);

    let ev_mask = EventMask::EXPOSURE
        | EventMask::POINTER_MOTION
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::KEY_PRESS
        | EventMask::LEAVE_WINDOW;
    let Ok((pop_win, pop_gc)) = create_popup_window(
        conn,
        screen_num,
        px.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        py.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        pop_w.max(1) as u16,
        pop_h.max(1) as u16,
        ev_mask,
    ) else {
        return None;
    };
    let depth = screen.root_depth;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, pop_w as u32, pop_h as u32);

    let mut hover: Option<usize> = choices.iter().position(|(c, _)| *c == current);
    let pkeys = PhysicalKeys::from_connection(conn);

    let paint_popup = |surf: &mut ShmSurface, text: &mut TextEngine, hover: Option<usize>| {
        surf.clear(palette.card);
        let b = s(1).max(1);
        surf.stroke_rect(0, 0, pop_w, pop_h, b, palette.popup_edge);
        let (asc, desc, _) = text.line_metrics(F_TEXT, sc, FontRole::UiRegular);
        for (i, (key, label)) in choices.iter().enumerate() {
            let ry = b + (i as i32) * row_h;
            if hover == Some(i) {
                surf.fill_rect(b, ry, pop_w - 2 * b, row_h, palette.popup_hover);
            }
            if *key == current {
                surf.fill_rect(
                    b + s(4),
                    ry + s(10),
                    s(3).max(2),
                    (row_h - s(20)).max(4),
                    palette.accent,
                );
            }
            let baseline = ry + (row_h + asc - desc) / 2;
            surf.draw_text(
                text,
                b + s(16),
                baseline,
                pop_w - s(8),
                &i18n::tr_dyn(label),
                F_TEXT,
                sc,
                FontRole::UiRegular,
                palette.text,
            );
        }
    };

    paint_popup(&mut surf, text, hover);
    let _ = conn.map_window(pop_win);
    let _ = surf.present(conn, pop_win, pop_gc, depth);

    // Leak-proof RAII grabs automatically ungrab on any return or unwind.
    let _kb_grab = KeyboardGrabGuard::acquire(conn, pop_win, false).ok().flatten();
    let _ptr_grab = PointerGrabGuard::acquire(
        conn,
        pop_win,
        false,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
    )
    .ok()
    .flatten();

    let row_at = |y: i32| -> Option<usize> {
        let b = s(1).max(1);
        if y < b {
            return None;
        }
        let idx = ((y - b) / row_h) as usize;
        if idx < choices.len() {
            Some(idx)
        } else {
            None
        }
    };

    let mut result: Option<Choice> = None;
    let mut pressed_row: Option<usize> = None;
    let mut open = true;
    while open {
        let mut dirty = false;
        if term_requested() {
            break;
        }
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    // X server gone: close instead of spinning on a dead socket.
                    open = false;
                    break;
                }
            };
            match ev {
                Event::Expose(e) if e.window == pop_win && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == parent && e.count == 0 => {
                    on_parent_expose();
                }
                Event::MotionNotify(m) => {
                    let rx = i32::from(m.root_x) - px;
                    let ry = i32::from(m.root_y) - py;
                    let nh = if rx >= 0 && rx < pop_w && ry >= 0 && ry < pop_h {
                        row_at(ry)
                    } else {
                        None
                    };
                    if nh != hover {
                        hover = nh;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    let rx = i32::from(bp.root_x) - px;
                    let ry = i32::from(bp.root_y) - py;
                    if rx < 0 || rx >= pop_w || ry < 0 || ry >= pop_h {
                        open = false;
                    } else if bp.detail == 1 {
                        // Arm on press; commit only on matching ButtonRelease over the same row.
                        pressed_row = row_at(ry);
                        if pressed_row != hover {
                            hover = pressed_row;
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    let pr = pressed_row.take();
                    let rx = i32::from(br.root_x) - px;
                    let ry = i32::from(br.root_y) - py;
                    if rx >= 0 && rx < pop_w && ry >= 0 && ry < pop_h {
                        if let Some(idx) = row_at(ry) {
                            if pr == Some(idx) {
                                result = Some(choices[idx].0);
                                open = false;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    match sym {
                        XK_ESCAPE => open = false,
                        XK_UP => {
                            let cur = hover.unwrap_or(0);
                            hover = Some(if cur == 0 { choices.len() - 1 } else { cur - 1 });
                            dirty = true;
                        }
                        XK_DOWN => {
                            let cur = hover.unwrap_or(choices.len() - 1);
                            hover = Some((cur + 1) % choices.len());
                            dirty = true;
                        }
                        XK_RETURN | XK_KP_ENTER | XK_SPACE => {
                            if let Some(idx) = hover {
                                result = Some(choices[idx].0);
                            }
                            open = false;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if !open {
            break;
        }
        if dirty {
            paint_popup(&mut surf, text, hover);
            let _ = surf.present(conn, pop_win, pop_gc, depth);
        }
        // Everything the popup reacts to arrives on the X11 socket (or as a signal): block
        // instead of the old 50 ms polling tick.
        let _ = conn.flush();
        wait_readable(conn.stream().as_raw_fd(), &[term_fd], -1);
    }

    drop(_ptr_grab);
    drop(_kb_grab);
    surf.release(conn);
    let _ = conn.unmap_window(pop_win);
    let _ = conn.destroy_window(pop_win);
    let _ = conn.free_gc(pop_gc);
    let _ = conn.sync();
    on_parent_expose();
    result
}

// ---------------------------------------------------------------------------
// Main X11 window loop
// ---------------------------------------------------------------------------

pub fn run_window(opts: RunOpts) -> Result<(), String> {
    shm_surface::configure_glibc_allocator();
    i18n::reload_active_locale();
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut text = TextEngine::new(None).ok_or_else(|| "TextEngine init failed".to_string())?;
    let mut theme_cache = ThemeCache::new();
    let mut watcher =
        FileWatcher::new(&[theme::theme_file(), theme::fonts_file(), i18n::locale_file()]).ok();

    let mut app = TrayApp::new(scale, opts.demo, opts.force_mode);

    let screen = &conn.setup().roots[screen_num];
    let fallback_wa = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let wa = x11::workarea(&conn, screen.root, fallback_wa);
    let wa_lw = ((wa.width as f32) / scale).round() as i32;
    let wa_lh = ((wa.height as f32) / scale).round() as i32;
    let (def_lw, def_lh) = fit_size(DEFAULT_LOGICAL_W, DEFAULT_LOGICAL_H, wa_lw, wa_lh, 0.9);
    let def_pw = ((def_lw as f32) * scale).round() as u32;
    let def_ph = ((def_lh as f32) * scale).round() as u32;
    let min_pw = ((MIN_LOGICAL_W as f32) * scale).round() as u32;
    let min_ph = ((MIN_LOGICAL_H as f32) * scale).round() as u32;

    let geom_store = WindowGeomStore::from_path(traycore::windows_path());
    let (init_x, init_y, init_w, init_h) = if opts.shot_path.is_some() {
        let cx = wa.x + (wa.width - def_pw as i32) / 2;
        let cy = wa.y + (wa.height - def_ph as i32) / 2;
        window_geom::clamp_to_workarea(&conn, screen_num, cx, cy, def_pw, def_ph, min_pw, min_ph)
    } else if let Some(saved) = geom_store.load("main", scale) {
        window_geom::clamp_to_workarea(
            &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_pw, min_ph,
        )
    } else {
        let cx = wa.x + (wa.width - def_pw as i32) / 2;
        let cy = wa.y + (wa.height - def_ph as i32) / 2;
        window_geom::clamp_to_workarea(&conn, screen_num, cx, cy, def_pw, def_ph, min_pw, min_ph)
    };

    app.win_w_px = init_w;
    app.win_h_px = init_h;

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let zwin = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        init_x,
        init_y,
        init_w,
        init_h,
        min_pw,
        min_ph,
        None,
        ev_mask,
    )?;
    window_geom::set_window_title(&conn, zwin.window, i18n::tr("Select which icons appear on the taskbar"));
    window_geom::set_wm_class(&conn, zwin.window, "nfua-tray", "nfua-tray");
    icons::set_window_icon(&conn, zwin.window);
    let _ = conn.configure_window(
        zwin.window,
        &ConfigureWindowAux::new()
            .x(init_x)
            .y(init_y)
            .width(init_w)
            .height(init_h),
    );

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, init_w, init_h);
    app.render(&mut surf, &mut text);

    let _ = conn.map_window(zwin.window);
    let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);

    if let Some(ref shot_file) = opts.shot_path {
        if !opts.demo {
            // Brief settle window when capturing live D-Bus state
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                if app.drain_loader() {
                    app.render(&mut surf, &mut text);
                    let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        surf.save_png(Path::new(shot_file))?;
        surf.release(&conn);
        let _ = conn.destroy_window(zwin.window);
        let _ = conn.free_gc(zwin.gc);
        let _ = conn.flush();
        return Ok(());
    }

    let term = TermSignals::install();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(&conn);
    let mut last_refresh = Instant::now();
    let mut pressed_target: Option<HoverTarget> = None;
    let mut right_press_app: Option<usize> = None;
    let mut running = true;
    let mut x_lost: Option<String> = None;

    while running {
        let mut dirty = false;
        if term_requested() {
            break;
        }

        // 1. Drain X11 events (coalescing motion & expose events for zero-flicker 160 Hz UX)
        let mut last_motion: Option<(i32, i32)> = None;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    // A dead X socket polls readable forever: stop instead of busy-looping.
                    x_lost = Some(format!("X11 connection lost: {e}"));
                    running = false;
                    break;
                }
            };
            match ev {
                Event::Expose(e) if e.window == zwin.window && e.count == 0 => {
                    dirty = true;
                }
                Event::ConfigureNotify(cfg) if cfg.window == zwin.window => {
                    let nw = u32::from(cfg.width).max(1);
                    let nh = u32::from(cfg.height).max(1);
                    if nw != app.win_w_px || nh != app.win_h_px {
                        app.win_w_px = nw;
                        app.win_h_px = nh;
                        surf.ensure_size(&conn, nw, nh);
                        app.clamp_scroll();
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.type_ == zwin.wm_protocols
                        && cm.data.as_data32()[0] == zwin.wm_delete_window
                    {
                        running = false;
                    }
                }
                Event::LeaveNotify(l) if l.event == zwin.window => {
                    if app.drag.is_none() && app.scroll_drag.is_none() && app.hover != HoverTarget::None {
                        app.hover = HoverTarget::None;
                        cursors.set(&conn, zwin.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    last_motion = Some((i32::from(m.event_x), i32::from(m.event_y)));
                }
                Event::ButtonPress(bp) if bp.event == zwin.window => {
                    let lx = (f32::from(bp.event_x) / scale).round() as i32;
                    let ly_view = (f32::from(bp.event_y) / scale).round() as i32;
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let step = ITEM_ROW_H;
                        let prev = app.scroll_y;
                        app.scroll_y = (app.scroll_y - dir * step).clamp(0, app.layout().max_scroll());
                        if app.scroll_y != prev {
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail == 1 {
                        let lay = app.layout();
                        if lay.scrollbar_visible && lay.scrollbar_track().contains(lx, ly_view) {
                            let thumb = lay.scrollbar_thumb(app.scroll_y);
                            if thumb.contains(lx, ly_view) {
                                app.scroll_drag = Some(ScrollDrag {
                                    grab_offset_ly: ly_view - thumb.y,
                                });
                            } else {
                                let max_s = lay.max_scroll();
                                let travel = (lay.viewport_h - thumb.h).max(1);
                                let target_y = (ly_view - thumb.h / 2).clamp(0, travel);
                                app.scroll_y = ((target_y as f32 / travel as f32) * max_s as f32)
                                    .round() as i32;
                                app.scroll_drag = Some(ScrollDrag {
                                    grab_offset_ly: thumb.h / 2,
                                });
                                dirty = true;
                            }
                            continue;
                        }
                        let ly = ly_view + app.scroll_y;
                        let strips = app.strip_items();
                        let mut hit_strip = false;
                        for (idx, rc, _) in app.strip_cells(&lay) {
                            if rc.contains(lx, ly) {
                                app.drag = Some(DragState {
                                    item_id: strips[idx].id.clone(),
                                    press_lx: lx,
                                    press_ly: ly,
                                    cur_lx: lx,
                                    cur_ly: ly,
                                    active: false,
                                });
                                hit_strip = true;
                                break;
                            }
                        }
                        if !hit_strip {
                            let target = app.hit_test(lx, ly_view);
                            pressed_target = match target {
                                HoverTarget::Toggle
                                | HoverTarget::AppCombo(_)
                                | HoverTarget::SysCombo(_) => Some(target),
                                _ => None,
                            };
                        } else {
                            pressed_target = None;
                        }
                    } else if bp.detail == 3 {
                        let lay = app.layout();
                        let ly = ly_view + app.scroll_y;
                        right_press_app = if ly >= lay.app_list_y
                            && ly < lay.app_list_y + lay.app_list_h
                            && lx >= PAD_L
                            && lx < PAD_L + lay.content_w
                        {
                            Some(((ly - lay.app_list_y) / ITEM_ROW_H) as usize)
                        } else {
                            None
                        };
                    }
                }
                Event::ButtonRelease(br) if br.event == zwin.window => {
                    let lx = (f32::from(br.event_x) / scale).round() as i32;
                    let ly_view = (f32::from(br.event_y) / scale).round() as i32;
                    let ly = ly_view + app.scroll_y;

                    if br.detail == 1 {
                        let armed_target = pressed_target.take();
                        if app.scroll_drag.take().is_some() {
                            dirty = true;
                            continue;
                        }
                        if let Some(d) = app.drag.take() {
                            if d.active {
                                let lay = app.layout();
                                let is_tb = lay.tb_box.contains(d.cur_lx, d.cur_ly);
                                let is_ov = lay.ov_box.contains(d.cur_lx, d.cur_ly);
                                let item_on_bar = app
                                    .apps
                                    .iter()
                                    .find(|a| a.id == d.item_id)
                                    .map(TrayItem::on_bar)
                                    .unwrap_or(false);
                                if is_tb && app.state.is_some() {
                                    let strips = app.strip_items();
                                    let mut bar: Vec<String> = app
                                        .strip_cells(&lay)
                                        .into_iter()
                                        .filter(|(idx, _, is_bar)| {
                                            *is_bar && strips[*idx].id != d.item_id
                                        })
                                        .map(|(idx, _, _)| strips[idx].id.clone())
                                        .collect();
                                    let ins = app
                                        .drop_index_on_bar(&lay, &d.item_id, d.cur_lx, d.cur_ly)
                                        .min(bar.len());
                                    bar.insert(ins, d.item_id);
                                    app.on_place(&bar[ins].clone(), bar);
                                } else if is_tb && !item_on_bar {
                                    app.on_choose(&d.item_id, Choice::Show, false);
                                } else if is_ov && item_on_bar {
                                    app.on_choose(&d.item_id, Choice::Notify, false);
                                }
                                cursors.set(&conn, zwin.window, app.desired_cursor());
                                dirty = true;
                                continue;
                            }
                        }

                        let lay = app.layout();
                        let release_target = app.hit_test(lx, ly_view);
                        if armed_target != Some(release_target) {
                            continue;
                        }
                        // Toggle click (only when press+release matched Toggle)
                        if release_target == HoverTarget::Toggle
                            && LRect::new(PAD_L, lay.toggle_y, lay.content_w, TOGGLE_H)
                                .contains(lx, ly)
                        {
                            app.on_toggle_hide_new();
                            dirty = true;
                            continue;
                        }

                        // Combo click (only when press+release matched the same combo)
                        let picked_combo: Option<(String, Choice, bool, LRect)> =
                            match release_target {
                                HoverTarget::AppCombo(i) => app.apps.get(i).and_then(|it| {
                                    let cr = lay.combo_rect(lay.app_list_y, i);
                                    (!it.locked && cr.contains(lx, ly))
                                        .then(|| (it.id.clone(), it.choice, false, cr))
                                }),
                                HoverTarget::SysCombo(i) => app.sysi.get(i).and_then(|it| {
                                    let cr = lay.combo_rect(lay.sys_list_y, i);
                                    (!it.locked && cr.contains(lx, ly))
                                        .then(|| (it.id.clone(), it.choice, true, cr))
                                }),
                                _ => None,
                            };
                        if let Some((iid, cur_ch, is_sys, cr)) = picked_combo {
                            let (win_rx, win_ry) = conn
                                .translate_coordinates(zwin.window, zwin.root, 0, 0)
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .map(|r| (i32::from(r.dst_x), i32::from(r.dst_y)))
                                .unwrap_or((0, 0));
                            let field_screen = LRect::new(
                                win_rx + ((cr.x as f32) * scale).round() as i32,
                                win_ry + (((cr.y - app.scroll_y) as f32) * scale).round() as i32,
                                ((cr.w as f32) * scale).round() as i32,
                                ((cr.h as f32) * scale).round() as i32,
                            );
                            let choices = if is_sys {
                                app.sys_choices()
                            } else {
                                APP_CHOICES
                            };
                            let mut repaint_parent = || {
                                let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                            };
                            if let Some(chosen) = show_choice_popup(
                                &conn,
                                screen_num,
                                zwin.window,
                                &mut text,
                                app.palette,
                                scale,
                                choices,
                                cur_ch,
                                field_screen,
                                term.raw_fd(),
                                &mut repaint_parent,
                            ) {
                                app.on_choose(&iid, chosen, is_sys);
                            }
                            dirty = true;
                        }
                    } else if br.detail == 3 {
                        let armed_row = right_press_app.take();
                        // Right-click on a non-running app row -> Forget confirmation (No default)
                        let lay = app.layout();
                        if ly >= lay.app_list_y
                            && ly < lay.app_list_y + lay.app_list_h
                            && lx >= PAD_L
                            && lx < PAD_L + lay.content_w
                        {
                            let idx = ((ly - lay.app_list_y) / ITEM_ROW_H) as usize;
                            if armed_row != Some(idx) {
                                continue;
                            }
                            if let Some(it) = app.apps.get(idx) {
                                if !it.system && !it.running {
                                    let iid = it.id.clone();
                                    let body = i18n::tr("\"{name}\" is not running. Forget its icon? It leaves this list until the app shows an icon in the tray again.")
                                        .replace("{name}", &it.title);
                                    let light = app.mode == ThemeMode::Light;
                                    let mut repaint_parent = || {
                                        let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
                                    };
                                    let yes = dialogs::show_confirm_dialog(
                                        &conn,
                                        screen_num,
                                        zwin.window,
                                        &mut text,
                                        scale,
                                        light,
                                        &ConfirmOpts {
                                            title: i18n::tr("Forget this icon?"),
                                            heading: i18n::tr("Forget this icon?"),
                                            body: &body,
                                            confirm_label: i18n::tr("Yes"),
                                            cancel_label: i18n::tr("No"),
                                            danger: true, // Focuses "No" by default
                                        },
                                        &mut repaint_parent,
                                    );
                                    if yes {
                                        app.on_forget(&iid);
                                    }
                                    dirty = true;
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == zwin.window => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    match sym {
                        XK_ESCAPE => running = false,
                        XK_UP => {
                            let prev = app.scroll_y;
                            app.scroll_y = (app.scroll_y - ITEM_ROW_H).max(0);
                            dirty |= app.scroll_y != prev;
                        }
                        XK_DOWN => {
                            let prev = app.scroll_y;
                            app.scroll_y = (app.scroll_y + ITEM_ROW_H).min(app.layout().max_scroll());
                            dirty |= app.scroll_y != prev;
                        }
                        XK_PAGE_UP => {
                            let prev = app.scroll_y;
                            let step = (app.layout().viewport_h - ITEM_ROW_H).max(ITEM_ROW_H);
                            app.scroll_y = (app.scroll_y - step).max(0);
                            dirty |= app.scroll_y != prev;
                        }
                        XK_PAGE_DOWN => {
                            let prev = app.scroll_y;
                            let step = (app.layout().viewport_h - ITEM_ROW_H).max(ITEM_ROW_H);
                            app.scroll_y = (app.scroll_y + step).min(app.layout().max_scroll());
                            dirty |= app.scroll_y != prev;
                        }
                        XK_HOME => {
                            if app.scroll_y != 0 {
                                app.scroll_y = 0;
                                dirty = true;
                            }
                        }
                        XK_END => {
                            let max_s = app.layout().max_scroll();
                            if app.scroll_y != max_s {
                                app.scroll_y = max_s;
                                dirty = true;
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced pointer motion
        if let Some((mx_px, my_px)) = last_motion {
            let lx = (mx_px as f32 / scale).round() as i32;
            let ly_view = (my_px as f32 / scale).round() as i32;
            if let Some(sd) = app.scroll_drag {
                let lay = app.layout();
                let thumb = lay.scrollbar_thumb(app.scroll_y);
                let travel = (lay.viewport_h - thumb.h).max(1);
                let max_s = lay.max_scroll();
                let new_ty = (ly_view - sd.grab_offset_ly).clamp(0, travel);
                let ns = ((new_ty as f32 / travel as f32) * max_s as f32).round() as i32;
                if ns != app.scroll_y {
                    app.scroll_y = ns;
                    dirty = true;
                }
            } else if let Some(ref mut d) = app.drag {
                let ly = ly_view + app.scroll_y;
                if !d.active
                    && ((lx - d.press_lx).abs() + (ly - d.press_ly).abs()) > 4
                {
                    d.active = true;
                }
                if d.active && (d.cur_lx != lx || d.cur_ly != ly) {
                    d.cur_lx = lx;
                    d.cur_ly = ly;
                    cursors.set(&conn, zwin.window, CursorKind::Grabbing);
                    dirty = true;
                }
            } else {
                let nh = app.hit_test(lx, ly_view);
                if nh != app.hover {
                    app.hover = nh;
                    cursors.set(&conn, zwin.window, app.desired_cursor());
                    dirty = true;
                }
            }
        }

        // 2. Drain background D-Bus loader responses
        if app.drain_loader() {
            dirty = true;
        }

        // 3. Watch shell theme.json, fonts.json & locale.json live changes
        let mut check_theme = false;
        if let Some(ref mut fw) = watcher {
            if !fw.drain_changes().is_empty() {
                check_theme = true;
            }
        }
        if check_theme {
            let prev_loc = i18n::active_locale();
            if i18n::reload_active_locale() != prev_loc {
                window_geom::set_window_title(
                    &conn,
                    zwin.window,
                    i18n::tr("Select which icons appear on the taskbar"),
                );
                dirty = true;
            }
            if theme_cache.refresh() {
                let snap = theme_cache.snapshot().clone();
                text.reload_smoothing();
                let _ = app.set_mode(snap.mode(THEME_TARGET));
                dirty = true;
            }
        }

        // 4. Periodic 2.5 s D-Bus refresh (mirrors app.py QTimer 2500 ms)
        if !opts.demo && last_refresh.elapsed() >= REFRESH_EVERY {
            last_refresh = Instant::now();
            if let Some(ref loader) = app.loader {
                loader.refresh();
            }
        }

        if !running {
            break;
        }

        if dirty {
            app.render(&mut surf, &mut text);
            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
        }

        // 5. Block cleanly in poll(2) across X11, loader eventfd, inotify fd and the signal
        //    eventfd; the only timer is the next 2.5 s refresh.
        let _ = conn.flush();
        wait_readable(
            conn.stream().as_raw_fd(),
            &[
                app.loader.as_ref().map(Loader::wake_raw_fd),
                watcher.as_ref().map(|fw| fw.as_raw_fd()),
                term.raw_fd(),
            ],
            main_loop_timeout_ms(opts.demo, last_refresh.elapsed()),
        );
    }

    if let Some(err) = x_lost {
        // Nothing left to save or free on a dead connection.
        return Err(err);
    }

    // Save exact outer geometry on close
    if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, zwin.root, zwin.window)
    {
        let maximized = window_geom::is_maximized(&conn, zwin.window);
        let _ = geom_store.save("main", SavedGeom::new(ox, oy, ow, oh, maximized, scale));
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(zwin.window);
    let _ = conn.free_gc(zwin.gc);
    let _ = conn.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fit_size_matches_python_suite() {
        // 4K at 200% (1920 x 1034 free) -> 720 x 860
        assert_eq!(fit_size(720, 860, 1920, 1034, 0.9), (720, 860));
        // 1080p at 100% (1920 x 1040) -> 720 x 860
        assert_eq!(fit_size(720, 860, 1920, 1040, 0.9), (720, 860));
        // 1366 x 728 laptop -> 720 x 655
        assert_eq!(fit_size(720, 860, 1366, 728, 0.9), (720, 655));
        // 1280 x 720 at 150% (853 x 450 free) -> 720 x 405
        assert_eq!(fit_size(720, 860, 853, 450, 0.9), (720, 405));
    }

    #[test]
    fn test_popup_spot_below_and_above_clamping() {
        let area = LRect::new(0, 0, 1366, 768);
        // Room below -> opens directly beneath field
        let field_top = LRect::new(400, 120, 250, 36);
        assert_eq!(popup_spot(field_top, 250, 74, area), (400, 156));
        // Near bottom edge -> opens ABOVE field, inside screen!
        let field_bot = LRect::new(400, 720, 250, 36);
        let (px, py) = popup_spot(field_bot, 250, 74, area);
        assert_eq!(px, 400);
        assert_eq!(py, 720 - 74);
        assert!(py >= area.y && py + 74 <= area.bottom());
        // Near right edge -> clamped inside right edge
        let field_right = LRect::new(1200, 200, 250, 36);
        let (rx, _) = popup_spot(field_right, 250, 74, area);
        assert_eq!(rx, 1366 - 250);
    }

    #[test]
    fn test_strips_dynamic_height_for_40_icons_never_cuts_off() {
        // Mirrors Wave B2 test: 40 icons (27 bar, 13 overflow) at width 900 then 600
        let l900 = Layout::compute(900, 420, false, 27, 13, 40, 2);
        let per900 = (((l900.content_w - 16) / 2 - 12) / STRIP_CELL).max(1) as usize;
        let rows900 = 27usize.div_ceil(per900) as i32;
        assert_eq!(24 + l900.tb_box.h + 4, 24 + 12 + rows900 * STRIP_CELL + 4);

        let l600 = Layout::compute(600, 420, false, 27, 13, 40, 2);
        let per600 = (((l600.content_w - 16) / 2 - 12) / STRIP_CELL).max(1) as usize;
        let rows600 = 27usize.div_ceil(per600) as i32;
        assert!(rows600 > rows900);
        assert_eq!(24 + l600.tb_box.h + 4, 24 + 12 + rows600 * STRIP_CELL + 4);
        assert!(l600.scrollbar_visible);
    }

    #[test]
    fn test_tiny_and_huge_windows_never_panic() {
        // Window shrunk below the min-size hint by the WM while content still scrolls
        for vh in [0, 1, 5, 23, 24, 25] {
            for vw in [0, 1, 50, 119] {
                let l = Layout::compute(vw, vh, true, 40, 40, 100, 6);
                assert!(l.scrollbar_visible);
                for sy in [-10, 0, l.max_scroll(), l.max_scroll() + 999] {
                    let t = l.scrollbar_thumb(sy);
                    assert!(t.h >= 0 && t.h <= vh.max(1), "vw {vw} vh {vh} sy {sy}: {t:?}");
                }
            }
        }
        // Empty everything
        let l = Layout::compute(720, 860, false, 0, 0, 0, 0);
        assert_eq!(l.max_scroll(), 0);
        assert_eq!(l.scrollbar_thumb(0).h, 860);
        // Huge lists
        let big = Layout::compute(320, 240, false, 5000, 5000, 5000, 5000);
        assert!(big.content_h > 0 && big.max_scroll() > 0);
        assert_eq!(fit_size(720, 860, 0, 0, 0.9), (320, 240));
        assert_eq!(fit_size(720, 860, -50, -50, 0.9), (320, 240));
    }

    #[test]
    fn test_popup_spot_bigger_than_area_stays_on_top_left() {
        let area = LRect::new(100, 50, 300, 200);
        let (x, y) = popup_spot(LRect::new(150, 100, 250, 36), 900, 900, area);
        assert_eq!((x, y), (100, 50));
    }

    #[test]
    fn test_main_loop_timeout_sleeps_until_refresh_not_500ms() {
        assert_eq!(main_loop_timeout_ms(true, Duration::ZERO), -1);
        assert_eq!(main_loop_timeout_ms(false, Duration::ZERO), 2500);
        assert_eq!(main_loop_timeout_ms(false, Duration::from_millis(1000)), 1500);
        // Sub-ms remainder rounds up instead of a 0 ms spin
        assert_eq!(main_loop_timeout_ms(false, Duration::from_micros(2_499_400)), 1);
        assert_eq!(main_loop_timeout_ms(false, Duration::from_secs(60)), 1);
    }

    #[test]
    fn test_demo_interactions_toggle_choose_place_forget() {
        let mut app = TrayApp::new(2.0, true, Some(ThemeMode::Dark));
        assert!(app.state.as_ref().unwrap().hide_new);
        app.on_toggle_hide_new();
        assert!(!app.state.as_ref().unwrap().hide_new);

        // Move alpha to overflow
        app.on_choose("alpha", Choice::Notify, false);
        assert_eq!(
            app.apps.iter().find(|a| a.id == "alpha").unwrap().choice,
            Choice::Notify
        );

        // Place alpha back on taskbar first
        app.on_place("alpha", vec!["alpha".into(), "gamma".into()]);
        assert_eq!(
            app.apps.iter().find(|a| a.id == "alpha").unwrap().choice,
            Choice::Show
        );
        assert_eq!(app.apps[0].id, "alpha");

        // Turn system icon solarclock on
        app.on_choose("bar:solarclock", Choice::Show, true);
        assert_eq!(
            app.sysi
                .iter()
                .find(|s| s.id == "bar:solarclock")
                .unwrap()
                .choice,
            Choice::Show
        );

        // Forget offline beta
        app.on_forget("beta");
        assert!(app.apps.iter().all(|a| a.id != "beta"));
    }
}
