//! `nfua-potato`: Reversible Potato Mode toggler (CLI + Pure-Rust X11 GUI) for NFUA OS.

mod engine;
mod l10n;
mod ui;

use std::env;
use std::os::fd::AsRawFd;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use nfua_common_rs::display_hz::ppoll_ns;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::x11::{workarea, Rect};
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, PropMode,
    Visibility, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::engine::{
    build_app_rows, disengage, emergency_thaw_all, engage, load_config, load_state, read_mem_snap,
    recover, save_config, RowDisposition,
};
use crate::l10n::{t, tf};
use crate::ui::{render, HitAction, UiState, LOGICAL_H, LOGICAL_W, MIN_H, MIN_W};

fn print_help() {
    println!(
        "NFUA Potato Mode — ultra-minimal desktop strip & instant restore.\n\n\
         \x20   nfua-potato             open the Potato Mode GUI\n\
         \x20   nfua-potato --on        engage Potato Mode (black wallpaper, freeze background apps)\n\
         \x20   nfua-potato --off       restore normal desktop & unfreeze all apps\n\
         \x20   nfua-potato --toggle    toggle Potato Mode on/off\n\
         \x20   nfua-potato --thaw      thaw every process Potato froze and restore the desktop\n\
         \x20   nfua-potato --recover   undo a Potato Mode left over from before a reboot (session start)\n\
         \x20   nfua-potato --status    JSON status & live RAM telemetry\n\
         \x20   nfua-potato --dry-run   list what would be frozen without changing anything\n"
    );
}

