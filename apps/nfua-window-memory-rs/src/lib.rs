//! NFUA Window Memory (`nfua-window-memory-rs`) — 1:1 Rust drop-in for `nfua-window-memory`.
//!
//! Remembers where hotkey-launched windows were placed and restores them on launch (X11 / xfwm4).
//! Pure-Rust event-driven X11 (`x11rb` + `poll` + `pidfd_open`) with zero helper subprocesses,
//! zero idle wakeups, fractional HiDPI scale support, and multi-monitor taskbar clamping.

mod geom;
mod regex;
mod state;
mod x11;

use std::env;
use std::io::Write;
use std::process::ExitCode;

use serde_json::{json, Map, Value};

use crate::state::{Frame, Spot, StatePaths, PROG};
use crate::x11::{TrackOpts, WindowSelector};

const USAGE: &str = "\
Remember where hotkey-launched windows were and put them back (Xfce/xfwm4).

  nfua-window-memory mpv-geometry NAME     print \"WxH+X+Y\" for mpv --geometry (empty if nothing saved)
  nfua-window-memory browser-args NAME     print --window-position/--window-size (logical px at the
                                           desktop's scale); `chrome-args` = the same
  nfua-window-memory track NAME (--pid PID | --class REGEX) [--restore] [--timeout S] [--fork]
        wait for the window, optionally move it to the saved spot, then save its spot each time it
        is moved or resized, until it closes. --class only takes windows that appear after the start
        (REGEX on the WM_CLASS instance, case ignored). With --class --restore the new window is
        caught before it is mapped and moved while still invisible. --fork returns once listening.
  nfua-window-memory --migrate             move spots out of the legacy folder and print what was done
  nfua-window-memory --status              print JSON status (paths, spot count, scale, screen)
  nfua-window-memory --list [--json]       list all saved spots
  nfua-window-memory --save NAME (X Y W H [LEFT TOP] | --win ID | --pid PID | --class REGEX)
  nfua-window-memory --restore NAME (--win ID | --pid PID | --class REGEX)
  nfua-window-memory --forget NAME         remove a saved spot

The old command name `window-memory` is a compatibility alias for this same program.
State: $XDG_STATE_HOME/nfua/window-memory/spots/NAME = \"frame_x frame_y client_w client_h [left top]\"
";

/// Write to stdout ignoring errors. `println!` panics when stdout is closed or a pipe reader quit
/// early (`nfua-window-memory --list | head -1`, Rust ignores SIGPIPE), which with `panic = "abort"`
/// would kill the process with a core attempt instead of a clean exit.
fn out(text: &str) {
    let mut lock = std::io::stdout().lock();
    let _ = lock.write_all(text.as_bytes());
    let _ = lock.flush();
}

macro_rules! outln {
    ($($arg:tt)*) => { out(&format!("{}\n", format_args!($($arg)*))) };
}

fn validate_name(sp: &StatePaths, name: &str) -> Result<(), i32> {
    if sp.spot_path(name).is_none() {
        eprintln!("{}", sp.bad_name_message());
        return Err(2);
    }
    Ok(())
}

fn parse_window_id(raw: &str) -> Option<u32> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        raw.parse::<u32>().ok()
    }
}

fn parse_selector(args: &[String]) -> Option<WindowSelector> {
    if args.len() != 2 {
        return None;
    }
    match args[0].as_str() {
        "--win" | "--window" => parse_window_id(&args[1]).map(WindowSelector::Win),
        "--pid" => args[1].parse::<u32>().ok().map(WindowSelector::Pid),
        "--class" => Some(WindowSelector::Class(args[1].clone())),
        _ => None,
    }
}

