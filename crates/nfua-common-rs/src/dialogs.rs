//! Native 200% HiDPI modal X11 dialogs (zero-flicker, Light + Dark, sharp 90° NFUA logo).
//!
//! Provides drop-in modal dialogs shared by NFUA OS Rust apps:
//! - [`draw_nfua_logo_3x3`] — canonical strict 90° sharp-corner 3×3 NFUA emblem (`rx=0` always)
//! - [`show_unsaved_changes_dialog`] — classic `Save` / `Don't Save` / `Cancel` guard
//!   ([`show_unsaved_changes_dialog_hosted`] keeps the app serving its selections, sockets
//!   and other windows through a [`ModalHost`] while the dialog is open)
//! - [`show_confirm_dialog`] — standard or red danger confirmation modal
//! - [`show_about_dialog`] — 1:1 with `nfua_common/qt/about.py` (logo, version badge, summary,
//!   feature bullets, divider, monospace keycap shortcuts, scrollable when tall, `OK` button)
//! - [`show_shortcuts_dialog`] — clean 2-column scrollable grouped shortcuts modal
//!
//! Each dialog also exports a deterministic `render_*_into` function for offline pixel tests
//! and `--shot` captures.

use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, InputFocus, KeyButMask, MapState,
    PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use crate::text::{FontRole, TextEngine};
use crate::theme;
use crate::window_geom;

const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;

const PT_TO_PX: f32 = 96.0 / 72.0;
const UI_LPX: f32 = 9.5 * PT_TO_PX;

/// Canonical outer-square cyan-blue (`#38bdf8`) and center-square gold-yellow (`#ffd700`)
/// for the 3×3 NFUA emblem, re-exported from [`crate::shm_surface`].
pub use crate::shm_surface::{NFUA_LOGO_BLUE, NFUA_LOGO_YELLOW};

/// Draw the canonical **strict 90° sharp-corner** 3×3 NFUA emblem inside `(x, y, size, size)`.
///
/// - 8 outer squares in `#38bdf8` (`NFUA_LOGO_BLUE`)
/// - 1 center square in `#ffd700` (`NFUA_LOGO_YELLOW`)
/// - Zero corner rounding (`rx = 0` always) and zero outer wrapper.
pub fn draw_nfua_logo_3x3(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    surf.draw_nfua_logo_3x3(x, y, size);
}

/// Choice returned by [`show_unsaved_changes_dialog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsavedChoice {
    Save,
    DontSave,
    Cancel,
}

/// Configuration for [`show_confirm_dialog`].
#[derive(Debug, Clone, Copy)]
pub struct ConfirmOpts<'a> {
    pub title: &'a str,
    pub heading: &'a str,
    pub body: &'a str,
    pub confirm_label: &'a str,
    pub cancel_label: &'a str,
    pub danger: bool,
}

/// Content descriptor for [`show_about_dialog`] (1:1 with `nfua_common/qt/about.py`).
#[derive(Debug, Clone, Copy)]
pub struct AboutInfo<'a> {
    pub app_name: &'a str,
    pub version: &'a str,
    pub summary: &'a str,
    pub bullets: &'a [&'a str],
    pub shortcuts: &'a [(&'a str, &'a str)],
    pub footer: &'a str,
}

#[derive(Debug, Clone, Copy, Default)]
struct DlgRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl DlgRect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Index of the first rect containing `(px, py)`.
fn hit_index(rects: &[DlgRect], px: i32, py: i32) -> Option<usize> {
    rects.iter().position(|r| r.contains(px, py))
}

/// Mouse-up button activation: a left press arms the button under the pointer, the left
/// release fires it only if the pointer is still over that same button; dragging off and
/// releasing elsewhere cancels the click (classic push-button behaviour).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ButtonClick {
    pressed: Option<usize>,
}

impl ButtonClick {
    /// Left button went down over `hit` (or over no button).
    fn press(&mut self, hit: Option<usize>) {
        self.pressed = hit;
    }

    /// Left button went up over `hit`: returns the button to activate, if any.
    fn release(&mut self, hit: Option<usize>) -> Option<usize> {
        let armed = self.pressed.take();
        if armed.is_some() && armed == hit {
            armed
        } else {
            None
        }
    }

    /// The button drawn pressed: the armed one, while the pointer is still over it.
    fn shown(&self, hover: Option<usize>) -> Option<usize> {
        if self.pressed.is_some() && self.pressed == hover {
            self.pressed
        } else {
            None
        }
    }

    fn is_armed(&self) -> bool {
        self.pressed.is_some()
    }
}

#[derive(Debug, Clone, Copy)]
struct DlgPalette {
    bg: (u8, u8, u8),
    top_bg: (u8, u8, u8),
    band_bg: (u8, u8, u8),
    fg: (u8, u8, u8),
    dim: (u8, u8, u8),
    heading_fg: (u8, u8, u8),
    accent: (u8, u8, u8),
    accent_hover: (u8, u8, u8),
    accent_ink: (u8, u8, u8),
    danger: (u8, u8, u8),
    danger_hover: (u8, u8, u8),
    danger_bg: (u8, u8, u8),
    danger_bdr: (u8, u8, u8),
    btn_bg: (u8, u8, u8),
    btn_hover: (u8, u8, u8),
    btn_bdr: (u8, u8, u8),
    divider: (u8, u8, u8),
    pill_bg: (u8, u8, u8),
    pill_bdr: (u8, u8, u8),
    sb_track: (u8, u8, u8),
    sb_thumb: (u8, u8, u8),
    focus_ring: (u8, u8, u8),
}

impl DlgPalette {
    fn for_mode(light: bool) -> Self {
        let th = theme::current_theme();
        Self::for_mode_accent(light, &th.accent)
    }

