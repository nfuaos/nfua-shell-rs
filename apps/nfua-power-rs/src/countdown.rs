//! Built-in 5-second shut-down countdown dialog (`nfua-power-rs --countdown`)
//! matching `nfua-power/countdown.py`:
//! - Focus starts on `Cancel` (Enter / KP_Enter = Cancel unless user Tabbed to `Shut down now`)
//! - Escape or `WM_DELETE_WINDOW` cancels
//! - At 0 seconds calls logind `PowerOff(false)` (only via `safe_system_bus`)
//! - Single-instance lock (`nfua-power-countdown`)

use crate::icons;
use crate::power::{self, APP};
use crate::theme::Palette;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::InstanceLock;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountdownOutcome {
    PowerOff,
    Cancelled,
    Failed(String),
}

fn countdown_seconds() -> u32 {
    power::power_env("COUNTDOWN")
        .and_then(|s| s.parse::<f64>().ok())
        .map(|v| (v.round() as u32).max(1))
        .unwrap_or(5)
}

fn call_power_off() -> Result<(), String> {
    let bus = power::safe_system_bus()?;
    power::logind_call_bool(&bus, "PowerOff", false)
}

pub fn run_countdown(shot_path: Option<&Path>, theme_override: Option<bool>) -> i32 {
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
    let log_w = 420.0f32;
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

    window_geom::set_window_title(&conn, win.window, "Shut down");
    window_geom::set_wm_class(&conn, win.window, "nfua-power", "nfua-power");
    window_geom::set_always_on_top(&conn, win.root, win.window, true);

    let mut icon_loader = IconLoader::new();
    icons::set_window_icon(&conn, win.window, &mut icon_loader);

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => return 1,
    };
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, cw, ch);

    let pin = power::settings(None, None)
        .get("theme")
        .and_then(|v| v.as_str())
        .unwrap_or("follow")
        .to_string();
    let pal = Palette::resolve(&pin, theme_override);
    let mut left = countdown_seconds();
    let mut focus = FocusBtn::Cancel; // Focus starts on Cancel (Enter never powers off by accident)
    let mut hover: Option<FocusBtn> = None;
    let mut failed = false;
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
        surf.clear(pal.cp_bg);
        let pad_x = (24.0 * scale).round() as i32;
        let pad_y = (20.0 * scale).round() as i32;

        let heading = if failed {
            "Could not shut down".to_string()
        } else if left == 1 {
            "Shutting down in 1 second".to_string()
        } else {
            format!("Shutting down in {left} seconds")
        };
        let (asc_h, _, lh_h) = text.line_metrics(15.0, scale, FontRole::UiRegular);
        let bw = surf.width();
        let bh = surf.height();
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            pad_x,
            pad_y + asc_h,
            w - pad_x,
            &heading,
            15.0,
            scale,
            FontRole::UiRegular,
            pal.cp_heading,
        );

        let sub_y = pad_y + lh_h + (14.0 * scale).round() as i32;
        let (asc_b, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            pad_x,
            sub_y + asc_b,
            w - pad_x,
            "Save your work. Choose Cancel to keep working.",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_text,
        );

        // Buttons row at bottom right
        let btn_h = (28.0 * scale).round() as i32;
        let btn_y = h - (18.0 * scale).round() as i32 - btn_h;
        let gap = (8.0 * scale).round() as i32;
        let cancel_label = if failed { "Close" } else { "Cancel" };
        let cancel_w = (text.measure_width(cancel_label, 12.0, scale, FontRole::UiRegular)
            + (24.0 * scale).round() as i32)
            .max((76.0 * scale).round() as i32);
        let now_label = "Shut down now";
        let now_w = (text.measure_width(now_label, 12.0, scale, FontRole::UiRegular)
            + (24.0 * scale).round() as i32)
            .max((110.0 * scale).round() as i32);

        let cancel_x = w - pad_x - cancel_w;
        let now_x = cancel_x - gap - now_w;
        *now_rect = (now_x, btn_y, now_w, btn_h);
        *cancel_rect = (cancel_x, btn_y, cancel_w, btn_h);

        let t_border = scale.round().max(1.0) as i32;
        let t_focus = (2.0 * scale).round().max(2.0) as i32;

        // Shut down now button
        let now_bg = if !failed && hover == Some(FocusBtn::ShutDownNow) {
            pal.btn_hover
        } else {
            pal.btn_bg
        };
        surf.fill_rect(now_x, btn_y, now_w, btn_h, now_bg);
        let now_border = if !failed && focus == FocusBtn::ShutDownNow {
            pal.accent
        } else {
            pal.btn_border
        };
        surf.stroke_rect(
            now_x,
            btn_y,
            now_w,
            btn_h,
            if !failed && focus == FocusBtn::ShutDownNow {
                t_focus
            } else {
                t_border
            },
            now_border,
        );
        let ntw = text.measure_width(now_label, 12.0, scale, FontRole::UiRegular);
        let (na, nd, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            now_x + (now_w - ntw) / 2,
            btn_y + (btn_h + na - nd) / 2,
            now_x + now_w,
            now_label,
            12.0,
            scale,
            FontRole::UiRegular,
            if failed {
                pal.btn_disabled_text
            } else {
                pal.btn_text
            },
        );

        // Cancel button
        let c_bg = if hover == Some(FocusBtn::Cancel) {
            pal.btn_hover
        } else {
            pal.btn_bg
        };
        surf.fill_rect(cancel_x, btn_y, cancel_w, btn_h, c_bg);
        let c_border = if focus == FocusBtn::Cancel {
            pal.accent
        } else {
            pal.btn_border
        };
        surf.stroke_rect(
            cancel_x,
            btn_y,
            cancel_w,
            btn_h,
            if focus == FocusBtn::Cancel {
                t_focus
            } else {
                t_border
            },
            c_border,
        );
        let ctw = text.measure_width(cancel_label, 12.0, scale, FontRole::UiRegular);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            cancel_x + (cancel_w - ctw) / 2,
            btn_y + (btn_h + na - nd) / 2,
            cancel_x + cancel_w,
            cancel_label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.btn_text,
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
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(_) => dirty = true,
                Event::ClientMessage(cm) => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        if outcome.is_none() {
                            outcome = Some(CountdownOutcome::Cancelled);
                        }
                        break;
                    }
                }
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
                }
                Event::ButtonRelease(b) if b.detail == 1 => {
                    let (px, py) = (b.event_x as i32, b.event_y as i32);
                    if hit(cancel_rect, px, py) {
                        if outcome.is_none() {
                            outcome = Some(CountdownOutcome::Cancelled);
                        }
                        break;
                    } else if !failed && hit(now_rect, px, py) {
                        finish_poweroff(&mut failed, &mut outcome);
                        dirty = true;
                    }
                }
                Event::KeyPress(kp) => {
                    if keys.is_keycode(kp.detail, shm_surface::XK_ESCAPE) {
                        if outcome.is_none() {
                            outcome = Some(CountdownOutcome::Cancelled);
                        }
                        break;
                    } else if keys.is_keycode(kp.detail, shm_surface::XK_TAB)
                        || keys.is_keycode(kp.detail, shm_surface::XK_LEFT)
                        || keys.is_keycode(kp.detail, shm_surface::XK_RIGHT)
                    {
                        if !failed {
                            focus = match focus {
                                FocusBtn::Cancel => FocusBtn::ShutDownNow,
                                FocusBtn::ShutDownNow => FocusBtn::Cancel,
                            };
                            dirty = true;
                        }
                    } else if keys.is_keycode(kp.detail, shm_surface::XK_RETURN)
                        || keys.is_keycode(kp.detail, 0xff8d) // KP_Enter
                    {
                        if !failed && focus == FocusBtn::ShutDownNow {
                            finish_poweroff(&mut failed, &mut outcome);
                            dirty = true;
                        } else {
                            if outcome.is_none() {
                                outcome = Some(CountdownOutcome::Cancelled);
                            }
                            break;
                        }
                    } else if keys.is_keycode(kp.detail, shm_surface::XK_SPACE) {
                        if !failed && focus == FocusBtn::ShutDownNow {
                            finish_poweroff(&mut failed, &mut outcome);
                            dirty = true;
                        } else {
                            if outcome.is_none() {
                                outcome = Some(CountdownOutcome::Cancelled);
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        }

        if matches!(
            outcome,
            Some(CountdownOutcome::PowerOff) | Some(CountdownOutcome::Cancelled)
        ) {
            break;
        }

        if !failed && Instant::now() >= next_tick {
            if left <= 1 {
                left = 0;
                finish_poweroff(&mut failed, &mut outcome);
                if matches!(outcome, Some(CountdownOutcome::PowerOff)) {
                    break;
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

        let wait_ms = if failed {
            250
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
