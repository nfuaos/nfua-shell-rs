//! Shared native X11 override-redirect right-click Context Menu widget for NFUA OS Rust apps.
//!
//! Features:
//! - `< 1 ms` open on MIT-SHM 24-bit TrueColor popup window; drops SHM + calls `trim_heap()` on close.
//! - Dark / Light theme + accent matching `~/.config/nfua/shell/theme.json`, 200% HiDPI FreeType text.
//! - Real PNG/SVG icons via `IconLoader`, separators, check/radio marks, shortcuts, and nested `▸` submenus.
//! - Keyboard navigation (`Up`/`Down`/`Right`/`Left`/`Enter`/`Esc`) + hover + click-outside dismiss.
//! - Compile-time leak-proof RAII `KeyboardGrabGuard` + `PointerGrabGuard` (NEVER leaks X11 grabs!).

use std::fs;
use std::io::BufWriter;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt, EventMask, StackMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icon_loader::{blit_rgba_to_bgra, IconLoader};
use crate::modern_ui::{self, ModernTokens};
use crate::shm_surface::{
    self, create_popup_window, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_UP,
};
use crate::text::{FontRole, TextEngine};
use crate::theme::{self, ThemeMode, ThemeTarget};
use crate::window_geom;
use crate::x11::{KeyboardGrabGuard, PointerGrabGuard};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuMark {
    None,
    Check,
    Radio,
}

#[derive(Debug, Clone)]
pub enum MenuItem {
    Action {
        id: String,
        label: String,
        shortcut: Option<String>,
        icon: Option<String>,
        mark: MenuMark,
        enabled: bool,
        danger: bool,
    },
    Separator,
    Submenu {
        label: String,
        icon: Option<String>,
        items: Vec<MenuItem>,
    },
}

impl MenuItem {
    pub fn action(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Action {
            id: id.into(),
            label: label.into(),
            shortcut: None,
            icon: None,
            mark: MenuMark::None,
            enabled: true,
            danger: false,
        }
    }

    pub fn with_shortcut(mut self, sc: impl Into<String>) -> Self {
        if let Self::Action { shortcut, .. } = &mut self {
            *shortcut = Some(sc.into());
        }
        self
    }

    pub fn with_icon(mut self, ic: impl Into<String>) -> Self {
        match &mut self {
            Self::Action { icon, .. } | Self::Submenu { icon, .. } => *icon = Some(ic.into()),
            _ => {}
        }
        self
    }

    pub fn with_mark(mut self, m: MenuMark) -> Self {
        if let Self::Action { mark, .. } = &mut self {
            *mark = m;
        }
        self
    }

    pub fn with_danger(mut self) -> Self {
        if let Self::Action { danger, .. } = &mut self {
            *danger = true;
        }
        self
    }

    pub fn with_enabled(mut self, en: bool) -> Self {
        if let Self::Action { enabled, .. } = &mut self {
            *enabled = en;
        }
        self
    }

    pub fn submenu(label: impl Into<String>, items: Vec<MenuItem>) -> Self {
        Self::Submenu {
            label: label.into(),
            icon: None,
            items,
        }
    }

