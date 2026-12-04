//! All folder-sharing dialogs matching `nfua-sharing/dialogs.py` 1:1:
//! - `NetworkAccess` (`--share PATH`) — 2-page wizard
//! - `StopSharing` (`--stop PATH`) — Remove access
//! - `PropertiesWindow` (`--properties PATH`) — `<folder> Properties` > Sharing tab
//! - `AdvancedSharing` (`--advanced-sharing PATH`) — + `NewShare`, `PermissionsDialog`, `SelectUsers`
//! - `PasswordDialog` (`--password`) — Network (Samba) password
//! - `ProtectionOffDialog` — red warning before turning Password protected sharing off

use crate::dbus_client::{self, ServiceState};
use crate::icons;
use crate::shares::{self, Conf, Share, Verdict, VerdictLevel};
use crate::theme_pal::{px, Palette};
use crate::widgets::{
    self, BannerKind, ButtonStyle, PillTone, Rect, TextInput, XK_KP_ENTER,
};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

pub const TROUBLE_TEMPLATE: &str = "Sharing a folder from this PC needs:\n\n\
• Samba (the file sharing server) installed and file sharing turned on (Network & Folder Sharing).\n\
• With password protected sharing on: a network password for you (Set password... on the same page). The other PC signs in to {HOST} with your user name and that password.\n\
• The other PC finds {HOST} under Network when network discovery is on (wsdd). If the name doesn't work, type the address shown on the \"Your folder is shared\" page.\n\
• Your home folder, ~/.ssh, ~/.config and ~/.local can't be shared: they hold your keys and passwords.";

/// Shared runtime UI context passed to windows and dialogs.
pub struct UiCtx {
    pub scale: f32,
    pub theme_override: Option<ThemeMode>,
    pub theme_setting: String,
    pub theme_cache: ThemeCache,
    pub text: TextEngine,
    pub icons: IconLoader,
    pub standalone: bool,
    pub shot_path: Option<PathBuf>,
    /// inotify on `theme.json` + `fonts.json`: theme changes wake the loops instead of a
    /// `stat()` poll (`None` when inotify is unavailable: then a rate-limited `stat()` poll).
    theme_watch: Option<FileWatcher>,
    /// Last fallback `stat()` check (only used without `theme_watch`).
    last_theme_stat: Instant,
    /// An event read ahead by [`wait_x11_or_timeout`] (x11rb may already hold events in its
    /// queue, which a `poll(2)` on the socket can't see).
    stashed_event: Option<Event>,
}

impl UiCtx {
    pub fn new(
        conn: &RustConnection,
        screen_num: usize,
        theme_override: Option<ThemeMode>,
        standalone: bool,
        shot_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        let scale = shares::env_opt("SCALE")
            .and_then(|s| s.parse::<f32>().ok())
            .filter(|s| s.is_finite() && (0.5..=4.0).contains(s))
            .unwrap_or_else(|| shm_surface::detect_scale_strict(Some(conn), screen_num));
        let cfg = nfua_common_rs::config::read(&shares::settings_path());
        let theme_setting = cfg
            .get("theme")
            .and_then(|v| v.as_str())
            .unwrap_or("follow")
            .to_string();
        let theme_cache = ThemeCache::new();
        let mut text = TextEngine::new(None)
            .ok_or_else(|| "cannot start the text engine (FreeType / fontconfig)".to_string())?;
        text.set_mode(theme_cache.snapshot().font_smoothing.into());
        let icons = IconLoader::new();
        Ok(Self {
            scale,
            theme_override,
            theme_setting,
            theme_cache,
            text,
            icons,
            standalone,
            shot_path,
            theme_watch: FileWatcher::new(&[theme::theme_file(), theme::fonts_file()]).ok(),
            last_theme_stat: Instant::now(),
            stashed_event: None,
        })
    }

    /// Next X11 event: first the one [`wait_x11_or_timeout`] read ahead, then the queue.
    pub fn poll_event(&mut self, conn: &RustConnection) -> Option<Event> {
        self.stashed_event
            .take()
            .or_else(|| conn.poll_for_event().ok().flatten())
    }

    /// Whether the theme files are watched by inotify (loops may then sleep indefinitely).
    pub fn theme_watched(&self) -> bool {
        self.theme_watch.is_some()
    }

    /// File descriptor that becomes readable when `theme.json` / `fonts.json` change.
    pub fn theme_watch_fd(&self) -> Option<RawFd> {
        self.theme_watch.as_ref().map(|w| w.as_raw_fd())
    }

    pub fn palette(&self) -> Palette {
        Palette::resolve(
            self.theme_cache.snapshot(),
            &self.theme_setting,
            self.theme_override,
        )
    }

    pub fn refresh_theme(&mut self) -> bool {
        let check = match self.theme_watch.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => {
                let due = self.last_theme_stat.elapsed() >= Duration::from_millis(THEME_STAT_MS as u64);
                if due {
                    self.last_theme_stat = Instant::now();
                }
                due
            }
        };
        if check && self.theme_cache.refresh() {
            self.text
                .set_mode(self.theme_cache.snapshot().font_smoothing.into());
            return true;
        }
        false
    }
}

/// Spawn another window of this applet (e.g. `--advanced`).
pub fn spawn_self(args: &[&str]) {
    let mut cmd = paths::self_command("nfua-sharing");
    cmd.args(args).stdin(std::process::Stdio::null());
    let _ = paths::spawn_reaped(&mut cmd);
}

/// Fallback theme `stat()` interval when inotify is unavailable.
const THEME_STAT_MS: i32 = 1000;
/// Short tick while a background worker (D-Bus call) is running: an `mpsc` channel has no fd.
pub const WORKER_POLL_MS: i32 = 40;

/// `poll(2)` timeout for an event loop: `-1` (sleep until an fd wakes us) when nothing is
/// time-based, the time to the nearest deadline (rounded up, at least 1 ms), a short tick
/// while a worker runs, and a 1 s cap for the theme `stat()` fallback without inotify.
pub fn idle_timeout_ms(
    now: Instant,
    deadlines: &[Option<Instant>],
    worker_busy: bool,
    theme_watched: bool,
) -> i32 {
    let mut ms: i32 = -1;
    let mut take = |v: i32| {
        if ms < 0 || v < ms {
            ms = v;
        }
    };
    for d in deadlines.iter().flatten() {
        let left = d.saturating_duration_since(now);
        let left_ms = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        take(left_ms.max(1));
    }
    if worker_busy {
        take(WORKER_POLL_MS);
    }
    if !theme_watched {
        take(THEME_STAT_MS);
    }
    ms
}

/// Sleep until the X11 socket (or, with `watch_theme`, the theme watch — only for loops that
/// call [`UiCtx::refresh_theme`], which drains it — or one of `extra_fds`) is readable or
/// `timeout_ms` passes (`-1` = no timeout). Flushes first, and never sleeps while x11rb
/// already holds an event in its own queue (that event is stashed for [`UiCtx::poll_event`]).
pub fn wait_x11_or_timeout(
    conn: &RustConnection,
    ctx: &mut UiCtx,
    watch_theme: bool,
    extra_fds: &[RawFd],
    timeout_ms: i32,
) {
    let _ = conn.flush();
    if ctx.stashed_event.is_some() {
        return;
    }
    if let Ok(Some(ev)) = conn.poll_for_event() {
        ctx.stashed_event = Some(ev);
        return;
    }
    let mut pfds = Vec::with_capacity(2 + extra_fds.len());
    let fds = std::iter::once(conn.stream().as_raw_fd())
        .chain(ctx.theme_watch_fd().filter(|_| watch_theme))
        .chain(extra_fds.iter().copied());
    for fd in fds {
        pfds.push(libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
    }
    // SAFETY: `pfds` is a valid, initialised array of `pollfd` for the duration of the call.
    unsafe {
        libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
    }
}

struct DlgWin {
    window: Window,
    gc: u32,
    depth: u8,
    root: Window,
    wm_protocols: x11rb::protocol::xproto::Atom,
    wm_delete: x11rb::protocol::xproto::Atom,
    width: u32,
    height: u32,
}

#[allow(clippy::too_many_arguments)]
fn open_dialog_window(
    conn: &RustConnection,
    screen_num: usize,
    title: &str,
    geom_key: Option<&str>,
    default_w_lpx: i32,
    default_h_lpx: i32,
    min_w_lpx: i32,
    min_h_lpx: i32,
    scale: f32,
    icons_ld: &mut IconLoader,
) -> Result<(DlgWin, Option<WindowGeomStore>), String> {
    let def_w = px(default_w_lpx, scale).max(200) as u32;
    let def_h = px(default_h_lpx, scale).max(140) as u32;
    let min_w = px(min_w_lpx, scale).max(160) as u32;
    let min_h = px(min_h_lpx, scale).max(120) as u32;

    let store = geom_key.and_then(|_| WindowGeomStore::for_app(shares::ID).ok());
    let screen = &conn.setup().roots[screen_num];
    let center_x = ((screen.width_in_pixels as i32) - (def_w as i32)) / 2;
    let center_y = ((screen.height_in_pixels as i32) - (def_h as i32)) / 2;

    let saved = store
        .as_ref()
        .and_then(|st| geom_key.and_then(|k| st.load(k, scale)))
        .unwrap_or_else(|| SavedGeom::new(center_x.max(0), center_y.max(0), def_w, def_h, false, scale));

    let (x, y, w, h) = window_geom::clamp_to_workarea(
        conn,
        screen_num,
        saved.x,
        saved.y,
        saved.w,
        saved.h,
        min_w,
        min_h,
    );

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::PROPERTY_CHANGE;
    let win = window_geom::create_zero_flicker_window(
        conn, screen_num, x, y, w, h, min_w, min_h, None, mask,
    )?;
    window_geom::set_window_title(conn, win.window, title);
    window_geom::set_wm_class(conn, win.window, shares::APP, "NfuaSharing");
    icons::set_window_icon(conn, win.window, icons_ld);
    Ok((
        DlgWin {
            window: win.window,
            gc: win.gc,
            depth: win.depth,
            root: win.root,
            wm_protocols: win.wm_protocols,
            wm_delete: win.wm_delete_window,
            width: w,
            height: h,
        },
        store,
    ))
}

fn save_dialog_geom(
    conn: &RustConnection,
    win: &DlgWin,
    store: &Option<WindowGeomStore>,
    geom_key: Option<&str>,
    scale: f32,
) {
    if let (Some(st), Some(key)) = (store, geom_key) {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, win.root, win.window)
        {
            let _ = st.save(key, SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
}

// ---------------------------------------------------------------------------
// Modal Info / Warning / ProtectionOff dialogs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgKind {
    Info,
    Warn,
    Error,
}

/// Simple modal message box (`OK` button) with zero-flicker MIT-SHM rendering.
pub fn show_message_dialog(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    title: &str,
    body: &str,
    kind: MsgKind,
    on_parent_expose: &mut dyn FnMut(),
) {
    let scale = ctx.scale;
    let pal = ctx.palette();
    let pad = px(18, scale);
    let icon_sz = px(28, scale);
    let gap = px(12, scale);
    let win_w = px(440, scale);
    let text_w = win_w - pad * 2 - icon_sz - gap;
    let body_h = widgets::measure_wrapped_height(
        &mut ctx.text,
        text_w,
        body,
        12.0,
        scale,
        FontRole::UiRegular,
    );
    let strip_h = px(46, scale);
    let win_h = (pad * 2 + body_h.max(icon_sz) + strip_h + px(8, scale)).max(px(140, scale));

    let Ok((win, _)) = open_dialog_window(
        conn,
        screen_num,
        title,
        None,
        (win_w as f32 / scale).round() as i32,
        (win_h as f32 / scale).round() as i32,
        340,
        120,
        scale,
        &mut ctx.icons,
    ) else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_ok = false;

    let render = |surf: &mut ShmSurface, ctx: &mut UiCtx, w: i32, h: i32, hover_ok: bool| -> Rect {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.page);
        let iy = pad;
        match kind {
            MsgKind::Info => icons::draw_info_sign(surf, pad, iy, icon_sz),
            MsgKind::Warn => icons::draw_warning_sign(surf, pad, iy, icon_sz),
            MsgKind::Error => icons::draw_error_sign(surf, pad, iy, icon_sz),
        }
        widgets::draw_wrapped_clipped(
            surf,
            &mut ctx.text,
            pad + icon_sz + gap,
            pad,
            (w - pad * 2 - icon_sz - gap).max(60),
            body,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
            0,
            h - strip_h,
        );
        let sy = h - strip_h;
        surf.fill_rect(0, sy, w, strip_h, pal.frame);
        surf.fill_rect(0, sy, w, px(1, scale).max(1), pal.dialog_strip_line);
        let bw = px(82, scale);
        let bh = px(26, scale);
        let ok_rect = Rect::new(w - pad - bw, sy + (strip_h - bh) / 2, bw, bh);
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            ok_rect,
            "OK",
            ButtonStyle {
                enabled: true,
                hovered: hover_ok,
                default: true,
                ..Default::default()
            },
            scale,
            &pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        ok_rect
    };

    let mut ok_rect = render(&mut surf, ctx, cur_w, cur_h, hover_ok);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    loop {
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => on_parent_expose(),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as i32 != cur_w || e.height as i32 != cur_h {
                        cur_w = e.width as i32;
                        cur_h = e.height as i32;
                        ok_rect = render(&mut surf, ctx, cur_w, cur_h, hover_ok);
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    let nh = ok_rect.contains(e.event_x as i32, e.event_y as i32);
                    if nh != hover_ok {
                        hover_ok = nh;
                        ok_rect = render(&mut surf, ctx, cur_w, cur_h, hover_ok);
                    }
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    if ok_rect.contains(e.event_x as i32, e.event_y as i32) {
                        surf.release(conn);
                        let _ = conn.destroy_window(win.window);
                        let _ = conn.flush();
                        on_parent_expose();
                        return;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    if matches!(sym, XK_RETURN | XK_KP_ENTER | XK_ESCAPE | XK_SPACE) {
                        surf.release(conn);
                        let _ = conn.destroy_window(win.window);
                        let _ = conn.flush();
                        on_parent_expose();
                        return;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    surf.release(conn);
                    let _ = conn.destroy_window(win.window);
                    let _ = conn.flush();
                    on_parent_expose();
                    return;
                }
                _ => {}
            }
        }
        wait_x11_or_timeout(conn, ctx, false, &[], -1);
    }
}

/// Red confirmation before turning Password protected sharing OFF (`dialogs.ProtectionOffDialog`).
/// Cancel is the default (`false`); returns `true` ONLY when the user clicks "Turn off protection".
pub fn show_protection_off_dialog(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    guest_shares: &[String],
    on_parent_expose: &mut dyn FnMut(),
) -> bool {
    let scale = ctx.scale;
    let pal = ctx.palette();
    let mut warn_text = String::from(
        "Anyone on your network will be able to open every folder you share, without a user name \
         or password (Read at least; Read/Write where Everyone may change files).",
    );
    if !guest_shares.is_empty() {
        let shown: Vec<&str> = guest_shares.iter().take(8).map(String::as_str).collect();
        let more = guest_shares.len().saturating_sub(shown.len());
        let suffix = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        warn_text.push_str(&format!(
            " Open to them at once: {}{suffix}.",
            shown.join(", ")
        ));
    }
    let dim_text = "Only do this on a network where you trust every device. You can turn it on again here.";

    let win_w = px(480, scale);
    let pad_x = px(20, scale);
    let pad_y = px(16, scale);
    let inner_w = win_w - pad_x * 2;
    let head_h = px(24, scale);
    let bar_h = widgets::measure_banner_height(&mut ctx.text, inner_w, &warn_text, false, scale);
    let dim_h = widgets::measure_wrapped_height(
        &mut ctx.text,
        inner_w,
        dim_text,
        12.0,
        scale,
        FontRole::UiRegular,
    );
    let strip_h = px(46, scale);
    let win_h = pad_y * 2 + head_h + px(10, scale) + bar_h + px(10, scale) + dim_h + px(12, scale) + strip_h;

    let Ok((win, _)) = open_dialog_window(
        conn,
        screen_num,
        "Advanced sharing settings",
        None,
        (win_w as f32 / scale).round() as i32,
        (win_h as f32 / scale).round() as i32,
        460,
        200,
        scale,
        &mut ctx.icons,
    ) else {
        return false;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_idx: Option<usize> = None; // 0 = yes, 1 = cancel

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  w: i32,
                  h: i32,
                  hover: Option<usize>|
     -> (Rect, Rect) {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.page);
        let iw = w - pad_x * 2;
        let mut y = pad_y;
        let (asc_h, lh_h) = widgets::line_metrics(&mut ctx.text, 16.0, scale, FontRole::UiRegular);
        surf.draw_text(
            &mut ctx.text,
            pad_x,
            y + asc_h,
            pad_x + iw,
            "Turn off password protected sharing?",
            16.0,
            scale,
            FontRole::UiRegular,
            pal.head,
        );
        y += lh_h + px(10, scale);
        let bh = widgets::measure_banner_height(&mut ctx.text, iw, &warn_text, false, scale);
        widgets::draw_banner(
            surf,
            &mut ctx.text,
            Rect::new(pad_x, y, iw, bh),
            BannerKind::Warn,
            &warn_text,
            false,
            scale,
            &pal,
            0,
            h - strip_h,
        );
        y += bh + px(10, scale);
        widgets::draw_wrapped_clipped(
            surf,
            &mut ctx.text,
            pad_x,
            y,
            iw,
            dim_text,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
            0,
            h - strip_h,
        );
        let sy = h - strip_h;
        surf.fill_rect(0, sy, w, strip_h, pal.frame);
        surf.fill_rect(0, sy, w, px(1, scale).max(1), pal.dialog_strip_line);
        let btn_h = px(26, scale);
        let cancel_w = widgets::measure_button_width(&mut ctx.text, "Cancel", false, scale);
        let yes_w =
            widgets::measure_button_width(&mut ctx.text, "Turn off protection", false, scale);
        let cancel_r = Rect::new(w - px(12, scale) - cancel_w, sy + (strip_h - btn_h) / 2, cancel_w, btn_h);
        let yes_r = Rect::new(cancel_r.x - px(8, scale) - yes_w, sy + (strip_h - btn_h) / 2, yes_w, btn_h);
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            yes_r,
            "Turn off protection",
            ButtonStyle {
                enabled: true,
                hovered: hover == Some(0),
                danger: true,
                ..Default::default()
            },
            scale,
            &pal,
        );
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            cancel_r,
            "Cancel",
            ButtonStyle {
                enabled: true,
                hovered: hover == Some(1),
                default: true,
                ..Default::default()
            },
            scale,
            &pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        (yes_r, cancel_r)
    };

    let (mut yes_r, mut cancel_r) = render(&mut surf, ctx, cur_w, cur_h, hover_idx);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let result;
    'ev: loop {
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => on_parent_expose(),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as i32 != cur_w || e.height as i32 != cur_h {
                        cur_w = e.width as i32;
                        cur_h = e.height as i32;
                        let r = render(&mut surf, ctx, cur_w, cur_h, hover_idx);
                        yes_r = r.0;
                        cancel_r = r.1;
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    let nh = if yes_r.contains(mx, my) {
                        Some(0)
                    } else if cancel_r.contains(mx, my) {
                        Some(1)
                    } else {
                        None
                    };
                    if nh != hover_idx {
                        hover_idx = nh;
                        let r = render(&mut surf, ctx, cur_w, cur_h, hover_idx);
                        yes_r = r.0;
                        cancel_r = r.1;
                    }
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if yes_r.contains(mx, my) {
                        result = true;
                        break 'ev;
                    } else if cancel_r.contains(mx, my) {
                        result = false;
                        break 'ev;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    // Cancel is default! Both Esc and Enter cancel safely.
                    if matches!(sym, XK_ESCAPE | XK_RETURN | XK_KP_ENTER) {
                        result = false;
                        break 'ev;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    result = false;
                    break 'ev;
                }
                _ => {}
            }
        }
        wait_x11_or_timeout(conn, ctx, false, &[], -1);
    }
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}