fn cmd_status(sp: &StatePaths) -> i32 {
    let spots = state::list_spots(sp);
    let scale = geom::desktop_scale();
    let screen = geom::screen_size();
    let bar = geom::bar_geometry();
    let display = env::var("DISPLAY").ok().filter(|s| !s.is_empty());

    let status = json!({
        "app": PROG,
        "version": env!("CARGO_PKG_VERSION"),
        "state_dir": sp.app_dir.to_string_lossy(),
        "spots_dir": sp.spots_dir.to_string_lossy(),
        "log_file": sp.log_file.to_string_lossy(),
        "spots_count": spots.len(),
        "scale": scale,
        "screen": screen.map(|(w, h)| json!([w, h])),
        "display": display,
        "taskbar_workarea": bar.and_then(|b| b.workarea).map(|r| json!([r.x, r.y, r.w, r.h])),
    });
    outln!("{}", serde_json::to_string_pretty(&status).unwrap_or_default());
    0
}

fn cmd_list(sp: &StatePaths, as_json: bool) -> i32 {
    let spots = state::list_spots(sp);
    if as_json {
        let mut map = Map::new();
        for (name, s, f) in spots {
            map.insert(
                name,
                json!({
                    "x": s.x,
                    "y": s.y,
                    "w": s.w,
                    "h": s.h,
                    "frame": f.map(|fr| json!([fr.left, fr.top])),
                }),
            );
        }
        outln!(
            "{}",
            serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default()
        );
    } else {
        for (name, s, f) in spots {
            match f {
                Some(fr) => outln!("{name} {} {} {} {} {} {}", s.x, s.y, s.w, s.h, fr.left, fr.top),
                None => outln!("{name} {} {} {} {}", s.x, s.y, s.w, s.h),
            }
        }
    }
    0
}

fn cmd_save(sp: &StatePaths, rest: &[String]) -> i32 {
    if rest.is_empty() {
        eprint!("{USAGE}");
        return 2;
    }
    let name = &rest[0];
    if let Err(rc) = validate_name(sp, name) {
        return rc;
    }
    state::migrate(sp);
    let tail = &rest[1..];
    if let Some(sel) = parse_selector(tail) {
        return x11::save_live_window(sp, name, &sel);
    }
    if tail.len() == 4 || tail.len() == 6 {
        let parsed: Option<Vec<i32>> = tail.iter().map(|s| s.parse::<i32>().ok()).collect();
        if let Some(nums) = parsed {
            let spot = Spot {
                x: nums[0],
                y: nums[1],
                w: nums[2],
                h: nums[3],
            };
            if spot.w < 100 || spot.h < 100 {
                eprintln!("{PROG}: width and height must be at least 100");
                return 2;
            }
            if !spot.in_range() {
                eprintln!(
                    "{PROG}: X Y must be within ±{lim} and W H at most {lim}",
                    lim = state::COORD_LIMIT
                );
                return 2;
            }
            let frame = if nums.len() == 6 {
                Some(Frame {
                    left: nums[4],
                    top: nums[5],
                })
            } else {
                None
            };
            if frame.is_some_and(|f| !f.in_range()) {
                eprintln!(
                    "{PROG}: LEFT TOP must be between 0 and {}",
                    state::FRAME_LIMIT
                );
                return 2;
            }
            return match state::save_spot(sp, name, spot, frame) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("{PROG}: failed to save spot: {e}");
                    1
                }
            };
        }
    }
    eprint!("{USAGE}");
    2
}

fn cmd_restore(sp: &StatePaths, rest: &[String]) -> i32 {
    if rest.len() < 3 {
        eprint!("{USAGE}");
        return 2;
    }
    let name = &rest[0];
    if let Err(rc) = validate_name(sp, name) {
        return rc;
    }
    state::migrate(sp);
    let Some(sel) = parse_selector(&rest[1..]) else {
        eprint!("{USAGE}");
        return 2;
    };
    x11::restore_live_window(sp, name, &sel)
}