    fn for_mode_accent(light: bool, accent_hex: &str) -> Self {
        let raw_accent = theme::hex_to_rgb(accent_hex).unwrap_or((0, 120, 215));
        let bg = if light { (244, 244, 244) } else { (32, 32, 32) };
        let btn_bg = if light { (225, 225, 225) } else { (51, 51, 51) };
        let mut accent = theme::ensure_visible_on_bg(raw_accent, bg, 3.5);
        if theme::contrast_ratio_rgb(accent, btn_bg) < 3.5 {
            accent = theme::ensure_visible_on_bg(accent, btn_bg, 3.5);
        }
        let accent_hover = if light {
            (
                accent.0.saturating_sub(18),
                accent.1.saturating_sub(18),
                accent.2.saturating_sub(18),
            )
        } else {
            (
                accent.0.saturating_add(18),
                accent.1.saturating_add(18),
                accent.2.saturating_add(18),
            )
        };
        let accent_ink = theme::contrast_ink(accent);
        let danger = (209, 52, 56);
        let danger_hover = (227, 68, 72);

        if light {
            Self {
                bg,
                top_bg: (255, 255, 255),
                band_bg: (240, 240, 240),
                fg: (18, 18, 18),
                dim: (96, 96, 96),
                heading_fg: (0, 51, 153),
                accent,
                accent_hover,
                accent_ink,
                danger,
                danger_hover,
                danger_bg: (253, 236, 236),
                danger_bdr: (218, 108, 112),
                btn_bg,
                btn_hover: (229, 241, 251),
                btn_bdr: (173, 173, 173),
                divider: (212, 212, 212),
                pill_bg: (232, 232, 232),
                pill_bdr: (188, 188, 188),
                sb_track: (235, 235, 235),
                sb_thumb: (176, 176, 176),
                focus_ring: (0, 0, 0),
            }
        } else {
            Self {
                bg,
                top_bg: (43, 43, 43),
                band_bg: (32, 32, 32),
                fg: (242, 242, 242),
                dim: (166, 166, 166),
                heading_fg: (126, 196, 255),
                accent,
                accent_hover,
                accent_ink,
                danger,
                danger_hover,
                danger_bg: (66, 28, 30),
                danger_bdr: (196, 72, 76),
                btn_bg,
                btn_hover: (66, 66, 66),
                btn_bdr: (94, 94, 94),
                divider: (64, 64, 64),
                pill_bg: (45, 45, 45),
                pill_bdr: (82, 82, 82),
                sb_track: (38, 38, 38),
                sb_thumb: (102, 102, 102),
                focus_ring: (255, 255, 255),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtnStyle {
    Standard,
    Primary,
    Danger,
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: DlgRect,
    label: &str,
    scale: f32,
    pal: &DlgPalette,
    style: BtnStyle,
    focused: bool,
    hovered: bool,
    pressed: bool,
) {
    let bdr_px = (1.0 * scale).round().max(1.0) as i32;
    let focus_px = (2.0 * scale).round().max(1.0) as i32;
    let (asc, desc, _) = text.line_metrics(UI_LPX, scale, FontRole::UiRegular);

    let (bg, bdr, fg) = match style {
        BtnStyle::Primary => (
            if hovered { pal.accent_hover } else { pal.accent },
            if focused { pal.focus_ring } else { pal.accent },
            pal.accent_ink,
        ),
        BtnStyle::Danger => (
            if hovered { pal.danger_hover } else { pal.danger },
            if focused { pal.focus_ring } else { pal.danger },
            (255, 255, 255),
        ),
        BtnStyle::Standard => (
            if hovered { pal.btn_hover } else { pal.btn_bg },
            if focused || hovered {
                pal.accent
            } else {
                pal.btn_bdr
            },
            pal.fg,
        ),
    };
    let bg = if pressed { pressed_shade(bg, pal.accent, style) } else { bg };

    surf.fill_rect(r.x, r.y, r.w, r.h, bg);
    surf.stroke_rect(r.x, r.y, r.w, r.h, if focused { focus_px } else { bdr_px }, bdr);

    let tw = text.measure_width(label, UI_LPX, scale, FontRole::UiRegular);
    let tx = r.x + ((r.w - tw) / 2).max(bdr_px * 3);
    let ty = r.y + (r.h - (asc + desc)) / 2 + asc;
    surf.draw_text(
        text,
        tx,
        ty,
        r.x + r.w - bdr_px * 2,
        label,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        fg,
    );
}

/// Pressed-button fill: filled buttons darken, standard buttons take an accent tint.
fn pressed_shade(bg: (u8, u8, u8), accent: (u8, u8, u8), style: BtnStyle) -> (u8, u8, u8) {
    let mix = |a: u8, b: u8, t: f32| (f32::from(a) * (1.0 - t) + f32::from(b) * t).round() as u8;
    match style {
        BtnStyle::Standard => (mix(bg.0, accent.0, 0.3), mix(bg.1, accent.1, 0.3), mix(bg.2, accent.2, 0.3)),
        BtnStyle::Primary | BtnStyle::Danger => (mix(bg.0, 0, 0.18), mix(bg.1, 0, 0.18), mix(bg.2, 0, 0.18)),
    }
}

fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
) -> Vec<String> {
    if max_w <= 20 || s.is_empty() {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    for para in s.split('\n') {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, logical_px, scale, role) <= max_w {
                cur = cand;
            } else if cur.is_empty() {
                let mut part = String::new();
                for ch in word.chars() {
                    let mut next = part.clone();
                    next.push(ch);
                    if !part.is_empty()
                        && text.measure_width(&next, logical_px, scale, role) > max_w
                    {
                        out.push(part);
                        part = ch.to_string();
                    } else {
                        part = next;
                    }
                }
                cur = part;
            } else {
                out.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() || para.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

// ---------------------------------------------------------------------------
// Termination-safe modal loops
// ---------------------------------------------------------------------------

static DIALOG_ABORT: AtomicBool = AtomicBool::new(false);
const MAX_SIG: usize = 65;
#[allow(clippy::declare_interior_mutable_const)]
const PREV_INIT: AtomicUsize = AtomicUsize::new(0);
#[allow(clippy::declare_interior_mutable_const)]
const FLAGS_INIT: AtomicI32 = AtomicI32::new(0);
static PREV_HANDLER: [AtomicUsize; MAX_SIG] = [PREV_INIT; MAX_SIG];
static PREV_FLAGS: [AtomicI32; MAX_SIG] = [FLAGS_INIT; MAX_SIG];
static TERM_CHAIN: Once = Once::new();

/// Ask every open shared modal dialog to close (as Cancel) at its next loop tick.
/// Async-signal-safe: apps may call it from their own SIGTERM handler.
pub fn request_dialog_abort() {
    DIALOG_ABORT.store(true, Ordering::SeqCst);
}

/// `true` once a termination request reached the shared dialogs.
pub fn dialog_abort_requested() -> bool {
    DIALOG_ABORT.load(Ordering::SeqCst)
}

/// Reset the abort flag (e.g. after an app decided to keep running).
pub fn clear_dialog_abort() {
    DIALOG_ABORT.store(false, Ordering::SeqCst);
}

extern "C" fn chained_term_handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    DIALOG_ABORT.store(true, Ordering::SeqCst);
    let idx = sig as usize;
    if idx >= MAX_SIG {
        return;
    }
    let prev = PREV_HANDLER[idx].load(Ordering::SeqCst);
    if prev == libc::SIG_DFL || prev == libc::SIG_IGN || prev == 0 {
        return;
    }
    unsafe {
        if PREV_FLAGS[idx].load(Ordering::SeqCst) & libc::SA_SIGINFO != 0 {
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                std::mem::transmute(prev);
            f(sig, info, ctx);
        } else {
            let f: extern "C" fn(libc::c_int) = std::mem::transmute(prev);
            f(sig);
        }
    }
}

/// Chain the dialog-abort flag in front of the app's own handler for `sig`.
/// Only chains when the app installed a real handler (a `SIG_DFL` signal already ends the
/// process, a `SIG_IGN` one must stay ignored). Returns `true` if chained.
fn chain_signal(sig: libc::c_int) -> bool {
    let idx = sig as usize;
    if idx == 0 || idx >= MAX_SIG {
        return false;
    }
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 {
            return false;
        }
        let h = old.sa_sigaction;
        if h == libc::SIG_DFL || h == libc::SIG_IGN || h == chained_term_handler as *const () as usize {
            return false;
        }
        PREV_HANDLER[idx].store(h, Ordering::SeqCst);
        PREV_FLAGS[idx].store(old.sa_flags, Ordering::SeqCst);
        let mut new: libc::sigaction = std::mem::zeroed();
        new.sa_sigaction = chained_term_handler as *const () as usize;
        new.sa_mask = old.sa_mask;
        new.sa_flags = (old.sa_flags | libc::SA_SIGINFO) & !libc::SA_RESETHAND;
        libc::sigaction(sig, &new, std::ptr::null_mut()) == 0
    }
}

/// Make SIGTERM / SIGINT close open shared dialogs instead of leaving the nested modal loop
/// spinning while the app's main loop waits for it (once per process, lazily on first dialog).
pub fn ensure_term_chain() {
    TERM_CHAIN.call_once(|| {
        chain_signal(libc::SIGTERM);
        chain_signal(libc::SIGINT);
    });
}

/// Choose which window gets focus back when a modal closes: the transient parent when known,
/// else whatever had focus before the modal opened (never `None` / `PointerRoot` / root / self).
pub fn focus_restore_target(parent: Window, root: Window, prev_focus: Window, modal: Window) -> Option<Window> {
    let usable = |w: Window| w > 1 && w != root && w != modal;
    if usable(parent) {
        Some(parent)
    } else if usable(prev_focus) {
        Some(prev_focus)
    } else {
        None
    }
}

/// Track held mouse buttons from events on `win` (bit `n` = button `n`).
fn update_held_buttons(held: u32, ev: &Event, win: Window) -> u32 {
    match ev {
        Event::ButtonPress(bp) if bp.event == win && bp.detail < 32 => held | (1u32 << bp.detail),
        Event::ButtonRelease(br) if br.event == win && br.detail < 32 => held & !(1u32 << br.detail),
        _ => held,
    }
}

struct ModalWindow<'a> {
    conn: &'a RustConnection,
    win: Window,
    gc: u32,
    depth: u8,
    wm_protocols: u32,
    wm_delete_window: u32,
    surf: ShmSurface,
    root: Window,
    parent: Window,
    prev_focus: Window,
    held_buttons: u32,
    focused_once: bool,
}

impl<'a> ModalWindow<'a> {
    fn create(
        conn: &'a RustConnection,
        screen_num: usize,
        parent: Window,
        title: &str,
        logical_w: i32,
        logical_h: i32,
        scale: f32,
    ) -> Result<Self, String> {
        let eff_scale = scale.max(0.5);
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;

        let want_w = ((logical_w as f32) * eff_scale).round().max(260.0) as u32;
        let want_h = ((logical_h as f32) * eff_scale).round().max(130.0) as u32;

        // Center over parent window when available, else screen center.
        let (want_x, want_y) = if parent != 0 && parent != root {
            if let Some((px, py, pw, ph)) = window_geom::query_outer_geometry(conn, root, parent) {
                (
                    px + (pw as i32 - want_w as i32) / 2,
                    py + (ph as i32 - want_h as i32) / 2,
                )
            } else {
                (
                    (i32::from(screen.width_in_pixels) - want_w as i32) / 2,
                    (i32::from(screen.height_in_pixels) - want_h as i32) / 2,
                )
            }
        } else {
            (
                (i32::from(screen.width_in_pixels) - want_w as i32) / 2,
                (i32::from(screen.height_in_pixels) - want_h as i32) / 2,
            )
        };

        let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(
            conn,
            screen_num,
            want_x,
            want_y,
            want_w,
            want_h,
            240,
            120,
        );

        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE;

        let zfw = window_geom::create_zero_flicker_window(
            conn,
            screen_num,
            x,
            y,
            cw,
            ch,
            cw,
            ch,
            Some((cw, ch)),
            mask,
        )?;

        window_geom::set_window_title(conn, zfw.window, title);

        if parent != 0 && parent != root {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                zfw.window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[parent],
            );
        }
        if let (Ok(Ok(wt)), Ok(Ok(wd))) = (
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").map(|c| c.reply()),
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG")
                .map(|c| c.reply()),
        ) {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                zfw.window,
                wt.atom,
                AtomEnum::ATOM,
                &[wd.atom],
            );
        }

        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, cw, ch);
        ensure_term_chain();
        let prev_focus = conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.focus)
            .unwrap_or(0);

        Ok(Self {
            conn,
            win: zfw.window,
            gc: zfw.gc,
            depth: zfw.depth,
            wm_protocols: zfw.wm_protocols,
            wm_delete_window: zfw.wm_delete_window,
            surf,
            root,
            parent,
            prev_focus,
            held_buttons: 0,
            focused_once: false,
        })
    }

    fn map_and_present(&self) {
        let _ = self.conn.map_window(self.win);
        self.request_active(self.win);
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }

    /// Ask the window manager to activate `w` (`_NET_ACTIVE_WINDOW`, source = application).
    fn request_active(&self, w: Window) {
        let Ok(Ok(atom)) = self
            .conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .map(|c| c.reply())
        else {
            return;
        };
        let ev = ClientMessageEvent::new(32, w, atom.atom, [1u32, x11rb::CURRENT_TIME, self.win, 0, 0]);
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
    }

    /// Common per-event bookkeeping: focus the modal once it is actually mapped (setting
    /// focus on an unviewable window is a `BadMatch`), and track held buttons.
    fn note_event(&mut self, ev: &Event) {
        if let Event::MapNotify(m) = ev {
            if m.window == self.win && !self.focused_once {
                self.focused_once = true;
                let _ = self.conn.set_input_focus(InputFocus::PARENT, self.win, x11rb::CURRENT_TIME);
                let _ = self.conn.flush();
            }
        }
        self.held_buttons = update_held_buttons(self.held_buttons, ev, self.win);
    }

    /// Swallow the trailing `ButtonRelease` of a click that closed the modal, so it is not
    /// delivered to (and does not activate) the control under the pointer in the parent.
    /// Events for other windows read meanwhile go to `forward`.
    fn drain_held_buttons(&mut self, forward: &mut dyn FnMut(Event)) {
        if self.held_buttons == 0 {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        while self.held_buttons != 0 && Instant::now() < deadline {
            match self.conn.poll_for_event() {
                Ok(Some(ev)) => {
                    self.held_buttons = update_held_buttons(self.held_buttons, &ev, self.win);
                    if event_window(&ev) != Some(self.win) {
                        forward(ev);
                    }
                }
                Ok(None) => poll_x11(self.conn, 10),
                Err(_) => break,
            }
        }
        self.held_buttons = 0;
    }

    /// Give focus back to the parent (or the previously focused window) if it is still mapped.
    fn restore_focus(&self) {
        let Some(target) = focus_restore_target(self.parent, self.root, self.prev_focus, self.win) else {
            return;
        };
        let viewable = self
            .conn
            .get_window_attributes(target)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.map_state == MapState::VIEWABLE);
        if viewable {
            self.request_active(target);
            let _ = self.conn.set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME);
        }
    }

    fn present(&self) {
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }
}