    pub fn is_selectable(&self) -> bool {
        match self {
            Self::Action { enabled, .. } => *enabled,
            Self::Submenu { .. } => true,
            Self::Separator => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MenuGeometry {
    pub width: u32,
    pub height: u32,
    pub row_rects: Vec<(i32, i32)>, // (y, h) per item
}

pub fn measure_menu(items: &[MenuItem], text: &mut TextEngine, scale: f32) -> MenuGeometry {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad_y = s(5);
    let row_h = s(26);
    let sep_h = s(9);
    let min_w = s(220);
    let max_w = s(520);

    let mut widest = min_w;
    let mut y = pad_y;
    let mut row_rects = Vec::with_capacity(items.len());
    for it in items {
        match it {
            MenuItem::Separator => {
                row_rects.push((y, sep_h));
                y += sep_h;
            }
            MenuItem::Action {
                label, shortcut, ..
            } => {
                let lw = text.measure_width(label, 12.5, scale, FontRole::UiRegular);
                let sw = shortcut
                    .as_deref()
                    .map(|sc| text.measure_width(sc, 11.0, scale, FontRole::UiRegular) + s(24))
                    .unwrap_or(0);
                widest = widest.max((s(42) + lw + sw + s(22)).min(max_w));
                row_rects.push((y, row_h));
                y += row_h;
            }
            MenuItem::Submenu { label, .. } => {
                let lw = text.measure_width(label, 12.5, scale, FontRole::UiRegular);
                widest = widest.max((s(42) + lw + s(34)).min(max_w));
                row_rects.push((y, row_h));
                y += row_h;
            }
        }
    }
    MenuGeometry {
        width: widest.max(1) as u32,
        height: (y + pad_y).max(1) as u32,
        row_rects,
    }
}

fn draw_checkmark(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: (u8, u8, u8)) {
    let s = |v: f32| (v * scale).round() as i32;
    let t = s(1.15).max(1);
    let leg1 = s(3.0).max(2);
    let leg2 = s(6.5).max(4);
    let vx = cx;
    let vy = cy + s(2.5);
    for i in 0..=leg1 {
        surf.fill_rect(vx - i, vy - i, t, t, col);
    }
    for i in 0..=leg2 {
        surf.fill_rect(vx + i, vy - i, t, t, col);
    }
}

fn draw_right_tri(surf: &mut ShmSurface, rx: i32, cy: i32, scale: f32, col: (u8, u8, u8)) {
    let half = (3.5 * scale).round() as i32;
    for d in 0..=half {
        let h = (half - d) * 2 + 1;
        surf.fill_rect(rx + d, cy - (half - d), 1, h.max(1), col);
    }
}

/// Render a menu into an existing `ShmSurface` (used both by live popup and deterministic screenshots).
pub fn render_menu_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    geom: &MenuGeometry,
    hovered: Option<usize>,
    scale: f32,
) {
    render_menu_into_themed(surf, text, icons, items, geom, hovered, scale, None);
}

/// Render a menu with explicit Light/Dark override (`Some(true)` = Light, `Some(false)` = Dark).
#[allow(clippy::too_many_arguments)]
pub fn render_menu_into_themed(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    geom: &MenuGeometry,
    hovered: Option<usize>,
    scale: f32,
    light_override: Option<bool>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let th = theme::current_theme();
    let light = light_override.unwrap_or(th.shell_mode == ThemeMode::Light);
    let modern = theme::ui_style().is_modern();
    let tok = ModernTokens::from_mode_accent(light, &th.accent);
    let bg = if modern {
        tok.card
    } else if light {
        (242, 242, 242)
    } else {
        (43, 43, 43)
    };
    let border = if modern {
        tok.border_strong
    } else if light {
        (204, 204, 204)
    } else {
        (83, 83, 83)
    };
    let sep = if modern {
        tok.border
    } else if light {
        (215, 215, 215)
    } else {
        (68, 68, 68)
    };
    let hover_bg = if modern {
        tok.accent_soft
    } else if light {
        (204, 232, 255)
    } else {
        (65, 65, 65)
    };
    let fg = if modern {
        tok.text
    } else if light {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    };
    let dim = if modern {
        tok.muted
    } else if light {
        (110, 110, 110)
    } else {
        (152, 152, 152)
    };
    let danger_col = if modern { tok.danger } else { (232, 72, 72) };

    surf.clear(bg);
    if modern {
        let r = ModernTokens::radius_px(tok.r_window, pw, ph, scale);
        modern_ui::fill_rounded_rect(surf, 0, 0, pw, ph, r, bg);
        modern_ui::stroke_rounded_rect(surf, 0, 0, pw, ph, r, s(1).max(1), border);
    } else {
        surf.stroke_rect(0, 0, pw, ph, s(1).max(1), border);
    }
    let _ = ThemeTarget::Shell;

    let ico_sz = s(16);
    let sw_u = surf.width();
    let sh_u = surf.height();

    for (idx, (it, &(ry, rh))) in items.iter().zip(geom.row_rects.iter()).enumerate() {
        match it {
            MenuItem::Separator => {
                let inset = if modern { s(10) } else { s(2) };
                surf.fill_rect(inset, ry + rh / 2, pw - inset * 2, s(1).max(1), sep);
            }
            MenuItem::Action {
                label,
                shortcut,
                icon,
                mark,
                enabled,
                danger,
                ..
            } => {
                let is_hov = hovered == Some(idx) && *enabled;
                if is_hov {
                    if modern {
                        let hx = s(5);
                        let hw = (pw - s(10)).max(1);
                        let hr = ModernTokens::radius_px(8, hw, rh - s(2), scale);
                        modern_ui::fill_rounded_rect(surf, hx, ry + s(1), hw, rh - s(2), hr, hover_bg);
                    } else {
                        surf.fill_rect(s(2), ry + s(1), pw - s(4), rh - s(2), hover_bg);
                    }
                }
                let col = if !*enabled {
                    dim
                } else if *danger {
                    danger_col
                } else {
                    fg
                };

                match mark {
                    MenuMark::Check => {
                        draw_checkmark(surf, s(14), ry + rh / 2, scale, col);
                    }
                    MenuMark::Radio => {
                        let r = s(3).max(2);
                        surf.fill_rect(s(14) - r / 2, ry + rh / 2 - r / 2, r + 1, r + 1, col);
                    }
                    MenuMark::None => {
                        if let Some(ic) = icon.as_deref() {
                            if let Some(pix) = icons.load(ic, ico_sz as u32) {
                                blit_rgba_to_bgra(
                                    surf.pixels_mut(),
                                    sw_u,
                                    sh_u,
                                    s(10),
                                    ry + (rh - ico_sz) / 2,
                                    pix,
                                );
                            }
                        }
                    }
                }

                let (a, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                let sc_w = shortcut
                    .as_deref()
                    .map(|sc| text.measure_width(sc, 11.0, scale, FontRole::UiRegular))
                    .unwrap_or(0);
                let max_x = if sc_w > 0 {
                    pw - s(14) - sc_w - s(16)
                } else {
                    pw - s(14)
                };
                let el = text.elide_right(label, (max_x - s(32)).max(24), 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    s(32),
                    ry + (rh - lh) / 2 + a,
                    max_x,
                    &el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    col,
                );

                if let Some(sc) = shortcut.as_deref() {
                    let (sa, _, slh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        pw - s(14) - sc_w,
                        ry + (rh - slh) / 2 + sa,
                        pw - s(8),
                        sc,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        dim,
                    );
                }
            }
            MenuItem::Submenu { label, icon, .. } => {
                let is_hov = hovered == Some(idx);
                if is_hov {
                    if modern {
                        let hx = s(5);
                        let hw = (pw - s(10)).max(1);
                        let hr = ModernTokens::radius_px(8, hw, rh - s(2), scale);
                        modern_ui::fill_rounded_rect(surf, hx, ry + s(1), hw, rh - s(2), hr, hover_bg);
                    } else {
                        surf.fill_rect(s(2), ry + s(1), pw - s(4), rh - s(2), hover_bg);
                    }
                }
                if let Some(ic) = icon.as_deref() {
                    if let Some(pix) = icons.load(ic, ico_sz as u32) {
                        blit_rgba_to_bgra(
                            surf.pixels_mut(),
                            sw_u,
                            sh_u,
                            s(10),
                            ry + (rh - ico_sz) / 2,
                            pix,
                        );
                    }
                }
                let (a, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                let el = text.elide_right(label, (pw - s(60)).max(24), 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    s(32),
                    ry + (rh - lh) / 2 + a,
                    pw - s(24),
                    &el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    fg,
                );
                draw_right_tri(surf, pw - s(14), ry + rh / 2, scale, fg);
            }
        }
    }
}

/// Save a rendered menu snapshot directly to a PNG file (for deterministic showcase & tests).
#[allow(clippy::too_many_arguments)]
pub fn save_menu_png_themed(
    conn: &RustConnection,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    hovered: Option<usize>,
    scale: f32,
    light_override: Option<bool>,
    path: &Path,
) -> Result<(), String> {
    let geom = measure_menu(items, text, scale);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, geom.width, geom.height);
    render_menu_into_themed(&mut surf, text, icons, items, &geom, hovered, scale, light_override);
    let file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(BufWriter::new(file), geom.width, geom.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let src = surf.pixels();
    let mut rgba = vec![0u8; (geom.width as usize) * (geom.height as usize) * 4];
    for (s, d) in src.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    let res = writer.write_image_data(&rgba).map_err(|e| e.to_string());
    surf.release(conn);
    res
}

pub fn save_menu_png(
    conn: &RustConnection,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    hovered: Option<usize>,
    scale: f32,
    path: &Path,
) -> Result<(), String> {
    save_menu_png_themed(conn, text, icons, items, hovered, scale, None, path)
}

struct PopupMenuGuard<'a> {
    conn: &'a RustConnection,
    win: Window,
    gc: u32,
    surf: ShmSurface,
}

impl Drop for PopupMenuGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.unmap_window(self.win);
        self.surf.release(self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.sync();
    }
}

/// `true` when `ev` is the release of `button` (the trailing half of a click).
pub fn is_release_of(ev: &Event, button: u8) -> bool {
    matches!(ev, Event::ButtonRelease(r) if r.detail == button)
}

/// Drain events until the `ButtonRelease` of `button` arrives (or `timeout` passes), while the
/// caller still holds its pointer grab. Returns `true` if the release was swallowed.
/// Call right before ungrabbing / unmapping a popup that closed on a `ButtonPress`.
pub fn swallow_button_release(conn: &RustConnection, button: u8, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let fd = conn.stream().as_raw_fd();
    loop {
        match conn.poll_for_event() {
            Ok(Some(ev)) => {
                if is_release_of(&ev, button) {
                    return true;
                }
            }
            Ok(None) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                unsafe {
                    libc::poll(&mut pfd, 1, (left.as_millis() as i32).clamp(1, 50));
                }
            }
            Err(_) => return false,
        }
    }
}

/// Show a modal X11 override-redirect context menu at root `(root_x, root_y)` with RAII grab
/// guards (unconditionally ungrabbed on Esc, click-outside, selection, timeout, or Drop!).
/// Returns `Some(action_id)` if an item was chosen, `None` if dismissed.
#[allow(clippy::too_many_arguments)]
pub fn show_context_menu(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
) -> Option<String> {
    show_context_menu_with_expose(conn, screen_num, text, icons, items, root_x, root_y, scale, max_wait, None, None)
}

#[allow(clippy::too_many_arguments)]
pub fn show_context_menu_themed(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
) -> Option<String> {
    show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        None,
    )
}