/// Confirm sharing a warned folder in Advanced Sharing (`dialogs.ask_share_anyway`).
pub fn show_share_anyway_dialog(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    verdict: &Verdict,
    on_parent_expose: &mut dyn FnMut(),
) -> bool {
    let mut parts = verdict.reasons.clone();
    if !verdict.note.is_empty() {
        parts.push(verdict.note.clone());
    }
    let body = format!(
        "{}\n\nAnyone you share it with can read it from another PC. Share it anyway?",
        parts.join("\n")
    );
    let light = ctx.palette().light;
    let opts = nfua_common_rs::dialogs::ConfirmOpts {
        title: "Network access",
        heading: "This folder may hold private data.",
        body: &body,
        confirm_label: "Share anyway",
        cancel_label: "Don't share",
        danger: true,
    };
    let screen = &conn.setup().roots[screen_num];
    nfua_common_rs::dialogs::show_confirm_dialog(
        conn,
        screen_num,
        screen.root,
        &mut ctx.text,
        ctx.scale,
        light,
        &opts,
        on_parent_expose,
    )
}

// ---------------------------------------------------------------------------
// PasswordDialog (`--password`)
// ---------------------------------------------------------------------------

pub fn run_password_dialog(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    on_parent_expose: Option<&mut dyn FnMut()>,
) -> bool {
    let scale = ctx.scale;
    let gate = shares::write_gate();
    let Ok((win, _)) = open_dialog_window(
        conn,
        screen_num,
        "Network password",
        None,
        440,
        if gate.is_some() { 295 } else { 250 },
        380,
        220,
        scale,
        &mut ctx.icons,
    ) else {
        return false;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let Ok(mut clip) = ClipboardManager::new(conn) else {
        let _ = conn.destroy_window(win.window);
        return false;
    };

    let mut pw1 = TextInput::new("");
    pw1.password = true;
    pw1.max_chars = 127;
    pw1.focused = gate.is_none();
    let mut pw2 = TextInput::new("");
    pw2.password = true;
    pw2.max_chars = 127;

    let mut status_text = String::new();
    let mut busy = false;
    let mut pending_rx: Option<Receiver<Result<(), String>>> = None;
    let mut finish_at: Option<Instant> = None;
    let mut accepted = false;
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;

    let host = shares::hostname();
    let user = shares::me();
    let sub_text = format!(
        "Another PC signs in to {host} as {user} with this password. It is kept by Samba and can \
         differ from the password you sign in to this PC with."
    );

    #[derive(Default, Clone, Copy)]
    struct PwLayout {
        pw1: Rect,
        pw2: Rect,
        ok: Rect,
        cancel: Rect,
    }

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  w: i32,
                  h: i32,
                  pw1: &TextInput,
                  pw2: &TextInput,
                  status: &str,
                  busy: bool,
                  mx: i32,
                  my: i32|
     -> PwLayout {
        let pal = ctx.palette();
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.frame);
        let pad_x = px(16, scale);
        let mut y = px(14, scale);
        let iw = w - pad_x * 2;
        let head = "Set the password other PCs use to open your shared folders";
        y += widgets::draw_wrapped_clipped(
            surf,
            &mut ctx.text,
            pad_x,
            y,
            iw,
            head,
            16.0,
            scale,
            FontRole::UiRegular,
            pal.head,
            0,
            h,
        );
        y += px(8, scale);
        y += widgets::draw_wrapped_clipped(
            surf,
            &mut ctx.text,
            pad_x,
            y,
            iw,
            &sub_text,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
            0,
            h,
        );
        y += px(12, scale);
        let lbl_w = px(124, scale);
        let fld_h = px(26, scale);
        let fld_x = pad_x + lbl_w;
        let fld_w = (w - pad_x - fld_x).max(px(120, scale));
        let enabled = gate.is_none() && !busy;

        let by1 = widgets::center_baseline(&mut ctx.text, y, fld_h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            &mut ctx.text,
            pad_x,
            by1,
            fld_x - px(6, scale),
            "New password:",
            12.0,
            scale,
            FontRole::UiRegular,
            if enabled { pal.text } else { pal.disabled_text },
        );
        let r_pw1 = Rect::new(fld_x, y, fld_w, fld_h);
        pw1.draw(surf, &mut ctx.text, r_pw1, enabled, r_pw1.contains(mx, my), 0, scale, &pal);
        y += fld_h + px(8, scale);

        let by2 = widgets::center_baseline(&mut ctx.text, y, fld_h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            &mut ctx.text,
            pad_x,
            by2,
            fld_x - px(6, scale),
            "Confirm password:",
            12.0,
            scale,
            FontRole::UiRegular,
            if enabled { pal.text } else { pal.disabled_text },
        );
        let r_pw2 = Rect::new(fld_x, y, fld_w, fld_h);
        pw2.draw(surf, &mut ctx.text, r_pw2, enabled, r_pw2.contains(mx, my), 0, scale, &pal);
        y += fld_h + px(8, scale);

        if !status.is_empty() {
            y += widgets::draw_wrapped_clipped(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                status,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
                0,
                h,
            );
            y += px(6, scale);
        }
        if let Some(ref g) = gate {
            let bh = widgets::measure_banner_height(&mut ctx.text, iw, g, false, scale);
            widgets::draw_banner(
                surf,
                &mut ctx.text,
                Rect::new(pad_x, y, iw, bh),
                BannerKind::Info,
                g,
                false,
                scale,
                &pal,
                0,
                h,
            );
        }

        let btn_h = px(26, scale);
        let by = h - px(12, scale) - btn_h;
        let cancel_w = widgets::measure_button_width(&mut ctx.text, "Cancel", false, scale);
        let ok_w = widgets::measure_button_width(&mut ctx.text, "OK", true, scale);
        let r_cancel = Rect::new(w - pad_x - cancel_w, by, cancel_w, btn_h);
        let r_ok = Rect::new(r_cancel.x - px(8, scale) - ok_w, by, ok_w, btn_h);
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            r_ok,
            "OK",
            ButtonStyle {
                enabled,
                hovered: r_ok.contains(mx, my),
                default: true,
                shield: true,
                ..Default::default()
            },
            scale,
            &pal,
        );
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            r_cancel,
            "Cancel",
            ButtonStyle {
                enabled: true,
                hovered: r_cancel.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        PwLayout {
            pw1: r_pw1,
            pw2: r_pw2,
            ok: r_ok,
            cancel: r_cancel,
        }
    };

    let mut lay = render(&mut surf, ctx, cur_w, cur_h, &pw1, &pw2, &status_text, busy, -1, -1);
    if let Some(ref sp) = ctx.shot_path {
        let _ = surf.save_png(sp);
        surf.release(conn);
        cursors.release(conn);
        let _ = conn.destroy_window(win.window);
        return true;
    }
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let submit = |pw1: &mut TextInput,
                      pw2: &mut TextInput,
                      status: &mut String,
                      busy: &mut bool,
                      pending: &mut Option<Receiver<Result<(), String>>>| {
        if gate.is_some() || *busy {
            return;
        }
        let a = pw1.text.clone();
        let b = pw2.text.clone();
        if a.is_empty() {
            *status = "Type a password.".to_string();
            return;
        }
        if a != b {
            *status = "The passwords don't match. Type them again.".to_string();
            pw1.clear_secure();
            pw2.clear_secure();
            return;
        }
        if a.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) || a.chars().count() > 127 {
            *status = "Use at most 127 characters and no line breaks.".to_string();
            return;
        }
        *busy = true;
        *status = "Waiting for permission...".to_string();
        pw1.clear_secure();
        pw2.clear_secure();
        *pending = Some(dbus_client::spawn_set_password(a));
    };

    let mut parent_cb = on_parent_expose;
    'ev: loop {
        if let Some(ref rx) = pending_rx {
            if let Ok(res) = rx.try_recv() {
                pending_rx = None;
                match res {
                    Ok(()) => {
                        status_text = "The network password is set.".to_string();
                        accepted = true;
                        finish_at = Some(Instant::now() + Duration::from_millis(600));
                    }
                    Err(e) => {
                        busy = false;
                        status_text = e;
                    }
                }
                lay = render(
                    &mut surf,
                    ctx,
                    cur_w,
                    cur_h,
                    &pw1,
                    &pw2,
                    &status_text,
                    busy,
                    hover_mx,
                    hover_my,
                );
            }
        }
        if let Some(at) = finish_at {
            if Instant::now() >= at {
                break 'ev;
            }
        }

        let mut dirty = false;
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => {
                    if let Some(ref mut cb) = parent_cb {
                        cb();
                    }
                }
                Event::SelectionRequest(req) => {
                    let _ = clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => clip.handle_selection_clear(&ev),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as i32 != cur_w || e.height as i32 != cur_h {
                        cur_w = e.width as i32;
                        cur_h = e.height as i32;
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    let kind = if busy {
                        CursorKind::Wait
                    } else if gate.is_none()
                        && (lay.pw1.contains(hover_mx, hover_my)
                            || lay.pw2.contains(hover_mx, hover_my))
                    {
                        CursorKind::Text
                    } else {
                        CursorKind::Arrow
                    };
                    cursors.set(conn, win.window, kind);
                    dirty = true;
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if lay.cancel.contains(mx, my) {
                        break 'ev;
                    } else if lay.ok.contains(mx, my) {
                        submit(&mut pw1, &mut pw2, &mut status_text, &mut busy, &mut pending_rx);
                        dirty = true;
                    } else if lay.pw1.contains(mx, my) && gate.is_none() && !busy {
                        pw1.focused = true;
                        pw2.focused = false;
                        dirty = true;
                    } else if lay.pw2.contains(mx, my) && gate.is_none() && !busy {
                        pw1.focused = false;
                        pw2.focused = true;
                        dirty = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    if sym == XK_ESCAPE {
                        break 'ev;
                    } else if sym == XK_TAB {
                        if pw1.focused {
                            pw1.focused = false;
                            pw2.focused = true;
                        } else {
                            pw1.focused = true;
                            pw2.focused = false;
                        }
                        dirty = true;
                    } else if matches!(sym, XK_RETURN | XK_KP_ENTER) {
                        submit(&mut pw1, &mut pw2, &mut status_text, &mut busy, &mut pending_rx);
                        dirty = true;
                    } else if gate.is_none() && !busy {
                        if pw1.focused
                            && pw1.handle_key(e.detail, e.state, &keys, conn, win.window, &mut clip)
                        {
                            dirty = true;
                        } else if pw2.focused
                            && pw2.handle_key(e.detail, e.state, &keys, conn, win.window, &mut clip)
                        {
                            dirty = true;
                        }
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }
        if ctx.refresh_theme() {
            dirty = true;
        }
        if dirty {
            lay = render(
                &mut surf,
                ctx,
                cur_w,
                cur_h,
                &pw1,
                &pw2,
                &status_text,
                busy,
                hover_mx,
                hover_my,
            );
        }
        let wait_ms = idle_timeout_ms(Instant::now(), &[finish_at], pending_rx.is_some(), ctx.theme_watched());
        wait_x11_or_timeout(conn, ctx, true, &[], wait_ms);
    }

    pw1.clear_secure();
    pw2.clear_secure();
    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    if let Some(ref mut cb) = parent_cb {
        cb();
    }
    accepted
}

// ---------------------------------------------------------------------------
// StopSharing (`--stop PATH`)
// ---------------------------------------------------------------------------

pub fn run_stop_sharing(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    path: &Path,
    mut on_parent_expose: Option<&mut dyn FnMut()>,
) -> bool {
    let scale = ctx.scale;
    let rp = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let folder_name = rp
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Folder")
        .to_string();
    let conf = Conf::load(None);
    let shares_list = shares::shares_for(&rp, &conf);
    let gate = shares::write_gate();

    let Ok((win, _)) = open_dialog_window(
        conn,
        screen_num,
        "Network access",
        None,
        560,
        300,
        420,
        240,
        scale,
        &mut ctx.icons,
    ) else {
        return false;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;

    #[derive(Default, Clone, Copy)]
    struct StopLay {
        stop_btn: Option<Rect>,
        change_btn: Option<Rect>,
        cancel_btn: Rect,
    }

    let net_paths: String = shares_list
        .iter()
        .map(|s| shares::network_path(&s.name, None))
        .collect::<Vec<_>>()
        .join(", ");

    let render = |surf: &mut ShmSurface, ctx: &mut UiCtx, w: i32, h: i32, mx: i32, my: i32| -> StopLay {
        let pal = ctx.palette();
        surf.ensure_size(conn, w as u32, h as u32);
        let strip_h = px(46, scale);
        surf.clear(pal.page);
        let pad_x = px(30, scale);
        let mut y = px(20, scale);
        let iw = w - pad_x * 2;
        let mut out = StopLay::default();

        if shares_list.is_empty() {
            let head = format!("\"{folder_name}\" isn't shared.");
            y += widgets::draw_wrapped_clipped(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                &head,
                16.0,
                scale,
                FontRole::UiRegular,
                pal.head,
                0,
                h - strip_h,
            );
            y += px(10, scale);
            widgets::draw_wrapped_clipped(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                "No one on another PC can open this folder through this PC.",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
                0,
                h - strip_h,
            );
        } else {
            let head = format!("Do you want to stop sharing \"{folder_name}\"?");
            y += widgets::draw_wrapped_clipped(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                &head,
                16.0,
                scale,
                FontRole::UiRegular,
                pal.head,
                0,
                h - strip_h,
            );
            y += px(14, scale);
            let enabled = gate.is_none();

            let mut draw_cmd = |title: &str, note: &str, danger: bool, y_pos: &mut i32| -> Rect {
                let pad_i = px(14, scale);
                let text_w = (iw - pad_i * 2).max(px(100, scale));
                let (asc_t, lh_t) = widgets::line_metrics(&mut ctx.text, 13.5, scale, FontRole::UiBold);
                let nh = widgets::measure_wrapped_height(&mut ctx.text, text_w, note, 11.5, scale, FontRole::UiRegular);
                let card_h = px(12, scale) * 2 + lh_t + px(4, scale) + nh;
                let r = Rect::new(pad_x, *y_pos, iw, card_h);
                let hov = enabled && r.contains(mx, my);
                let rad = (8.0 * scale).max(4.0);
                let bg = if hov {
                    if danger { pal.danger_bg } else { pal.card_sub }
                } else {
                    pal.card_bg
                };
                let bdr = if hov {
                    if danger { pal.danger_border } else { pal.accent }
                } else {
                    pal.card_border
                };
                icons::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rad, bg, 0, h - strip_h);
                icons::stroke_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rad, px(1, scale).max(1), bdr, 0, h - strip_h);
                let title_col = if !enabled {
                    pal.disabled_text
                } else if danger && hov {
                    pal.danger_fg
                } else {
                    pal.head
                };
                surf.draw_text(
                    &mut ctx.text,
                    r.x + pad_i,
                    r.y + px(12, scale) + asc_t,
                    r.right() - pad_i,
                    title,
                    13.5,
                    scale,
                    FontRole::UiBold,
                    title_col,
                );
                widgets::draw_wrapped_clipped(
                    surf,
                    &mut ctx.text,
                    r.x + pad_i,
                    r.y + px(12, scale) + lh_t + px(4, scale),
                    text_w,
                    note,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                    0,
                    h - strip_h,
                );
                *y_pos += card_h + px(10, scale);
                r
            };

            let stop_note = format!("No one will be able to open {net_paths} from another PC.");
            out.stop_btn = Some(draw_cmd("Stop sharing", &stop_note, true, &mut y));
            out.change_btn = Some(draw_cmd(
                "Change sharing permissions",
                "Choose who can open the folder and whether they can change files in it.",
                false,
                &mut y,
            ));

            if let Some(ref g) = gate {
                let bh = widgets::measure_banner_height(&mut ctx.text, iw, g, false, scale);
                widgets::draw_banner(
                    surf,
                    &mut ctx.text,
                    Rect::new(pad_x, y, iw, bh),
                    BannerKind::Info,
                    g,
                    false,
                    scale,
                    &pal,
                    0,
                    h - strip_h,
                );
            }
        }

        let sy = h - strip_h;
        surf.fill_rect(0, sy, w, strip_h, pal.frame);
        surf.fill_rect(0, sy, w, px(1, scale).max(1), pal.dialog_strip_line);
        let cancel_label = if shares_list.is_empty() {
            "Close"
        } else {
            "Cancel"
        };
        let bw = widgets::measure_button_width(&mut ctx.text, cancel_label, false, scale);
        let bh = px(26, scale);
        out.cancel_btn = Rect::new(w - px(12, scale) - bw, sy + (strip_h - bh) / 2, bw, bh);
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            out.cancel_btn,
            cancel_label,
            ButtonStyle {
                enabled: true,
                hovered: out.cancel_btn.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        out
    };

    let mut lay = render(&mut surf, ctx, cur_w, cur_h, -1, -1);
    if let Some(ref sp) = ctx.shot_path {
        let _ = surf.save_png(sp);
        surf.release(conn);
        cursors.release(conn);
        let _ = conn.destroy_window(win.window);
        return true;
    }
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let mut accepted = false;
    let mut open_share_after = false;

    'ev: loop {
        let mut dirty = false;
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => {
                    if let Some(ref mut cb) = on_parent_expose {
                        cb();
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as i32 != cur_w || e.height as i32 != cur_h {
                        cur_w = e.width as i32;
                        cur_h = e.height as i32;
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    let on_link = gate.is_none()
                        && (lay.stop_btn.map_or(false, |r| r.contains(hover_mx, hover_my))
                            || lay
                                .change_btn
                                .map_or(false, |r| r.contains(hover_mx, hover_my)));
                    cursors.set(
                        conn,
                        win.window,
                        if on_link {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    dirty = true;
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if lay.cancel_btn.contains(mx, my) {
                        break 'ev;
                    }
                    if gate.is_none() {
                        if lay.stop_btn.map_or(false, |r| r.contains(mx, my)) {
                            match shares::stop_sharing(&rp, &conf) {
                                Ok(_) => {
                                    accepted = true;
                                    break 'ev;
                                }
                                Err(err) => {
                                    let msg = format!("Sharing couldn't be stopped.\n\n{err}");
                                    let mut repaint = || {
                                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                                    };
                                    show_message_dialog(
                                        conn,
                                        screen_num,
                                        ctx,
                                        "Network access",
                                        &msg,
                                        MsgKind::Error,
                                        &mut repaint,
                                    );
                                    dirty = true;
                                }
                            }
                        } else if lay.change_btn.map_or(false, |r| r.contains(mx, my)) {
                            open_share_after = true;
                            accepted = true;
                            break 'ev;
                        }
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    if keys.group0_keysym(e.detail) == XK_ESCAPE {
                        break 'ev;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }
        if ctx.refresh_theme() {
            dirty = true;
        }
        if dirty {
            lay = render(&mut surf, ctx, cur_w, cur_h, hover_mx, hover_my);
        }
        let wait_ms = idle_timeout_ms(Instant::now(), &[], false, ctx.theme_watched());
        wait_x11_or_timeout(conn, ctx, true, &[], wait_ms);
    }

    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    if let Some(ref mut cb) = on_parent_expose {
        cb();
    }
    if open_share_after {
        run_network_access(conn, screen_num, ctx, &rp, None);
    }
    accepted
}

// ---------------------------------------------------------------------------
// NetworkAccess (`--share PATH`) — 2-page wizard
// ---------------------------------------------------------------------------

pub fn run_network_access(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    path: &Path,
    mut on_parent_expose: Option<&mut dyn FnMut()>,
) -> bool {
    let scale = ctx.scale;
    let rp = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let conf = Conf::load(None);
    let existing = shares::shares_for(&rp, &conf);
    let first_share = existing.first().cloned();
    let verdict = shares::check_folder(&rp, true);
    let gate = shares::write_gate();
    let me_sid = shares::sid_of_me();
    let choices: Vec<(String, String)> = shares::people_choices()
        .into_iter()
        .filter(|(_, n)| n != &shares::me())
        .collect();

    let mut rows: Vec<(String, char, bool)> = vec![(me_sid.clone(), 'F', true)];
    if let Some(ref sh) = first_share {
        for (sid, letter) in &sh.acl {
            if sid != &me_sid && matches!(letter, 'R' | 'F') {
                rows.push((sid.clone(), *letter, false));
            }
        }
    }

    let mut problems: Vec<(BannerKind, String)> = Vec::new();
    let us_state = shares::usershare_dir_state(&conf);
    if verdict.level == VerdictLevel::Refuse {
        problems.push((BannerKind::Warn, verdict.reasons.join(" ")));
    }
    if us_state != "ok" {
        problems.push((
            BannerKind::Info,
            shares::usershare_problem_text(us_state).to_string(),
        ));
    }
    if let Some(ref g) = gate {
        problems.push((BannerKind::Info, g.clone()));
    }
    let blocked = !problems.is_empty();
    let has_warn = verdict.level == VerdictLevel::Warn && !blocked;
    let warn_msg = {
        let mut s = verdict.reasons.join("\n");
        if !verdict.note.is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(&verdict.note);
        }
        s
    };

    let Ok((win, geom_store)) = open_dialog_window(
        conn,
        screen_num,
        "Network access",
        Some("share"),
        640,
        470,
        500,
        360,
        scale,
        &mut ctx.icons,
    ) else {
        return false;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let Ok(mut clip) = ClipboardManager::new(conn) else {
        let _ = conn.destroy_window(win.window);
        return false;
    };

    let mut name_input = TextInput::new("");
    name_input.focused = !blocked;
    let mut share_anyway = false;
    let mut selected_row: Option<usize> = None;
    let mut page2_name: Option<String> = None;
    let mut copy_path_until: Option<Instant> = None;
    let mut copy_ip_until: Option<Instant> = None;
    let mut turning_on = false;
    let mut turn_on_rx: Option<Receiver<(Option<String>, Option<String>)>> = None;
    let mut fw_warn_after: Option<String> = None;
    // Without the system helper the switch can't work: keep the button disabled up front
    // (as the main window does) instead of failing with "service isn't reachable".
    let svc_ok = shares::service_installed() || shares::env_opt("BUS_ADDRESS").is_some();
    let mut svc_state: Option<ServiceState> = if svc_ok {
        dbus_client::get_service_state()
    } else {
        None
    };

    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;

    #[derive(Default, Clone)]
    struct NaLay {
        combo: Rect,
        combo_arrow: Rect,
        add_btn: Rect,
        tree_rect: Rect,
        row_rects: Vec<Rect>,
        level_btns: Vec<(usize, Rect)>,
        anyway_cb: Option<Rect>,
        trouble_link: Rect,
        share_btn: Rect,
        cancel_btn: Rect,
        // page 2
        copy_path_btn: Rect,
        copy_ip_btn: Option<Rect>,
        turn_on_btn: Option<Rect>,
        set_pw_btn: Option<Rect>,
        show_all_link: Rect,
        done_btn: Rect,
    }

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  w: i32,
                  h: i32,
                  name_input: &TextInput,
                  rows: &[(String, char, bool)],
                  selected_row: Option<usize>,
                  share_anyway: bool,
                  page2_name: &Option<String>,
                  copy_path_until: Option<Instant>,
                  copy_ip_until: Option<Instant>,
                  turning_on: bool,
                  fw_warn_after: &Option<String>,
                  svc_state: &Option<ServiceState>,
                  mx: i32,
                  my: i32|
     -> NaLay {
        let pal = ctx.palette();
        surf.ensure_size(conn, w as u32, h as u32);
        let strip_h = px(46, scale);
        surf.clear(pal.page);
        let pad_x = px(30, scale);
        let iw = w - pad_x * 2;
        let mut lay = NaLay::default();

        if let Some(ref shared_name) = page2_name {
            // ---------------- Page 2: Your folder is shared / Almost ready ----------------
            let units = shares::unit_states();
            let smbd_missing = !units.smbd.installed && units.smbd.program != Some(true);
            let smbd_off = !smbd_missing && !units.smbd.active;
            let need_pw = conf.password_protected()
                && svc_state.as_ref().and_then(|s| s.has_password) == Some(false);
            let ready = !smbd_missing && !smbd_off && !need_pw;
            let heading = if ready {
                "✓ Your folder is shared"
            } else {
                "Almost ready to share"
            };
            let mut y = px(20, scale);
            y += widgets::draw_wrapped_clipped(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                heading,
                16.0,
                scale,
                FontRole::UiRegular,
                pal.head,
                0,
                h - strip_h,
            );
            y += px(8, scale);
            y += widgets::draw_wrapped_clipped(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                "Copy a network path below to open this folder from another PC.",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
                0,
                h - strip_h,
            );
            y += px(10, scale);

            let addrs = shares::addresses();
            let alt_text = if !addrs.is_empty() {
                let paths_s: Vec<String> = addrs
                    .iter()
                    .map(|a| format!("\\\\{a}\\{shared_name}"))
                    .collect();
                Some(format!(
                    "If another PC can't find {} by name: {}",
                    shares::hostname(),
                    paths_s.join("  ")
                ))
            } else {
                None
            };
            let box_h = if alt_text.is_some() {
                px(94, scale)
            } else {
                px(68, scale)
            };
            let box_r = Rect::new(pad_x, y, iw, box_h);
            widgets::draw_card_clipped(surf, box_r, scale, &pal, 0, h - strip_h);

            let ic_sz = px(32, scale);
            icons::draw_shared_folder(surf, box_r.x + px(12, scale), box_r.y + px(14, scale), ic_sz, &pal);
            let tx = box_r.x + px(12, scale) + ic_sz + px(10, scale);
            let btn_w = px(92, scale);
            let btn_h = px(25, scale);
            let bx = box_r.right() - px(12, scale) - btn_w;
            let text_max_x = bx - px(8, scale);

            let fname = rp
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Folder");
            let (asc, _) = widgets::line_metrics(&mut ctx.text, 12.5, scale, FontRole::UiBold);
            surf.draw_text(
                &mut ctx.text,
                tx,
                box_r.y + px(12, scale) + asc,
                text_max_x,
                fname,
                12.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );

            let np = shares::network_path(shared_name, None);
            let row2_y = box_r.y + px(34, scale);
            let by2 = widgets::center_baseline(&mut ctx.text, row2_y, btn_h, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                &mut ctx.text,
                tx,
                by2,
                text_max_x,
                &np,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            lay.copy_path_btn = Rect::new(bx, row2_y, btn_w, btn_h);
            let cp_lbl = if copy_path_until.map_or(false, |t| Instant::now() < t) {
                "Copied ✓"
            } else {
                "Copy path"
            };
            widgets::draw_button(
                surf,
                &mut ctx.text,
                &mut ctx.icons,
                lay.copy_path_btn,
                cp_lbl,
                ButtonStyle {
                    enabled: true,
                    hovered: lay.copy_path_btn.contains(mx, my),
                    pill: true,
                    ..Default::default()
                },
                scale,
                &pal,
            );

            if let Some(ref alt) = alt_text {
                let row3_y = box_r.y + px(62, scale);
                let by3 = widgets::center_baseline(
                    &mut ctx.text,
                    row3_y,
                    btn_h,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                );
                surf.draw_text(
                    &mut ctx.text,
                    tx,
                    by3,
                    text_max_x,
                    alt,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
                let ip_r = Rect::new(bx, row3_y, btn_w, btn_h);
                lay.copy_ip_btn = Some(ip_r);
                let cip_lbl = if copy_ip_until.map_or(false, |t| Instant::now() < t) {
                    "Copied ✓"
                } else {
                    "Copy IP"
                };
                widgets::draw_button(
                    surf,
                    &mut ctx.text,
                    &mut ctx.icons,
                    ip_r,
                    cip_lbl,
                    ButtonStyle {
                        enabled: true,
                        hovered: ip_r.contains(mx, my),
                        pill: true,
                        ..Default::default()
                    },
                    scale,
                    &pal,
                );
            }
            y += box_h + px(10, scale);

            if smbd_missing {
                let msg = "Samba (the file sharing server) isn't installed, so other PCs can't open the folder yet.";
                let bh = widgets::measure_banner_height(&mut ctx.text, iw, msg, false, scale);
                widgets::draw_banner(
                    surf,
                    &mut ctx.text,
                    Rect::new(pad_x, y, iw, bh),
                    BannerKind::Info,
                    msg,
                    false,
                    scale,
                    &pal,
                    0,
                    h - strip_h,
                );
                y += bh + px(8, scale);
            } else if smbd_off {
                let msg = "File sharing is turned off, so other PCs can't open this folder yet.";
                let bh = widgets::measure_banner_height(&mut ctx.text, iw, msg, true, scale);
                if let Some(er) = widgets::draw_banner(
                    surf,
                    &mut ctx.text,
                    Rect::new(pad_x, y, iw, bh),
                    BannerKind::Info,
                    msg,
                    true,
                    scale,
                    &pal,
                    0,
                    h - strip_h,
                ) {
                    let lbl = if turning_on {
                        "Waiting for permission..."
                    } else {
                        "Turn on file sharing"
                    };
                    let bw = widgets::measure_button_width(&mut ctx.text, lbl, true, scale);
                    let br = Rect::new(er.x, er.y, bw, er.h);
                    widgets::draw_button(
                        surf,
                        &mut ctx.text,
                        &mut ctx.icons,
                        br,
                        lbl,
                        ButtonStyle {
                            enabled: gate.is_none() && !turning_on && svc_ok,
                            hovered: br.contains(mx, my),
                            shield: true,
                            ..Default::default()
                        },
                        scale,
                        &pal,
                    );
                    lay.turn_on_btn = Some(br);
                }
                y += bh + px(8, scale);
            }

            if need_pw {
                let msg = format!(
                    "Other PCs sign in as {} with a network password, and it isn't set yet.",
                    shares::me()
                );
                let bh = widgets::measure_banner_height(&mut ctx.text, iw, &msg, true, scale);
                if let Some(er) = widgets::draw_banner(
                    surf,
                    &mut ctx.text,
                    Rect::new(pad_x, y, iw, bh),
                    BannerKind::Info,
                    &msg,
                    true,
                    scale,
                    &pal,
                    0,
                    h - strip_h,
                ) {
                    let lbl = "Set network password...";
                    let bw = widgets::measure_button_width(&mut ctx.text, lbl, true, scale);
                    let br = Rect::new(er.x, er.y, bw, er.h);
                    widgets::draw_button(
                        surf,
                        &mut ctx.text,
                        &mut ctx.icons,
                        br,
                        lbl,
                        ButtonStyle {
                            enabled: gate.is_none(),
                            hovered: br.contains(mx, my),
                            shield: true,
                            ..Default::default()
                        },
                        scale,
                        &pal,
                    );
                    lay.set_pw_btn = Some(br);
                }
                y += bh + px(8, scale);
            }

            if let Some(ref fwe) = fw_warn_after {
                let msg = format!(
                    "File sharing is on, but the firewall wasn't changed: {fwe} Other PCs can't \
                     connect while the firewall is on and File and Printer Sharing isn't allowed."
                );
                let bh = widgets::measure_banner_height(&mut ctx.text, iw, &msg, false, scale);
                widgets::draw_banner(
                    surf,
                    &mut ctx.text,
                    Rect::new(pad_x, y, iw, bh),
                    BannerKind::Info,
                    &msg,
                    false,
                    scale,
                    &pal,
                    0,
                    h - strip_h,
                );
                y += bh + px(8, scale);
            }

            let link_text = "Show me all the network shares on this computer.";
            let lhov = Rect::new(pad_x, y, iw, px(20, scale)).contains(mx, my);
            lay.show_all_link = widgets::draw_link(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                link_text,
                true,
                lhov,
                scale,
                &pal,
            );

            // Bottom strip: Done
            let sy = h - strip_h;
            surf.fill_rect(0, sy, w, strip_h, pal.frame);
            surf.fill_rect(0, sy, w, px(1, scale).max(1), pal.dialog_strip_line);
            let dw = widgets::measure_button_width(&mut ctx.text, "Done", false, scale);
            let dh = px(26, scale);
            lay.done_btn = Rect::new(w - px(12, scale) - dw, sy + (strip_h - dh) / 2, dw, dh);
            widgets::draw_button(
                surf,
                &mut ctx.text,
                &mut ctx.icons,
                lay.done_btn,
                "Done",
                ButtonStyle {
                    enabled: true,
                    hovered: lay.done_btn.contains(mx, my),
                    default: true,
                    ..Default::default()
                },
                scale,
                &pal,
            );
        } else {
            // ---------------- Page 1: Choose people to share with ----------------
            let mut y = px(20, scale);
            y += widgets::draw_wrapped_clipped(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                "Choose people to share with",
                16.0,
                scale,
                FontRole::UiRegular,
                pal.head,
                0,
                h - strip_h,
            );
            y += px(8, scale);
            y += widgets::draw_wrapped_clipped(
                surf,
                &mut ctx.text,
                pad_x,
                y,
                iw,
                "Type a name and then click Add, or click the arrow to find someone.",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
                0,
                h - strip_h,
            );
            y += px(10, scale);

            let combo_w = px(300, scale).min(iw - px(90, scale));
            let combo_h = px(26, scale);
            let arrow_w = px(22, scale);
            lay.combo = Rect::new(pad_x, y, combo_w, combo_h);
            lay.combo_arrow = Rect::new(lay.combo.right() - arrow_w, y, arrow_w, combo_h);
            name_input.draw(
                surf,
                &mut ctx.text,
                lay.combo,
                !blocked,
                lay.combo.contains(mx, my),
                arrow_w,
                scale,
                &pal,
            );
            let arr_sz = px(10, scale);
            icons::draw_small_arrow(
                surf,
                lay.combo_arrow.x + (arrow_w - arr_sz) / 2,
                lay.combo_arrow.y + (combo_h - arr_sz) / 2,
                arr_sz,
                true,
                if blocked { pal.disabled_text } else { pal.text },
            );

            let add_w = widgets::measure_button_width(&mut ctx.text, "Add", false, scale);
            lay.add_btn = Rect::new(lay.combo.right() + px(8, scale), y, add_w, combo_h);
            widgets::draw_button(
                surf,
                &mut ctx.text,
                &mut ctx.icons,
                lay.add_btn,
                "Add",
                ButtonStyle {
                    enabled: !blocked,
                    hovered: lay.add_btn.contains(mx, my),
                    ..Default::default()
                },
                scale,
                &pal,
            );
            y += combo_h + px(10, scale);

            // Compute bottom space needed for bars + trouble link
            let mut bars_total_h = 0;
            for (_, txt) in &problems {
                bars_total_h +=
                    widgets::measure_banner_height(&mut ctx.text, iw, txt, false, scale)
                        + px(6, scale);
            }
            if has_warn {
                bars_total_h +=
                    widgets::measure_banner_height(&mut ctx.text, iw, &warn_msg, true, scale)
                        + px(6, scale);
            }
            let trouble_h = px(22, scale);
            let tree_bottom = h - strip_h - px(14, scale) - trouble_h - bars_total_h;
            let tree_h = (tree_bottom - y).max(px(90, scale));
            lay.tree_rect = Rect::new(pad_x, y, iw, tree_h);

            // Draw tree table
            surf.fill_rect(
                lay.tree_rect.x,
                lay.tree_rect.y,
                lay.tree_rect.w,
                lay.tree_rect.h,
                pal.table,
            );
            let hdr_h = px(24, scale);
            let col1_w = px(160, scale).min(iw / 2);
            let col0_w = iw - col1_w;
            surf.fill_rect(lay.tree_rect.x, lay.tree_rect.y, iw, hdr_h, pal.table_head);
            let st = px(1, scale).max(1);
            surf.fill_rect(
                lay.tree_rect.x,
                lay.tree_rect.y + hdr_h - st,
                iw,
                st,
                pal.group_line,
            );
            surf.fill_rect(
                lay.tree_rect.x + col0_w,
                lay.tree_rect.y,
                st,
                hdr_h,
                pal.group_line,
            );
            let hby = widgets::center_baseline(
                &mut ctx.text,
                lay.tree_rect.y,
                hdr_h,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                &mut ctx.text,
                lay.tree_rect.x + px(6, scale),
                hby,
                lay.tree_rect.x + col0_w - px(4, scale),
                "Name",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            surf.draw_text(
                &mut ctx.text,
                lay.tree_rect.x + col0_w + px(6, scale),
                hby,
                lay.tree_rect.right() - px(4, scale),
                "Permission Level",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );

            let row_h = px(24, scale);
            let ic_sz = px(16, scale);
            let mut ry = lay.tree_rect.y + hdr_h + px(2, scale);
            for (idx, (sid, letter, is_owner)) in rows.iter().enumerate() {
                if ry + row_h > lay.tree_rect.bottom() - st {
                    break;
                }
                let rr = Rect::new(lay.tree_rect.x + st, ry, iw - st * 2, row_h);
                lay.row_rects.push(rr);
                let is_sel = selected_row == Some(idx);
                let is_hov = rr.contains(mx, my);
                if is_sel {
                    surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.row_sel);
                } else if is_hov {
                    surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.hover_list);
                }
                let fg = if is_sel { pal.row_sel_text } else { pal.text };
                let ix = rr.x + px(6, scale);
                let iy = rr.y + (row_h - ic_sz) / 2;
                if sid == shares::EVERYONE {
                    icons::draw_people(surf, ix, iy, ic_sz, &pal);
                } else {
                    icons::draw_person(surf, ix, iy, ic_sz, &pal);
                }
                let rby = widgets::center_baseline(
                    &mut ctx.text,
                    rr.y,
                    rr.h,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let nm = shares::sid_name(sid);
                surf.draw_text(
                    &mut ctx.text,
                    ix + ic_sz + px(6, scale),
                    rby,
                    lay.tree_rect.x + col0_w - px(4, scale),
                    &nm,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    fg,
                );

                let perm_x = lay.tree_rect.x + col0_w + px(6, scale);
                if *is_owner {
                    surf.draw_text(
                        &mut ctx.text,
                        perm_x,
                        rby,
                        lay.tree_rect.right() - px(4, scale),
                        "Owner",
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        fg,
                    );
                } else {
                    let lbl = format!("{}  ▾", shares::level_label(*letter));
                    let lw = widgets::text_width(&mut ctx.text, &lbl, 12.0, scale, FontRole::UiRegular)
                        + px(12, scale);
                    let lbtn = Rect::new(perm_x - px(2, scale), rr.y + px(1, scale), lw, row_h - px(2, scale));
                    if !blocked && lbtn.contains(mx, my) {
                        surf.fill_rect(lbtn.x, lbtn.y, lbtn.w, lbtn.h, pal.button_hover);
                        surf.stroke_rect(lbtn.x, lbtn.y, lbtn.w, lbtn.h, st, pal.border);
                    }
                    surf.draw_text(
                        &mut ctx.text,
                        perm_x + px(2, scale),
                        rby,
                        lay.tree_rect.right() - px(4, scale),
                        &lbl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        if blocked { pal.disabled_text } else { fg },
                    );
                    lay.level_btns.push((idx, lbtn));
                }
                ry += row_h;
            }
            surf.stroke_rect(
                lay.tree_rect.x,
                lay.tree_rect.y,
                lay.tree_rect.w,
                lay.tree_rect.h,
                st,
                pal.border,
            );

            let mut by_pos = lay.tree_rect.bottom() + px(8, scale);
            for (kind, txt) in &problems {
                let bh = widgets::measure_banner_height(&mut ctx.text, iw, txt, false, scale);
                widgets::draw_banner(
                    surf,
                    &mut ctx.text,
                    Rect::new(pad_x, by_pos, iw, bh),
                    *kind,
                    txt,
                    false,
                    scale,
                    &pal,
                    0,
                    h - strip_h,
                );
                by_pos += bh + px(6, scale);
            }
            if has_warn {
                let bh = widgets::measure_banner_height(&mut ctx.text, iw, &warn_msg, true, scale);
                if let Some(er) = widgets::draw_banner(
                    surf,
                    &mut ctx.text,
                    Rect::new(pad_x, by_pos, iw, bh),
                    BannerKind::Warn,
                    &warn_msg,
                    true,
                    scale,
                    &pal,
                    0,
                    h - strip_h,
                ) {
                    let cb_sz = px(15, scale);
                    let cb_y = er.y + (er.h - cb_sz) / 2;
                    let cb_rect = Rect::new(er.x, er.y, px(160, scale), er.h);
                    icons::draw_checkbox(
                        surf,
                        er.x,
                        cb_y,
                        cb_sz,
                        share_anyway,
                        true,
                        cb_rect.contains(mx, my),
                        &pal,
                    );
                    let cby = widgets::center_baseline(
                        &mut ctx.text,
                        er.y,
                        er.h,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                    );
                    surf.draw_text(
                        &mut ctx.text,
                        er.x + cb_sz + px(6, scale),
                        cby,
                        er.right(),
                        "Share it anyway",
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.warn_text,
                    );
                    lay.anyway_cb = Some(cb_rect);
                }
                by_pos += bh + px(6, scale);
            }

            let tr_hov = Rect::new(pad_x, by_pos, px(180, scale), px(20, scale)).contains(mx, my);
            lay.trouble_link = widgets::draw_link(
                surf,
                &mut ctx.text,
                pad_x,
                by_pos,
                iw,
                "I'm having trouble sharing",
                true,
                tr_hov,
                scale,
                &pal,
            );

            // Bottom strip: Share + Cancel
            let sy = h - strip_h;
            surf.fill_rect(0, sy, w, strip_h, pal.frame);
            surf.fill_rect(0, sy, w, st, pal.dialog_strip_line);
            let btn_h = px(26, scale);
            let cancel_w = widgets::measure_button_width(&mut ctx.text, "Cancel", false, scale);
            let share_w = widgets::measure_button_width(&mut ctx.text, "Share", false, scale);
            lay.cancel_btn = Rect::new(
                w - px(12, scale) - cancel_w,
                sy + (strip_h - btn_h) / 2,
                cancel_w,
                btn_h,
            );
            lay.share_btn = Rect::new(
                lay.cancel_btn.x - px(8, scale) - share_w,
                sy + (strip_h - btn_h) / 2,
                share_w,
                btn_h,
            );
            let can_share = !blocked && (!has_warn || share_anyway);
            widgets::draw_button(
                surf,
                &mut ctx.text,
                &mut ctx.icons,
                lay.share_btn,
                "Share",
                ButtonStyle {
                    enabled: can_share,
                    hovered: lay.share_btn.contains(mx, my),
                    primary: true,
                    ..Default::default()
                },
                scale,
                &pal,
            );
            widgets::draw_button(
                surf,
                &mut ctx.text,
                &mut ctx.icons,
                lay.cancel_btn,
                "Cancel",
                ButtonStyle {
                    enabled: true,
                    hovered: lay.cancel_btn.contains(mx, my),
                    ..Default::default()
                },
                scale,
                &pal,
            );
        }

        let _ = surf.present(conn, win.window, win.gc, win.depth);
        lay
    };

    let mut lay = render(
        &mut surf,
        ctx,
        cur_w,
        cur_h,
        &name_input,
        &rows,
        selected_row,
        share_anyway,
        &page2_name,
        copy_path_until,
        copy_ip_until,
        turning_on,
        &fw_warn_after,
        &svc_state,
        -1,
        -1,
    );
    if let Some(ref sp) = ctx.shot_path {
        let _ = surf.save_png(sp);
        surf.release(conn);
        cursors.release(conn);
        let _ = conn.destroy_window(win.window);
        return true;
    }
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let mut accepted = false;
    'ev: loop {
        let mut dirty = false;
        if let Some(ref rx) = turn_on_rx {
            if let Ok((share_err, fw_err)) = rx.try_recv() {
                turn_on_rx = None;
                turning_on = false;
                if let Some(err) = share_err {
                    let mut repaint = || {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    };
                    show_message_dialog(
                        conn,
                        screen_num,
                        ctx,
                        "Network access",
                        &err,
                        MsgKind::Error,
                        &mut repaint,
                    );
                } else {
                    fw_warn_after = fw_err;
                }
                dirty = true;
            }
        }
        if let Some(t) = copy_path_until {
            if Instant::now() >= t {
                copy_path_until = None;
                dirty = true;
            }
        }
        if let Some(t) = copy_ip_until {
            if Instant::now() >= t {
                copy_ip_until = None;
                dirty = true;
            }
        }

        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => {
                    if let Some(ref mut cb) = on_parent_expose {
                        cb();
                    }
                }
                Event::SelectionRequest(req) => {
                    let _ = clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => clip.handle_selection_clear(&ev),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as i32 != cur_w || e.height as i32 != cur_h {
                        cur_w = e.width as i32;
                        cur_h = e.height as i32;
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    let kind = if turning_on {
                        CursorKind::Wait
                    } else if page2_name.is_some() {
                        if lay.show_all_link.contains(hover_mx, hover_my) {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        }
                    } else if lay.trouble_link.contains(hover_mx, hover_my) {
                        CursorKind::Pointer
                    } else if !blocked
                        && lay.combo.contains(hover_mx, hover_my)
                        && !lay.combo_arrow.contains(hover_mx, hover_my)
                    {
                        CursorKind::Text
                    } else {
                        CursorKind::Arrow
                    };
                    cursors.set(conn, win.window, kind);
                    dirty = true;
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if let Some(ref sname) = page2_name.clone() {
                        if lay.done_btn.contains(mx, my) {
                            accepted = true;
                            break 'ev;
                        } else if lay.copy_path_btn.contains(mx, my) {
                            clip.set_text(conn, win.window, shares::network_path(sname, None));
                            copy_path_until = Some(Instant::now() + Duration::from_millis(1500));
                            dirty = true;
                        } else if lay.copy_ip_btn.map_or(false, |r| r.contains(mx, my)) {
                            if let Some(addr) = shares::addresses().first() {
                                clip.set_text(conn, win.window, format!("\\\\{addr}\\{sname}"));
                                copy_ip_until = Some(Instant::now() + Duration::from_millis(1500));
                                dirty = true;
                            }
                        } else if lay.turn_on_btn.map_or(false, |r| r.contains(mx, my))
                            && gate.is_none()
                            && !turning_on
                            && svc_ok
                        {
                            turning_on = true;
                            turn_on_rx = Some(dbus_client::spawn_turn_on_sharing());
                            dirty = true;
                        } else if lay.set_pw_btn.map_or(false, |r| r.contains(mx, my))
                            && gate.is_none()
                        {
                            let mut repaint = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            run_password_dialog(conn, screen_num, ctx, Some(&mut repaint));
                            svc_state = dbus_client::get_service_state();
                            dirty = true;
                        } else if lay.show_all_link.contains(mx, my) {
                            spawn_self(&["--advanced", "shares"]);
                        }
                    } else {
                        if lay.cancel_btn.contains(mx, my) {
                            break 'ev;
                        } else if lay.trouble_link.contains(mx, my) {
                            let body = TROUBLE_TEMPLATE.replace("{HOST}", &shares::hostname());
                            let mut repaint = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            show_message_dialog(
                                conn,
                                screen_num,
                                ctx,
                                "Network access",
                                &body,
                                MsgKind::Info,
                                &mut repaint,
                            );
                            dirty = true;
                        } else if !blocked && lay.combo_arrow.contains(mx, my) {
                            let items: Vec<MenuItem> = choices
                                .iter()
                                .map(|(sid, nm)| MenuItem::action(sid.clone(), nm.clone()))
                                .collect();
                            if !items.is_empty() {
                                let (ox, oy) = window_origin(conn, win.root, win.window);
                                let light = ctx.palette().light;
                                let mut repaint = || {
                                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                                };
                                if let Some(picked_sid) = show_context_menu_with_expose(
                                    conn,
                                    screen_num,
                                    &mut ctx.text,
                                    &mut ctx.icons,
                                    &items,
                                    ox + lay.combo.x,
                                    oy + lay.combo.bottom(),
                                    scale,
                                    None,
                                    Some(light),
                                    Some(&mut repaint),
                                ) {
                                    name_input.set_text(shares::sid_name(&picked_sid));
                                    dirty = true;
                                }
                            }
                        } else if !blocked && lay.combo.contains(mx, my) {
                            name_input.focused = true;
                            dirty = true;
                        } else if !blocked && lay.add_btn.contains(mx, my) {
                            let typed = name_input.text.trim().to_string();
                            if let Some(sid) = shares::resolve_name(&typed) {
                                if !rows.iter().any(|(s, _, _)| s == &sid) {
                                    rows.push((sid, 'R', false));
                                }
                                name_input.set_text("");
                                dirty = true;
                            } else {
                                let msg = format!(
                                    "\"{typed}\" was not found. Choose a name from the list \
                                     (people who can sign in to this PC, or Everyone)."
                                );
                                let mut repaint = || {
                                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                                };
                                show_message_dialog(
                                    conn,
                                    screen_num,
                                    ctx,
                                    "Network access",
                                    &msg,
                                    MsgKind::Warn,
                                    &mut repaint,
                                );
                                dirty = true;
                            }
                        } else if lay.anyway_cb.map_or(false, |r| r.contains(mx, my)) {
                            share_anyway = !share_anyway;
                            dirty = true;
                        } else if !blocked
                            && (!has_warn || share_anyway)
                            && lay.share_btn.contains(mx, my)
                        {
                            let acl: Vec<(String, char)> =
                                rows.iter().map(|(s, l, _)| (s.clone(), *l)).collect();
                            let protected = conf.password_protected();
                            let guest =
                                !protected && acl.iter().any(|(s, _)| s == shares::EVERYONE);
                            let name = first_share
                                .as_ref()
                                .map(|s| s.name.clone())
                                .unwrap_or_else(|| {
                                    shares::unique_name(&rp, &conf, &shares::read_shares(&conf))
                                });
                            let comment = first_share
                                .as_ref()
                                .map(|s| s.comment.clone())
                                .unwrap_or_default();
                            match shares::add_share(
                                &name,
                                &rp,
                                &acl,
                                &comment,
                                guest,
                                first_share.is_some(),
                                &conf,
                                has_warn && share_anyway,
                            ) {
                                Ok(()) => {
                                    page2_name = Some(name);
                                    dirty = true;
                                }
                                Err(err) => {
                                    let msg = format!("The folder couldn't be shared.\n\n{err}");
                                    let mut repaint = || {
                                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                                    };
                                    show_message_dialog(
                                        conn,
                                        screen_num,
                                        ctx,
                                        "Network access",
                                        &msg,
                                        MsgKind::Error,
                                        &mut repaint,
                                    );
                                    dirty = true;
                                }
                            }
                        } else {
                            // Check permission dropdown buttons first
                            let mut handled_lvl = false;
                            if !blocked {
                                for &(row_idx, lbtn) in &lay.level_btns {
                                    if lbtn.contains(mx, my) {
                                        let cur_letter = rows[row_idx].1;
                                        let items = vec![
                                            MenuItem::action("R", "Read").with_mark(
                                                if cur_letter == 'R' {
                                                    MenuMark::Check
                                                } else {
                                                    MenuMark::None
                                                },
                                            ),
                                            MenuItem::action("F", "Read/Write").with_mark(
                                                if cur_letter == 'F' {
                                                    MenuMark::Check
                                                } else {
                                                    MenuMark::None
                                                },
                                            ),
                                            MenuItem::Separator,
                                            MenuItem::action("remove", "Remove"),
                                        ];
                                        let (ox, oy) = window_origin(conn, win.root, win.window);
                                        let light = ctx.palette().light;
                                        let mut repaint = || {
                                            let _ =
                                                surf.present(conn, win.window, win.gc, win.depth);
                                        };
                                        if let Some(act) = show_context_menu_with_expose(
                                            conn,
                                            screen_num,
                                            &mut ctx.text,
                                            &mut ctx.icons,
                                            &items,
                                            ox + lbtn.x,
                                            oy + lbtn.bottom(),
                                            scale,
                                            None,
                                            Some(light),
                                            Some(&mut repaint),
                                        ) {
                                            match act.as_str() {
                                                "R" => rows[row_idx].1 = 'R',
                                                "F" => rows[row_idx].1 = 'F',
                                                "remove" => {
                                                    rows.remove(row_idx);
                                                    selected_row = None;
                                                }
                                                _ => {}
                                            }
                                            dirty = true;
                                        }
                                        handled_lvl = true;
                                        break;
                                    }
                                }
                            }
                            if !handled_lvl {
                                for (idx, rr) in lay.row_rects.iter().enumerate() {
                                    if rr.contains(mx, my) {
                                        selected_row = Some(idx);
                                        name_input.focused = false;
                                        dirty = true;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    if sym == XK_ESCAPE {
                        if page2_name.is_some() {
                            accepted = true;
                        }
                        break 'ev;
                    } else if matches!(sym, XK_RETURN | XK_KP_ENTER) && page2_name.is_some() {
                        accepted = true;
                        break 'ev;
                    } else if page2_name.is_none()
                        && !blocked
                        && name_input.focused
                        && name_input.handle_key(e.detail, e.state, &keys, conn, win.window, &mut clip)
                    {
                        dirty = true;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    if page2_name.is_some() {
                        accepted = true;
                    }
                    break 'ev;
                }
                _ => {}
            }
        }
        if ctx.refresh_theme() {
            dirty = true;
        }
        if dirty {
            lay = render(
                &mut surf,
                ctx,
                cur_w,
                cur_h,
                &name_input,
                &rows,
                selected_row,
                share_anyway,
                &page2_name,
                copy_path_until,
                copy_ip_until,
                turning_on,
                &fw_warn_after,
                &svc_state,
                hover_mx,
                hover_my,
            );
        }
        let wait_ms = idle_timeout_ms(
            Instant::now(),
            &[copy_path_until, copy_ip_until],
            turn_on_rx.is_some(),
            ctx.theme_watched(),
        );
        wait_x11_or_timeout(conn, ctx, true, &[], wait_ms);
    }

    save_dialog_geom(conn, &win, &geom_store, Some("share"), scale);
    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    if let Some(ref mut cb) = on_parent_expose {
        cb();
    }
    accepted
}

// ---------------------------------------------------------------------------
// PropertiesWindow (`--properties PATH`) — `<folder> Properties` > Sharing tab
// ---------------------------------------------------------------------------

pub fn run_properties(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    path: &Path,
) -> bool {
    let scale = ctx.scale;
    let rp = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let folder_name = rp
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Folder")
        .to_string();
    let rp_str = rp.to_string_lossy().into_owned();
    let title = format!("{folder_name} — Sharing");

    let Ok((win, geom_store)) = open_dialog_window(
        conn,
        screen_num,
        &title,
        Some("properties"),
        460,
        430,
        380,
        360,
        scale,
        &mut ctx.icons,
    ) else {
        return false;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let Ok(mut clip) = ClipboardManager::new(conn) else {
        let _ = conn.destroy_window(win.window);
        return false;
    };
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;
    let mut copy_until: Option<Instant> = None;

    let mut conf = Conf::load(None);
    let mut mine: Vec<Share> = shares::shares_for(&rp, &conf);
    let mut verdict = shares::check_folder(&rp, false);
    let mut watcher = FileWatcher::new(&[conf.usershare_dir.join(".watch")]).ok();

    #[derive(Default, Clone, Copy)]
    struct PropLay {
        copy_btn: Option<Rect>,
        share_btn: Rect,
        adv_btn: Rect,
        nsc_link: Rect,
        ok_btn: Rect,
        cancel_btn: Rect,
    }

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  w: i32,
                  h: i32,
                  conf: &Conf,
                  mine: &[Share],
                  verdict: &Verdict,
                  copy_until: Option<Instant>,
                  mx: i32,
                  my: i32|
     -> PropLay {
        let pal = ctx.palette();
        let st = px(1, scale).max(1);
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.page);

        let pad = px(16, scale);
        let strip_h = px(52, scale);
        let view_bot = h - strip_h;
        let iw = (w - pad * 2).max(px(200, scale));
        let refused = verdict.level == VerdictLevel::Refuse;
        let is_shared = !mine.is_empty();
        let mut lay = PropLay::default();

        // Top folder summary header
        let mut y = pad;
        let ic_sz = px(34, scale);
        if is_shared {
            icons::draw_shared_folder(surf, pad, y + px(2, scale), ic_sz, &pal);
        } else {
            icons::draw_folder(surf, pad, y + px(2, scale), ic_sz, &pal);
        }
        let htx = pad + ic_sz + px(12, scale);
        let status_lbl = if is_shared { "Shared" } else { "Not shared" };
        let st_w = widgets::measure_pill_width(&mut ctx.text, status_lbl, true, scale);
        let st_h = px(22, scale);
        let st_r = Rect::new(w - pad - st_w, y + px(4, scale), st_w, st_h);
        widgets::draw_pill_clipped(
            surf,
            &mut ctx.text,
            st_r,
            status_lbl,
            if is_shared { PillTone::Ok } else { PillTone::Off },
            true,
            scale,
            &pal,
            0,
            view_bot,
        );
        let (asc_t, lh_t) = widgets::line_metrics(&mut ctx.text, 15.0, scale, FontRole::UiBold);
        let (asc_p, lh_p) = widgets::line_metrics(&mut ctx.text, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            &mut ctx.text,
            htx,
            y + asc_t,
            st_r.x - px(8, scale),
            &folder_name,
            15.0,
            scale,
            FontRole::UiBold,
            pal.head,
        );
        surf.draw_text(
            &mut ctx.text,
            htx,
            y + lh_t + px(3, scale) + asc_p,
            w - pad,
            &rp_str,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        y += (lh_t + px(3, scale) + lh_p).max(ic_sz) + px(14, scale);

        // Card 1: Network Sharing
        let pad_i = px(14, scale);
        let ciw = (iw - pad_i * 2).max(px(140, scale));
        let net_paths_str = if is_shared {
            mine.iter()
                .map(|s| shares::network_path(&s.name, None))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            "Not shared on the network yet.".to_string()
        };
        let copy_lbl = if copy_until.map_or(false, |t| Instant::now() < t) {
            "Copied ✓"
        } else {
            "Copy path"
        };
        let copy_w = if is_shared {
            widgets::measure_pill_button_width(&mut ctx.text, copy_lbl, false, scale)
        } else {
            0
        };
        let np_tw = if is_shared {
            (ciw - copy_w - px(10, scale)).max(px(100, scale))
        } else {
            ciw
        };
        let np_h = widgets::measure_wrapped_height(&mut ctx.text, np_tw, &net_paths_str, 12.0, scale, FontRole::UiRegular);
        let (_, hdr_lh) = widgets::line_metrics(&mut ctx.text, 13.0, scale, FontRole::UiBold);
        let btn_h = px(28, scale);
        let c1_h = pad_i * 2 + hdr_lh + px(8, scale) + np_h.max(px(24, scale)) + px(12, scale) + btn_h;
        let c1 = Rect::new(pad, y, iw, c1_h);
        widgets::draw_card_clipped(surf, c1, scale, &pal, 0, view_bot);

        let (asc_h, _) = widgets::line_metrics(&mut ctx.text, 13.0, scale, FontRole::UiBold);
        let mut cy = c1.y + pad_i;
        surf.draw_text(
            &mut ctx.text,
            c1.x + pad_i,
            cy + asc_h,
            c1.right() - pad_i,
            "Network path",
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        cy += hdr_lh + px(8, scale);

        let drawn_np_h = widgets::draw_wrapped_clipped(
            surf,
            &mut ctx.text,
            c1.x + pad_i,
            cy,
            np_tw,
            &net_paths_str,
            12.0,
            scale,
            if is_shared { FontRole::UiBold } else { FontRole::UiRegular },
            if is_shared { pal.text } else { pal.dim },
            0,
            view_bot,
        );
        if is_shared {
            let cbh = px(24, scale);
            let cr = Rect::new(c1.right() - pad_i - copy_w, cy - px(2, scale), copy_w, cbh);
            lay.copy_btn = Some(cr);
            widgets::draw_button_clipped(
                surf,
                &mut ctx.text,
                &mut ctx.icons,
                cr,
                copy_lbl,
                ButtonStyle {
                    enabled: true,
                    hovered: cr.contains(mx, my),
                    pill: true,
                    ..Default::default()
                },
                scale,
                &pal,
                0,
                view_bot,
            );
        }
        cy += drawn_np_h.max(px(24, scale)) + px(12, scale);

        let sb_w = widgets::measure_button_width(&mut ctx.text, "Share folder...", false, scale);
        let ab_w = widgets::measure_button_width(&mut ctx.text, "Advanced sharing...", true, scale);
        lay.share_btn = Rect::new(c1.x + pad_i, cy, sb_w, btn_h);
        lay.adv_btn = Rect::new(lay.share_btn.right() + px(8, scale), cy, ab_w, btn_h);
        widgets::draw_button_clipped(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            lay.share_btn,
            "Share folder...",
            ButtonStyle {
                enabled: !refused,
                hovered: lay.share_btn.contains(mx, my),
                primary: true,
                ..Default::default()
            },
            scale,
            &pal,
            0,
            view_bot,
        );
        widgets::draw_button_clipped(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            lay.adv_btn,
            "Advanced sharing...",
            ButtonStyle {
                enabled: !refused,
                hovered: lay.adv_btn.contains(mx, my),
                shield: true,
                ..Default::default()
            },
            scale,
            &pal,
            0,
            view_bot,
        );
        y += c1_h + px(12, scale);

        // Card 2: Password Protection
        let prot = conf.password_protected();
        let pw_desc = if prot {
            "People must sign in with a user account and network password on this computer to open shared folders."
        } else {
            "Password-protected sharing is off: anyone on your network can open folders shared with Everyone."
        };
        let pw_dh = widgets::measure_wrapped_height(&mut ctx.text, ciw, pw_desc, 11.5, scale, FontRole::UiRegular);
        let c2_h = pad_i * 2 + hdr_lh + px(8, scale) + pw_dh + px(10, scale) + px(20, scale);
        let c2 = Rect::new(pad, y, iw, c2_h.min((view_bot - y - px(10, scale)).max(px(80, scale))));
        widgets::draw_card_clipped(surf, c2, scale, &pal, 0, view_bot);

        let mut y2 = c2.y + pad_i;
        surf.draw_text(
            &mut ctx.text,
            c2.x + pad_i,
            y2 + asc_h,
            c2.right() - pad_i - px(110, scale),
            "Password protection",
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let p_lbl = if prot { "Protected" } else { "Guest access" };
        let p_w = widgets::measure_pill_width(&mut ctx.text, p_lbl, true, scale);
        let p_h = px(20, scale);
        let p_r = Rect::new(c2.right() - pad_i - p_w, y2 + (hdr_lh - p_h) / 2, p_w, p_h);
        widgets::draw_pill_clipped(
            surf,
            &mut ctx.text,
            p_r,
            p_lbl,
            if prot { PillTone::Ok } else { PillTone::Danger },
            true,
            scale,
            &pal,
            0,
            view_bot,
        );
        y2 += hdr_lh + px(8, scale);
        y2 += widgets::draw_wrapped_clipped(
            surf,
            &mut ctx.text,
            c2.x + pad_i,
            y2,
            ciw,
            pw_desc,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
            0,
            c2.bottom() - px(24, scale),
        );
        y2 += px(8, scale);
        let link_lbl = "Open Network & Folder Sharing settings →";
        let lhov = Rect::new(c2.x + pad_i, y2, ciw, px(20, scale)).contains(mx, my);
        lay.nsc_link = widgets::draw_link(
            surf,
            &mut ctx.text,
            c2.x + pad_i,
            y2,
            ciw,
            link_lbl,
            true,
            lhov,
            scale,
            &pal,
        );

        // Clean bottom bar: OK + Close
        let sy = h - strip_h;
        surf.fill_rect(0, sy, w, strip_h, pal.frame);
        surf.fill_rect(0, sy, w, st, pal.dialog_strip_line);
        let bh = px(28, scale);
        let by = sy + (strip_h - bh) / 2;
        let close_w = widgets::measure_button_width(&mut ctx.text, "Close", false, scale);
        let ok_w = widgets::measure_button_width(&mut ctx.text, "OK", false, scale);
        lay.cancel_btn = Rect::new(w - pad - close_w, by, close_w, bh);
        lay.ok_btn = Rect::new(lay.cancel_btn.x - px(8, scale) - ok_w, by, ok_w, bh);
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            lay.ok_btn,
            "OK",
            ButtonStyle {
                enabled: true,
                hovered: lay.ok_btn.contains(mx, my),
                default: true,
                ..Default::default()
            },
            scale,
            &pal,
        );
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            lay.cancel_btn,
            "Close",
            ButtonStyle {
                enabled: true,
                hovered: lay.cancel_btn.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
        );

        let _ = surf.present(conn, win.window, win.gc, win.depth);
        lay
    };

    let mut lay = render(&mut surf, ctx, cur_w, cur_h, &conf, &mine, &verdict, copy_until, -1, -1);
    if let Some(ref sp) = ctx.shot_path {
        let _ = surf.save_png(sp);
        surf.release(conn);
        cursors.release(conn);
        let _ = conn.destroy_window(win.window);
        return true;
    }
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let mut accepted = false;
    'ev: loop {
        let mut dirty = false;
        if let Some(t) = copy_until {
            if Instant::now() >= t {
                copy_until = None;
                dirty = true;
            }
        }
        if let Some(ref mut w) = watcher {
            if !w.drain_changes().is_empty() {
                conf = Conf::load(None);
                mine = shares::shares_for(&rp, &conf);
                verdict = shares::check_folder(&rp, false);
                dirty = true;
            }
        }
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::SelectionRequest(req) => {
                    let _ = clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => clip.handle_selection_clear(&ev),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as i32 != cur_w || e.height as i32 != cur_h {
                        cur_w = e.width as i32;
                        cur_h = e.height as i32;
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    let on_ptr = lay.nsc_link.contains(hover_mx, hover_my)
                        || lay.copy_btn.map_or(false, |r| r.contains(hover_mx, hover_my))
                        || lay.share_btn.contains(hover_mx, hover_my)
                        || lay.adv_btn.contains(hover_mx, hover_my);
                    cursors.set(
                        conn,
                        win.window,
                        if on_ptr { CursorKind::Pointer } else { CursorKind::Arrow },
                    );
                    dirty = true;
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    let refused = verdict.level == VerdictLevel::Refuse;
                    if lay.ok_btn.contains(mx, my) {
                        accepted = true;
                        break 'ev;
                    } else if lay.cancel_btn.contains(mx, my) {
                        break 'ev;
                    } else if lay.copy_btn.map_or(false, |r| r.contains(mx, my)) {
                        if let Some(first) = mine.first() {
                            clip.set_text(conn, win.window, shares::network_path(&first.name, None));
                            copy_until = Some(Instant::now() + Duration::from_secs(2));
                            dirty = true;
                        }
                    } else if !refused && lay.share_btn.contains(mx, my) {
                        let mut repaint = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        run_network_access(conn, screen_num, ctx, &rp, Some(&mut repaint));
                        conf = Conf::load(None);
                        mine = shares::shares_for(&rp, &conf);
                        dirty = true;
                    } else if !refused && lay.adv_btn.contains(mx, my) {
                        let mut repaint = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        run_advanced_sharing(conn, screen_num, ctx, &rp, Some(&mut repaint));
                        conf = Conf::load(None);
                        mine = shares::shares_for(&rp, &conf);
                        dirty = true;
                    } else if lay.nsc_link.contains(mx, my) {
                        spawn_self(&["--advanced"]);
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    if sym == XK_ESCAPE {
                        break 'ev;
                    } else if matches!(sym, XK_RETURN | XK_KP_ENTER) {
                        accepted = true;
                        break 'ev;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }
        if ctx.refresh_theme() {
            dirty = true;
        }
        if dirty {
            lay = render(&mut surf, ctx, cur_w, cur_h, &conf, &mine, &verdict, copy_until, hover_mx, hover_my);
        }
        let wait_ms = idle_timeout_ms(Instant::now(), &[copy_until], false, ctx.theme_watched());
        let share_fd: Vec<RawFd> = watcher.as_ref().map(|w| w.as_raw_fd()).into_iter().collect();
        wait_x11_or_timeout(conn, ctx, true, &share_fd, wait_ms);
    }

    save_dialog_geom(conn, &win, &geom_store, Some("properties"), scale);
    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    accepted
}

// ---------------------------------------------------------------------------
// Permissions logic & dialogs (`PermissionsDialog`, `SelectUsers`, `NewShare`)
// ---------------------------------------------------------------------------

/// `(allow_full, allow_change, allow_read, deny_full, deny_change, deny_read)`
pub fn letter_rights(letter: Option<char>) -> ([bool; 3], [bool; 3]) {
    match letter {
        Some('F') => ([true, true, true], [false, false, false]),
        Some('R') => ([false, false, true], [false, false, false]),
        Some('D') => ([false, false, false], [true, true, true]),
        _ => ([false, false, false], [false, false, false]),
    }
}

/// Update usershare letter (`R`/`F`/`D`/`None`) on a checkbox click matching `dialogs.click_letter`.
pub fn click_letter(letter: Option<char>, is_allow: bool, right_idx: usize, ticked: bool) -> Option<char> {
    if is_allow {
        if right_idx < 2 {
            // Full Control or Change
            if ticked {
                Some('F')
            } else if letter == Some('F') {
                Some('R')
            } else {
                letter
            }
        } else {
            // Read
            if ticked {
                if letter.is_none() || letter == Some('D') {
                    Some('R')
                } else {
                    letter
                }
            } else {
                None
            }
        }
    } else if right_idx == 2 {
        // Deny Read
        if ticked { Some('D') } else { None }
    } else {
        letter
    }
}

fn run_select_users(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<Vec<String>> {
    let scale = ctx.scale;
    let Ok((win, _)) = open_dialog_window(
        conn,
        screen_num,
        "Select Users or Groups",
        None,
        460,
        290,
        380,
        250,
        scale,
        &mut ctx.icons,
    ) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let Ok(mut clip) = ClipboardManager::new(conn) else {
        let _ = conn.destroy_window(win.window);
        return None;
    };

    let mut names = TextInput::new("");
    names.multiline = true;
    names.focused = true;
    names.placeholder = format!("Everyone; {}", shares::me());
    let known_str = format!(
        "Known here: {}",
        shares::people_choices()
            .into_iter()
            .map(|(_, n)| n)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let host = shares::hostname();
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;

    #[derive(Default, Clone, Copy)]
    struct SuLay {
        names: Rect,
        check_btn: Rect,
        ok_btn: Rect,
        cancel_btn: Rect,
    }

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  w: i32,
                  h: i32,
                  names: &TextInput,
                  mx: i32,
                  my: i32|
     -> SuLay {
        let pal = ctx.palette();
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.frame);
        let pad = px(12, scale);
        let btn_w = px(108, scale);
        let fld_w = (w - pad * 2 - btn_w - px(8, scale)).max(px(140, scale));
        let bx = pad + fld_w + px(8, scale);
        let fld_h = px(24, scale);
        let (asc, lh) = widgets::line_metrics(&mut ctx.text, 12.0, scale, FontRole::UiRegular);
        let mut y = pad;

        surf.draw_text(&mut ctx.text, pad, y + asc, w - pad, "Select this object type:", 12.0, scale, FontRole::UiRegular, pal.text);
        y += lh + px(4, scale);
        let ro1 = TextInput::new("Users or Built-in security principals");
        ro1.draw(surf, &mut ctx.text, Rect::new(pad, y, fld_w, fld_h), false, false, 0, scale, &pal);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, Rect::new(bx, y, btn_w, fld_h), "Object Types...", ButtonStyle { enabled: false, ..Default::default() }, scale, &pal);
        y += fld_h + px(8, scale);

        surf.draw_text(&mut ctx.text, pad, y + asc, w - pad, "From this location:", 12.0, scale, FontRole::UiRegular, pal.text);
        y += lh + px(4, scale);
        let ro2 = TextInput::new(&host);
        ro2.draw(surf, &mut ctx.text, Rect::new(pad, y, fld_w, fld_h), false, false, 0, scale, &pal);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, Rect::new(bx, y, btn_w, fld_h), "Locations...", ButtonStyle { enabled: false, ..Default::default() }, scale, &pal);
        y += fld_h + px(8, scale);

        surf.draw_text(&mut ctx.text, pad, y + asc, w - pad, "Enter the object names to select (one per line or separated by ;):", 12.0, scale, FontRole::UiRegular, pal.text);
        y += lh + px(4, scale);

        let bottom_area = px(64, scale);
        let box_h = (h - y - bottom_area).max(px(48, scale));
        let r_names = Rect::new(pad, y, fld_w, box_h);
        names.draw(surf, &mut ctx.text, r_names, true, r_names.contains(mx, my), 0, scale, &pal);
        let r_check = Rect::new(bx, y, btn_w, px(26, scale));
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            r_check,
            "Check Names",
            ButtonStyle {
                enabled: true,
                hovered: r_check.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
        );
        y += box_h + px(6, scale);

        surf.draw_text(&mut ctx.text, pad, y + asc, w - pad, &known_str, 12.0, scale, FontRole::UiRegular, pal.dim);

        let bh = px(26, scale);
        let by = h - pad - bh;
        let cw = px(75, scale);
        let r_cancel = Rect::new(w - pad - cw, by, cw, bh);
        let r_ok = Rect::new(r_cancel.x - px(8, scale) - cw, by, cw, bh);
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            r_ok,
            "OK",
            ButtonStyle {
                enabled: true,
                hovered: r_ok.contains(mx, my),
                default: true,
                ..Default::default()
            },
            scale,
            &pal,
        );
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            r_cancel,
            "Cancel",
            ButtonStyle {
                enabled: true,
                hovered: r_cancel.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        SuLay {
            names: r_names,
            check_btn: r_check,
            ok_btn: r_ok,
            cancel_btn: r_cancel,
        }
    };

    let parse_names = |txt: &str| -> (Vec<String>, Vec<String>) {
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for part in txt.replace('\n', ";").split(';') {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            if let Some(sid) = shares::resolve_name(p) {
                found.push(sid);
            } else {
                missing.push(p.to_string());
            }
        }
        (found, missing)
    };

    let mut lay = render(&mut surf, ctx, cur_w, cur_h, &names, -1, -1);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let mut result: Option<Vec<String>> = None;
    'ev: loop {
        let mut dirty = false;
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => on_parent_expose(),
                Event::SelectionRequest(req) => {
                    let _ = clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => clip.handle_selection_clear(&ev),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    cur_w = e.width as i32;
                    cur_h = e.height as i32;
                    dirty = true;
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    cursors.set(
                        conn,
                        win.window,
                        if lay.names.contains(hover_mx, hover_my) {
                            CursorKind::Text
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    dirty = true;
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if lay.cancel_btn.contains(mx, my) {
                        break 'ev;
                    } else if lay.check_btn.contains(mx, my) || lay.ok_btn.contains(mx, my) {
                        let is_ok = lay.ok_btn.contains(mx, my);
                        let (found, missing) = parse_names(&names.text);
                        if !missing.is_empty() {
                            let msg = format!(
                                "An object named \"{}\" cannot be found. Check the name and try again.",
                                missing[0]
                            );
                            let mut repaint = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            show_message_dialog(
                                conn,
                                screen_num,
                                ctx,
                                "Name Not Found",
                                &msg,
                                MsgKind::Warn,
                                &mut repaint,
                            );
                            let mut parts: Vec<String> =
                                found.iter().map(|s| shares::sid_name(s)).collect();
                            parts.extend(missing);
                            names.set_text(parts.join("; "));
                            dirty = true;
                        } else if is_ok {
                            result = Some(found);
                            break 'ev;
                        } else {
                            let resolved: Vec<String> =
                                found.iter().map(|s| shares::sid_name(s)).collect();
                            names.set_text(resolved.join("; "));
                            dirty = true;
                        }
                    } else if lay.names.contains(mx, my) {
                        names.focused = true;
                        dirty = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    if sym == XK_ESCAPE {
                        break 'ev;
                    } else if names.focused
                        && names.handle_key(e.detail, e.state, &keys, conn, win.window, &mut clip)
                    {
                        dirty = true;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }
        if dirty {
            lay = render(&mut surf, ctx, cur_w, cur_h, &names, hover_mx, hover_my);
        }
        wait_x11_or_timeout(conn, ctx, false, &[], -1);
    }

    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}

pub fn run_permissions_dialog(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    share_name: &str,
    acl: &[(String, char)],
    on_parent_expose: &mut dyn FnMut(),
) -> Option<Vec<(String, char)>> {
    let scale = ctx.scale;
    let title = format!("Permissions for {share_name}");
    let Ok((win, _)) = open_dialog_window(
        conn,
        screen_num,
        &title,
        None,
        380,
        440,
        340,
        390,
        scale,
        &mut ctx.icons,
    ) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut entries: Vec<(String, Option<char>)> =
        acl.iter().map(|(s, c)| (s.clone(), Some(*c))).collect();
    let mut selected: Option<usize> = if entries.is_empty() { None } else { Some(0) };
    let mut apply_enabled = false;
    let mut applied_acl: Option<Vec<(String, char)>> = None;
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;

    #[derive(Default, Clone)]
    struct PermLay {
        row_rects: Vec<Rect>,
        add_btn: Rect,
        rm_btn: Rect,
        cbs: [(Rect, Rect); 3], // (allow, deny) for Full, Change, Read
        ok_btn: Rect,
        cancel_btn: Rect,
        apply_btn: Rect,
    }

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  w: i32,
                  h: i32,
                  entries: &[(String, Option<char>)],
                  selected: Option<usize>,
                  apply_enabled: bool,
                  mx: i32,
                  my: i32|
     -> PermLay {
        let pal = ctx.palette();
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.frame);
        let pad = px(8, scale);
        let strip_h = px(44, scale);
        let tab_h = px(24, scale);
        let st = px(1, scale).max(1);
        let pane_y = pad + tab_h - st;
        let pane = Rect::new(pad, pane_y, w - pad * 2, (h - strip_h - pane_y).max(120));
        surf.fill_rect(pane.x, pane.y, pane.w, pane.h, pal.page);
        surf.stroke_rect(pane.x, pane.y, pane.w, pane.h, st, pal.border);

        let tab_lbl = "Share Permissions";
        let tab_w = widgets::text_width(&mut ctx.text, tab_lbl, 12.0, scale, FontRole::UiRegular)
            + px(18, scale);
        let tab_r = Rect::new(pane.x, pad, tab_w, tab_h);
        surf.fill_rect(tab_r.x, tab_r.y, tab_r.w, tab_r.h, pal.page);
        surf.stroke_rect(tab_r.x, tab_r.y, tab_r.w, tab_r.h, st, pal.border);
        surf.fill_rect(tab_r.x + st, pane.y, tab_r.w - st * 2, st, pal.page);
        let tby = widgets::center_baseline(&mut ctx.text, tab_r.y, tab_r.h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(&mut ctx.text, tab_r.x + px(9, scale), tby, tab_r.right(), tab_lbl, 12.0, scale, FontRole::UiRegular, pal.text);

        let ix = pane.x + px(10, scale);
        let iw = pane.w - px(20, scale);
        let (asc, lh) = widgets::line_metrics(&mut ctx.text, 12.0, scale, FontRole::UiRegular);
        let mut y = pane.y + px(10, scale);
        let mut lay = PermLay::default();

        surf.draw_text(&mut ctx.text, ix, y + asc, ix + iw, "Group or user names:", 12.0, scale, FontRole::UiRegular, pal.text);
        y += lh + px(4, scale);

        let grid_and_note_h = px(170, scale);
        let list_h = (pane.bottom() - y - grid_and_note_h).max(px(80, scale));
        let list_r = Rect::new(ix, y, iw, list_h);
        surf.fill_rect(list_r.x, list_r.y, list_r.w, list_r.h, pal.table);
        let row_h = px(22, scale);
        let ic_sz = px(16, scale);
        let mut ry = list_r.y + px(2, scale);
        for (i, (sid, _)) in entries.iter().enumerate() {
            if ry + row_h > list_r.bottom() {
                break;
            }
            let rr = Rect::new(list_r.x + st, ry, list_r.w - st * 2, row_h);
            lay.row_rects.push(rr);
            let is_sel = selected == Some(i);
            if is_sel {
                surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.row_sel);
            } else if rr.contains(mx, my) {
                surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.hover_list);
            }
            let icon_x = rr.x + px(6, scale);
            let icon_y = rr.y + (row_h - ic_sz) / 2;
            if sid == shares::EVERYONE {
                icons::draw_people(surf, icon_x, icon_y, ic_sz, &pal);
            } else {
                icons::draw_person(surf, icon_x, icon_y, ic_sz, &pal);
            }
            let rby = widgets::center_baseline(&mut ctx.text, rr.y, rr.h, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                &mut ctx.text,
                icon_x + ic_sz + px(6, scale),
                rby,
                rr.right() - px(4, scale),
                &shares::sid_name(sid),
                12.0,
                scale,
                FontRole::UiRegular,
                if is_sel { pal.row_sel_text } else { pal.text },
            );
            ry += row_h;
        }
        surf.stroke_rect(list_r.x, list_r.y, list_r.w, list_r.h, st, pal.border);
        y += list_h + px(6, scale);

        let bh = px(24, scale);
        let bw = px(75, scale);
        lay.rm_btn = Rect::new(ix + iw - bw, y, bw, bh);
        lay.add_btn = Rect::new(lay.rm_btn.x - px(8, scale) - bw, y, bw, bh);
        let has_sel = selected.map_or(false, |i| i < entries.len());
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            lay.add_btn,
            "Add...",
            ButtonStyle {
                enabled: true,
                hovered: lay.add_btn.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
        );
        widgets::draw_button(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            lay.rm_btn,
            "Remove",
            ButtonStyle {
                enabled: has_sel,
                hovered: lay.rm_btn.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
        );
        y += bh + px(8, scale);

        // Permissions grid
        let col_w = px(60, scale);
        let deny_x = ix + iw - col_w;
        let allow_x = deny_x - col_w;
        let who = selected
            .and_then(|i| entries.get(i))
            .map(|(s, _)| shares::sid_name(s))
            .unwrap_or_default();
        surf.draw_text(
            &mut ctx.text,
            ix,
            y + asc,
            allow_x - px(4, scale),
            &format!("Permissions for {who}"),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let aw = widgets::text_width(&mut ctx.text, "Allow", 12.0, scale, FontRole::UiRegular);
        let dw = widgets::text_width(&mut ctx.text, "Deny", 12.0, scale, FontRole::UiRegular);
        surf.draw_text(&mut ctx.text, allow_x + (col_w - aw) / 2, y + asc, deny_x, "Allow", 12.0, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(&mut ctx.text, deny_x + (col_w - dw) / 2, y + asc, ix + iw, "Deny", 12.0, scale, FontRole::UiRegular, pal.text);
        y += lh + px(6, scale);

        let cur_letter = selected.and_then(|i| entries.get(i)).and_then(|(_, l)| *l);
        let (allow_arr, deny_arr) = letter_rights(cur_letter);
        let cb_sz = px(15, scale);
        let right_labels = ["Full Control", "Change", "Read"];
        for (i, rlbl) in right_labels.iter().enumerate() {
            let row_h2 = px(22, scale);
            let rby = widgets::center_baseline(&mut ctx.text, y, row_h2, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(&mut ctx.text, ix, rby, allow_x, rlbl, 12.0, scale, FontRole::UiRegular, pal.text);
            let ar = Rect::new(allow_x + (col_w - cb_sz) / 2, y + (row_h2 - cb_sz) / 2, cb_sz, cb_sz);
            let dr = Rect::new(deny_x + (col_w - cb_sz) / 2, y + (row_h2 - cb_sz) / 2, cb_sz, cb_sz);
            icons::draw_checkbox(surf, ar.x, ar.y, cb_sz, allow_arr[i], has_sel, ar.contains(mx, my), &pal);
            let deny_en = has_sel && i == 2;
            icons::draw_checkbox(surf, dr.x, dr.y, cb_sz, deny_arr[i], deny_en, dr.contains(mx, my), &pal);
            lay.cbs[i] = (ar, dr);
            y += row_h2;
        }
        y += px(4, scale);
        widgets::draw_wrapped_clipped(
            surf,
            &mut ctx.text,
            ix,
            y,
            iw,
            "Here Change and Full Control are the same: read and write. Read is read only; Deny Read keeps the person out.",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
            pane.y,
            pane.bottom(),
        );

        // Strip: OK, Cancel, Apply
        let sy = h - strip_h;
        let bh2 = px(26, scale);
        let by = sy + (strip_h - bh2) / 2;
        lay.apply_btn = Rect::new(w - pad - bw, by, bw, bh2);
        lay.cancel_btn = Rect::new(lay.apply_btn.x - px(8, scale) - bw, by, bw, bh2);
        lay.ok_btn = Rect::new(lay.cancel_btn.x - px(8, scale) - bw, by, bw, bh2);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.ok_btn, "OK", ButtonStyle { enabled: true, hovered: lay.ok_btn.contains(mx, my), default: true, ..Default::default() }, scale, &pal);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.cancel_btn, "Cancel", ButtonStyle { enabled: true, hovered: lay.cancel_btn.contains(mx, my), ..Default::default() }, scale, &pal);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.apply_btn, "Apply", ButtonStyle { enabled: apply_enabled, hovered: lay.apply_btn.contains(mx, my), ..Default::default() }, scale, &pal);

        let _ = surf.present(conn, win.window, win.gc, win.depth);
        lay
    };

    let build_acl = |entries: &[(String, Option<char>)]| -> Vec<(String, char)> {
        entries
            .iter()
            .filter_map(|(s, l)| l.map(|ch| (s.clone(), ch)))
            .collect()
    };

    let mut lay = render(&mut surf, ctx, cur_w, cur_h, &entries, selected, apply_enabled, -1, -1);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let mut ok_pressed = false;
    'ev: loop {
        let mut dirty = false;
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => on_parent_expose(),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    cur_w = e.width as i32;
                    cur_h = e.height as i32;
                    dirty = true;
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    dirty = true;
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if lay.ok_btn.contains(mx, my) {
                        ok_pressed = true;
                        break 'ev;
                    } else if lay.cancel_btn.contains(mx, my) {
                        break 'ev;
                    } else if apply_enabled && lay.apply_btn.contains(mx, my) {
                        applied_acl = Some(build_acl(&entries));
                        apply_enabled = false;
                        dirty = true;
                    } else if lay.add_btn.contains(mx, my) {
                        let mut repaint = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        if let Some(new_sids) = run_select_users(conn, screen_num, ctx, &mut repaint) {
                            for sid in new_sids {
                                if !entries.iter().any(|(s, _)| s == &sid) {
                                    entries.push((sid, Some('R')));
                                }
                            }
                            if !entries.is_empty() {
                                selected = Some(entries.len() - 1);
                            }
                            apply_enabled = true;
                            dirty = true;
                        }
                    } else if lay.rm_btn.contains(mx, my) {
                        if let Some(idx) = selected {
                            if idx < entries.len() {
                                entries.remove(idx);
                                selected = if entries.is_empty() {
                                    None
                                } else {
                                    Some(idx.min(entries.len() - 1))
                                };
                                apply_enabled = true;
                                dirty = true;
                            }
                        }
                    } else {
                        for (i, rr) in lay.row_rects.iter().enumerate() {
                            if rr.contains(mx, my) {
                                selected = Some(i);
                                dirty = true;
                                break;
                            }
                        }
                        if let Some(idx) = selected {
                            if idx < entries.len() {
                                let cur_l = entries[idx].1;
                                let (allow_arr, deny_arr) = letter_rights(cur_l);
                                for i in 0..3 {
                                    let (ar, dr) = lay.cbs[i];
                                    if ar.contains(mx, my) {
                                        entries[idx].1 = click_letter(cur_l, true, i, !allow_arr[i]);
                                        apply_enabled = true;
                                        dirty = true;
                                        break;
                                    } else if i == 2 && dr.contains(mx, my) {
                                        entries[idx].1 = click_letter(cur_l, false, i, !deny_arr[i]);
                                        apply_enabled = true;
                                        dirty = true;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    if sym == XK_ESCAPE {
                        break 'ev;
                    } else if matches!(sym, XK_RETURN | XK_KP_ENTER) {
                        ok_pressed = true;
                        break 'ev;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }
        if dirty {
            lay = render(&mut surf, ctx, cur_w, cur_h, &entries, selected, apply_enabled, hover_mx, hover_my);
        }
        wait_x11_or_timeout(conn, ctx, false, &[], -1);
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    if ok_pressed {
        Some(build_acl(&entries))
    } else {
        applied_acl
    }
}

fn run_new_share(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    path: &Path,
    conf: &Conf,
    taken: &[String],
    on_parent_expose: &mut dyn FnMut(),
) -> Option<(String, String, Vec<(String, char)>)> {
    let scale = ctx.scale;
    let Ok((win, _)) = open_dialog_window(
        conn,
        screen_num,
        "New Share",
        None,
        360,
        200,
        320,
        180,
        scale,
        &mut ctx.icons,
    ) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let Ok(mut clip) = ClipboardManager::new(conn) else {
        let _ = conn.destroy_window(win.window);
        return None;
    };

    let existing = shares::read_shares(conf);
    let mut name_edit = TextInput::new(shares::unique_name(path, conf, &existing));
    name_edit.focused = true;
    let mut comment_edit = TextInput::new("");
    comment_edit.multiline = true;
    let mut acl = vec![(shares::EVERYONE.to_string(), 'R')];
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;

    #[derive(Default, Clone, Copy)]
    struct NsLay {
        name: Rect,
        comment: Rect,
        perm_btn: Rect,
        ok_btn: Rect,
        cancel_btn: Rect,
    }

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  w: i32,
                  h: i32,
                  name_edit: &TextInput,
                  comment_edit: &TextInput,
                  mx: i32,
                  my: i32|
     -> NsLay {
        let pal = ctx.palette();
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.frame);
        let pad = px(12, scale);
        let lbl_w = px(82, scale);
        let fx = pad + lbl_w;
        let fw = (w - pad - fx).max(100);
        let mut y = pad;
        let fh = px(24, scale);
        let by = widgets::center_baseline(&mut ctx.text, y, fh, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(&mut ctx.text, pad, by, fx - px(6, scale), "Share name:", 12.0, scale, FontRole::UiRegular, pal.text);
        let r_name = Rect::new(fx, y, fw, fh);
        name_edit.draw(surf, &mut ctx.text, r_name, true, r_name.contains(mx, my), 0, scale, &pal);
        y += fh + px(8, scale);

        let (asc, _) = widgets::line_metrics(&mut ctx.text, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(&mut ctx.text, pad, y + asc, fx - px(6, scale), "Comments:", 12.0, scale, FontRole::UiRegular, pal.text);
        let ch = px(52, scale);
        let r_comment = Rect::new(fx, y, fw, ch);
        comment_edit.draw(surf, &mut ctx.text, r_comment, true, r_comment.contains(mx, my), 0, scale, &pal);
        y += ch + px(8, scale);

        let pw = widgets::measure_button_width(&mut ctx.text, "Permissions", false, scale);
        let r_perm = Rect::new(fx, y, pw, px(26, scale));
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, r_perm, "Permissions", ButtonStyle { enabled: true, hovered: r_perm.contains(mx, my), ..Default::default() }, scale, &pal);

        let bh = px(26, scale);
        let bw = px(75, scale);
        let b_y = h - pad - bh;
        let r_cancel = Rect::new(w - pad - bw, b_y, bw, bh);
        let r_ok = Rect::new(r_cancel.x - px(8, scale) - bw, b_y, bw, bh);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, r_ok, "OK", ButtonStyle { enabled: true, hovered: r_ok.contains(mx, my), default: true, ..Default::default() }, scale, &pal);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, r_cancel, "Cancel", ButtonStyle { enabled: true, hovered: r_cancel.contains(mx, my), ..Default::default() }, scale, &pal);
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        NsLay {
            name: r_name,
            comment: r_comment,
            perm_btn: r_perm,
            ok_btn: r_ok,
            cancel_btn: r_cancel,
        }
    };

    let mut lay = render(&mut surf, ctx, cur_w, cur_h, &name_edit, &comment_edit, -1, -1);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let mut result = None;
    'ev: loop {
        let mut dirty = false;
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => on_parent_expose(),
                Event::SelectionRequest(req) => {
                    let _ = clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => clip.handle_selection_clear(&ev),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    cur_w = e.width as i32;
                    cur_h = e.height as i32;
                    dirty = true;
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    let on_text = lay.name.contains(hover_mx, hover_my)
                        || lay.comment.contains(hover_mx, hover_my);
                    cursors.set(
                        conn,
                        win.window,
                        if on_text { CursorKind::Text } else { CursorKind::Arrow },
                    );
                    dirty = true;
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if lay.cancel_btn.contains(mx, my) {
                        break 'ev;
                    } else if lay.perm_btn.contains(mx, my) {
                        let mut repaint = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        if let Some(got) = run_permissions_dialog(
                            conn,
                            screen_num,
                            ctx,
                            &name_edit.text,
                            &acl,
                            &mut repaint,
                        ) {
                            acl = got;
                        }
                        dirty = true;
                    } else if lay.ok_btn.contains(mx, my) {
                        let n = name_edit.text.trim().to_string();
                        let mut problem = shares::name_problem(&n, conf, &existing, &[]);
                        if problem.is_none()
                            && taken.iter().any(|t| t.eq_ignore_ascii_case(&n))
                        {
                            problem = Some(format!(
                                "The share name \"{n}\" is already in use on this computer."
                            ));
                        }
                        if let Some(prob) = problem {
                            let mut repaint = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            show_message_dialog(
                                conn,
                                screen_num,
                                ctx,
                                "New Share",
                                &prob,
                                MsgKind::Warn,
                                &mut repaint,
                            );
                            dirty = true;
                        } else {
                            let cmt = comment_edit.text.replace('\n', " ");
                            result = Some((n, cmt, acl.clone()));
                            break 'ev;
                        }
                    } else if lay.name.contains(mx, my) {
                        name_edit.focused = true;
                        comment_edit.focused = false;
                        dirty = true;
                    } else if lay.comment.contains(mx, my) {
                        name_edit.focused = false;
                        comment_edit.focused = true;
                        dirty = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    if sym == XK_ESCAPE {
                        break 'ev;
                    } else if sym == XK_TAB {
                        let nf = !name_edit.focused;
                        name_edit.focused = nf;
                        comment_edit.focused = !nf;
                        dirty = true;
                    } else if name_edit.focused
                        && name_edit.handle_key(e.detail, e.state, &keys, conn, win.window, &mut clip)
                    {
                        dirty = true;
                    } else if comment_edit.focused
                        && comment_edit.handle_key(e.detail, e.state, &keys, conn, win.window, &mut clip)
                    {
                        dirty = true;
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }
        if dirty {
            lay = render(&mut surf, ctx, cur_w, cur_h, &name_edit, &comment_edit, hover_mx, hover_my);
        }
        wait_x11_or_timeout(conn, ctx, false, &[], -1);
    }

    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}

// ---------------------------------------------------------------------------
// AdvancedSharing (`--advanced-sharing PATH`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StagedShare {
    comment: String,
    acl: Vec<(String, char)>,
    existed: bool,
}

pub fn run_advanced_sharing(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    path: &Path,
    mut on_parent_expose: Option<&mut dyn FnMut()>,
) -> bool {
    let scale = ctx.scale;
    let rp = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let conf = Conf::load(None);
    let gate = shares::write_gate();
    let verdict = shares::check_folder(&rp, true);

    let mut model: HashMap<String, StagedShare> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut removed: HashSet<String> = HashSet::new();
    for s in shares::shares_for(&rp, &conf) {
        order.push(s.name.clone());
        model.insert(
            s.name,
            StagedShare {
                comment: s.comment,
                acl: s.acl,
                existed: true,
            },
        );
    }
    let mut share_checked = !model.is_empty();
    let mut picked_idx: usize = 0;
    let mut pending_acl: Option<Vec<(String, char)>> = None;

    let mut problems: Vec<(BannerKind, String)> = Vec::new();
    if verdict.level == VerdictLevel::Refuse {
        problems.push((BannerKind::Warn, verdict.reasons.join(" ")));
    }
    let us_state = shares::usershare_dir_state(&conf);
    if us_state != "ok" {
        problems.push((
            BannerKind::Info,
            shares::usershare_problem_text(us_state).to_string(),
        ));
    }
    if let Some(ref g) = gate {
        problems.push((BannerKind::Info, g.clone()));
    }
    let blocked = !problems.is_empty();

    let Ok((win, geom_store)) = open_dialog_window(
        conn,
        screen_num,
        "Advanced Sharing",
        Some("advanced_sharing"),
        400,
        450,
        360,
        400,
        scale,
        &mut ctx.icons,
    ) else {
        return false;
    };
    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let Ok(mut clip) = ClipboardManager::new(conn) else {
        let _ = conn.destroy_window(win.window);
        return false;
    };

    let init_name = if let Some(first) = order.first() {
        first.clone()
    } else {
        shares::unique_name(&rp, &conf, &shares::read_shares(&conf))
    };
    let mut name_edit = TextInput::new(&init_name);
    let init_cmt = order
        .first()
        .and_then(|n| model.get(n))
        .map(|m| m.comment.clone())
        .unwrap_or_default();
    let mut comment_edit = TextInput::new(&init_cmt);
    comment_edit.multiline = true;

    let mut dirty_data = false;
    let mut apply_enabled = false;
    let mut cur_w = win.width as i32;
    let mut cur_h = win.height as i32;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;

    #[derive(Default, Clone, Copy)]
    struct AdvLay {
        share_cb: Rect,
        name_box: Rect,
        name_arrow: Rect,
        add_btn: Rect,
        rm_btn: Rect,
        comment_box: Rect,
        perm_btn: Rect,
        ok_btn: Rect,
        cancel_btn: Rect,
        apply_btn: Rect,
    }

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  w: i32,
                  h: i32,
                  share_checked: bool,
                  order: &[String],
                  picked_idx: usize,
                  name_edit: &TextInput,
                  comment_edit: &TextInput,
                  apply_enabled: bool,
                  mx: i32,
                  my: i32|
     -> AdvLay {
        let pal = ctx.palette();
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.page);
        let pad = px(14, scale);
        let strip_h = px(50, scale);
        let view_bot = h - strip_h;
        let iw = (w - pad * 2).max(px(180, scale));
        let st = px(1, scale).max(1);
        let mut y = pad;
        let mut lay = AdvLay::default();

        // Card 1: Modern pill toggle for "Share this folder"
        let sw_card_h = px(54, scale);
        let sw_card = Rect::new(pad, y, iw, sw_card_h);
        widgets::draw_card_clipped(surf, sw_card, scale, &pal, 0, view_bot);
        let pad_i = px(14, scale);
        let sw_w = px(42, scale);
        let sw_h = px(22, scale);
        let sw_x = sw_card.right() - pad_i - sw_w;
        let sw_y = sw_card.y + (sw_card_h - sw_h) / 2;
        lay.share_cb = Rect::new(sw_card.x, sw_card.y, sw_card.w, sw_card.h);
        let (asc_t, lh_t) = widgets::line_metrics(&mut ctx.text, 13.0, scale, FontRole::UiBold);
        let (asc_d, _) = widgets::line_metrics(&mut ctx.text, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            &mut ctx.text,
            sw_card.x + pad_i,
            sw_card.y + px(10, scale) + asc_t,
            sw_x - px(10, scale),
            "Share this folder",
            13.0,
            scale,
            FontRole::UiBold,
            if blocked { pal.disabled_text } else { pal.text },
        );
        surf.draw_text(
            &mut ctx.text,
            sw_card.x + pad_i,
            sw_card.y + px(10, scale) + lh_t + px(3, scale) + asc_d,
            sw_x - px(10, scale),
            "Expose this folder over SMB on your local network",
            11.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        icons::draw_toggle_switch_clipped(
            surf,
            sw_x,
            sw_y,
            sw_w,
            sw_h,
            share_checked,
            !blocked,
            !blocked && lay.share_cb.contains(mx, my),
            &pal,
            0,
            view_bot,
        );
        y += sw_card_h + px(12, scale);

        // Card 2: Share Settings card
        let group_en = share_checked && !blocked;
        let grp_h = px(236, scale);
        let grp = Rect::new(pad, y, iw, grp_h);
        widgets::draw_card_clipped(surf, grp, scale, &pal, 0, view_bot);
        let gx = grp.x + pad_i;
        let gw = grp.w - pad_i * 2;
        let (asc, lh) = widgets::line_metrics(&mut ctx.text, 12.0, scale, FontRole::UiRegular);
        let fg_g = if group_en { pal.text } else { pal.disabled_text };
        let mut gy = grp.y + px(14, scale);

        // Share name:
        surf.draw_text(&mut ctx.text, gx, gy + asc, gx + gw, "Share name", 12.0, scale, FontRole::UiBold, fg_g);
        gy += lh + px(5, scale);
        let combo_h = px(28, scale);
        let arr_w = px(22, scale);
        lay.name_box = Rect::new(gx, gy, gw, combo_h);
        lay.name_arrow = Rect::new(lay.name_box.right() - arr_w, gy, arr_w, combo_h);
        if !order.is_empty() {
            let bg = if group_en { pal.field } else { pal.button_disabled };
            let bdr = if !group_en {
                pal.button_border_disabled
            } else if lay.name_box.contains(mx, my) {
                pal.field_border_hover
            } else {
                pal.field_border
            };
            let rad = (5.0 * scale).max(3.0);
            icons::fill_rounded_rect_clipped(surf, lay.name_box.x, lay.name_box.y, lay.name_box.w, lay.name_box.h, rad, bg, 0, view_bot);
            icons::stroke_rounded_rect_clipped(surf, lay.name_box.x, lay.name_box.y, lay.name_box.w, lay.name_box.h, rad, st, bdr, 0, view_bot);
            let cur_s = order.get(picked_idx).map(String::as_str).unwrap_or("");
            let nby = widgets::center_baseline(&mut ctx.text, gy, combo_h, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(&mut ctx.text, gx + px(8, scale), nby, lay.name_arrow.x - px(4, scale), cur_s, 12.0, scale, FontRole::UiRegular, fg_g);
        } else {
            name_edit.draw(
                surf,
                &mut ctx.text,
                lay.name_box,
                group_en,
                lay.name_box.contains(mx, my),
                arr_w,
                scale,
                &pal,
            );
        }
        let arr_sz = px(9, scale);
        icons::draw_small_arrow(
            surf,
            lay.name_arrow.x + (arr_w - arr_sz) / 2,
            lay.name_arrow.y + (combo_h - arr_sz) / 2,
            arr_sz,
            true,
            fg_g,
        );
        gy += combo_h + px(8, scale);

        // Add / Remove
        let bh = px(26, scale);
        let bw = px(82, scale);
        lay.add_btn = Rect::new(gx, gy, bw, bh);
        lay.rm_btn = Rect::new(lay.add_btn.right() + px(8, scale), gy, bw, bh);
        let rm_en = group_en && !order.is_empty();
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.add_btn, "Add...", ButtonStyle { enabled: group_en, hovered: lay.add_btn.contains(mx, my), ..Default::default() }, scale, &pal);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.rm_btn, "Remove", ButtonStyle { enabled: rm_en, hovered: lay.rm_btn.contains(mx, my), danger: true, ..Default::default() }, scale, &pal);
        gy += bh + px(12, scale);

        // Comments:
        surf.draw_text(&mut ctx.text, gx, gy + asc, gx + gw, "Comment", 12.0, scale, FontRole::UiBold, fg_g);
        gy += lh + px(5, scale);
        let cmt_h = px(54, scale);
        lay.comment_box = Rect::new(gx, gy, gw, cmt_h);
        comment_edit.draw(surf, &mut ctx.text, lay.comment_box, group_en, lay.comment_box.contains(mx, my), 0, scale, &pal);
        gy += cmt_h + px(10, scale);

        // Permissions button
        let perm_w = widgets::measure_button_width(&mut ctx.text, "Permissions...", false, scale);
        lay.perm_btn = Rect::new(gx, gy, perm_w, bh);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.perm_btn, "Permissions...", ButtonStyle { enabled: group_en, hovered: lay.perm_btn.contains(mx, my), ..Default::default() }, scale, &pal);

        // Problem bars below card
        let mut by_pos = grp.bottom() + px(10, scale);
        for (kind, txt) in &problems {
            let bh_b = widgets::measure_banner_height(&mut ctx.text, iw, txt, false, scale);
            widgets::draw_banner(surf, &mut ctx.text, Rect::new(pad, by_pos, iw, bh_b), *kind, txt, false, scale, &pal, 0, view_bot);
            by_pos += bh_b + px(6, scale);
        }

        // Bottom strip: OK, Cancel, Apply
        let sy = h - strip_h;
        surf.fill_rect(0, sy, w, strip_h, pal.frame);
        surf.fill_rect(0, sy, w, st, pal.dialog_strip_line);
        let bh2 = px(28, scale);
        let b_y = sy + (strip_h - bh2) / 2;
        lay.apply_btn = Rect::new(w - pad - bw, b_y, bw, bh2);
        lay.cancel_btn = Rect::new(lay.apply_btn.x - px(8, scale) - bw, b_y, bw, bh2);
        lay.ok_btn = Rect::new(lay.cancel_btn.x - px(8, scale) - bw, b_y, bw, bh2);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.ok_btn, "OK", ButtonStyle { enabled: true, hovered: lay.ok_btn.contains(mx, my), primary: true, ..Default::default() }, scale, &pal);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.cancel_btn, "Cancel", ButtonStyle { enabled: true, hovered: lay.cancel_btn.contains(mx, my), ..Default::default() }, scale, &pal);
        widgets::draw_button(surf, &mut ctx.text, &mut ctx.icons, lay.apply_btn, "Apply", ButtonStyle { enabled: apply_enabled && !blocked, hovered: lay.apply_btn.contains(mx, my), ..Default::default() }, scale, &pal);

        let _ = surf.present(conn, win.window, win.gc, win.depth);
        lay
    };

    let apply_changes = |conn: &RustConnection,
                         ctx: &mut UiCtx,
                         surf: &ShmSurface,
                         share_checked: bool,
                         model: &mut HashMap<String, StagedShare>,
                         order: &mut Vec<String>,
                         removed: &mut HashSet<String>,
                         name_edit: &TextInput,
                         comment_edit: &TextInput,
                         pending_acl: &Option<Vec<(String, char)>>,
                         dirty_data: &mut bool,
                         apply_enabled: &mut bool|
     -> bool {
        if !*dirty_data && !*apply_enabled {
            return true;
        }
        let protected = conf.password_protected();
        let mut repaint = || {
            let _ = surf.present(conn, win.window, win.gc, win.depth);
        };
        if !share_checked {
            let mut to_del: Vec<String> = removed.iter().cloned().collect();
            for (n, m) in model.iter() {
                if m.existed && !to_del.contains(n) {
                    to_del.push(n.clone());
                }
            }
            for n in to_del {
                if let Err(err) = shares::delete_share(&n, &conf) {
                    let msg = format!("The change couldn't be saved.\n\n{err}");
                    show_message_dialog(conn, screen_num, ctx, "Advanced Sharing", &msg, MsgKind::Error, &mut repaint);
                    return false;
                }
            }
            model.clear();
            order.clear();
            removed.clear();
        } else {
            if model.is_empty() {
                let name = name_edit.text.trim().to_string();
                let existing = shares::read_shares(&conf);
                if let Some(prob) = shares::name_problem(&name, &conf, &existing, &[]) {
                    show_message_dialog(conn, screen_num, ctx, "Advanced Sharing", &prob, MsgKind::Warn, &mut repaint);
                    return false;
                }
                let acl = pending_acl
                    .clone()
                    .unwrap_or_else(|| vec![(shares::EVERYONE.to_string(), 'R')]);
                model.insert(
                    name.clone(),
                    StagedShare {
                        comment: comment_edit.text.replace('\n', " "),
                        acl,
                        existed: false,
                    },
                );
                order.push(name);
            }
            let mut allow_warn = false;
            if model.values().any(|m| !m.existed) && verdict.level == VerdictLevel::Warn {
                if !show_share_anyway_dialog(conn, screen_num, ctx, &verdict, &mut repaint) {
                    return false;
                }
                allow_warn = true;
            }
            let mut rm_sorted: Vec<String> = removed.iter().cloned().collect();
            rm_sorted.sort();
            for n in rm_sorted {
                if let Err(err) = shares::delete_share(&n, &conf) {
                    let msg = format!("The change couldn't be saved.\n\n{err}");
                    show_message_dialog(conn, screen_num, ctx, "Advanced Sharing", &msg, MsgKind::Error, &mut repaint);
                    return false;
                }
            }
            removed.clear();
            for n in order.iter() {
                if let Some(m) = model.get_mut(n) {
                    if m.acl.is_empty() {
                        let msg = format!("{n} has no one to share with. Add someone in Permissions.");
                        show_message_dialog(conn, screen_num, ctx, "Advanced Sharing", &msg, MsgKind::Warn, &mut repaint);
                        return false;
                    }
                    let guest = !protected
                        && m.acl
                            .iter()
                            .any(|(s, l)| s == shares::EVERYONE && *l != 'D');
                    if let Err(err) = shares::add_share(
                        n,
                        &rp,
                        &m.acl,
                        &m.comment,
                        guest,
                        m.existed,
                        &conf,
                        allow_warn || m.existed,
                    ) {
                        let msg = format!("The change couldn't be saved.\n\n{err}");
                        show_message_dialog(conn, screen_num, ctx, "Advanced Sharing", &msg, MsgKind::Error, &mut repaint);
                        return false;
                    }
                    m.existed = true;
                }
            }
        }
        *dirty_data = false;
        *apply_enabled = false;
        true
    };

    let mut lay = render(
        &mut surf,
        ctx,
        cur_w,
        cur_h,
        share_checked,
        &order,
        picked_idx,
        &name_edit,
        &comment_edit,
        apply_enabled,
        -1,
        -1,
    );
    if let Some(ref sp) = ctx.shot_path {
        let _ = surf.save_png(sp);
        surf.release(conn);
        cursors.release(conn);
        let _ = conn.destroy_window(win.window);
        return true;
    }
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let mut accepted = false;
    'ev: loop {
        let mut dirty = false;
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::Expose(_) => {
                    if let Some(ref mut cb) = on_parent_expose {
                        cb();
                    }
                }
                Event::SelectionRequest(req) => {
                    let _ = clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => clip.handle_selection_clear(&ev),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    cur_w = e.width as i32;
                    cur_h = e.height as i32;
                    dirty = true;
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    let group_en = share_checked && !blocked;
                    let on_text = group_en
                        && (lay.comment_box.contains(hover_mx, hover_my)
                            || (order.is_empty() && lay.name_box.contains(hover_mx, hover_my)));
                    cursors.set(
                        conn,
                        win.window,
                        if on_text { CursorKind::Text } else { CursorKind::Arrow },
                    );
                    dirty = true;
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    let group_en = share_checked && !blocked;
                    if lay.cancel_btn.contains(mx, my) {
                        break 'ev;
                    } else if lay.ok_btn.contains(mx, my) {
                        if (!dirty_data && !apply_enabled)
                            || blocked
                            || apply_changes(
                                conn,
                                ctx,
                                &surf,
                                share_checked,
                                &mut model,
                                &mut order,
                                &mut removed,
                                &name_edit,
                                &comment_edit,
                                &pending_acl,
                                &mut dirty_data,
                                &mut apply_enabled,
                            )
                        {
                            accepted = true;
                            break 'ev;
                        }
                        dirty = true;
                    } else if apply_enabled && !blocked && lay.apply_btn.contains(mx, my) {
                        apply_changes(
                            conn,
                            ctx,
                            &surf,
                            share_checked,
                            &mut model,
                            &mut order,
                            &mut removed,
                            &name_edit,
                            &comment_edit,
                            &pending_acl,
                            &mut dirty_data,
                            &mut apply_enabled,
                        );
                        dirty = true;
                    } else if !blocked && lay.share_cb.contains(mx, my) {
                        share_checked = !share_checked;
                        dirty_data = true;
                        apply_enabled = true;
                        dirty = true;
                    } else if group_en && lay.add_btn.contains(mx, my) {
                        let mut repaint = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        if let Some((nm, cmt, acl)) =
                            run_new_share(conn, screen_num, ctx, &rp, &conf, &order, &mut repaint)
                        {
                            model.insert(
                                nm.clone(),
                                StagedShare {
                                    comment: cmt.clone(),
                                    acl,
                                    existed: false,
                                },
                            );
                            order.push(nm.clone());
                            removed.remove(&nm);
                            picked_idx = order.len() - 1;
                            comment_edit.set_text(cmt);
                            dirty_data = true;
                            apply_enabled = true;
                        }
                        dirty = true;
                    } else if group_en && !order.is_empty() && lay.rm_btn.contains(mx, my) {
                        if let Some(n) = order.get(picked_idx).cloned() {
                            if model.get(&n).map_or(false, |m| m.existed) {
                                removed.insert(n.clone());
                            }
                            model.remove(&n);
                            order.remove(picked_idx);
                            if order.is_empty() {
                                share_checked = false;
                                name_edit.set_text(shares::unique_name(
                                    &rp,
                                    &conf,
                                    &shares::read_shares(&conf),
                                ));
                                comment_edit.set_text("");
                            } else {
                                picked_idx = picked_idx.min(order.len() - 1);
                                let next_cmt = model
                                    .get(&order[picked_idx])
                                    .map(|m| m.comment.clone())
                                    .unwrap_or_default();
                                comment_edit.set_text(next_cmt);
                            }
                            dirty_data = true;
                            apply_enabled = true;
                            dirty = true;
                        }
                    } else if group_en && lay.perm_btn.contains(mx, my) {
                        let cur_name = order
                            .get(picked_idx)
                            .cloned()
                            .unwrap_or_else(|| name_edit.text.clone());
                        let cur_acl = order
                            .get(picked_idx)
                            .and_then(|n| model.get(n))
                            .map(|m| m.acl.clone())
                            .or_else(|| pending_acl.clone())
                            .unwrap_or_else(|| vec![(shares::EVERYONE.to_string(), 'R')]);
                        let mut repaint = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        if let Some(got) = run_permissions_dialog(
                            conn,
                            screen_num,
                            ctx,
                            &cur_name,
                            &cur_acl,
                            &mut repaint,
                        ) {
                            if let Some(n) = order.get(picked_idx) {
                                if let Some(m) = model.get_mut(n) {
                                    m.acl = got;
                                }
                            } else {
                                pending_acl = Some(got);
                            }
                            dirty_data = true;
                            apply_enabled = true;
                        }
                        dirty = true;
                    } else if group_en && !order.is_empty() && lay.name_box.contains(mx, my) {
                        let items: Vec<MenuItem> = order
                            .iter()
                            .enumerate()
                            .map(|(i, n)| {
                                MenuItem::action(i.to_string(), n.clone()).with_mark(
                                    if i == picked_idx {
                                        MenuMark::Check
                                    } else {
                                        MenuMark::None
                                    },
                                )
                            })
                            .collect();
                        let (ox, oy) = window_origin(conn, win.root, win.window);
                        let light = ctx.palette().light;
                        let mut repaint = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        if let Some(id) = show_context_menu_with_expose(
                            conn,
                            screen_num,
                            &mut ctx.text,
                            &mut ctx.icons,
                            &items,
                            ox + lay.name_box.x,
                            oy + lay.name_box.bottom(),
                            scale,
                            None,
                            Some(light),
                            Some(&mut repaint),
                        ) {
                            if let Ok(idx) = id.parse::<usize>() {
                                if idx < order.len() {
                                    picked_idx = idx;
                                    let cmt = model
                                        .get(&order[picked_idx])
                                        .map(|m| m.comment.clone())
                                        .unwrap_or_default();
                                    comment_edit.set_text(cmt);
                                    dirty = true;
                                }
                            }
                        }
                    } else if group_en && order.is_empty() && lay.name_box.contains(mx, my) {
                        name_edit.focused = true;
                        comment_edit.focused = false;
                        dirty = true;
                    } else if group_en && lay.comment_box.contains(mx, my) {
                        name_edit.focused = false;
                        comment_edit.focused = true;
                        dirty = true;
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    let group_en = share_checked && !blocked;
                    if sym == XK_ESCAPE {
                        break 'ev;
                    } else if group_en && name_edit.focused && order.is_empty() {
                        if name_edit.handle_key(e.detail, e.state, &keys, conn, win.window, &mut clip)
                        {
                            dirty_data = true;
                            apply_enabled = true;
                            dirty = true;
                        }
                    } else if group_en && comment_edit.focused {
                        if comment_edit.handle_key(e.detail, e.state, &keys, conn, win.window, &mut clip)
                        {
                            if let Some(n) = order.get(picked_idx) {
                                if let Some(m) = model.get_mut(n) {
                                    m.comment = comment_edit.text.replace('\n', " ");
                                }
                            }
                            dirty_data = true;
                            apply_enabled = true;
                            dirty = true;
                        }
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }
        if ctx.refresh_theme() {
            dirty = true;
        }
        if dirty {
            lay = render(
                &mut surf,
                ctx,
                cur_w,
                cur_h,
                share_checked,
                &order,
                picked_idx,
                &name_edit,
                &comment_edit,
                apply_enabled,
                hover_mx,
                hover_my,
            );
        }
        let wait_ms = idle_timeout_ms(Instant::now(), &[], false, ctx.theme_watched());
        wait_x11_or_timeout(conn, ctx, true, &[], wait_ms);
    }

    save_dialog_geom(conn, &win, &geom_store, Some("advanced_sharing"), scale);
    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    if let Some(ref mut cb) = on_parent_expose {
        cb();
    }
    accepted
}

/// Query top-left root coordinates of a client window (for anchoring popup menus).
pub fn window_origin(conn: &RustConnection, root: Window, win: Window) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}
