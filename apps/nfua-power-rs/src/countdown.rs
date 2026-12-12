//! Built-in 5-second shut-down countdown dialog (`nfua-power-rs --countdown`)
//! matching `nfua-power/countdown.py`:
//! - Focus starts on `Cancel` (Enter / KP_Enter = Cancel unless user Tabbed to `Shut down now`)
//! - Escape or `WM_DELETE_WINDOW` cancels
//! - At 0 seconds calls logind `PowerOff(false)` (only via `safe_system_bus`)
//! - Single-instance lock (`nfua-power-countdown`)

use crate::icons;
use crate::power::{self, APP};
use crate::theme::Palette;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::InstanceLock;
use nfua_common_rs::modern_ui::mix_rgb;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_ui::math_ui::{self, SQUIRCLE_N};
use std::borrow::Cow;
use std::path::Path;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, EventMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusBtn {
    Cancel,
    ShutDownNow,
}

/// One user input on the countdown window, already decoded from X11.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CdInput {
    /// Escape key or the window manager's close button.
    Dismiss,
    /// Tab / Left / Right: move focus between the two buttons.
    Toggle,
    /// Enter / KP_Enter / Space on the focused button.
    Activate,
    ClickCancel,
    ClickNow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CdAction {
    Nothing,
    Repaint,
    PowerOff,
    Quit,
}

/// Decide what an input does. After a failed power-off the only live control is `Close`
/// (Escape, the close button, Enter / Space and a click on it all close the window): the
/// window is always on top, so it must never get stuck there.
fn cd_step(focus: &mut FocusBtn, failed: bool, input: CdInput) -> CdAction {
    if failed {
        *focus = FocusBtn::Cancel;
    }
    match input {
        CdInput::Dismiss | CdInput::ClickCancel => CdAction::Quit,
        CdInput::ClickNow => {
            if failed {
                CdAction::Nothing
            } else {
                CdAction::PowerOff
            }
        }
        CdInput::Toggle => {
            if failed {
                CdAction::Nothing
            } else {
                *focus = match *focus {
                    FocusBtn::Cancel => FocusBtn::ShutDownNow,
                    FocusBtn::ShutDownNow => FocusBtn::Cancel,
                };
                CdAction::Repaint
            }
        }
        CdInput::Activate => {
            if !failed && *focus == FocusBtn::ShutDownNow {
                CdAction::PowerOff
            } else {
                CdAction::Quit
            }
        }
    }
}

/// Shown under "Could not shut down". The raw error (bus addresses, socket paths, polkit
/// text) only goes to stderr: it is long enough to be cut off at the window edge and may
/// carry local paths.
const FAIL_TEXT: &str = "The system did not switch off. Choose Close to keep working.";

fn tr_cd_text<'a>(s: &'a str) -> Cow<'a, str> {
    let cat = i18n::tr_dyn(s);
    if cat.as_ref() != s {
        return cat;
    }
    if !crate::is_uk() {
        return Cow::Borrowed(s);
    }
    match s {
        "Shut down" => Cow::Borrowed("Вимкнення"),
        "Could not shut down" => Cow::Borrowed("Не вдалося вимкнути"),
        FAIL_TEXT => {
            Cow::Borrowed("Систему не вдалося вимкнути. Натисніть «Закрити», щоб продовжити роботу.")
        }
        "Save your work. Choose Cancel to keep working." => {
            Cow::Borrowed("Збережіть свою роботу. Натисніть «Скасувати», щоб продовжити роботу.")
        }
        "Close" => Cow::Borrowed("Закрити"),
        "Cancel" => Cow::Borrowed("Скасувати"),
        "Shut down now" => Cow::Borrowed("Вимкнути зараз"),
        _ => Cow::Borrowed(s),
    }
}