fn print_status() {
    let cfg = load_config();
    let st = load_state();
    let mem = read_mem_snap();
    let rows = build_app_rows(&cfg, &st);
    let targets: Vec<_> = rows
        .iter()
        .filter(|r| r.disposition == RowDisposition::WillFreeze || r.disposition == RowDisposition::Frozen)
        .map(|r| json!({"app": r.app_key, "pids": r.pids.len(), "rss_mb": r.rss_mb, "gpu": r.uses_gpu, "frozen": r.frozen_count}))
        .collect();
    let out = json!({
        "active": st.active,
        "frozen_pids": st.frozen.len(),
        "closed_windows": st.closed_windows,
        "engaged_gamemode": st.engaged_gamemode,
        "ram_reclaim_note": st.ram_reclaim_note,
        "cache_reclaimed_mb": st.cache_reclaimed_mb,
        "mem": mem,
        "before_mem": st.before_mem,
        "config": cfg,
        "targets": targets,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
}

fn main() -> ExitCode {
    shm_surface::configure_glibc_allocator();
    nfua_common_rs::i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--status" || a == "--dry-run") {
        print_status();
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--on") {
        let cfg = load_config();
        let rep = engage(&cfg);
        println!("{}", rep.summary);
        return if rep.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if args.iter().any(|a| a == "--off") {
        let rep = disengage();
        println!("{}", rep.summary);
        return if rep.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if args.iter().any(|a| a == "--thaw") {
        let rep = emergency_thaw_all();
        println!("{}", rep.summary);
        return if rep.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if args.iter().any(|a| a == "--recover") {
        // Runs at every session start: never fail the starter.
        println!("{}", recover().summary);
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--toggle") {
        let rep = if load_state().active {
            disengage()
        } else {
            engage(&load_config())
        };
        println!("{}", rep.summary);
        return if rep.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }

    match run_gui() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nfua-potato: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_gui() -> Result<(), String> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);

    let init_w = (LOGICAL_W * scale).round().max(320.0) as u16;
    let init_h = (LOGICAL_H * scale).round().max(320.0) as u16;
    let min_w = (MIN_W * scale).round().max(280.0) as u32;
    let min_h = (MIN_H * scale).round().max(260.0) as u32;

    let fallback_wa = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let wa = workarea(&conn, root, fallback_wa);
    let win_x = wa.x + ((wa.width - init_w as i32) / 2).max(0);
    let win_y = wa.y + ((wa.height - init_h as i32) / 2).max(0);

    let win = conn.generate_id().map_err(|e| e.to_string())?;
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::VISIBILITY_CHANGE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW
                | EventMask::KEY_PRESS,
        );
    conn.create_window(
        depth,
        win,
        root,
        win_x as i16,
        win_y as i16,
        init_w,
        init_h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &aux,
    )
    .map_err(|e| e.to_string())?;

    // Set window title, WM_CLASS, WM_DELETE_WINDOW, WM_NORMAL_HINTS
    let a_utf8 = conn.intern_atom(false, b"UTF8_STRING").map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.atom;
    let a_net_name = conn.intern_atom(false, b"_NET_WM_NAME").map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.atom;
    let a_proto = conn.intern_atom(false, b"WM_PROTOCOLS").map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.atom;
    let a_del = conn.intern_atom(false, b"WM_DELETE_WINDOW").map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.atom;
    let title = format!("NFUA {}", t("Potato Mode"));
    let _ = conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_NAME, AtomEnum::STRING, b"NFUA Potato Mode");
    let _ = conn.change_property8(PropMode::REPLACE, win, a_net_name, a_utf8, title.as_bytes());
    let _ = conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_CLASS, AtomEnum::STRING, b"nfua-potato\0nfua-potato\0");
    let _ = conn.change_property32(PropMode::REPLACE, win, a_proto, AtomEnum::ATOM, &[a_del]);
    // WM_NORMAL_HINTS: PMinSize (1 << 4 = 16)
    let mut hints = [0u32; 18];
    hints[0] = 16;
    hints[5] = min_w;
    hints[6] = min_h;
    let _ = conn.change_property32(PropMode::REPLACE, win, AtomEnum::WM_NORMAL_HINTS, AtomEnum::WM_SIZE_HINTS, &hints);

    let gc = conn.generate_id().map_err(|e| e.to_string())?;
    conn.create_gc(gc, win, &CreateGCAux::new()).map_err(|e| e.to_string())?;

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, u32::from(init_w), u32::from(init_h));
    let mut te = TextEngine::new(None).ok_or("failed to initialize TextEngine")?;
    te.set_mode(TextMode::HardPixel);

    let keys = PhysicalKeys::from_connection(&conn);
    // A Potato Mode left over from before a reboot must not show as engaged.
    let _ = recover();
    let cfg = load_config();
    let state = load_state();
    let mem = read_mem_snap();
    let rows = build_app_rows(&cfg, &state);
    let mut ui = UiState::new(cfg, state, mem, rows);

    render(&mut surf, &mut te, &mut ui, scale);
    conn.map_window(win).map_err(|e| e.to_string())?;
    let _ = surf.present(&conn, win, gc, depth);
    conn.flush().map_err(|e| e.to_string())?;

    let x_fd = conn.stream().as_raw_fd();
    let mut visible = true;
    let mut dirty = false;
    let mut last_refresh = Instant::now();
    let wheel_step = (48.0 * scale).round().max(24.0) as i32;

    let refresh_data = |ui: &mut UiState| {
        ui.state = load_state();
        ui.mem = read_mem_snap();
        ui.rows = build_app_rows(&ui.cfg, &ui.state);
    };

    loop {
        if dirty {
            render(&mut surf, &mut te, &mut ui, scale);
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
            dirty = false;
        }

        let mut fds = [libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        let timeout = if visible {
            let elapsed = last_refresh.elapsed();
            let period = Duration::from_secs(2);
            Some(period.saturating_sub(elapsed))
        } else {
            None
        };
        let queued = conn.poll_for_event().map_err(|e| e.to_string())?;
        if queued.is_none() {
            let _ = ppoll_ns(&mut fds, timeout);
        }

        let mut next = queued;
        let mut quit = false;
        loop {
            let ev = match next.take() {
                Some(e) => e,
                None => match conn.poll_for_event() {
                    Ok(Some(e)) => e,
                    Ok(None) => break,
                    Err(_) => {
                        quit = true;
                        break;
                    }
                },
            };
            match ev {
                Event::Expose(e) if e.count == 0 => dirty = true,
                Event::VisibilityNotify(v) => {
                    let now_visible = v.state != Visibility::FULLY_OBSCURED;
                    if now_visible && !visible {
                        refresh_data(&mut ui);
                        last_refresh = Instant::now();
                        dirty = true;
                    }
                    visible = now_visible;
                }
                // Minimized (nfua-wm unmaps iconic windows): stop the /proc scan entirely.
                Event::UnmapNotify(u) if u.window == win => visible = false,
                Event::MapNotify(m) if m.window == win => {
                    if !visible {
                        refresh_data(&mut ui);
                        last_refresh = Instant::now();
                    }
                    visible = true;
                    dirty = true;
                }
                Event::ConfigureNotify(c) => {
                    let nw = u32::from(c.width);
                    let nh = u32::from(c.height);
                    if nw > 0 && nh > 0 && (nw != surf.width() || nh != surf.height()) {
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) => {
                    let mx = i32::from(m.event_x);
                    let my = i32::from(m.event_y);
                    if let Some(grab) = ui.bar_drag_grab {
                        if let Some(sb) = ui.vbar {
                            let s = sb.drag_scroll(my, grab);
                            if s != ui.scroll {
                                ui.scroll = s;
                                dirty = true;
                            }
                        }
                    } else {
                        let new_hov = ui.hit_at(mx, my);
                        let new_bar = ui.vbar.is_some_and(|sb| sb.hit_track(mx, my));
                        if new_hov != ui.hover || new_bar != ui.hover_bar {
                            ui.hover = new_hov;
                            ui.hover_bar = new_bar;
                            dirty = true;
                        }
                    }
                }
                Event::LeaveNotify(_) => {
                    if ui.bar_drag_grab.is_none() && (ui.hover.is_some() || ui.hover_bar) {
                        ui.hover = None;
                        ui.hover_bar = false;
                        dirty = true;
                    }
                }
                Event::ButtonPress(b) => {
                    let mx = i32::from(b.event_x);
                    let my = i32::from(b.event_y);
                    match b.detail {
                        1 => {
                            if let Some((grab, jumped)) = ui.vbar.and_then(|sb| sb.on_press(mx, my)) {
                                ui.bar_drag_grab = Some(grab);
                                if let Some(s) = jumped {
                                    ui.scroll = s;
                                }
                                dirty = true;
                            } else if let Some(act) = ui.hit_at(mx, my) {
                                handle_action(act, &mut ui);
                                last_refresh = Instant::now();
                                dirty = true;
                            }
                        }
                        4 if ui.in_list(mx, my) => {
                            dirty |= ui.scroll_by(-wheel_step);
                        }
                        5 if ui.in_list(mx, my) => {
                            dirty |= ui.scroll_by(wheel_step);
                        }
                        _ => {}
                    }
                }
                Event::ButtonRelease(b) if b.detail == 1 => {
                    if ui.bar_drag_grab.take().is_some() {
                        dirty = true;
                    }
                }
                Event::KeyPress(k) => {
                    let sym = keys.group0_keysym(k.detail);
                    let ctrl = (u16::from(k.state) & 4) != 0;
                    match sym {
                        shm_surface::XK_ESCAPE => quit = true,
                        0x71 | 0x77 if ctrl => quit = true,
                        shm_surface::XK_UP => dirty |= ui.scroll_by(-wheel_step),
                        shm_surface::XK_DOWN => dirty |= ui.scroll_by(wheel_step),
                        0xff55 => dirty |= ui.scroll_by(-(ui.list_rect.3 / 2).max(wheel_step)),
                        0xff56 => dirty |= ui.scroll_by((ui.list_rect.3 / 2).max(wheel_step)),
                        shm_surface::XK_HOME => dirty |= ui.scroll_by(-ui.max_scroll),
                        shm_surface::XK_END => dirty |= ui.scroll_by(ui.max_scroll),
                        _ => {}
                    }
                }
                Event::ClientMessage(c) if c.data.as_data32()[0] == a_del => quit = true,
                Event::DestroyNotify(_) => quit = true,
                _ => {}
            }
        }
        if quit {
            break;
        }
        if visible && last_refresh.elapsed() >= Duration::from_secs(2) && ui.bar_drag_grab.is_none() {
            refresh_data(&mut ui);
            last_refresh = Instant::now();
            dirty = true;
        }
    }

    surf.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    Ok(())
}

fn handle_action(act: HitAction, ui: &mut UiState) {
    ui.banner_err = false;
    match act {
        HitAction::TogglePotato => {
            let rep = if ui.state.active {
                disengage()
            } else {
                engage(&ui.cfg)
            };
            ui.banner = rep.summary;
            ui.banner_err = !rep.ok;
            ui.state = load_state();
            ui.mem = read_mem_snap();
            ui.rows = build_app_rows(&ui.cfg, &ui.state);
        }
        HitAction::ThawAll => {
            let rep = emergency_thaw_all();
            ui.banner = rep.summary;
            ui.banner_err = !rep.ok;
            ui.state = load_state();
            ui.mem = read_mem_snap();
            ui.rows = build_app_rows(&ui.cfg, &ui.state);
        }
        HitAction::Refresh => {
            ui.state = load_state();
            ui.mem = read_mem_snap();
            ui.rows = build_app_rows(&ui.cfg, &ui.state);
            ui.banner = t("Data refreshed").into();
        }
        HitAction::OptWallpaper => {
            ui.cfg.wallpaper_black = !ui.cfg.wallpaper_black;
            let _ = save_config(&ui.cfg);
        }
        HitAction::OptFreeze => {
            ui.cfg.freeze_bg_apps = !ui.cfg.freeze_bg_apps;
            let _ = save_config(&ui.cfg);
        }
        HitAction::OptCleanRam => {
            ui.cfg.clean_ram = !ui.cfg.clean_ram;
            let _ = save_config(&ui.cfg);
        }
        HitAction::OptGameMode => {
            ui.cfg.game_mode = !ui.cfg.game_mode;
            let _ = save_config(&ui.cfg);
        }
        HitAction::OptCloseWindows => {
            ui.cfg.close_bg_windows = !ui.cfg.close_bg_windows;
            let _ = save_config(&ui.cfg);
        }
        HitAction::ToggleExclude(idx) => {
            if let Some(row) = ui.rows.get(idx) {
                if row.disposition != RowDisposition::Protected {
                    let key = row.app_key.clone();
                    if !ui.cfg.excluded.remove(&key) {
                        ui.cfg.excluded.insert(key.clone());
                        ui.banner = tf("Kept running: {key}", &[("key", &key)]);
                    } else {
                        ui.banner = tf("Will freeze: {key}", &[("key", &key)]);
                    }
                    let _ = save_config(&ui.cfg);
                    ui.rows = build_app_rows(&ui.cfg, &ui.state);
                }
            }
        }
    }
}