impl Drop for ModalWindow<'_> {
    fn drop(&mut self) {
        self.drain_held_buttons(&mut |_| {});
        let _ = self.conn.unmap_window(self.win);
        self.surf.release(self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        self.restore_focus();
        let _ = self.conn.sync();
    }
}

fn poll_x11(conn: &RustConnection, timeout_ms: i32) {
    let mut pfd = libc::pollfd {
        fd: conn.stream().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe {
        libc::poll(&mut pfd, 1, timeout_ms);
    }
}

// ---------------------------------------------------------------------------
// Hosted modals: the app keeps serving its clipboard, sockets and other windows
// ---------------------------------------------------------------------------

/// Lets the app that opened a modal keep the rest of its work going while the dialog runs
/// its own event loop: X events the dialog does not use, and the app's own file descriptors.
///
/// The plain `show_*` functions use a host that drops foreign events and waits on nothing
/// but the X connection, which is the classic modal behaviour.
pub trait ModalHost {
    /// An X event the dialog did not use: a `SelectionRequest` for a selection the app
    /// owns, events for the app's other windows, input sent to the parent, and so on.
    /// Selection requests should be answered right away; the rest may be queued.
    fn foreign_event(&mut self, _ev: Event) {}

    /// Extra file descriptors to wait on next to the X connection. Asked again on every
    /// tick, so a socket server's changing client list is fine.
    fn wait_fds(&mut self, _fds: &mut Vec<RawFd>) {}

    /// Called after every wait (an extra descriptor became readable or the tick ran out).
    fn service(&mut self) {}

    /// `true` closes the dialog as Cancel at its next tick (the app is quitting).
    fn wants_close(&self) -> bool {
        false
    }
}

/// The classic modal: foreign events are dropped, only the X connection is watched.
struct NoHost;

impl ModalHost for NoHost {}

/// The window an event is addressed to, when it has one.
fn event_window(ev: &Event) -> Option<Window> {
    Some(match ev {
        Event::Expose(e) => e.window,
        Event::GraphicsExposure(e) => e.drawable,
        Event::NoExposure(e) => e.drawable,
        Event::KeyPress(e) => e.event,
        Event::KeyRelease(e) => e.event,
        Event::ButtonPress(e) => e.event,
        Event::ButtonRelease(e) => e.event,
        Event::MotionNotify(e) => e.event,
        Event::EnterNotify(e) => e.event,
        Event::LeaveNotify(e) => e.event,
        Event::FocusIn(e) => e.event,
        Event::FocusOut(e) => e.event,
        Event::MapNotify(e) => e.window,
        Event::UnmapNotify(e) => e.window,
        Event::ConfigureNotify(e) => e.window,
        Event::DestroyNotify(e) => e.window,
        Event::ReparentNotify(e) => e.window,
        Event::VisibilityNotify(e) => e.window,
        Event::PropertyNotify(e) => e.window,
        Event::ClientMessage(e) => e.window,
        Event::ShmCompletion(e) => e.drawable,
        _ => return None,
    })
}

/// Wait up to `timeout_ms` for the X connection or any of the host's descriptors, then let
/// the host service whatever became ready.
fn poll_x11_hosted(conn: &RustConnection, timeout_ms: i32, host: &mut dyn ModalHost, fds: &mut Vec<RawFd>) {
    fds.clear();
    host.wait_fds(fds);
    let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(fds.len() + 1);
    pfds.push(libc::pollfd {
        fd: conn.stream().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    pfds.extend(fds.iter().filter(|&&fd| fd >= 0).map(|&fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }));
    unsafe {
        libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
    }
    host.service();
}

// ===========================================================================
// 1. Unsaved Changes Confirmation Dialog ("Save" / "Don't Save" / "Cancel")
// ===========================================================================

/// Render the Unsaved Changes dialog into an existing `ShmSurface` and return button rects.
#[allow(clippy::too_many_arguments)]
fn render_unsaved_inner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    doc_name: &str,
    focused_btn: usize,
    hovered_btn: Option<usize>,
    pressed_btn: Option<usize>,
) -> [DlgRect; 3] {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pal = DlgPalette::for_mode(light);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let bdr_px = s(1).max(1);
    let band_h = s(50);
    let top_h = (h - band_h).max(s(60));

    surf.fill_rect(0, 0, w, top_h, pal.top_bg);
    surf.fill_rect(0, top_h, w, h - top_h, pal.band_bg);
    surf.fill_rect(0, top_h, w, bdr_px, pal.divider);

    let message = crate::i18n::tr("Do you want to save changes to {doc}?").replace("{doc}", doc_name);
    let msg_lpx = 11.5 * PT_TO_PX;
    let max_text_w = (w - s(40)).max(s(120));
    let lines = wrap_lines(text, &message, msg_lpx, scale, FontRole::UiRegular, max_text_w);
    let (m_asc, _, m_lh) = text.line_metrics(msg_lpx, scale, FontRole::UiRegular);
    let step_y = m_lh + s(4);
    let total_h = (lines.len() as i32) * step_y - s(4);
    let mut y = ((top_h - total_h) / 2).max(s(18));
    for line in &lines {
        surf.draw_text(
            text,
            s(20),
            y + m_asc,
            w - s(16),
            line,
            msg_lpx,
            scale,
            FontRole::UiRegular,
            pal.heading_fg,
        );
        y += step_y;
    }

    let labels = [
        crate::i18n::tr("Save"),
        crate::i18n::tr("Don't Save"),
        crate::i18n::tr("Cancel"),
    ];
    let bh = s(28);
    let by = top_h + (band_h - bh) / 2;
    let gap = s(8);
    let w_save = (text.measure_width(labels[0], UI_LPX, scale, FontRole::UiRegular) + s(28))
        .max(s(80));
    let w_dont = (text.measure_width(labels[1], UI_LPX, scale, FontRole::UiRegular) + s(28))
        .max(s(96));
    let w_cancel = (text.measure_width(labels[2], UI_LPX, scale, FontRole::UiRegular) + s(28))
        .max(s(80));
    let x_cancel = w - s(16) - w_cancel;
    let x_dont = x_cancel - gap - w_dont;
    let x_save = x_dont - gap - w_save;

    let rects = [
        DlgRect::new(x_save, by, w_save, bh),
        DlgRect::new(x_dont, by, w_dont, bh),
        DlgRect::new(x_cancel, by, w_cancel, bh),
    ];
    for i in 0..3 {
        draw_button(
            surf,
            text,
            rects[i],
            labels[i],
            scale,
            &pal,
            if i == 0 {
                BtnStyle::Primary
            } else {
                BtnStyle::Standard
            },
            focused_btn == i,
            hovered_btn == Some(i),
            pressed_btn == Some(i),
        );
    }
    rects
}

/// Deterministically render the Unsaved Changes dialog into `surf` (useful for tests & `--shot`).
#[allow(clippy::too_many_arguments)]
pub fn render_unsaved_changes_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    doc_name: &str,
    focused_btn: usize,
    hovered_btn: Option<usize>,
) {
    let _ = render_unsaved_inner(surf, text, scale, light, doc_name, focused_btn, hovered_btn, None);
}

/// Show a native modal Unsaved Changes dialog (`"Do you want to save changes to <doc_name>?"`)
/// with `[Save]` (`Enter`/`S`), `[Don't Save]` (`N`/`D`), and `[Cancel]` (`Esc`/`X`).
#[allow(clippy::too_many_arguments)]
pub fn show_unsaved_changes_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    doc_name: &str,
    on_parent_expose: &mut dyn FnMut(),
) -> UnsavedChoice {
    show_unsaved_changes_dialog_hosted(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        doc_name,
        on_parent_expose,
        &mut NoHost,
    )
}