/// Outcome of a top-level menubar dropdown (supports seamless horizontal flyover across headers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuOutcome {
    Picked(String),
    SwitchMenu(usize),
    Closed,
}

/// Host callback event delivered while a modal popup menu is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupHostEvent {
    /// Host window received Expose, a child submenu closed, or the popup closed; re-present surface.
    Expose,
    /// Periodic timer tick (~100 ms) while the popup is open so live host UI (e.g. graphs) keeps updating.
    Tick,
}

/// Modal X11 override-redirect context menu with explicit Light/Dark override AND an optional
/// `on_host_expose` callback so uncomposited X11 host windows immediately re-present their
/// backing surface whenever a submenu is closed/switched (zero ghost/stacked submenus!).
#[allow(clippy::too_many_arguments)]
pub fn show_context_menu_with_expose<'a>(
    conn: &'a RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    on_host_expose: Option<&mut dyn FnMut()>,
) -> Option<String> {
    match show_menubar_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        on_host_expose,
        &[],
        usize::MAX,
    ) {
        MenuOutcome::Picked(id) => Some(id),
        _ => None,
    }
}

/// Modal X11 override-redirect context menu that periodically invokes `on_host_event` with
/// `PopupHostEvent::Tick` (~100 ms via `poll(2)`) so live host UI (e.g. Task Manager graphs)
/// keeps updating smoothly while the menu stays open, plus `PopupHostEvent::Expose` on expose/close.
#[allow(clippy::too_many_arguments)]
pub fn show_popup_with_tick<'a>(
    conn: &'a RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    on_host_event: Option<&mut dyn FnMut(PopupHostEvent, &mut TextEngine, &mut IconLoader)>,
) -> Option<String> {
    match show_menubar_menu_with_tick(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        on_host_event,
        &[],
        usize::MAX,
    ) {
        MenuOutcome::Picked(id) => Some(id),
        _ => None,
    }
}

