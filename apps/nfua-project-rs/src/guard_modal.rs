//! Native C6 — Titanium Neon 15-second "Keep these display settings?" safety modal.
//!
//! Shown immediately after applying a layout or refresh rate change.
//! - Live 15-second countdown with progress bar
//! - `Revert` focused by default so blind Enter on a black screen never locks in a broken mode
//! - `Escape`, clicking `Revert`, or countdown hitting 0 automatically restores the exact
//!   previous NVIDIA MetaMode or `xrandr` layout snapshot.

use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::ipc::LineServer;

use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{
    create_popup_window, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_SPACE, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{FontSmoothing, ThemeMode, ThemeSnapshot};
use nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard, Rect};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, StackMode,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

use crate::keymap::LayoutKeys;
use crate::render::HitRect;
use crate::topology::{revert_display, RevertPayload};

const MODAL_W: i32 = 456;
const MODAL_H: i32 = 204;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_LOWER_K: u32 = 0x006b;
const XK_LOWER_R: u32 = 0x0072;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardDecision {
    Kept,
    Reverted,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardButton {
    Keep,
    Revert,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GuardHits {
    pub keep_btn: HitRect,
    pub revert_btn: HitRect,
}

impl GuardHits {
    pub fn hit_test(&self, x: i32, y: i32) -> Option<GuardButton> {
        if self.keep_btn.contains(x, y) {
            Some(GuardButton::Keep)
        } else if self.revert_btn.contains(x, y) {
            Some(GuardButton::Revert)
        } else {
            None
        }
    }
}

/// Pure C6 renderer for the Keep-or-Revert modal (also usable in offscreen unit tests).
#[allow(clippy::too_many_arguments)]
pub fn render_guard_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    summary: &str,
    remaining_secs: u64,
    total_secs: u64,
    progress: f32,
    focused: GuardButton,
    hovered: Option<GuardButton>,
    theme: &ThemeSnapshot,
    scale: f32,
) -> GuardHits {
    let s = |v: f32| (v * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let is_light = theme.apps_mode == ThemeMode::Light;
    let tok = ModernTokens::from_mode_accent(is_light, &theme.accent);
    let bw = s(1.0).max(1);

    // Outer canvas + C6 Titanium Neon card frame
    surf.clear(tok.canvas);
    draw_card(surf, 0, 0, w, h, scale, &tok);
    // Crisp accent top bar inside card
    let r_win = ModernTokens::radius_px(tok.r_card, w, h, scale);
    let bar_h = s(3.0).max(2);
    surf.fill_rect(r_win, bw, (w - r_win * 2).max(1), bar_h, tok.accent);

    let pad_x = s(24.0);
    let mut y = s(24.0);

    // Title
    let (a_title, _, lh_title) = text.line_metrics(17.0, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        pad_x,
        y + a_title,
        w - pad_x,
        i18n::tr("Keep these display settings?"),
        17.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    y += lh_title + s(8.0);

    // Summary line (e.g. "Layout changed to Extend" / "Refresh rate changed to 120 Hz")
    let (a_sub, _, lh_sub) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        pad_x,
        y + a_sub,
        w - pad_x,
        summary,
        13.0,
        scale,
        FontRole::UiRegular,
        tok.muted,
    );
    y += lh_sub + s(12.0);

    // Countdown text
    let countdown_txt = if i18n::current_locale() == "en" {
        let unit = if remaining_secs == 1 { "second" } else { "seconds" };
        format!("Reverting to previous settings in {remaining_secs} {unit}...")
    } else {
        format!(
            "{} — {remaining_secs} {}",
            i18n::tr("Revert"),
            i18n::tr("seconds")
        )
    };
    let (a_cd, _, lh_cd) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    let cd_col = if remaining_secs <= 5 {
        nfua_common_rs::theme::ensure_visible_on_bg(tok.warning, tok.card, 4.5)
    } else {
        tok.text
    };
    surf.draw_text(
        text,
        pad_x,
        y + a_cd,
        w - pad_x,
        &countdown_txt,
        13.0,
        scale,
        FontRole::UiRegular,
        cd_col,
    );
    y += lh_cd + s(10.0);

    // Countdown progress track + bar
    let track_w = (w - pad_x * 2).max(1);
    let track_h = s(6.0).max(4);
    let track_r = track_h / 2;
    fill_rounded_rect(surf, pad_x, y, track_w, track_h, track_r, tok.card2);
    let frac = if total_secs == 0 {
        0.0
    } else {
        progress.clamp(0.0, 1.0)
    };
    let fill_w = ((track_w as f32) * frac).round() as i32;
    if fill_w > 0 {
        let fill_col = if remaining_secs <= 5 {
            tok.warning
        } else {
            tok.accent
        };
        fill_rounded_rect(surf, pad_x, y, fill_w.min(track_w), track_h, track_r, fill_col);
    }

    // Bottom buttons row
    let btn_h = s(36.0);
    let btn_y = h - s(22.0) - btn_h;
    let btn_gap = s(10.0);
    let keep_lbl = i18n::tr("Keep changes");
    let rev_lbl = i18n::tr("Revert");
    let kw = text
        .layout_line(keep_lbl, 13.0, scale, FontRole::UiBold)
        .width_phys;
    let rw = text
        .layout_line(rev_lbl, 13.0, scale, FontRole::UiBold)
        .width_phys;
    let avail_btns = (w - pad_x * 2 - btn_gap).max(s(80.0));
    let mut revert_w = s(112.0).max(rw + s(28.0));
    let mut keep_w = s(146.0).max(kw + s(28.0));
    if revert_w + keep_w > avail_btns {
        revert_w = (rw + s(20.0)).min(avail_btns / 2).max(s(60.0));
        keep_w = (avail_btns - revert_w).max(s(60.0));
    }
    let revert_x = w - pad_x - revert_w;
    let keep_x = revert_x - btn_gap - keep_w;
    let btn_r = ModernTokens::radius_px(tok.r_input, keep_w, btn_h, scale);
    let (a_btn, d_btn, _) = text.line_metrics(13.0, scale, FontRole::UiBold);

    // Keep changes button
    let keep_bg = if hovered == Some(GuardButton::Keep) {
        mix_rgb(tok.accent, (255, 255, 255), 0.14)
    } else {
        tok.accent
    };
    fill_rounded_rect(surf, keep_x, btn_y, keep_w, btn_h, btn_r, keep_bg);
    if focused == GuardButton::Keep {
        stroke_rounded_rect(surf, keep_x, btn_y, keep_w, btn_h, btn_r, s(2.0).max(2), tok.text);
    }
    let kw_draw = kw.min(keep_w - s(8.0));
    surf.draw_text(
        text,
        keep_x + (keep_w - kw_draw) / 2,
        btn_y + (btn_h + a_btn - d_btn) / 2,
        keep_x + keep_w - s(4.0),
        keep_lbl,
        13.0,
        scale,
        FontRole::UiBold,
        tok.accent_ink,
    );

    // Revert button
    let rev_bg = if hovered == Some(GuardButton::Revert) {
        tok.hover
    } else {
        tok.card2
    };
    fill_rounded_rect(surf, revert_x, btn_y, revert_w, btn_h, btn_r, rev_bg);
    let rev_border = if focused == GuardButton::Revert {
        tok.accent
    } else {
        tok.border_strong
    };
    let rev_bw = if focused == GuardButton::Revert {
        s(2.0).max(2)
    } else {
        bw
    };
    stroke_rounded_rect(surf, revert_x, btn_y, revert_w, btn_h, btn_r, rev_bw, rev_border);
    let rw_draw = rw.min(revert_w - s(8.0));
    surf.draw_text(
        text,
        revert_x + (revert_w - rw_draw) / 2,
        btn_y + (btn_h + a_btn - d_btn) / 2,
        revert_x + revert_w - s(4.0),
        rev_lbl,
        13.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );

    GuardHits {
        keep_btn: HitRect {
            x: keep_x,
            y: btn_y,
            w: keep_w,
            h: btn_h,
        },
        revert_btn: HitRect {
            x: revert_x,
            y: btn_y,
            w: revert_w,
            h: btn_h,
        },
    }
}

/// Reply to an IPC line while the modal owns the event loop: answer at once instead of
/// letting `--status` / `--show` callers hit their 2 s timeout during the countdown.
pub fn busy_ipc_reply(line: &str) -> String {
    let verb = line.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
    match verb.as_str() {
        "PING" => "PONG".into(),
        "STATUS" => serde_json::json!({
            "running": true,
            "pid": std::process::id(),
            "visible": false,
            "busy": true,
            "guard": true,
            "last": "guard",
        })
        .to_string(),
        _ => "ERR busy: confirming a display change".into(),
    }
}

/// Milliseconds until the countdown's shown second changes (at most 1 s, at least 1 ms), so
/// the modal wakes once per second instead of ten times.
pub fn ms_to_next_tick(rem: Duration) -> i32 {
    if rem.is_zero() {
        return 1;
    }
    // The label shows `ceil(rem)`; it changes right after `rem` crosses a whole second.
    let ns = rem.subsec_nanos();
    let ms = if ns == 0 { 1000 } else { ns / 1_000_000 + 1 };
    ms.clamp(1, 1000) as i32
}

fn center_modal_rect(conn: &RustConnection, screen_num: usize, scale: f32) -> (i32, i32, u32, u32) {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let mut mon = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let (ptr_x, ptr_y) = conn
        .query_pointer(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (i32::from(r.root_x), i32::from(r.root_y)))
        .unwrap_or((0, 0));

    if let Ok(res) = randr::get_screen_resources_current(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .ok_or(())
    {
        for &crtc_id in &res.crtcs {
            if let Ok(c) = randr::get_crtc_info(conn, crtc_id, res.config_timestamp)
                .ok()
                .and_then(|ck| ck.reply().ok())
                .ok_or(())
            {
                if c.width > 0 && c.height > 0 {
                    let rx = i32::from(c.x);
                    let ry = i32::from(c.y);
                    let rw = i32::from(c.width);
                    let rh = i32::from(c.height);
                    if ptr_x >= rx && ptr_x < rx + rw && ptr_y >= ry && ptr_y < ry + rh {
                        mon = Rect {
                            x: rx,
                            y: ry,
                            width: rw,
                            height: rh,
                        };
                        break;
                    }
                }
            }
        }
    }

    let mw = ((MODAL_W as f32) * scale).round().max(1.0) as i32;
    let mh = ((MODAL_H as f32) * scale).round().max(1.0) as i32;
    let w = mw.min(mon.width).max(1);
    let h = mh.min(mon.height).max(1);
    let x = mon.x + (mon.width - w) / 2;
    let y = mon.y + (mon.height - h) / 2;
    (x, y, w as u32, h as u32)
}

/// Run the centered C6 Keep-or-Revert modal for `timeout_secs` (normally 15 s).
/// Automatically calls `revert_display(revert)` if Revert is clicked, Escape is pressed,
/// or the countdown hits 0.
#[allow(clippy::too_many_arguments)]
pub fn run_keep_or_revert_modal(
    conn: &RustConnection,
    screen_num: usize,
    scale: f32,
    pkeys: &PhysicalKeys,
    lkeys: &LayoutKeys,
    text_engine: &mut Option<TextEngine>,
    cursors: &mut CursorManager,
    theme: &ThemeSnapshot,
    summary: &str,
    revert: &RevertPayload,
    timeout_secs: u64,
    stop: &AtomicBool,
    mut server: Option<&mut LineServer>,
) -> (GuardDecision, Option<String>) {
    let total_secs = timeout_secs.max(1);
    let total_dur = Duration::from_secs(total_secs);
    let start = Instant::now();
    let deadline = start + total_dur;

    let screen = &conn.setup().roots[screen_num];
    let depth = screen.root_depth;
    let (mx, my, mw, mh) = center_modal_rect(conn, screen_num, scale);

    let (win, gc) = match create_popup_window(
        conn,
        screen_num,
        mx as i16,
        my as i16,
        mw as u16,
        mh as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            // Fail safe: revert immediately if the modal cannot even be created!
            let rev_err = revert_display(revert).err();
            return (
                GuardDecision::Reverted,
                Some(rev_err.unwrap_or_else(|| format!("guard window failed: {e}"))),
            );
        }
    };

    let _ = conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(mx)
            .y(my)
            .width(mw)
            .height(mh)
            .stack_mode(StackMode::ABOVE),
    );
    let _ = conn.map_window(win);
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, CURRENT_TIME);
    let _ = conn.flush();

    let mut kb_grab = KeyboardGrabGuard::acquire(conn, win, true).ok().flatten();
    let mut ptr_grab = PointerGrabGuard::acquire(
        conn,
        win,
        true,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
    )
    .ok()
    .flatten();

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, mw, mh);

    if text_engine.is_none() {
        *text_engine = TextEngine::new(None);
    }
    if let Some(ref mut eng) = text_engine {
        eng.set_mode(match theme.font_smoothing {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        });
    }

    // Focus Revert by default for safety
    let mut focused = GuardButton::Revert;
    let mut hovered: Option<GuardButton> = None;
    let mut pressed: Option<GuardButton> = None;
    let mut hits = GuardHits::default();
    let mut last_sec_shown = total_secs + 1;
    let mut need_repaint = true;
    let mut decision: Option<GuardDecision> = None;
    let xfd = conn.stream().as_raw_fd();

    while decision.is_none() {
        let now = Instant::now();
        if stop.load(Ordering::SeqCst) {
            // SIGTERM / SIGINT during the countdown: restore the old layout before exiting.
            decision = Some(GuardDecision::Reverted);
            break;
        }
        if now >= deadline {
            decision = Some(GuardDecision::TimedOut);
            break;
        }
        let rem = deadline.saturating_duration_since(now);
        let rem_secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
        let rem_secs = rem_secs.clamp(1, total_secs);
        let progress = rem.as_secs_f32() / total_dur.as_secs_f32();
        if rem_secs != last_sec_shown {
            last_sec_shown = rem_secs;
            need_repaint = true;
        }

        // Retry transient grabs if X server was busy right after mode switch
        if kb_grab.is_none() {
            kb_grab = KeyboardGrabGuard::acquire(conn, win, true).ok().flatten();
        }
        if ptr_grab.is_none() {
            ptr_grab = PointerGrabGuard::acquire(
                conn,
                win,
                true,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            )
            .ok()
            .flatten();
        }

        if need_repaint {
            if let Some(ref mut eng) = text_engine {
                hits = render_guard_modal(
                    &mut surf,
                    eng,
                    summary,
                    rem_secs,
                    total_secs,
                    progress,
                    focused,
                    hovered,
                    theme,
                    scale,
                );
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            }
            need_repaint = false;
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(_) => need_repaint = true,
                Event::LeaveNotify(_) => {
                    if hovered.is_some() {
                        hovered = None;
                        cursors.set(conn, win, CursorKind::Arrow);
                        need_repaint = true;
                    }
                }
                Event::MotionNotify(e) => {
                    let h_new = hits.hit_test(i32::from(e.event_x), i32::from(e.event_y));
                    if h_new != hovered {
                        hovered = h_new;
                        cursors.set(
                            conn,
                            win,
                            if hovered.is_some() {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            },
                        );
                        need_repaint = true;
                    }
                }
                Event::ButtonPress(e) if e.detail == 1 => {
                    pressed = hits.hit_test(i32::from(e.event_x), i32::from(e.event_y));
                }
                Event::ButtonRelease(e) if e.detail == 1 => {
                    let rel = hits.hit_test(i32::from(e.event_x), i32::from(e.event_y));
                    if rel.is_some() && rel == pressed {
                        match rel {
                            Some(GuardButton::Keep) => decision = Some(GuardDecision::Kept),
                            Some(GuardButton::Revert) => decision = Some(GuardDecision::Reverted),
                            None => {}
                        }
                    }
                    pressed = None;
                }
                Event::KeyPress(e) => {
                    let ks = pkeys.group0_keysym(e.detail);
                    if ks == XK_ESCAPE || lkeys.is_letter(e.detail, XK_LOWER_R) {
                        decision = Some(GuardDecision::Reverted);
                    } else if lkeys.is_letter(e.detail, XK_LOWER_K) {
                        decision = Some(GuardDecision::Kept);
                    } else if ks == XK_TAB || ks == XK_LEFT || ks == XK_RIGHT {
                        focused = match focused {
                            GuardButton::Keep => GuardButton::Revert,
                            GuardButton::Revert => GuardButton::Keep,
                        };
                        need_repaint = true;
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER || ks == XK_SPACE {
                        decision = Some(match focused {
                            GuardButton::Keep => GuardDecision::Kept,
                            GuardButton::Revert => GuardDecision::Reverted,
                        });
                    }
                }
                _ => {}
            }
        }

        if decision.is_some() {
            break;
        }

        if let Some(srv) = server.as_deref_mut() {
            let _ = srv.poll_once(|line, _| Some(busy_ipc_reply(line.trim())));
        }

        let mut pfds = vec![libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(srv) = server.as_deref() {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            pfds.extend(srv.client_fds().into_iter().map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            }));
        }
        let tick = ms_to_next_tick(deadline.saturating_duration_since(Instant::now()));
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, tick);
        }
    }

    drop(ptr_grab);
    drop(kb_grab);
    cursors.set(conn, win, CursorKind::Arrow);
    let _ = conn.unmap_window(win);
    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();

    let final_dec = decision.unwrap_or(GuardDecision::TimedOut);
    let rev_err = if matches!(final_dec, GuardDecision::Reverted | GuardDecision::TimedOut) {
        revert_display(revert).err()
    } else {
        None
    };
    (final_dec, rev_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::theme::{FontSmoothing, ThemeMode, ThemeSnapshot};

    #[test]
    fn test_render_guard_modal_offscreen_hit_targets() {
        let mut surf = ShmSurface::new_offscreen(912, 408);
        let mut eng = TextEngine::new(None).expect("text engine");
        let th = ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#3898ff".into(),
            font_smoothing: FontSmoothing::Off,
        };
        let hits = render_guard_modal(
            &mut surf,
            &mut eng,
            "Layout changed to Extend",
            12,
            15,
            0.8,
            GuardButton::Revert,
            Some(GuardButton::Keep),
            &th,
            2.0,
        );
        assert!(hits.keep_btn.w > 100 && hits.keep_btn.h > 40);
        assert!(hits.revert_btn.w > 100 && hits.revert_btn.h > 40);
        assert_eq!(
            hits.hit_test(hits.keep_btn.x + 10, hits.keep_btn.y + 10),
            Some(GuardButton::Keep)
        );
        assert_eq!(
            hits.hit_test(hits.revert_btn.x + 10, hits.revert_btn.y + 10),
            Some(GuardButton::Revert)
        );
    }

    #[test]
    fn busy_ipc_reply_answers_ping_status_and_refuses_the_rest() {
        assert_eq!(busy_ipc_reply("PING"), "PONG");
        let st: serde_json::Value = serde_json::from_str(&busy_ipc_reply("STATUS")).unwrap();
        assert_eq!(st["busy"], true);
        assert_eq!(st["guard"], true);
        assert!(busy_ipc_reply("SHOW").starts_with("ERR busy"));
        assert!(busy_ipc_reply("").starts_with("ERR busy"));
        assert!(busy_ipc_reply("\u{0}\u{ffff} garbage").starts_with("ERR busy"));
    }

    #[test]
    fn countdown_wakes_once_per_second() {
        assert_eq!(ms_to_next_tick(Duration::from_millis(14_250)), 251);
        assert_eq!(ms_to_next_tick(Duration::from_secs(3)), 1000);
        assert_eq!(ms_to_next_tick(Duration::ZERO), 1);
        assert_eq!(ms_to_next_tick(Duration::from_micros(10)), 1);
        assert_eq!(ms_to_next_tick(Duration::from_nanos(999_999_999)), 1000);
    }

    #[test]
    fn guard_modal_renders_on_a_tiny_surface_without_panicking() {
        let mut surf = ShmSurface::new_offscreen(8, 8);
        let mut eng = TextEngine::new(None).expect("text engine");
        let th = ThemeSnapshot {
            apps_mode: ThemeMode::Light,
            shell_mode: ThemeMode::Light,
            accent: "not-a-colour".into(),
            font_smoothing: FontSmoothing::Off,
        };
        let _ = render_guard_modal(
            &mut surf, &mut eng, "", 1, 0, f32::NAN, GuardButton::Keep, None, &th, 1.0,
        );
    }
}