/// [`show_unsaved_changes_dialog`] for apps that must stay responsive while it is open:
/// every X event the dialog does not use goes to `host` (in arrival order), and the
/// host's descriptors are waited on and serviced on every tick.
#[allow(clippy::too_many_arguments)]
pub fn show_unsaved_changes_dialog_hosted(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    doc_name: &str,
    on_parent_expose: &mut dyn FnMut(),
    host: &mut dyn ModalHost,
) -> UnsavedChoice {
    let eff_scale = scale.max(0.5);
    let s = |v: i32| ((v as f32) * eff_scale).round() as i32;
    let w_save = (text.measure_width(crate::i18n::tr("Save"), UI_LPX, eff_scale, FontRole::UiRegular) + s(28))
        .max(s(80));
    let w_dont = (text.measure_width(crate::i18n::tr("Don't Save"), UI_LPX, eff_scale, FontRole::UiRegular) + s(28))
        .max(s(96));
    let w_cancel = (text.measure_width(crate::i18n::tr("Cancel"), UI_LPX, eff_scale, FontRole::UiRegular) + s(28))
        .max(s(80));
    let min_btn_log_w = (((w_save + w_dont + w_cancel + s(16) + s(32)) as f32) / eff_scale).ceil() as i32;
    let log_w = 436.max(min_btn_log_w);
    let msg = crate::i18n::tr("Do you want to save changes to {doc}?").replace("{doc}", doc_name);
    let msg_lpx = 11.5 * PT_TO_PX;
    let lines = wrap_lines(text, &msg, msg_lpx, eff_scale, FontRole::UiRegular, s(log_w - 40));
    let (_, _, msg_lh) = text.line_metrics(msg_lpx, eff_scale, FontRole::UiRegular);
    let block_h = ((lines.len() as i32) * (msg_lh + s(4))).max(s(28));
    let log_h = ((block_h as f32 / eff_scale).ceil() as i32 + 104).clamp(150, 290);

    let Ok(mut mw) = ModalWindow::create(conn, screen_num, parent, crate::i18n::tr("Unsaved Changes"), log_w, log_h, eff_scale) else {
        return UnsavedChoice::Cancel;
    };

    let pkeys = PhysicalKeys::from_connection(conn);
    let mut focused: usize = 0; // 0 = Save (default), 1 = Don't Save, 2 = Cancel
    let mut hovered: Option<usize> = None;
    let mut click = ButtonClick::default();

    let mut btn_rects = render_unsaved_inner(&mut mw.surf, text, eff_scale, light, doc_name, focused, hovered, click.shown(hovered));
    mw.map_and_present();

    let mut choice = UnsavedChoice::Cancel;
    let mut open = true;
    let mut host_fds: Vec<RawFd> = Vec::new();
    while open {
        if dialog_abort_requested() || host.wants_close() {
            break;
        }
        let mut dirty = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    // The display is gone: end like Cancel instead of spinning.
                    open = false;
                    break;
                }
            };
            mw.note_event(&ev);
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == parent && e.count == 0 => {
                    on_parent_expose();
                }
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == mw.wm_protocols && cm.data.as_data32()[0] == mw.wm_delete_window {
                        choice = UnsavedChoice::Cancel;
                        open = false;
                    }
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let nh = btn_rects
                        .iter()
                        .position(|r| r.contains(i32::from(m.event_x), i32::from(m.event_y)));
                    if nh != hovered {
                        hovered = nh;
                        dirty = true;
                    }
                }
                Event::LeaveNotify(l) if l.event == mw.win => {
                    if hovered.is_some() {
                        hovered = None;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win && bp.detail == 1 => {
                    click.press(hit_index(&btn_rects, i32::from(bp.event_x), i32::from(bp.event_y)));
                    dirty |= click.is_armed();
                }
                Event::ButtonRelease(br) if br.event == mw.win && br.detail == 1 => {
                    let was_armed = click.is_armed();
                    let hit = hit_index(&btn_rects, i32::from(br.event_x), i32::from(br.event_y));
                    dirty |= was_armed;
                    if let Some(idx) = click.release(hit) {
                        choice = match idx {
                            0 => UnsavedChoice::Save,
                            1 => UnsavedChoice::DontSave,
                            _ => UnsavedChoice::Cancel,
                        };
                        open = false;
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    match ks {
                        XK_ESCAPE => {
                            choice = UnsavedChoice::Cancel;
                            open = false;
                        }
                        XK_RETURN | XK_KP_ENTER | XK_SPACE => {
                            choice = match focused {
                                0 => UnsavedChoice::Save,
                                1 => UnsavedChoice::DontSave,
                                _ => UnsavedChoice::Cancel,
                            };
                            open = false;
                        }
                        XK_LEFT => {
                            focused = (focused + 2) % 3;
                            dirty = true;
                        }
                        XK_RIGHT => {
                            focused = (focused + 1) % 3;
                            dirty = true;
                        }
                        XK_TAB => {
                            focused = if shift {
                                (focused + 2) % 3
                            } else {
                                (focused + 1) % 3
                            };
                            dirty = true;
                        }
                        0x0073 | 0x0053 => {
                            // S
                            choice = UnsavedChoice::Save;
                            open = false;
                        }
                        0x006e | 0x004e | 0x0064 | 0x0044 => {
                            // N / D
                            choice = UnsavedChoice::DontSave;
                            open = false;
                        }
                        _ => {}
                    }
                }
                other => {
                    if event_window(&other) != Some(mw.win) {
                        host.foreign_event(other);
                    }
                }
            }
        }
        if !open {
            break;
        }
        if dirty {
            btn_rects = render_unsaved_inner(&mut mw.surf, text, eff_scale, light, doc_name, focused, hovered, click.shown(hovered));
            mw.present();
        }
        poll_x11_hosted(conn, 16, host, &mut host_fds);
    }

    mw.drain_held_buttons(&mut |ev| host.foreign_event(ev));
    drop(mw);
    on_parent_expose();
    shm_surface::trim_heap();
    choice
}

// ===========================================================================
// 2. Reusable Confirmation Dialog (Normal & Red Danger Mode)
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn render_confirm_inner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    opts: &ConfirmOpts<'_>,
    focused_btn: usize,
    hovered_btn: Option<usize>,
    pressed_btn: Option<usize>,
) -> [DlgRect; 2] {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pal = DlgPalette::for_mode(light);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let bdr_px = s(1).max(1);
    let band_h = s(52);
    let top_h = (h - band_h).max(s(80));

    let body_bg = if opts.danger { pal.danger_bg } else { pal.top_bg };
    surf.fill_rect(0, 0, w, top_h, body_bg);
    if opts.danger {
        // Left crimson danger accent bar
        surf.fill_rect(0, 0, s(5).max(3), top_h, pal.danger);
    }
    surf.fill_rect(0, top_h, w, h - top_h, pal.band_bg);
    surf.fill_rect(
        0,
        top_h,
        w,
        bdr_px,
        if opts.danger { pal.danger_bdr } else { pal.divider },
    );

    let pad_x = s(22);
    let mut y = s(20);
    let max_w = (w - pad_x * 2).max(s(120));

    if !opts.heading.is_empty() {
        let head_lpx = 11.5 * PT_TO_PX;
        let (h_asc, _, h_lh) = text.line_metrics(head_lpx, scale, FontRole::UiBold);
        let h_col = if opts.danger { pal.danger } else { pal.heading_fg };
        let h_lines = wrap_lines(text, opts.heading, head_lpx, scale, FontRole::UiBold, max_w);
        for line in &h_lines {
            surf.draw_text(
                text,
                pad_x,
                y + h_asc,
                w - pad_x,
                line,
                head_lpx,
                scale,
                FontRole::UiBold,
                h_col,
            );
            y += h_lh + s(3);
        }
        y += s(6);
    }

    if !opts.body.is_empty() {
        let body_lpx = 9.5 * PT_TO_PX;
        let (b_asc, _, b_lh) = text.line_metrics(body_lpx, scale, FontRole::UiRegular);
        let b_lines = wrap_lines(text, opts.body, body_lpx, scale, FontRole::UiRegular, max_w);
        for line in &b_lines {
            surf.draw_text(
                text,
                pad_x,
                y + b_asc,
                w - pad_x,
                line,
                body_lpx,
                scale,
                FontRole::UiRegular,
                pal.fg,
            );
            y += b_lh + s(3);
        }
    }

    let confirm_lbl = if opts.confirm_label.is_empty() {
        crate::i18n::tr("OK")
    } else {
        opts.confirm_label
    };
    let cancel_lbl = if opts.cancel_label.is_empty() {
        crate::i18n::tr("Cancel")
    } else {
        opts.cancel_label
    };

    let bh = s(28);
    let by = top_h + (band_h - bh) / 2;
    let gap = s(8);
    let w_cancel = (text.measure_width(cancel_lbl, UI_LPX, scale, FontRole::UiRegular) + s(28))
        .max(s(84));
    let w_confirm = (text.measure_width(confirm_lbl, UI_LPX, scale, FontRole::UiRegular) + s(28))
        .max(s(84));
    let x_cancel = w - s(16) - w_cancel;
    let x_confirm = x_cancel - gap - w_confirm;

    let rects = [
        DlgRect::new(x_confirm, by, w_confirm, bh),
        DlgRect::new(x_cancel, by, w_cancel, bh),
    ];

    draw_button(
        surf,
        text,
        rects[0],
        confirm_lbl,
        scale,
        &pal,
        if opts.danger {
            BtnStyle::Danger
        } else {
            BtnStyle::Primary
        },
        focused_btn == 0,
        hovered_btn == Some(0),
        pressed_btn == Some(0),
    );
    draw_button(
        surf,
        text,
        rects[1],
        cancel_lbl,
        scale,
        &pal,
        BtnStyle::Standard,
        focused_btn == 1,
        hovered_btn == Some(1),
        pressed_btn == Some(1),
    );
    rects
}

/// Deterministically render a confirmation dialog into `surf`.
#[allow(clippy::too_many_arguments)]
pub fn render_confirm_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    opts: &ConfirmOpts<'_>,
    focused_btn: usize,
    hovered_btn: Option<usize>,
) {
    let _ = render_confirm_inner(surf, text, scale, light, opts, focused_btn, hovered_btn, None);
}