/// Modal menubar dropdown that also returns `MenuOutcome::SwitchMenu(idx)` immediately when
/// the mouse flies over another top-level menubar rect in `menubar_rects` (`(root_x, root_y, w, h)`).
#[allow(clippy::too_many_arguments)]
pub fn show_menubar_menu_with_expose<'a>(
    conn: &'a RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    mut on_host_expose: Option<&mut dyn FnMut()>,
    menubar_rects: &[(i32, i32, i32, i32)],
    current_menu_idx: usize,
) -> MenuOutcome {
    let mut adapter = |ev: PopupHostEvent, _t: &mut TextEngine, _i: &mut IconLoader| {
        if ev == PopupHostEvent::Expose {
            if let Some(cb) = on_host_expose.as_deref_mut() {
                cb();
            }
        }
    };
    show_menubar_menu_with_tick(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        Some(&mut adapter),
        menubar_rects,
        current_menu_idx,
    )
}

/// Modal menubar dropdown with `poll(2)`-driven periodic `PopupHostEvent::Tick` callbacks (~100 ms)
/// so live host UI keeps updating while menus or submenus are open, while keeping mouse/keyboard
/// interaction responsive at full refresh rate.
#[allow(clippy::too_many_arguments)]
pub fn show_menubar_menu_with_tick<'a>(
    conn: &'a RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    mut on_host_event: Option<&mut dyn FnMut(PopupHostEvent, &mut TextEngine, &mut IconLoader)>,
    menubar_rects: &[(i32, i32, i32, i32)],
    current_menu_idx: usize,
) -> MenuOutcome {
    if items.is_empty() {
        return MenuOutcome::Closed;
    }
    let screen = &conn.setup().roots[screen_num];
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    let pkeys = PhysicalKeys::from_connection(conn);

    let geom = measure_menu(items, text, scale);
    let mx = root_x.min(scr_w - geom.width as i32 - 4).max(2);
    let my = root_y.min(scr_h - geom.height as i32 - 4).max(2);

    let Ok((win, gc)) = create_popup_window(
        conn,
        screen_num,
        mx as i16,
        my as i16,
        geom.width as u16,
        geom.height as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::POINTER_MOTION,
    ) else {
        return MenuOutcome::Closed;
    };
    let _ = conn.change_window_attributes(win, &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().save_under(1));
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, geom.width, geom.height);
    let mut popup = PopupMenuGuard {
        conn,
        win,
        gc,
        surf,
    };

    let mut hovered: Option<usize> = None;
    render_menu_into_themed(&mut popup.surf, text, icons, items, &geom, hovered, scale, light_override);
    let shape_r = if theme::ui_style().is_modern() {
        let tok = ModernTokens::current(ThemeTarget::Shell);
        ModernTokens::radius_px(tok.r_window, geom.width as i32, geom.height as i32, scale)
    } else {
        0
    };
    window_geom::apply_rounded_window_shape(conn, popup.win, geom.width, geom.height, shape_r);
    let _ = conn.configure_window(
        popup.win,
        &ConfigureWindowAux::new()
            .x(mx)
            .y(my)
            .width(geom.width)
            .height(geom.height)
            .stack_mode(StackMode::ABOVE),
    );
    let _ = conn.map_window(popup.win);
    let _ = popup.surf.present(conn, popup.win, popup.gc, depth);
    let _ = conn.sync();

    // Compile-time leak-proof RAII keyboard + pointer grab guards with brief retry
    // to survive right-click release / parent grab handoff races so Esc never goes dead.
    let mut _kbd_grab = None;
    let mut _ptr_grab = None;
    for attempt in 0..5 {
        if _kbd_grab.is_none() {
            _kbd_grab = KeyboardGrabGuard::acquire(conn, popup.win, true).ok().flatten();
        }
        if _ptr_grab.is_none() {
            _ptr_grab = PointerGrabGuard::acquire(
                conn,
                popup.win,
                true,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            )
            .ok()
            .flatten();
        }
        if _kbd_grab.is_some() && _ptr_grab.is_some() {
            break;
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // Strictly at most ONE active child submenu window at any moment:
    // (guard, parent_idx, items, geom, x, y, hovered_idx)
    let mut sub_popup: Option<(PopupMenuGuard<'_>, usize, Vec<MenuItem>, MenuGeometry, i32, i32, Option<usize>)> = None;
    let started = Instant::now();
    let mut result: Option<String> = None;
    let mut switch_to: Option<usize> = None;

    let hit_row = |y: i32, g: &MenuGeometry| -> Option<usize> {
        g.row_rects
            .iter()
            .enumerate()
            .find(|(_, &(ry, rh))| y >= ry && y < ry + rh)
            .map(|(i, _)| i)
    };

    let close_sub = |sub: &mut Option<(PopupMenuGuard<'a>, usize, Vec<MenuItem>, MenuGeometry, i32, i32, Option<usize>)>,
                     text: &mut TextEngine,
                     icons: &mut IconLoader,
                     host_cb: &mut Option<&mut dyn FnMut(PopupHostEvent, &mut TextEngine, &mut IconLoader)>| {
        if sub.take().is_some() {
            // PopupMenuGuard::drop already unmapped, destroyed, and conn.sync()'d the old submenu!
            // Immediately repaint the uncomposited host window so zero ghost submenu pixels remain!
            if let Some(cb) = host_cb.as_deref_mut() {
                cb(PopupHostEvent::Expose, text, icons);
            }
        }
    };

    let open_sub = |parent_idx: usize,
                    sub_items: &[MenuItem],
                    init_hov: Option<usize>,
                    sub: &mut Option<(PopupMenuGuard<'a>, usize, Vec<MenuItem>, MenuGeometry, i32, i32, Option<usize>)>,
                    text: &mut TextEngine,
                    icons: &mut IconLoader,
                    host_cb: &mut Option<&mut dyn FnMut(PopupHostEvent, &mut TextEngine, &mut IconLoader)>| {
        if let Some((_, pidx, _, _, _, _, _)) = sub.as_ref() {
            if *pidx == parent_idx {
                return;
            }
        }
        // Unconditionally destroy any previous submenu and restore host pixels FIRST!
        close_sub(sub, text, icons, host_cb);
        if sub_items.is_empty() {
            return;
        }
        let sg = measure_menu(sub_items, text, scale);
        let sx = if mx + geom.width as i32 + sg.width as i32 <= scr_w {
            mx + geom.width as i32 - 2
        } else {
            (mx - sg.width as i32 + 2).max(2)
        };
        let sy = (my + geom.row_rects[parent_idx].0)
            .min(scr_h - sg.height as i32 - 4)
            .max(2);
        if let Ok((swin, sgc)) = create_popup_window(
            conn,
            screen_num,
            sx as i16,
            sy as i16,
            sg.width as u16,
            sg.height as u16,
            EventMask::EXPOSURE,
        ) {
            let _ = conn.change_window_attributes(
                swin,
                &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().save_under(1),
            );
            let _ = conn.configure_window(
                swin,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
            let mut ssurf = ShmSurface::new(conn);
            ssurf.ensure_size(conn, sg.width, sg.height);
            let mut sp = PopupMenuGuard {
                conn,
                win: swin,
                gc: sgc,
                surf: ssurf,
            };
            render_menu_into_themed(&mut sp.surf, text, icons, sub_items, &sg, init_hov, scale, light_override);
            let sub_shape_r = if theme::ui_style().is_modern() {
                let tok = ModernTokens::current(ThemeTarget::Shell);
                ModernTokens::radius_px(tok.r_window, sg.width as i32, sg.height as i32, scale)
            } else {
                0
            };
            window_geom::apply_rounded_window_shape(conn, sp.win, sg.width, sg.height, sub_shape_r);
            let _ = conn.map_window(sp.win);
            let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
            let _ = conn.sync();
            *sub = Some((sp, parent_idx, sub_items.to_vec(), sg, sx, sy, init_hov));
        }
    };

    let tick_interval = Duration::from_millis(100);
    let mut last_tick = Instant::now();
    let x11_fd = conn.stream().as_raw_fd();
    let mut pending_release: Option<u8> = None;

    'modal: loop {
        if let Some(limit) = max_wait {
            if started.elapsed() >= limit {
                break;
            }
        }
        let mut need_repaint = false;
        let mut need_sub_repaint = false;
        let mut need_host_expose = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                // The display is gone: end without a choice instead of spinning.
                Err(_) => break 'modal,
            };
            match ev {
                Event::Expose(e) => {
                    if e.window == popup.win {
                        need_repaint = true;
                    } else if sub_popup.as_ref().is_some_and(|(sp, ..)| e.window == sp.win) {
                        need_sub_repaint = true;
                    } else if e.count == 0 {
                        need_host_expose = true;
                    }
                }
                Event::MotionNotify(e) => {
                    let rx = e.root_x as i32;
                    let ry = e.root_y as i32;
                    // Seamless menubar flyover (File <-> Options <-> View): immediately switch!
                    if !menubar_rects.is_empty() {
                        if let Some((midx, _)) = menubar_rects.iter().enumerate().find(|(i, &(bx, by, bw, bh))| {
                            *i != current_menu_idx && rx >= bx && rx < bx + bw && ry >= by && ry < by + bh
                        }) {
                            switch_to = Some(midx);
                            break 'modal;
                        }
                    }
                    let mut in_sub = false;
                    if let Some((ref mut sp, pidx, ref sitems, ref sgeom, sx, sy, ref mut shov)) = sub_popup {
                        if rx >= sx && rx < sx + sgeom.width as i32 && ry >= sy && ry < sy + sgeom.height as i32 {
                            in_sub = true;
                            if hovered != Some(pidx) {
                                hovered = Some(pidx);
                                need_repaint = true;
                            }
                            let nh = hit_row(ry - sy, sgeom).filter(|&i| sitems[i].is_selectable());
                            if nh != *shov {
                                *shov = nh;
                                render_menu_into_themed(&mut sp.surf, text, icons, sitems, sgeom, *shov, scale, light_override);
                                let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                let _ = conn.flush();
                            }
                        }
                    }
                    if !in_sub && rx >= mx && rx < mx + geom.width as i32 && ry >= my && ry < my + geom.height as i32 {
                        let nh = hit_row(ry - my, &geom).filter(|&i| items[i].is_selectable());
                        if nh != hovered {
                            hovered = nh;
                            need_repaint = true;
                            match hovered.and_then(|i| match &items[i] {
                                MenuItem::Submenu { items: sub_items, .. } => Some((i, sub_items.as_slice())),
                                _ => None,
                            }) {
                                Some((i, sub_items)) => {
                                    open_sub(i, sub_items, None, &mut sub_popup, text, icons, &mut on_host_event);
                                }
                                None => {
                                    close_sub(&mut sub_popup, text, icons, &mut on_host_event);
                                }
                            }
                        } else if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, ref mut shov)) = sub_popup {
                            if shov.is_some() {
                                *shov = None;
                                render_menu_into_themed(&mut sp.surf, text, icons, sitems, sgeom, None, scale, light_override);
                                let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                let _ = conn.flush();
                            }
                        }
                    }
                }
                Event::ButtonPress(e) => {
                    let rx = e.root_x as i32;
                    let ry = e.root_y as i32;
                    // Whatever this press does (pick / dismiss), its release must stay ours.
                    pending_release = Some(e.detail);
                    if let Some((_, _, ref sitems, ref sgeom, sx, sy, _)) = sub_popup {
                        if rx >= sx && rx < sx + sgeom.width as i32 && ry >= sy && ry < sy + sgeom.height as i32 {
                            if let Some(i) = hit_row(ry - sy, sgeom) {
                                if let MenuItem::Action { id, enabled: true, .. } = &sitems[i] {
                                    result = Some(id.clone());
                                }
                            }
                            break 'modal;
                        }
                    }
                    if rx >= mx && rx < mx + geom.width as i32 && ry >= my && ry < my + geom.height as i32 {
                        if let Some(i) = hit_row(ry - my, &geom) {
                            match &items[i] {
                                MenuItem::Action { id, enabled: true, .. } => {
                                    result = Some(id.clone());
                                    break 'modal;
                                }
                                MenuItem::Submenu { items: sub_items, .. } => {
                                    hovered = Some(i);
                                    need_repaint = true;
                                    open_sub(i, sub_items, None, &mut sub_popup, text, icons, &mut on_host_event);
                                }
                                _ => {}
                            }
                        }
                    } else {
                        // Click outside dismisses immediately!
                        result = None;
                        break 'modal;
                    }
                }
                Event::KeyPress(e) => {
                    let ks = pkeys.group0_keysym(e.detail);
                    if ks == XK_ESCAPE {
                        if sub_popup.is_some() {
                            close_sub(&mut sub_popup, text, icons, &mut on_host_event);
                            need_repaint = true;
                        } else {
                            result = None;
                            break 'modal;
                        }
                    } else if ks == XK_LEFT {
                        close_sub(&mut sub_popup, text, icons, &mut on_host_event);
                        need_repaint = true;
                    } else if ks == XK_DOWN {
                        if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, ref mut shov)) = sub_popup {
                            let start = shov.map(|i| (i + 1) % sitems.len()).unwrap_or(0);
                            for step in 0..sitems.len() {
                                let idx = (start + step) % sitems.len();
                                if sitems[idx].is_selectable() {
                                    *shov = Some(idx);
                                    render_menu_into_themed(&mut sp.surf, text, icons, sitems, sgeom, *shov, scale, light_override);
                                    let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                    let _ = conn.flush();
                                    break;
                                }
                            }
                        } else {
                            let start = hovered.map(|i| (i + 1) % items.len()).unwrap_or(0);
                            for step in 0..items.len() {
                                let idx = (start + step) % items.len();
                                if items[idx].is_selectable() {
                                    hovered = Some(idx);
                                    need_repaint = true;
                                    break;
                                }
                            }
                        }
                    } else if ks == XK_UP {
                        if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, ref mut shov)) = sub_popup {
                            let start = shov.map(|i| (i + sitems.len() - 1) % sitems.len()).unwrap_or(sitems.len() - 1);
                            for step in 0..sitems.len() {
                                let idx = (start + sitems.len() - step) % sitems.len();
                                if sitems[idx].is_selectable() {
                                    *shov = Some(idx);
                                    render_menu_into_themed(&mut sp.surf, text, icons, sitems, sgeom, *shov, scale, light_override);
                                    let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                    let _ = conn.flush();
                                    break;
                                }
                            }
                        } else {
                            let start = hovered.map(|i| (i + items.len() - 1) % items.len()).unwrap_or(items.len() - 1);
                            for step in 0..items.len() {
                                let idx = (start + items.len() - step) % items.len();
                                if items[idx].is_selectable() {
                                    hovered = Some(idx);
                                    need_repaint = true;
                                    break;
                                }
                            }
                        }
                    } else if ks == XK_RIGHT {
                        if let Some(i) = hovered {
                            if let MenuItem::Submenu { items: sub_items, .. } = &items[i] {
                                let sh0 = sub_items.iter().position(|it| it.is_selectable());
                                open_sub(i, sub_items, sh0, &mut sub_popup, text, icons, &mut on_host_event);
                            }
                        }
                    } else if ks == XK_RETURN {
                        if let Some((_, _, ref sitems, _, _, _, Some(si))) = sub_popup {
                            if let MenuItem::Action { id, enabled: true, .. } = &sitems[si] {
                                result = Some(id.clone());
                                break 'modal;
                            }
                        } else if let Some(i) = hovered {
                            if let MenuItem::Action { id, enabled: true, .. } = &items[i] {
                                result = Some(id.clone());
                                break 'modal;
                            } else if let MenuItem::Submenu { items: sub_items, .. } = &items[i] {
                                let sh0 = sub_items.iter().position(|it| it.is_selectable());
                                open_sub(i, sub_items, sh0, &mut sub_popup, text, icons, &mut on_host_event);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if need_host_expose {
            if let Some(cb) = on_host_event.as_deref_mut() {
                cb(PopupHostEvent::Expose, text, icons);
            }
            need_repaint = true;
            if sub_popup.is_some() {
                need_sub_repaint = true;
            }
        }
        if need_repaint {
            render_menu_into_themed(&mut popup.surf, text, icons, items, &geom, hovered, scale, light_override);
            let _ = popup.surf.present(conn, popup.win, popup.gc, depth);
            let _ = conn.flush();
        }
        if need_sub_repaint {
            if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, shov)) = sub_popup {
                render_menu_into_themed(&mut sp.surf, text, icons, sitems, sgeom, shov, scale, light_override);
                let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                let _ = conn.flush();
            }
        }
        if last_tick.elapsed() >= tick_interval {
            last_tick = Instant::now();
            if let Some(cb) = on_host_event.as_deref_mut() {
                cb(PopupHostEvent::Tick, text, icons);
            }
        }
        let mut wait_dur = tick_interval.saturating_sub(last_tick.elapsed());
        if let Some(limit) = max_wait {
            wait_dur = wait_dur.min(limit.saturating_sub(started.elapsed()));
        }
        if !wait_dur.is_zero() {
            let wait_ms = (wait_dur.as_millis() as i32).clamp(1, 100);
            let mut pfd = libc::pollfd {
                fd: x11_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                libc::poll(&mut pfd, 1, wait_ms);
            }
        }
    }

    // Click-through guard: if the menu closed on a ButtonPress (item picked or outside click),
    // eat its trailing ButtonRelease while the pointer grab is still ours, so it never reaches
    // (and activates) the control under the pointer in the parent window.
    if let (Some(button), true) = (pending_release, _ptr_grab.is_some()) {
        swallow_button_release(conn, button, Duration::from_millis(400));
    }
    drop(_ptr_grab);
    drop(_kbd_grab);

    // Explicitly tear down submenu + main popup BEFORE returning and immediately restore host window!
    drop(sub_popup);
    drop(popup);
    if let Some(cb) = on_host_event.as_deref_mut() {
        cb(PopupHostEvent::Expose, text, icons);
    }
    shm_surface::trim_heap();
    if let Some(idx) = switch_to {
        MenuOutcome::SwitchMenu(idx)
    } else if let Some(id) = result {
        MenuOutcome::Picked(id)
    } else {
        MenuOutcome::Closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trailing_release_detection() {
        use x11rb::protocol::xproto::{ButtonPressEvent, ButtonReleaseEvent};
        let rel1 = Event::ButtonRelease(ButtonReleaseEvent { detail: 1, ..Default::default() });
        let rel3 = Event::ButtonRelease(ButtonReleaseEvent { detail: 3, ..Default::default() });
        let press1 = Event::ButtonPress(ButtonPressEvent { detail: 1, ..Default::default() });
        assert!(is_release_of(&rel1, 1));
        assert!(!is_release_of(&rel3, 1), "other button's release is not the trailing one");
        assert!(!is_release_of(&press1, 1), "a press is never the trailing release");
        assert!(is_release_of(&rel3, 3));
    }

    #[test]
    fn test_menu_builder_and_selectability() {
        let items = vec![
            MenuItem::action("open", "Open").with_shortcut("Enter"),
            MenuItem::Separator,
            MenuItem::submenu("View", vec![MenuItem::action("details", "Details").with_mark(MenuMark::Radio)]),
            MenuItem::action("del", "Delete").with_danger().with_enabled(false),
        ];
        assert!(items[0].is_selectable());
        assert!(!items[1].is_selectable());
        assert!(items[2].is_selectable());
        assert!(!items[3].is_selectable());
    }
}