fn tr_countdown_heading(failed: bool, left: u32) -> String {
    if failed {
        return tr_cd_text("Could not shut down").into_owned();
    }
    if crate::is_uk() {
        let unit = crate::uk_plural(left as i64, "секунду", "секунди", "секунд");
        return format!("Вимкнення через {left} {unit}");
    }
    if left == 1 {
        crate::tr_tpl("Shutting down in 1 second", "Вимкнення через 1 секунду").to_string()
    } else {
        crate::tr_tpl("Shutting down in {0} seconds", "Вимкнення через {0} секунд")
            .replace("{0}", &left.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountdownOutcome {
    PowerOff,
    Cancelled,
    Failed(String),
}

/// Notice length: 5 s. `NFUA_POWER_COUNTDOWN` may shorten it only inside hidden test runs; a
/// real session can lengthen it (up to 60 s) but never cut the notice below 5 s.
fn countdown_seconds() -> u32 {
    countdown_seconds_for(power::power_env("COUNTDOWN").as_deref(), power::in_test())
}

fn countdown_seconds_for(raw: Option<&str>, test: bool) -> u32 {
    let floor = if test { 1 } else { 5 };
    raw.and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| (v.round().clamp(0.0, 60.0) as u32).max(floor))
        .unwrap_or(5)
}

/// An automation session (agent-session env / NFUA_AUTOMATION) never switches the real PC off; only a
/// hidden test session may go on, and `safe_system_bus` then insists on a private system bus.
fn power_off_gate(automation: bool, test: bool) -> Result<(), String> {
    if automation && !test {
        Err("refused from an automation session (read-only)".into())
    } else {
        Ok(())
    }
}

fn call_power_off() -> Result<(), String> {
    power_off_gate(crate::cooling::in_automation(), power::in_test())?;
    let bus = power::safe_system_bus()?;
    power::logind_call_bool(&bus, "PowerOff", false)
}

pub fn run_countdown(shot_path: Option<&Path>, theme_override: Option<bool>) -> i32 {
    let _ = i18n::reload_active_locale();
    let _lock = if shot_path.is_none() {
        match InstanceLock::acquire_app(&format!("{APP}-countdown")) {
            Ok(Some(l)) => Some(l),
            Ok(None) => return 0,
            Err(_) => return 1,
        }
    } else {
        None
    };

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{APP}: cannot open X11 display for countdown");
        return 1;
    };
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => return 1,
    };

    let mut left = countdown_seconds();
    let pad_log = 20.0f32;
    let logo_log = 18.0f32 + 10.0f32;
    let head_sample = tr_countdown_heading(false, left.max(5));
    let head_fail = tr_countdown_heading(true, 0);
    let sub_norm = tr_cd_text("Save your work. Choose Cancel to keep working.");
    let sub_fail = tr_cd_text(FAIL_TEXT);
    let mut max_txt_w = text
        .measure_width(&head_sample, 15.0, scale, FontRole::UiBold)
        .max(text.measure_width(&head_fail, 15.0, scale, FontRole::UiBold)) as f32
        / scale
        + logo_log;
    max_txt_w = max_txt_w
        .max(text.measure_width(&sub_norm, 12.0, scale, FontRole::UiRegular) as f32 / scale)
        .max(text.measure_width(&sub_fail, 12.0, scale, FontRole::UiRegular) as f32 / scale);
    let log_w = 420.0f32.max((max_txt_w + pad_log * 2.0 + 16.0).ceil());
    let log_h = 148.0f32;
    let phys_w = (log_w * scale).round() as u32;
    let phys_h = (log_h * scale).round() as u32;

    let screen = &conn.setup().roots[screen_num];
    let x = ((screen.width_in_pixels as i32 - phys_w as i32) / 2).max(0);
    let y = ((screen.height_in_pixels as i32 - phys_h as i32) / 2).max(0);
    let (cx, cy, cw, ch) =
        window_geom::clamp_to_workarea(&conn, screen_num, x, y, phys_w, phys_h, phys_w, phys_h);

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        cx,
        cy,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    ) else {
        return 1;
    };

    window_geom::set_window_title(&conn, win.window, &tr_cd_text("Shut down"));
    window_geom::set_wm_class(&conn, win.window, "nfua-power", "nfua-power");
    window_geom::set_always_on_top(&conn, win.root, win.window, true);

    let mut icon_loader = IconLoader::new();
    icons::set_window_icon(&conn, win.window, &mut icon_loader);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, cw, ch);

    let pin = power::settings(None, None)
        .get("theme")
        .and_then(|v| v.as_str())
        .unwrap_or("follow")
        .to_string();
    let pal = Palette::resolve(&pin, theme_override);
    let mut focus = FocusBtn::Cancel; // Focus starts on Cancel (Enter never powers off by accident)
    let mut hover: Option<FocusBtn> = None;
    let mut failed = false;
    let mut quit = false;
    let mut outcome: Option<CountdownOutcome> = None;

    let mut now_rect = (0i32, 0i32, 0i32, 0i32);
    let mut cancel_rect = (0i32, 0i32, 0i32, 0i32);

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 left: u32,
                 focus: FocusBtn,
                 hover: Option<FocusBtn>,
                 failed: bool,
                 now_rect: &mut (i32, i32, i32, i32),
                 cancel_rect: &mut (i32, i32, i32, i32)| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let fill_box = |surf: &mut ShmSurface, x: i32, y: i32, bw: i32, bh: i32, r: i32, col| {
            if r <= 0 {
                surf.fill_rect(x, y, bw, bh, col);
            } else {
                math_ui::fill_squircle_rect(surf, x, y, bw, bh, r, SQUIRCLE_N, col);
            }
        };
        let stroke_box = |surf: &mut ShmSurface, x: i32, y: i32, bw: i32, bh: i32, r: i32, th: i32, col| {
            if r <= 0 {
                surf.stroke_rect(x, y, bw, bh, th, col);
            } else {
                math_ui::stroke_squircle_rect(surf, x, y, bw, bh, r, th, SQUIRCLE_N, col);
            }
        };

        surf.clear(pal.cp_bg);
        let pad_x = (20.0 * scale).round() as i32;
        let pad_y = (16.0 * scale).round() as i32;
        let t_border = scale.round().max(1.0) as i32;
        let t_focus = (2.0 * scale).round().max(2.0) as i32;

        // Elevated Titanium Neon card framing the dialog
        let card_x = (10.0 * scale).round() as i32;
        let card_y = (10.0 * scale).round() as i32;
        let card_w = (w - card_x * 2).max(100);
        let card_h = (h - card_y * 2).max(60);
        let card_r = pal.radius(pal.tok.r_card, card_w, card_h, scale);
        fill_box(surf, card_x, card_y, card_w, card_h, card_r, pal.card);
        stroke_box(surf, card_x, card_y, card_w, card_h, card_r, t_border, pal.border_strong);

        // Strict 90-deg NFUA 3x3 emblem + countdown heading
        let logo_sz = (18.0 * scale).round() as i32;
        surf.draw_nfua_logo_3x3(pad_x, pad_y + (2.0 * scale).round() as i32, logo_sz);

        let heading = tr_countdown_heading(failed, left);
        let (asc_h, _, lh_h) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let bw = surf.width();
        let bh = surf.height();
        let tx = pad_x + logo_sz + (10.0 * scale).round() as i32;
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            tx,
            pad_y + asc_h,
            w - pad_x,
            &heading,
            15.0,
            scale,
            FontRole::UiBold,
            pal.cp_heading,
        );

        let sub_y = pad_y + lh_h + (10.0 * scale).round() as i32;
        let (asc_b, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let sub_label = if failed {
            tr_cd_text(FAIL_TEXT)
        } else {
            tr_cd_text("Save your work. Choose Cancel to keep working.")
        };
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            pad_x,
            sub_y + asc_b,
            w - pad_x,
            &sub_label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
        );

        // Buttons row at bottom right
        let btn_h = (30.0 * scale).round() as i32;
        let btn_y = h - (20.0 * scale).round() as i32 - btn_h;
        let gap = (8.0 * scale).round() as i32;
        let cancel_label = if failed {
            tr_cd_text("Close")
        } else {
            tr_cd_text("Cancel")
        };
        let cancel_w = (text.measure_width(&cancel_label, 12.0, scale, FontRole::UiBold)
            + (26.0 * scale).round() as i32)
            .max((78.0 * scale).round() as i32);
        let now_label = tr_cd_text("Shut down now");
        let now_w = (text.measure_width(&now_label, 12.0, scale, FontRole::UiRegular)
            + (24.0 * scale).round() as i32)
            .max((112.0 * scale).round() as i32);

        let cancel_x = w - pad_x - cancel_w;
        let now_x = cancel_x - gap - now_w;
        *now_rect = (now_x, btn_y, now_w, btn_h);
        *cancel_rect = (cancel_x, btn_y, cancel_w, btn_h);

        // Shut down now button
        let now_r = pal.radius(8, now_w, btn_h, scale);
        let now_bg = if !failed && hover == Some(FocusBtn::ShutDownNow) {
            pal.btn_hover
        } else {
            pal.btn_bg
        };
        fill_box(surf, now_x, btn_y, now_w, btn_h, now_r, now_bg);
        let now_border = if !failed && focus == FocusBtn::ShutDownNow {
            pal.accent
        } else {
            pal.btn_border
        };
        stroke_box(
            surf,
            now_x,
            btn_y,
            now_w,
            btn_h,
            now_r,
            if !failed && focus == FocusBtn::ShutDownNow {
                t_focus
            } else {
                t_border
            },
            now_border,
        );
        let ntw = text.measure_width(&now_label, 12.0, scale, FontRole::UiRegular);
        let (na, nd, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            now_x + (now_w - ntw) / 2,
            btn_y + (btn_h + na - nd) / 2,
            now_x + now_w,
            &now_label,
            12.0,
            scale,
            FontRole::UiRegular,
            if failed {
                pal.btn_disabled_text
            } else {
                pal.btn_text
            },
        );

        // Cancel button (focused by default -> accented Titanium Neon fill)
        let c_r = pal.radius(8, cancel_w, btn_h, scale);
        let c_focused = focus == FocusBtn::Cancel;
        let c_bg = if c_focused {
            if hover == Some(FocusBtn::Cancel) {
                mix_rgb(pal.accent, (255, 255, 255), 0.12)
            } else {
                pal.accent
            }
        } else if hover == Some(FocusBtn::Cancel) {
            pal.btn_hover
        } else {
            pal.btn_bg
        };
        let c_fg = if c_focused { pal.accent_ink } else { pal.btn_text };
        fill_box(surf, cancel_x, btn_y, cancel_w, btn_h, c_r, c_bg);
        if !c_focused {
            stroke_box(surf, cancel_x, btn_y, cancel_w, btn_h, c_r, t_border, pal.btn_border);
        }
        let c_role = if c_focused { FontRole::UiBold } else { FontRole::UiRegular };
        let ctw = text.measure_width(&cancel_label, 12.0, scale, c_role);
        let (ca, cd, _) = text.line_metrics(12.0, scale, c_role);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            cancel_x + (cancel_w - ctw) / 2,
            btn_y + (btn_h + ca - cd) / 2,
            cancel_x + cancel_w,
            &cancel_label,
            12.0,
            scale,
            c_role,
            c_fg,
        );
    };

    paint(
        &mut surf,
        &mut text,
        left,
        focus,
        hover,
        failed,
        &mut now_rect,
        &mut cancel_rect,
    );

    if let Some(sp) = shot_path {
        let _ = surf.save_png(sp);
        surf.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        return 0;
    }

    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    window_geom::raise_and_activate(&conn, win.root, win.window);

    let keys = PhysicalKeys::from_connection(&conn);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut next_tick = Instant::now() + Duration::from_secs(1);

    let hit = |r: (i32, i32, i32, i32), px: i32, py: i32| -> bool {
        px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
    };

    let finish_poweroff = |failed: &mut bool, outcome: &mut Option<CountdownOutcome>| {
        match call_power_off() {
            Ok(()) => *outcome = Some(CountdownOutcome::PowerOff),
            Err(e) => {
                *failed = true;
                *outcome = Some(CountdownOutcome::Failed(e));
            }
        }
    };

    loop {
        let mut dirty = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    // The X server is gone (session ending): poll(2) would now report POLLHUP
                    // at once forever, so leave instead of spinning a core.
                    eprintln!("countdown: X connection lost: {e}");
                    if outcome.is_none() {
                        outcome = Some(CountdownOutcome::Cancelled);
                    }
                    quit = true;
                    break;
                }
            };
            let input = match ev {
                Event::Expose(_) => {
                    dirty = true;
                    None
                }
                Event::ClientMessage(cm) if cm.data.as_data32()[0] == win.wm_delete_window => {
                    Some(CdInput::Dismiss)
                }
                // Destroyed from outside: nothing is left on screen to answer, so close.
                Event::DestroyNotify(d) if d.window == win.window => Some(CdInput::Dismiss),
                Event::MotionNotify(m) => {
                    let next_h = if hit(cancel_rect, m.event_x as i32, m.event_y as i32) {
                        Some(FocusBtn::Cancel)
                    } else if !failed && hit(now_rect, m.event_x as i32, m.event_y as i32) {
                        Some(FocusBtn::ShutDownNow)
                    } else {
                        None
                    };
                    if next_h != hover {
                        hover = next_h;
                        cursors.set(
                            &conn,
                            win.window,
                            if hover.is_some() {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            },
                        );
                        dirty = true;
                    }
                    None
                }
                Event::ButtonRelease(b) if b.detail == 1 => {
                    let (px, py) = (b.event_x as i32, b.event_y as i32);
                    if hit(cancel_rect, px, py) {
                        Some(CdInput::ClickCancel)
                    } else if hit(now_rect, px, py) {
                        Some(CdInput::ClickNow)
                    } else {
                        None
                    }
                }
                Event::KeyPress(kp) => {
                    if keys.is_keycode(kp.detail, shm_surface::XK_ESCAPE) {
                        Some(CdInput::Dismiss)
                    } else if keys.is_keycode(kp.detail, shm_surface::XK_TAB)
                        || keys.is_keycode(kp.detail, shm_surface::XK_LEFT)
                        || keys.is_keycode(kp.detail, shm_surface::XK_RIGHT)
                    {
                        Some(CdInput::Toggle)
                    } else if keys.is_keycode(kp.detail, shm_surface::XK_RETURN)
                        || keys.is_keycode(kp.detail, 0xff8d) // KP_Enter
                        || keys.is_keycode(kp.detail, shm_surface::XK_SPACE)
                    {
                        Some(CdInput::Activate)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            let Some(input) = input else { continue };
            match cd_step(&mut focus, failed, input) {
                CdAction::Nothing => {}
                CdAction::Repaint => dirty = true,
                CdAction::PowerOff => {
                    finish_poweroff(&mut failed, &mut outcome);
                    if failed {
                        focus = FocusBtn::Cancel;
                    }
                    dirty = true;
                }
                CdAction::Quit => {
                    if outcome.is_none() {
                        outcome = Some(CountdownOutcome::Cancelled);
                    }
                    quit = true;
                }
            }
            if quit || matches!(outcome, Some(CountdownOutcome::PowerOff)) {
                break;
            }
        }

        if quit || matches!(outcome, Some(CountdownOutcome::PowerOff)) {
            break;
        }

        if !failed && Instant::now() >= next_tick {
            if left <= 1 {
                left = 0;
                finish_poweroff(&mut failed, &mut outcome);
                if matches!(outcome, Some(CountdownOutcome::PowerOff)) {
                    break;
                }
                if failed {
                    focus = FocusBtn::Cancel;
                }
            } else {
                left -= 1;
            }
            next_tick = Instant::now() + Duration::from_secs(1);
            dirty = true;
        }

        if dirty {
            paint(
                &mut surf,
                &mut text,
                left,
                focus,
                hover,
                failed,
                        &mut now_rect,
                &mut cancel_rect,
            );
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
        }

        // The failed state only waits for Close / Esc: sleep until X11 wakes us.
        let wait_ms = if failed {
            -1
        } else {
            next_tick
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(10, 250) as i32
        };
        let mut pfd = libc::pollfd {
            fd: {
                use std::os::unix::io::AsRawFd;
                conn.stream().as_raw_fd()
            },
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: Valid single pollfd.
        unsafe {
            libc::poll(&mut pfd, 1, wait_ms);
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();

    match outcome.unwrap_or(CountdownOutcome::Cancelled) {
        CountdownOutcome::PowerOff => {
            eprintln!("poweroff");
            0
        }
        CountdownOutcome::Cancelled => {
            eprintln!("cancelled");
            1
        }
        CountdownOutcome::Failed(e) => {
            eprintln!("failed: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_is_never_shorter_than_five_seconds_outside_tests() {
        assert_eq!(countdown_seconds_for(None, false), 5);
        assert_eq!(countdown_seconds_for(Some("1"), false), 5);
        assert_eq!(countdown_seconds_for(Some("0"), false), 5);
        assert_eq!(countdown_seconds_for(Some("-3"), false), 5);
        assert_eq!(countdown_seconds_for(Some("nan"), false), 5);
        assert_eq!(countdown_seconds_for(Some("10"), false), 10);
        assert_eq!(countdown_seconds_for(Some("9999"), false), 60);
        assert_eq!(countdown_seconds_for(Some("1"), true), 1);
    }

    #[test]
    fn failed_countdown_can_always_be_closed() {
        // Regression: after a refused PowerOff, Escape / the close button / Close / Enter only
        // broke the inner event loop, so the always-on-top window could never be closed.
        for input in [CdInput::Dismiss, CdInput::ClickCancel, CdInput::Activate] {
            let mut focus = FocusBtn::ShutDownNow;
            assert_eq!(cd_step(&mut focus, true, input), CdAction::Quit, "{input:?}");
            assert_eq!(focus, FocusBtn::Cancel);
        }
        let mut focus = FocusBtn::Cancel;
        assert_eq!(cd_step(&mut focus, true, CdInput::ClickNow), CdAction::Nothing);
        assert_eq!(cd_step(&mut focus, true, CdInput::Toggle), CdAction::Nothing);
        assert_eq!(focus, FocusBtn::Cancel);
    }

    #[test]
    fn countdown_keys_before_failure() {
        let mut focus = FocusBtn::Cancel;
        // Enter on the initial focus cancels; it never powers off by accident.
        assert_eq!(cd_step(&mut focus, false, CdInput::Activate), CdAction::Quit);
        assert_eq!(cd_step(&mut focus, false, CdInput::Toggle), CdAction::Repaint);
        assert_eq!(focus, FocusBtn::ShutDownNow);
        assert_eq!(cd_step(&mut focus, false, CdInput::Activate), CdAction::PowerOff);
        assert_eq!(cd_step(&mut focus, false, CdInput::ClickNow), CdAction::PowerOff);
        assert_eq!(cd_step(&mut focus, false, CdInput::Dismiss), CdAction::Quit);
        assert_eq!(cd_step(&mut focus, false, CdInput::ClickCancel), CdAction::Quit);
    }

    #[test]
    fn automation_session_never_powers_off_for_real() {
        assert!(power_off_gate(true, false).is_err());
        assert!(power_off_gate(true, true).is_ok());
        assert!(power_off_gate(false, false).is_ok());
    }

    #[test]
    fn failure_text_fits_and_names_no_paths() {
        // Regression: the raw zbus error was drawn in the dialog, cut off at the edge and
        // showing a socket path.
        assert!(FAIL_TEXT.chars().count() <= 64);
        assert!(!FAIL_TEXT.contains('/'));
        assert!(FAIL_TEXT.contains("Close"));
    }
}