/// Show a reusable confirmation dialog (`true` if confirmed, `false` if cancelled).
///
/// In `danger` mode, renders a red warning treatment and focuses Cancel by default so an
/// accidental `Enter` cannot trigger a destructive action.
#[allow(clippy::too_many_arguments)]
pub fn show_confirm_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    opts: &ConfirmOpts<'_>,
    on_parent_expose: &mut dyn FnMut(),
) -> bool {
    let eff_scale = scale.max(0.5);
    let s = |v: i32| ((v as f32) * eff_scale).round() as i32;
    let log_w = 460;
    let max_w = s(log_w - 44);

    let head_lpx = 11.5 * PT_TO_PX;
    let body_lpx = 9.5 * PT_TO_PX;
    let (_, _, h_lh) = text.line_metrics(head_lpx, eff_scale, FontRole::UiBold);
    let (_, _, b_lh) = text.line_metrics(body_lpx, eff_scale, FontRole::UiRegular);
    let h_cnt = if opts.heading.is_empty() {
        0
    } else {
        wrap_lines(text, opts.heading, head_lpx, eff_scale, FontRole::UiBold, max_w).len() as i32
    };
    let b_cnt = if opts.body.is_empty() {
        0
    } else {
        wrap_lines(text, opts.body, body_lpx, eff_scale, FontRole::UiRegular, max_w).len() as i32
    };
    let content_px = h_cnt * (h_lh + s(3)) + b_cnt * (b_lh + s(3)) + s(112);
    let log_h = ((content_px as f32 / eff_scale).ceil() as i32).clamp(160, 420);

    let title = if opts.title.is_empty() {
        crate::i18n::tr("Confirm")
    } else {
        opts.title
    };
    let Ok(mut mw) = ModalWindow::create(conn, screen_num, parent, title, log_w, log_h, eff_scale) else {
        return false;
    };

    let pkeys = PhysicalKeys::from_connection(conn);
    // Safe default: Cancel focused on danger dialogs, Confirm focused on normal dialogs.
    let mut focused: usize = if opts.danger { 1 } else { 0 };
    let mut hovered: Option<usize> = None;
    let mut click = ButtonClick::default();

    let mut btn_rects =
        render_confirm_inner(&mut mw.surf, text, eff_scale, light, opts, focused, hovered, click.shown(hovered));
    mw.map_and_present();

    let mut confirmed = false;
    let mut open = true;
    while open {
        if dialog_abort_requested() {
            break;
        }
        let mut dirty = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    // The display is gone: end like Cancel instead of spinning.
                    open = false;
                    break;
                }
            };
            mw.note_event(&ev);
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == parent && e.count == 0 => {
                    on_parent_expose();
                }
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == mw.wm_protocols && cm.data.as_data32()[0] == mw.wm_delete_window {
                        confirmed = false;
                        open = false;
                    }
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let nh = btn_rects
                        .iter()
                        .position(|r| r.contains(i32::from(m.event_x), i32::from(m.event_y)));
                    if nh != hovered {
                        hovered = nh;
                        dirty = true;
                    }
                }
                Event::LeaveNotify(l) if l.event == mw.win => {
                    if hovered.is_some() {
                        hovered = None;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win && bp.detail == 1 => {
                    click.press(hit_index(&btn_rects, i32::from(bp.event_x), i32::from(bp.event_y)));
                    dirty |= click.is_armed();
                }
                Event::ButtonRelease(br) if br.event == mw.win && br.detail == 1 => {
                    let was_armed = click.is_armed();
                    let hit = hit_index(&btn_rects, i32::from(br.event_x), i32::from(br.event_y));
                    dirty |= was_armed;
                    if let Some(idx) = click.release(hit) {
                        confirmed = idx == 0;
                        open = false;
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    match ks {
                        XK_ESCAPE => {
                            confirmed = false;
                            open = false;
                        }
                        XK_RETURN | XK_KP_ENTER | XK_SPACE => {
                            confirmed = focused == 0;
                            open = false;
                        }
                        XK_LEFT | XK_RIGHT | XK_TAB => {
                            focused = 1 - focused;
                            dirty = true;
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
            btn_rects =
                render_confirm_inner(&mut mw.surf, text, eff_scale, light, opts, focused, hovered, click.shown(hovered));
            mw.present();
        }
        poll_x11(conn, 16);
    }

    drop(mw);
    on_parent_expose();
    shm_surface::trim_heap();
    confirmed
}

// ===========================================================================
// 3. About Dialog (1:1 with `nfua_common/qt/about.py`)
// ===========================================================================

struct ScrollRenderInfo {
    ok_rect: DlgRect,
    sb_track: Option<DlgRect>,
    sb_thumb: Option<DlgRect>,
    max_scroll: i32,
}

#[allow(clippy::too_many_arguments)]
fn render_about_inner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    info: &AboutInfo<'_>,
    scroll_px: &mut i32,
    hover_ok: bool,
    pressed_ok: bool,
) -> ScrollRenderInfo {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pal = DlgPalette::for_mode(light);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let bdr_px = s(1).max(1);

    surf.clear(pal.bg);

    let pad_x = s(24);
    let mut y = s(22);

    // Header: strict 90° sharp 3×3 NFUA emblem + App name + Version badge + Summary
    let logo_sz = s(48);
    draw_nfua_logo_3x3(surf, pad_x, y, logo_sz);

    let hx = pad_x + logo_sz + s(16);
    let title_lpx = 13.5 * PT_TO_PX;
    let (t_asc, t_desc, _) = text.line_metrics(title_lpx, scale, FontRole::UiBold);
    let app_label = if info.app_name.is_empty() {
        crate::i18n::tr("About")
    } else {
        info.app_name
    };
    let title_w = surf.draw_text(
        text,
        hx,
        y + t_asc,
        w - pad_x,
        app_label,
        title_lpx,
        scale,
        FontRole::UiBold,
        pal.fg,
    );

    if !info.version.is_empty() {
        let ver_lpx = 8.5 * PT_TO_PX;
        let (v_asc, v_desc, _) = text.line_metrics(ver_lpx, scale, FontRole::UiBold);
        let vw = text.measure_width(info.version, ver_lpx, scale, FontRole::UiBold);
        let pill_w = vw + s(16);
        let pill_h = (v_asc + v_desc) + s(6);
        let pill_x = (hx + title_w + s(10)).min(w - pad_x - pill_w);
        let pill_y = y + ((t_asc + t_desc) - pill_h) / 2;
        surf.fill_rect(pill_x, pill_y, pill_w, pill_h, pal.pill_bg);
        surf.stroke_rect(pill_x, pill_y, pill_w, pill_h, bdr_px, pal.pill_bdr);
        surf.draw_text(
            text,
            pill_x + s(8),
            pill_y + (pill_h - (v_asc + v_desc)) / 2 + v_asc,
            pill_x + pill_w - s(4),
            info.version,
            ver_lpx,
            scale,
            FontRole::UiBold,
            pal.dim,
        );
    }

    let mut sy = y + (t_asc + t_desc) + s(6);
    if !info.summary.is_empty() {
        let sum_lpx = 9.5 * PT_TO_PX;
        let (s_asc, _, s_lh) = text.line_metrics(sum_lpx, scale, FontRole::UiRegular);
        let sum_lines = wrap_lines(
            text,
            info.summary,
            sum_lpx,
            scale,
            FontRole::UiRegular,
            (w - hx - pad_x).max(s(120)),
        );
        for line in &sum_lines {
            surf.draw_text(
                text,
                hx,
                sy + s_asc,
                w - pad_x,
                line,
                sum_lpx,
                scale,
                FontRole::UiRegular,
                pal.fg,
            );
            sy += s_lh + s(2);
        }
    }
    y = sy.max(y + logo_sz) + s(13);

    // Feature bullets
    let feat_lpx = 9.0 * PT_TO_PX;
    let (f_asc, _, f_lh) = text.line_metrics(feat_lpx, scale, FontRole::UiRegular);
    for bullet in info.bullets {
        if bullet.trim().is_empty() {
            continue;
        }
        surf.draw_text(
            text,
            pad_x + s(2),
            y + f_asc,
            pad_x + s(18),
            "\u{2022}",
            feat_lpx,
            scale,
            FontRole::UiBold,
            pal.accent,
        );
        let blines = wrap_lines(
            text,
            bullet,
            feat_lpx,
            scale,
            FontRole::UiRegular,
            (w - pad_x * 2 - s(16)).max(s(120)),
        );
        for line in &blines {
            surf.draw_text(
                text,
                pad_x + s(16),
                y + f_asc,
                w - pad_x,
                line,
                feat_lpx,
                scale,
                FontRole::UiRegular,
                pal.fg,
            );
            y += f_lh + s(2);
        }
        y += s(4);
    }

    // Horizontal divider
    y += s(4);
    surf.fill_rect(pad_x, y, w - pad_x * 2, bdr_px, pal.divider);
    y += s(11);

    // Reserve footer + OK button band at bottom
    let has_footer = !info.footer.trim().is_empty();
    let footer_h = if has_footer { s(74) } else { s(52) };
    let foot_y = h - footer_h;

    let mut sb_track = None;
    let mut sb_thumb = None;
    let mut max_scroll = 0i32;

    if !info.shortcuts.is_empty() {
        let sec_lpx = 9.5 * PT_TO_PX;
        let (sh_asc, _, sh_lh) = text.line_metrics(sec_lpx, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            pad_x,
            y + sh_asc,
            w - pad_x,
            crate::i18n::tr("Keyboard Shortcuts"),
            sec_lpx,
            scale,
            FontRole::UiBold,
            pal.fg,
        );
        y += sh_lh + s(8);

        let list_rect = DlgRect::new(pad_x, y, w - pad_x * 2, (foot_y - y - s(6)).max(s(60)));
        let key_lpx = 8.5 * PT_TO_PX;
        let (k_asc, k_desc, _) = text.line_metrics(key_lpx, scale, FontRole::Mono);
        let mut max_key_w = s(96);
        for (keys, _) in info.shortcuts {
            let kw = text.measure_width(keys, key_lpx, scale, FontRole::Mono) + s(16);
            max_key_w = max_key_w.max(kw);
        }
        max_key_w = max_key_w.min(list_rect.w / 2);

        let sb_w = s(12);
        let desc_x = list_rect.x + max_key_w + s(12);
        let desc_max_w = (list_rect.x + list_rect.w - sb_w - s(6) - desc_x).max(s(80));
        let base_row_h = (k_asc + k_desc + s(10)).max(f_lh + s(8));
        let row_gap = s(5);

        let mut rows = Vec::with_capacity(info.shortcuts.len());
        let mut total_h = 0i32;
        for (_, desc) in info.shortcuts {
            let dlines = wrap_lines(text, desc, feat_lpx, scale, FontRole::UiRegular, desc_max_w);
            let rh = base_row_h.max((dlines.len() as i32) * (f_lh + s(2)) + s(4));
            rows.push((rh, dlines));
            total_h += rh + row_gap;
        }
        max_scroll = (total_h - list_rect.h).max(0);
        *scroll_px = (*scroll_px).clamp(0, max_scroll);

        let mut cy = list_rect.y - *scroll_px;
        for (idx, (keys, _)) in info.shortcuts.iter().enumerate() {
            let (rh, ref dlines) = rows[idx];
            if cy >= list_rect.y - s(2) && cy + rh <= list_rect.y + list_rect.h + s(2) {
                let kw = (text.measure_width(keys, key_lpx, scale, FontRole::Mono) + s(14))
                    .min(max_key_w);
                let kh = (k_asc + k_desc) + s(6);
                let ky = cy + (rh - kh) / 2;
                surf.fill_rect(list_rect.x, ky, kw, kh, pal.pill_bg);
                surf.stroke_rect(list_rect.x, ky, kw, kh, bdr_px, pal.pill_bdr);
                surf.draw_text(
                    text,
                    list_rect.x + s(7),
                    ky + (kh - (k_asc + k_desc)) / 2 + k_asc,
                    list_rect.x + kw - s(4),
                    keys,
                    key_lpx,
                    scale,
                    FontRole::Mono,
                    pal.fg,
                );

                let d_total_h = (dlines.len() as i32) * (f_lh + s(2)) - s(2);
                let mut dy = cy + (rh - d_total_h) / 2;
                for dl in dlines {
                    surf.draw_text(
                        text,
                        desc_x,
                        dy + f_asc,
                        desc_x + desc_max_w,
                        dl,
                        feat_lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.fg,
                    );
                    dy += f_lh + s(2);
                }
            }
            cy += rh + row_gap;
        }

        if max_scroll > 0 {
            let tr = DlgRect::new(list_rect.x + list_rect.w - sb_w, list_rect.y, sb_w, list_rect.h);
            surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.sb_track);
            let th = crate::scrollbar::clamp_len(
                ((list_rect.h as f32 / total_h.max(1) as f32) * tr.h as f32).round() as i32,
                s(24),
                tr.h,
            );
            let avail = (tr.h - th).max(0);
            let ty = tr.y + ((*scroll_px as f32 / max_scroll as f32) * avail as f32).round() as i32;
            let thumb = DlgRect::new(tr.x + s(2), ty, (tr.w - s(4)).max(4), th);
            surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, pal.sb_thumb);
            sb_track = Some(tr);
            sb_thumb = Some(thumb);
        }
    }

    // Footer band + OK button
    surf.fill_rect(0, foot_y, w, footer_h, pal.bg);
    if has_footer {
        surf.fill_rect(pad_x, foot_y + s(2), w - pad_x * 2, bdr_px, pal.divider);
        let foot_lpx = 8.5 * PT_TO_PX;
        let (e_asc, _, _) = text.line_metrics(foot_lpx, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad_x,
            foot_y + s(10) + e_asc,
            w - pad_x,
            info.footer,
            foot_lpx,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    }

    let ok_lbl = crate::i18n::tr("OK");
    let ok_w = (text.measure_width(ok_lbl, UI_LPX, scale, FontRole::UiRegular) + s(28)).max(s(84));
    let ok_h = s(28);
    let ok_rect = DlgRect::new(w - pad_x - ok_w, h - s(16) - ok_h, ok_w, ok_h);
    draw_button(
        surf,
        text,
        ok_rect,
        ok_lbl,
        scale,
        &pal,
        BtnStyle::Primary,
        true,
        hover_ok,
        pressed_ok,
    );

    ScrollRenderInfo {
        ok_rect,
        sb_track,
        sb_thumb,
        max_scroll,
    }
}

/// Deterministically render the About dialog into `surf`.
#[allow(clippy::too_many_arguments)]
pub fn render_about_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    info: &AboutInfo<'_>,
    scroll_px: i32,
    hover_ok: bool,
) {
    let mut sp = scroll_px;
    let _ = render_about_inner(surf, text, scale, light, info, &mut sp, hover_ok, false);
}