fn run_cli(argv: &[String], sp: &StatePaths) -> i32 {
    if argv.is_empty() {
        eprint!("{USAGE}");
        return 2;
    }

    match argv[0].as_str() {
        "-h" | "--help" => {
            out(USAGE);
            return 0;
        }
        "--migrate" => {
            outln!("{}", state::migrate(sp));
            return 0;
        }
        "--status" => return cmd_status(sp),
        "--list" => {
            let as_json = argv.get(1).map(String::as_str) == Some("--json");
            return cmd_list(sp, as_json);
        }
        "--save" | "save" => return cmd_save(sp, &argv[1..]),
        "--restore" | "restore" => return cmd_restore(sp, &argv[1..]),
        "--forget" | "--delete" => {
            let Some(name) = argv.get(1) else {
                eprint!("{USAGE}");
                return 2;
            };
            if let Err(rc) = validate_name(sp, name) {
                return rc;
            }
            state::migrate(sp);
            return match state::delete_spot(sp, name) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("{PROG}: failed to remove spot: {e}");
                    1
                }
            };
        }
        _ => {}
    }

    let core_cmds = ["mpv-geometry", "browser-args", "chrome-args", "track"];
    if argv.len() >= 2 && core_cmds.contains(&argv[0].as_str()) {
        if let Err(rc) = validate_name(sp, &argv[1]) {
            return rc;
        }
    }
    if core_cmds.contains(&argv[0].as_str()) {
        state::migrate(sp);
    }

    match argv[0].as_str() {
        "mpv-geometry" if argv.len() >= 2 => {
            if let Some(g) = geom::load_spot(sp, &argv[1]) {
                outln!("{}x{}+{}+{}", g.w, g.h, g.x, g.y);
            }
            0
        }
        "browser-args" | "chrome-args" if argv.len() >= 2 => {
            if let Some(g) = geom::load_spot(sp, &argv[1]) {
                let (lx, ly, lw, lh) = geom::browser_rect(g, geom::desktop_scale());
                outln!("--window-position={lx},{ly}");
                outln!("--window-size={lw},{lh}");
            }
            0
        }
        "track" if argv.len() >= 3 => {
            let name = argv[1].clone();
            let rest = &argv[2..];
            let mut pid: Option<u32> = None;
            let mut class_regex: Option<String> = None;
            let mut restore = false;
            let mut timeout_secs: f64 = 30.0;
            let mut fork = false;

            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--pid" => {
                        let Some(val) = rest.get(i + 1).and_then(|s| s.parse::<u32>().ok()) else {
                            eprint!("{USAGE}");
                            return 2;
                        };
                        pid = Some(val);
                        i += 2;
                    }
                    "--class" => {
                        let Some(val) = rest.get(i + 1) else {
                            eprint!("{USAGE}");
                            return 2;
                        };
                        class_regex = Some(val.clone());
                        i += 2;
                    }
                    "--timeout" => {
                        let Some(val) = rest
                            .get(i + 1)
                            .and_then(|s| s.parse::<f64>().ok())
                            .filter(|v| v.is_finite())
                        else {
                            eprint!("{USAGE}");
                            return 2;
                        };
                        timeout_secs = val;
                        i += 2;
                    }
                    "--restore" => {
                        restore = true;
                        i += 1;
                    }
                    "--fork" => {
                        fork = true;
                        i += 1;
                    }
                    _ => break,
                }
            }

            if pid.is_none() && class_regex.is_none() {
                eprint!("{USAGE}");
                return 2;
            }
            x11::track(
                sp,
                TrackOpts {
                    name,
                    pid,
                    class_regex,
                    restore,
                    timeout_secs,
                    fork,
                },
            )
        }
        _ => {
            eprint!("{USAGE}");
            2
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    let args: Vec<String> = env::args().skip(1).collect();
    let sp = StatePaths::from_env();
    let code = run_cli(&args, &sp);
    ExitCode::from(code as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static CLI_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_sp(tag: &str) -> (std::path::PathBuf, StatePaths) {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-wm-cli-{}-{}-{}",
            tag,
            std::process::id(),
            CLI_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sp = StatePaths::from_state_home(dir.join("state"));
        (dir, sp)
    }

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn test_cli_validation_save_list_forget() {
        let (dir, sp) = temp_sp("crud");
        assert_eq!(run_cli(&sv(&[]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--help"]), &sp), 0);
        assert_eq!(run_cli(&sv(&["mpv-geometry", "../evil"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["track", "../evil", "--pid", "1"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "demo", "100", "200", "800", "600", "2", "60"]), &sp), 0);

        let spots = state::list_spots(&sp);
        assert_eq!(spots.len(), 1);
        assert_eq!(spots[0].0, "demo");
        assert_eq!(spots[0].1, Spot { x: 100, y: 200, w: 800, h: 600 });
        assert_eq!(spots[0].2, Some(Frame { left: 2, top: 60 }));

        assert_eq!(run_cli(&sv(&["--list"]), &sp), 0);
        assert_eq!(run_cli(&sv(&["--list", "--json"]), &sp), 0);
        assert_eq!(run_cli(&sv(&["--forget", "demo"]), &sp), 0);
        assert!(state::list_spots(&sp).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_usage_contains_compat_alias() {
        assert!(USAGE.contains("nfua-window-memory track NAME"));
        assert!(USAGE.contains("`window-memory`"));
    }

    #[test]
    fn test_parse_window_id_dec_and_hex() {
        assert_eq!(parse_window_id("12345"), Some(12345));
        assert_eq!(parse_window_id("0x1a00003"), Some(0x1a00003));
        assert_eq!(parse_window_id("0XFF"), Some(255));
        assert_eq!(parse_window_id("bad"), None);
    }

    #[test]
    fn test_cli_rejects_out_of_range_and_malformed_input() {
        let (dir, sp) = temp_sp("chaos");
        // Out-of-range coordinates / frames are refused instead of written.
        assert_eq!(run_cli(&sv(&["--save", "big", "2147483647", "0", "800", "600"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "big", "0", "0", "99999999", "600"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "big", "0", "0", "800", "600", "-1", "60"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "big", "0", "0", "800", "600", "2", "99999"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "big", "0", "0", "99", "600"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "big", "0", "0", "x", "600"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "big", "1", "2", "3"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "big", "1", "2", "300", "400", "5"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save"]), &sp), 2);
        assert!(state::list_spots(&sp).is_empty());
        // Negative positions on a left/top monitor are fine.
        assert_eq!(run_cli(&sv(&["--save", "left", "-1920", "-40", "800", "600", "2", "60"]), &sp), 0);

        // Bad names everywhere.
        for name in ["", ".", "..", "a/b", "/etc/passwd"] {
            assert_eq!(run_cli(&sv(&["--save", name, "0", "0", "800", "600"]), &sp), 2);
            assert_eq!(run_cli(&sv(&["--forget", name]), &sp), 2);
            assert_eq!(run_cli(&sv(&["browser-args", name]), &sp), 2);
            assert_eq!(run_cli(&sv(&["--restore", name, "--win", "1"]), &sp), 2);
        }
        // Malformed selectors / track options are usage errors, never panics or X connections.
        assert_eq!(run_cli(&sv(&["--restore", "left", "--win", "zz"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--restore", "left", "--bogus", "1"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["--save", "left", "--pid", "-1"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["track", "left", "--pid"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["track", "left", "--pid", "abc"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["track", "left", "--class"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["track", "left", "--timeout", "nan", "--pid", "1"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["track", "left", "--timeout", "inf", "--pid", "1"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["track", "left", "--restore"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["track", "left", "--class", "(", "--restore"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["unknown-cmd"]), &sp), 2);
        assert_eq!(run_cli(&sv(&["mpv-geometry"]), &sp), 2);
        // Missing spot prints nothing and succeeds (launcher contract).
        assert_eq!(run_cli(&sv(&["mpv-geometry", "missing"]), &sp), 0);
        assert_eq!(parse_window_id("0x"), None);
        assert_eq!(parse_window_id("0x1ffffffff"), None);
        assert_eq!(parse_window_id("-1"), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