/// Show the standard NFUA OS About dialog (`Esc`/`Enter`/`OK`/close button dismisses).
#[allow(clippy::too_many_arguments)]
pub fn show_about_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    info: &AboutInfo<'_>,
    on_parent_expose: &mut dyn FnMut(),
) {
    let eff_scale = scale.max(0.5);
    let log_w = 580;
    let base_h = 150
        + (info.bullets.len() as i32) * 28
        + if info.shortcuts.is_empty() {
            0
        } else {
            50 + ((info.shortcuts.len() as i32) * 30).min(300)
        }
        + if info.footer.trim().is_empty() { 40 } else { 66 };
    let log_h = base_h.clamp(240, 680);

    let win_title = if info.app_name.is_empty() {
        crate::i18n::tr("About").to_string()
    } else if info.app_name.to_ascii_lowercase().starts_with("about ") {
        info.app_name.to_string()
    } else {
        format!("{} {}", crate::i18n::tr("About"), info.app_name)
    };

    let Ok(mut mw) = ModalWindow::create(conn, screen_num, parent, &win_title, log_w, log_h, eff_scale) else {
        return;
    };

    let pkeys = PhysicalKeys::from_connection(conn);
    let mut scroll_px = 0i32;
    let mut hover_ok = false;
    let mut ok_click = ButtonClick::default();
    let mut dragging_sb: Option<i32> = None;

    let mut info_r = render_about_inner(&mut mw.surf, text, eff_scale, light, info, &mut scroll_px, hover_ok, ok_click.is_armed() && hover_ok);
    mw.map_and_present();

    let scroll_step = ((36.0 * eff_scale).round() as i32).max(16);
    let wheel_step = ((18.0 * eff_scale).round() as i32).max(8);
    let page_step = ((180.0 * eff_scale).round() as i32).max(80);

    let mut open = true;
    while open {
        if dialog_abort_requested() {
            break;
        }
        let mut dirty = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    // The display is gone: end like Cancel instead of spinning.
                    open = false;
                    break;
                }
            };
            mw.note_event(&ev);
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => dirty = true,
                Event::Expose(e) if e.window == parent && e.count == 0 => on_parent_expose(),
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == mw.wm_protocols && cm.data.as_data32()[0] == mw.wm_delete_window {
                        open = false;
                    }
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let (px, py) = (i32::from(m.event_x), i32::from(m.event_y));
                    if let (Some(grab_off), Some(tr), Some(th)) =
                        (dragging_sb, info_r.sb_track, info_r.sb_thumb)
                    {
                        let avail = (tr.h - th.h).max(1);
                        let rel = (py - tr.y - grab_off).clamp(0, avail);
                        let ns = ((rel as f32 / avail as f32) * info_r.max_scroll as f32).round() as i32;
                        if ns != scroll_px {
                            scroll_px = ns;
                            dirty = true;
                        }
                    } else {
                        let nh = info_r.ok_rect.contains(px, py);
                        if nh != hover_ok {
                            hover_ok = nh;
                            dirty = true;
                        }
                    }
                }
                Event::LeaveNotify(l) if l.event == mw.win => {
                    if hover_ok && dragging_sb.is_none() {
                        hover_ok = false;
                        dirty = true;
                    }
                }
                Event::ButtonRelease(br) if br.event == mw.win && br.detail == 1 => {
                    dragging_sb = None;
                    if ok_click.is_armed() {
                        dirty = true;
                        let hit = hit_index(&[info_r.ok_rect], i32::from(br.event_x), i32::from(br.event_y));
                        if ok_click.release(hit).is_some() {
                            open = false;
                        }
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win => {
                    let (px, py) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    if bp.detail == 1 {
                        if info_r.ok_rect.contains(px, py) {
                            ok_click.press(Some(0));
                            dirty = true;
                        } else if let Some(th) = info_r.sb_thumb {
                            if th.contains(px, py) {
                                dragging_sb = Some(py - th.y);
                            } else if let Some(tr) = info_r.sb_track {
                                if tr.contains(px, py) {
                                    let avail = (tr.h - th.h).max(1);
                                    let rel = (py - tr.y - th.h / 2).clamp(0, avail);
                                    scroll_px = ((rel as f32 / avail as f32) * info_r.max_scroll as f32).round() as i32;
                                    dirty = true;
                                }
                            }
                        }
                    } else if matches!(bp.detail, 4 | 5) && info_r.max_scroll > 0 {
                        let dir = if bp.detail == 4 { 1 } else { -1 };
                        let ns = (scroll_px - dir * wheel_step).clamp(0, info_r.max_scroll);
                        if ns != scroll_px {
                            scroll_px = ns;
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    match ks {
                        XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE => open = false,
                        XK_UP => {
                            let ns = (scroll_px - scroll_step).clamp(0, info_r.max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_DOWN => {
                            let ns = (scroll_px + scroll_step).clamp(0, info_r.max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_PAGE_UP => {
                            let ns = (scroll_px - page_step).clamp(0, info_r.max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_PAGE_DOWN => {
                            let ns = (scroll_px + page_step).clamp(0, info_r.max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_HOME => {
                            if scroll_px != 0 {
                                scroll_px = 0;
                                dirty = true;
                            }
                        }
                        XK_END if scroll_px != info_r.max_scroll => {
                            scroll_px = info_r.max_scroll;
                            dirty = true;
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
            info_r = render_about_inner(&mut mw.surf, text, eff_scale, light, info, &mut scroll_px, hover_ok, ok_click.is_armed() && hover_ok);
            mw.present();
        }
        poll_x11(conn, 16);
    }

    drop(mw);
    on_parent_expose();
    shm_surface::trim_heap();
}

// ===========================================================================
// 4. Grouped 2-Column Scrollable Keyboard Shortcuts Modal
// ===========================================================================

enum ShortcutRow<'a> {
    Heading(&'a str),
    Item(&'a str, Vec<String>),
}

#[allow(clippy::too_many_arguments)]
fn render_shortcuts_inner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    title: &str,
    sections: &[(&str, &[(&str, &str)])],
    scroll_px: &mut i32,
    hover_ok: bool,
    pressed_ok: bool,
) -> ScrollRenderInfo {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pal = DlgPalette::for_mode(light);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let bdr_px = s(1).max(1);

    surf.clear(pal.bg);

    let pad_x = s(22);
    let header_h = s(52);
    let footer_h = s(54);
    let list_rect = DlgRect::new(pad_x, header_h, w - pad_x * 2, (h - header_h - footer_h).max(s(80)));

    let key_lpx = 8.5 * PT_TO_PX;
    let desc_lpx = 9.0 * PT_TO_PX;
    let sec_lpx = 10.0 * PT_TO_PX;
    let (k_asc, k_desc, _) = text.line_metrics(key_lpx, scale, FontRole::Mono);
    let (d_asc, _, d_lh) = text.line_metrics(desc_lpx, scale, FontRole::UiRegular);
    let (s_asc, _, s_lh) = text.line_metrics(sec_lpx, scale, FontRole::UiBold);

    let mut max_key_w = s(96);
    for (_, entries) in sections {
        for (keys, _) in *entries {
            let kw = text.measure_width(keys, key_lpx, scale, FontRole::Mono) + s(16);
            max_key_w = max_key_w.max(kw);
        }
    }
    max_key_w = max_key_w.min(list_rect.w / 2);

    let sb_w = s(12);
    let desc_x = list_rect.x + max_key_w + s(12);
    let desc_max_w = (list_rect.x + list_rect.w - sb_w - s(8) - desc_x).max(s(80));
    let base_row_h = (k_asc + k_desc + s(10)).max(d_lh + s(8));
    let row_gap = s(5);

    let mut flat: Vec<(i32, ShortcutRow<'_>)> = Vec::new();
    let mut total_h = 0i32;
    for (s_idx, (sec_title, entries)) in sections.iter().enumerate() {
        let heading_h = s_lh + s(if s_idx == 0 { 8 } else { 14 });
        flat.push((heading_h, ShortcutRow::Heading(sec_title)));
        total_h += heading_h;
        for (keys, desc) in *entries {
            let dlines = wrap_lines(text, desc, desc_lpx, scale, FontRole::UiRegular, desc_max_w);
            let rh = base_row_h.max((dlines.len() as i32) * (d_lh + s(2)) + s(4));
            flat.push((rh + row_gap, ShortcutRow::Item(keys, dlines)));
            total_h += rh + row_gap;
        }
    }

    let max_scroll = (total_h - list_rect.h).max(0);
    *scroll_px = (*scroll_px).clamp(0, max_scroll);

    let mut cy = list_rect.y - *scroll_px;
    for (rh, row) in &flat {
        if cy >= list_rect.y - s(2) && cy + *rh <= list_rect.y + list_rect.h + s(2) {
            match row {
                ShortcutRow::Heading(sec_title) => {
                    let top_pad = (*rh - s_lh).max(s(4)) - s(4);
                    surf.draw_text(
                        text,
                        list_rect.x,
                        cy + top_pad + s_asc,
                        list_rect.x + list_rect.w - sb_w - s(6),
                        sec_title,
                        sec_lpx,
                        scale,
                        FontRole::UiBold,
                        pal.heading_fg,
                    );
                    surf.fill_rect(
                        list_rect.x,
                        cy + *rh - s(3),
                        list_rect.w - sb_w - s(6),
                        bdr_px,
                        pal.divider,
                    );
                }
                ShortcutRow::Item(keys, dlines) => {
                    let item_h = *rh - row_gap;
                    let kw = (text.measure_width(keys, key_lpx, scale, FontRole::Mono) + s(14))
                        .min(max_key_w);
                    let kh = (k_asc + k_desc) + s(6);
                    let ky = cy + (item_h - kh) / 2;
                    surf.fill_rect(list_rect.x, ky, kw, kh, pal.pill_bg);
                    surf.stroke_rect(list_rect.x, ky, kw, kh, bdr_px, pal.pill_bdr);
                    surf.draw_text(
                        text,
                        list_rect.x + s(7),
                        ky + (kh - (k_asc + k_desc)) / 2 + k_asc,
                        list_rect.x + kw - s(4),
                        keys,
                        key_lpx,
                        scale,
                        FontRole::Mono,
                        pal.fg,
                    );

                    let d_total_h = (dlines.len() as i32) * (d_lh + s(2)) - s(2);
                    let mut dy = cy + (item_h - d_total_h) / 2;
                    for dl in dlines {
                        surf.draw_text(
                            text,
                            desc_x,
                            dy + d_asc,
                            desc_x + desc_max_w,
                            dl,
                            desc_lpx,
                            scale,
                            FontRole::UiRegular,
                            pal.fg,
                        );
                        dy += d_lh + s(2);
                    }
                }
            }
        }
        cy += *rh;
    }

    // Scrollbar
    let mut sb_track = None;
    let mut sb_thumb = None;
    if max_scroll > 0 {
        let tr = DlgRect::new(list_rect.x + list_rect.w - sb_w, list_rect.y, sb_w, list_rect.h);
        surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.sb_track);
        let th = crate::scrollbar::clamp_len(
            ((list_rect.h as f32 / total_h.max(1) as f32) * tr.h as f32).round() as i32,
            s(24),
            tr.h,
        );
        let avail = (tr.h - th).max(0);
        let ty = tr.y + ((*scroll_px as f32 / max_scroll as f32) * avail as f32).round() as i32;
        let thumb = DlgRect::new(tr.x + s(2), ty, (tr.w - s(4)).max(4), th);
        surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, pal.sb_thumb);
        sb_track = Some(tr);
        sb_thumb = Some(thumb);
    }

    // Clean top header mask + title
    surf.fill_rect(0, 0, w, header_h - s(2), pal.bg);
    let title_lpx = 12.5 * PT_TO_PX;
    let (t_asc, _, _) = text.line_metrics(title_lpx, scale, FontRole::UiBold);
    let heading_txt = if title.is_empty() {
        crate::i18n::tr("Keyboard Shortcuts")
    } else {
        title
    };
    surf.draw_text(
        text,
        pad_x,
        s(16) + t_asc,
        w - pad_x,
        heading_txt,
        title_lpx,
        scale,
        FontRole::UiBold,
        pal.fg,
    );
    surf.fill_rect(pad_x, header_h - s(4), w - pad_x * 2, bdr_px, pal.divider);

    // Clean footer mask + OK button
    let foot_y = h - footer_h;
    surf.fill_rect(0, foot_y, w, footer_h, pal.bg);
    surf.fill_rect(pad_x, foot_y + s(2), w - pad_x * 2, bdr_px, pal.divider);

    let ok_lbl = crate::i18n::tr("OK");
    let ok_w = (text.measure_width(ok_lbl, UI_LPX, scale, FontRole::UiRegular) + s(28)).max(s(84));
    let ok_h = s(28);
    let ok_rect = DlgRect::new(w - pad_x - ok_w, foot_y + (footer_h - ok_h) / 2, ok_w, ok_h);
    draw_button(
        surf,
        text,
        ok_rect,
        ok_lbl,
        scale,
        &pal,
        BtnStyle::Primary,
        true,
        hover_ok,
        pressed_ok,
    );

    ScrollRenderInfo {
        ok_rect,
        sb_track,
        sb_thumb,
        max_scroll,
    }
}

/// Deterministically render the grouped Keyboard Shortcuts modal into `surf`.
#[allow(clippy::too_many_arguments)]
pub fn render_shortcuts_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    title: &str,
    sections: &[(&str, &[(&str, &str)])],
    scroll_px: i32,
    hover_ok: bool,
) {
    let mut sp = scroll_px;
    let _ = render_shortcuts_inner(surf, text, scale, light, title, sections, &mut sp, hover_ok, false);
}

/// Show a clean 2-column scrollable Keyboard Shortcuts modal grouped by section headings.
#[allow(clippy::too_many_arguments)]
pub fn show_shortcuts_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    title: &str,
    sections: &[(&str, &[(&str, &str)])],
    on_parent_expose: &mut dyn FnMut(),
) {
    let eff_scale = scale.max(0.5);
    let row_count: i32 = sections
        .iter()
        .map(|(_, items)| 1 + items.len() as i32)
        .sum();
    let log_w = 560;
    let log_h = (130 + row_count * 32).clamp(260, 640);
    let win_title = if title.is_empty() {
        crate::i18n::tr("Keyboard Shortcuts")
    } else {
        title
    };

    let Ok(mut mw) = ModalWindow::create(conn, screen_num, parent, win_title, log_w, log_h, eff_scale) else {
        return;
    };

    let pkeys = PhysicalKeys::from_connection(conn);
    let mut scroll_px = 0i32;
    let mut hover_ok = false;
    let mut ok_click = ButtonClick::default();
    let mut dragging_sb: Option<i32> = None;

    let mut info_r = render_shortcuts_inner(
        &mut mw.surf,
        text,
        eff_scale,
        light,
        win_title,
        sections,
        &mut scroll_px,
        hover_ok,
        ok_click.is_armed() && hover_ok,
    );
    mw.map_and_present();

    let scroll_step = ((36.0 * eff_scale).round() as i32).max(16);
    let wheel_step = ((18.0 * eff_scale).round() as i32).max(8);
    let page_step = ((180.0 * eff_scale).round() as i32).max(80);

    let mut open = true;
    while open {
        if dialog_abort_requested() {
            break;
        }
        let mut dirty = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    // The display is gone: end like Cancel instead of spinning.
                    open = false;
                    break;
                }
            };
            mw.note_event(&ev);
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => dirty = true,
                Event::Expose(e) if e.window == parent && e.count == 0 => on_parent_expose(),
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == mw.wm_protocols && cm.data.as_data32()[0] == mw.wm_delete_window {
                        open = false;
                    }
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let (px, py) = (i32::from(m.event_x), i32::from(m.event_y));
                    if let (Some(grab_off), Some(tr), Some(th)) =
                        (dragging_sb, info_r.sb_track, info_r.sb_thumb)
                    {
                        let avail = (tr.h - th.h).max(1);
                        let rel = (py - tr.y - grab_off).clamp(0, avail);
                        let ns = ((rel as f32 / avail as f32) * info_r.max_scroll as f32).round() as i32;
                        if ns != scroll_px {
                            scroll_px = ns;
                            dirty = true;
                        }
                    } else {
                        let nh = info_r.ok_rect.contains(px, py);
                        if nh != hover_ok {
                            hover_ok = nh;
                            dirty = true;
                        }
                    }
                }
                Event::LeaveNotify(l) if l.event == mw.win => {
                    if hover_ok && dragging_sb.is_none() {
                        hover_ok = false;
                        dirty = true;
                    }
                }
                Event::ButtonRelease(br) if br.event == mw.win && br.detail == 1 => {
                    dragging_sb = None;
                    if ok_click.is_armed() {
                        dirty = true;
                        let hit = hit_index(&[info_r.ok_rect], i32::from(br.event_x), i32::from(br.event_y));
                        if ok_click.release(hit).is_some() {
                            open = false;
                        }
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win => {
                    let (px, py) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    if bp.detail == 1 {
                        if info_r.ok_rect.contains(px, py) {
                            ok_click.press(Some(0));
                            dirty = true;
                        } else if let Some(th) = info_r.sb_thumb {
                            if th.contains(px, py) {
                                dragging_sb = Some(py - th.y);
                            } else if let Some(tr) = info_r.sb_track {
                                if tr.contains(px, py) {
                                    let avail = (tr.h - th.h).max(1);
                                    let rel = (py - tr.y - th.h / 2).clamp(0, avail);
                                    scroll_px = ((rel as f32 / avail as f32) * info_r.max_scroll as f32).round() as i32;
                                    dirty = true;
                                }
                            }
                        }
                    } else if matches!(bp.detail, 4 | 5) && info_r.max_scroll > 0 {
                        let dir = if bp.detail == 4 { 1 } else { -1 };
                        let ns = (scroll_px - dir * wheel_step).clamp(0, info_r.max_scroll);
                        if ns != scroll_px {
                            scroll_px = ns;
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    match ks {
                        XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE => open = false,
                        XK_UP => {
                            let ns = (scroll_px - scroll_step).clamp(0, info_r.max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_DOWN => {
                            let ns = (scroll_px + scroll_step).clamp(0, info_r.max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_PAGE_UP => {
                            let ns = (scroll_px - page_step).clamp(0, info_r.max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_PAGE_DOWN => {
                            let ns = (scroll_px + page_step).clamp(0, info_r.max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_HOME => {
                            if scroll_px != 0 {
                                scroll_px = 0;
                                dirty = true;
                            }
                        }
                        XK_END if scroll_px != info_r.max_scroll => {
                            scroll_px = info_r.max_scroll;
                            dirty = true;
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
            info_r = render_shortcuts_inner(
                &mut mw.surf,
                text,
                eff_scale,
                light,
                win_title,
                sections,
                &mut scroll_px,
                hover_ok,
                ok_click.is_armed() && hover_ok,
            );
            mw.present();
        }
        poll_x11(conn, 16);
    }

    drop(mw);
    on_parent_expose();
    shm_surface::trim_heap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_window_routes_foreign_events_and_selection_requests() {
        use x11rb::protocol::xproto::{ExposeEvent, SelectionRequestEvent};
        let expose = Event::Expose(ExposeEvent {
            response_type: 12,
            sequence: 0,
            window: 0x42,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            count: 0,
        });
        assert_eq!(event_window(&expose), Some(0x42));
        // Selection requests carry no "our window" and must always reach the host.
        let sel = Event::SelectionRequest(SelectionRequestEvent {
            response_type: 30,
            sequence: 0,
            time: 0,
            owner: 0x42,
            requestor: 0x77,
            selection: 1,
            target: 2,
            property: 3,
        });
        assert_eq!(event_window(&sel), None);
        // The default host drops everything and never asks the dialog to close.
        let mut h = NoHost;
        h.foreign_event(sel);
        let mut fds = Vec::new();
        h.wait_fds(&mut fds);
        assert!(fds.is_empty());
        assert!(!h.wants_close());
    }

    #[test]
    fn test_focus_restore_target_prefers_parent_then_previous() {
        let (root, modal) = (0x100, 0x500);
        assert_eq!(focus_restore_target(0x200, root, 0x300, modal), Some(0x200));
        assert_eq!(focus_restore_target(0, root, 0x300, modal), Some(0x300));
        assert_eq!(focus_restore_target(root, root, 0x300, modal), Some(0x300));
        // PointerRoot (1) / None (0) / root / the modal itself are never focus targets
        assert_eq!(focus_restore_target(0, root, 1, modal), None);
        assert_eq!(focus_restore_target(0, root, 0, modal), None);
        assert_eq!(focus_restore_target(0, root, root, modal), None);
        assert_eq!(focus_restore_target(0, root, modal, modal), None);
    }

    #[test]
    fn test_held_buttons_tracking_swallows_trailing_release() {
        use x11rb::protocol::xproto::{ButtonPressEvent, ButtonReleaseEvent};
        let win = 0x42;
        let press = Event::ButtonPress(ButtonPressEvent { event: win, detail: 1, ..Default::default() });
        let release = Event::ButtonRelease(ButtonReleaseEvent { event: win, detail: 1, ..Default::default() });
        let other = Event::ButtonRelease(ButtonReleaseEvent { event: 0x99, detail: 1, ..Default::default() });
        let held = update_held_buttons(0, &press, win);
        assert_eq!(held, 1 << 1);
        assert_eq!(update_held_buttons(held, &other, win), held, "other windows don't count");
        assert_eq!(update_held_buttons(held, &release, win), 0);
    }

    fn three_buttons() -> [DlgRect; 3] {
        [DlgRect::new(10, 10, 80, 28), DlgRect::new(100, 10, 80, 28), DlgRect::new(190, 10, 80, 28)]
    }

    #[test]
    fn test_button_press_then_release_inside_fires() {
        let rects = three_buttons();
        let mut click = ButtonClick::default();
        click.press(hit_index(&rects, 120, 20));
        assert!(click.is_armed());
        assert_eq!(click.shown(Some(1)), Some(1), "armed button drawn pressed while hovered");
        assert_eq!(click.release(hit_index(&rects, 150, 30)), Some(1), "release on the same button fires");
        assert!(!click.is_armed(), "release always disarms");
    }

    #[test]
    fn test_button_press_drag_off_release_cancels() {
        let rects = three_buttons();
        let mut click = ButtonClick::default();
        click.press(hit_index(&rects, 20, 20));
        assert_eq!(click.shown(None), None, "dragged off: no longer drawn pressed");
        assert_eq!(click.release(hit_index(&rects, 400, 200)), None, "release outside cancels");
        // Press on one button, release on another: nothing fires.
        click.press(hit_index(&rects, 20, 20));
        assert_eq!(click.shown(Some(2)), None);
        assert_eq!(click.release(hit_index(&rects, 200, 20)), None);
        // Drag off and back on before releasing still fires, like any push button.
        click.press(hit_index(&rects, 200, 20));
        assert_eq!(click.release(hit_index(&rects, 260, 30)), Some(2));
    }

    #[test]
    fn test_button_release_without_press_never_fires() {
        let rects = three_buttons();
        let mut click = ButtonClick::default();
        // The trailing release of the click that opened the dialog must not activate anything.
        assert_eq!(click.release(hit_index(&rects, 20, 20)), None);
        // A press on empty space arms nothing.
        click.press(hit_index(&rects, 5, 5));
        assert!(!click.is_armed());
        assert_eq!(click.release(hit_index(&rects, 20, 20)), None);
    }

    #[test]
    fn test_pressed_shade_differs_from_rest() {
        let pal = DlgPalette::for_mode(true);
        for (bg, style) in [(pal.btn_hover, BtnStyle::Standard), (pal.accent_hover, BtnStyle::Primary), (pal.danger_hover, BtnStyle::Danger)] {
            assert_ne!(pressed_shade(bg, pal.accent, style), bg);
        }
    }

    static APP_HANDLER_HITS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn fake_app_handler(_: libc::c_int) {
        APP_HANDLER_HITS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn test_term_chain_sets_abort_and_keeps_app_handler() {
        // SIGUSR2 stands in for SIGTERM so the test binary is never at risk.
        let sig = libc::SIGUSR2;
        unsafe {
            libc::signal(sig, fake_app_handler as *const () as usize as libc::sighandler_t);
        }
        clear_dialog_abort();
        assert!(chain_signal(sig), "real app handler gets chained");
        assert!(!chain_signal(sig), "chaining is idempotent");
        unsafe {
            libc::raise(sig);
        }
        assert!(dialog_abort_requested(), "abort flag set by the signal");
        assert_eq!(APP_HANDLER_HITS.load(Ordering::SeqCst), 1, "app handler still runs");
        clear_dialog_abort();
        unsafe {
            libc::signal(sig, libc::SIG_IGN);
        }
        // Ignored / default signals are never chained
        assert!(!chain_signal(sig));
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
        }
        assert!(!chain_signal(sig));
    }

    #[test]
    fn test_dlg_palette_contrast_extremes_and_canonical_logo_colors() {
        assert_eq!(NFUA_LOGO_BLUE, shm_surface::NFUA_LOGO_BLUE);
        assert_eq!(NFUA_LOGO_YELLOW, shm_surface::NFUA_LOGO_YELLOW);
        assert_eq!(NFUA_LOGO_BLUE, (0x38, 0xbd, 0xf8));
        assert_eq!(NFUA_LOGO_YELLOW, (0xff, 0xd7, 0x00));

        // Pure black accent on Dark mode and pure white accent on Light mode must stay visible
        for (light, hex) in [
            (false, "#000000"),
            (true, "#ffffff"),
            (false, "#00b7c3"),
            (true, "#00b7c3"),
            (false, "#0078d7"),
            (true, "#0078d7"),
        ] {
            let pal = DlgPalette::for_mode_accent(light, hex);
            assert!(
                theme::contrast_ratio_rgb(pal.accent, pal.bg) >= 3.5,
                "light={light} accent={hex} failed bg contrast"
            );
            assert!(
                theme::contrast_ratio_rgb(pal.accent, pal.btn_bg) >= 3.5,
                "light={light} accent={hex} failed btn_bg contrast"
            );
            assert_eq!(pal.accent_ink, theme::contrast_ink(pal.accent));
        }
    }
}
