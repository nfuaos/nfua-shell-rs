//! Drop-in Rust Volume, Brightness & Media OSD (`nfua-osd-rs`) matching `nfua-osd`.

mod audio;
mod backlight;
mod bar;
mod daemon;
mod glyphs;
mod media;
mod nightlight;
mod radios;
mod render;
mod touchpad;
mod wire;

use nfua_common_rs::cli::{self, OK, REFUSED, USAGE};
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::paths;
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Map, Value};
use std::env;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const USAGE_LINE: &str = "usage: nfua-osd-rs volume up|down|mute|N | brightness N|up|down [--device ID] [--no-show] | kbd-brightness N|up|down [--device ID] [--no-show] | airplane key|toggle|on|off|status [--json] | media prev|play|next|stop|pause | touchpad toggle|on|off|status [--json] | --get-brightness [--json] [--ddc] | screen-off [--dry-run] | nightlight on|off|toggle|status [--json]|--daemon|--quit|--restore | text TEXT [--sub T] [--icon I] [--ms N] | --status | --get K | --set K=V | --keys [--json] | --daemon [--show LINE] | --quit | --restart";
const TEXT_USAGE: &str =
    "usage: nfua-osd-rs text TEXT [--sub TEXT] [--icon NAME|/path.png] [--ms N (200..60000)]";

/// Write to stdout without panicking (`SIGABRT`) when the caller closes the pipe early
/// (e.g. a UI timeout while `ddcutil` probes a non-DDC monitor).
macro_rules! safe_println {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

fn stopped_fields() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("visible".into(), json!(false));
    m.insert(
        "config_file".into(),
        json!(wire::config_file().to_string_lossy().into_owned()),
    );
    for (k, v) in theme::status_fields(ThemeTarget::Shell) {
        m.insert(k, v);
    }
    m
}

fn wire_request(line: &str) -> String {
    if line.starts_with("TEXT ") || line.starts_with("KEY ") {
        line.to_string()
    } else {
        format!("SHOW {line}")
    }
}

fn spawn_detached(args: &[&str]) -> io::Result<()> {
    let mut cmd = paths::self_command(wire::APP);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid()` is async-signal-safe and detaches the spawned daemon session.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    paths::spawn_reaped(&mut cmd)?;
    Ok(())
}

fn spawn_cmd_detached(argv: &[String]) -> io::Result<()> {
    if argv.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty command"));
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid()` is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    paths::spawn_reaped(&mut cmd)?;
    Ok(())
}

fn start_daemon_detached(first: Option<&str>) -> io::Result<()> {
    if let Some(f) = first {
        spawn_detached(&["--daemon", "--show", f])
    } else {
        spawn_detached(&["--daemon"])
    }
}

fn send_show(line: &str) -> i32 {
    let sock = wire::socket_path();
    let req = wire_request(line);
    match ipc::ask(&sock, &req, Duration::from_millis(2500)) {
        AskResult::Reply(r) => {
            if r == "OFF" {
                return REFUSED;
            }
            if r.starts_with("OK") {
                return OK;
            }
            eprintln!("{}: {r}", wire::APP);
            REFUSED
        }
        AskResult::NoReply => {
            eprintln!(
                "{} is running but did not answer within 2.5 seconds",
                wire::APP
            );
            REFUSED
        }
        AskResult::NoServer => {
            if ipc::lock_pid(wire::APP).is_some() {
                if let Some(r) = ipc::hand_over(
                    &sock,
                    &req,
                    Duration::from_secs(5),
                    Duration::from_millis(2500),
                ) {
                    return if r.starts_with("OK") { OK } else { REFUSED };
                }
            }
            match start_daemon_detached(Some(line)) {
                Ok(()) => OK,
                Err(e) => {
                    eprintln!("{}: cannot start the panel: {e}", wire::APP);
                    REFUSED
                }
            }
        }
    }
}

fn show_state(title: &str, slot: &str) -> i32 {
    if !wire::OsdSettings::load().enabled {
        return OK;
    }
    let payload = json!({
        "title": title,
        "sub": "",
        "icon": format!("slot:{slot}"),
        "ms": Value::Null,
    });
    send_show(&format!("TEXT {payload}"))
}

fn airplane_osd_title(on: bool) -> String {
    if i18n::current_locale() == "en" {
        if on {
            "Airplane mode on".into()
        } else {
            "Airplane mode off".into()
        }
    } else if on {
        let on_txt = i18n::tr("Airplane mode is on");
        if on_txt != "Airplane mode is on" {
            on_txt.to_string()
        } else {
            format!("{} ({})", i18n::tr("Airplane mode"), i18n::tr("On"))
        }
    } else {
        format!("{} ({})", i18n::tr("Airplane mode"), i18n::tr("Off"))
    }
}

fn touchpad_osd_title(on: bool) -> String {
    if i18n::current_locale() == "en" {
        if on {
            "Touchpad on".into()
        } else {
            "Touchpad off".into()
        }
    } else if on {
        let on_txt = i18n::tr("Touchpad enabled");
        if on_txt != "Touchpad enabled" {
            on_txt.to_string()
        } else {
            format!("{} ({})", i18n::tr("Touchpad"), i18n::tr("On"))
        }
    } else {
        format!("{} ({})", i18n::tr("Touchpad"), i18n::tr("Off"))
    }
}

fn guard_automation(what: &str) -> Option<i32> {
    if paths::in_automation() && !paths::in_test() {
        eprintln!(
            "{}: {what} refused from an automation session (status is read-only and allowed)",
            wire::APP
        );
        return Some(REFUSED);
    }
    None
}

/// Brightness writes reach real hardware (logind / sysfs / DDC/CI). An automation session may
/// write only when every path it could touch is a stand-in.
fn brightness_write_allowed() -> bool {
    let set = |k: &str| env::var(k).map(|v| !v.is_empty()).unwrap_or(false);
    set("NFUA_OSD_SYSFS") && set("NFUA_OSD_DDCUTIL") && set("NFUA_OSD_LOGIND_BUS")
}

fn cmd_volume(action: &str) -> i32 {
    if matches!(action, "up" | "down" | "mute") {
        let sock = wire::socket_path();
        if let AskResult::Reply(r) =
            ipc::ask(&sock, &format!("KEY {action}"), Duration::from_millis(2500))
        {
            if r.starts_with("OK") || r.starts_with("OFF") {
                return OK;
            }
        }
        let s = wire::OsdSettings::load();
        let Some((level, muted)) = audio::key(action, s.step) else {
            eprintln!(
                "{}: no audio output device (wpctl / pactl gave no default sink)",
                wire::APP
            );
            if s.enabled {
                let payload = json!({
                    "title": i18n::tr("No audio output device"),
                    "sub": "",
                    "icon": "audio-volume-muted",
                    "ms": Value::Null,
                });
                let _ = send_show(&format!("TEXT {payload}"));
            }
            return REFUSED;
        };
        if !s.enabled {
            return OK;
        }
        return send_show(&format!("volume {level} {}", if muted { 1 } else { 0 }));
    }

    if let Ok(n) = action.parse::<i32>() {
        if (0..=100).contains(&n) {
            let s = wire::OsdSettings::load();
            let (level, muted) = audio::set_level(n).unwrap_or((n, false));
            if !s.enabled {
                return OK;
            }
            return send_show(&format!("volume {level} {}", if muted { 1 } else { 0 }));
        }
    }

    eprintln!("{USAGE_LINE}");
    USAGE
}

fn cmd_brightness(args: &[String]) -> i32 {
    let mut value: Option<&str> = None;
    let mut dev_id: Option<&str> = None;
    let mut quiet = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--device" if i + 1 < args.len() => {
                dev_id = Some(&args[i + 1]);
                i += 2;
            }
            "--no-show" => {
                quiet = true;
                i += 1;
            }
            a if value.is_none() && !a.starts_with("--") => {
                value = Some(a);
                i += 1;
            }
            _ => {
                eprintln!("{USAGE_LINE}");
                return USAGE;
            }
        }
    }
    let Some(val) = value else {
        eprintln!("{USAGE_LINE}");
        return USAGE;
    };
    let is_step = matches!(val, "up" | "down");
    let mut target_n = 0i32;
    if !is_step {
        match val.parse::<i32>() {
            Ok(n) if (0..=100).contains(&n) => target_n = n,
            _ => {
                eprintln!(
                    "{}: brightness wants a number 0..100, up or down",
                    wire::APP
                );
                return USAGE;
            }
        }
    }

    let s = wire::OsdSettings::load();
    let pref = dev_id.unwrap_or(&s.brightness_device);
    let mut dev = if pref != "auto" {
        let found = backlight::find(pref);
        if found.is_none() && dev_id.is_some() {
            eprintln!("{}: no brightness device {}", wire::APP, pref);
            return REFUSED;
        }
        found
    } else {
        None
    };

    if dev.is_none() {
        let p = backlight::panels();
        dev = backlight::choose(&p, "auto").cloned();
    }

    let Some(dev) = dev else {
        if is_step {
            eprintln!(
                "{}: no laptop panel here (DDC/CI monitors: --device ddc:BUS)",
                wire::APP
            );
            return REFUSED;
        }
        if quiet || !s.enabled {
            return OK;
        }
        return send_show(&format!("brightness {target_n}"));
    };

    let mut step_raw: Option<i64> = None;
    if is_step {
        if dev.kind == "internal" {
            let mx = dev.max.unwrap_or(100);
            let (nr, np) = backlight::step_raw_and_percent(dev.raw, mx, s.brightness_step, val == "up");
            step_raw = Some(nr);
            target_n = np;
        } else {
            target_n = audio::next_level(dev.level, s.brightness_step, val == "up").clamp(0, 100);
        }
    }
    if dev.kind == "internal" {
        target_n = target_n.max(backlight::MIN_PERCENT);
    }
    let changed = step_raw.map_or(target_n != dev.level, |r| r != dev.raw);
    if changed || !is_step {
        if !brightness_write_allowed() {
            if let Some(rc) = guard_automation("brightness changes") {
                return rc;
            }
        }
        let (ok, detail) = match step_raw {
            Some(r) => backlight::set_raw_level(&dev, r),
            None => backlight::set_level(&dev, target_n),
        };
        if !ok {
            eprintln!("{}: {detail}", wire::APP);
            return REFUSED;
        }
    }
    if quiet || !s.enabled {
        return OK;
    }
    send_show(&format!("brightness {target_n}"))
}

fn cmd_kbd_brightness(args: &[String]) -> i32 {
    let mut value: Option<&str> = None;
    let mut dev_id: Option<&str> = None;
    let mut quiet = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--device" if i + 1 < args.len() => {
                dev_id = Some(&args[i + 1]);
                i += 2;
            }
            "--no-show" => {
                quiet = true;
                i += 1;
            }
            a if value.is_none() && !a.starts_with("--") => {
                value = Some(a);
                i += 1;
            }
            _ => {
                eprintln!("{USAGE_LINE}");
                return USAGE;
            }
        }
    }
    let Some(val) = value else {
        eprintln!("{USAGE_LINE}");
        return USAGE;
    };
    let kbds = backlight::kbd_backlights();
    let dev = match dev_id {
        Some(id) => kbds.into_iter().find(|k| k.id == id || k.name == id),
        None => kbds.into_iter().next(),
    };
    let Some(dev) = dev else {
        eprintln!("{}: no keyboard backlight (/sys/class/leds/*::kbd_backlight)", wire::APP);
        return REFUSED;
    };
    let mx = dev.max.unwrap_or(1).max(1);
    let (next_raw, next_pct) = match val {
        "up" => backlight::step_kbd_raw_and_percent(dev.raw, mx, true),
        "down" => backlight::step_kbd_raw_and_percent(dev.raw, mx, false),
        _ => match val.parse::<i32>() {
            Ok(n) if (0..=100).contains(&n) => {
                let raw = ((f64::from(n) * (mx as f64)) / 100.0).round() as i64;
                (raw.clamp(0, mx), backlight::to_percent(raw.clamp(0, mx), mx))
            }
            _ => {
                eprintln!("{}: kbd-brightness wants a number 0..100, up or down", wire::APP);
                return USAGE;
            }
        },
    };
    if next_raw != dev.raw || !matches!(val, "up" | "down") {
        let has_stub = env::var("NFUA_OSD_SYSFS").map(|v| !v.is_empty()).unwrap_or(false)
            && env::var("NFUA_OSD_LOGIND_BUS").map(|v| !v.is_empty()).unwrap_or(false);
        if !has_stub {
            if let Some(rc) = guard_automation("keyboard backlight changes") {
                return rc;
            }
        }
        let (ok, detail) = backlight::set_raw_level(&dev, next_raw);
        if !ok {
            eprintln!("{}: {detail}", wire::APP);
            return REFUSED;
        }
    }
    if quiet || !wire::OsdSettings::load().enabled {
        return OK;
    }
    let payload = json!({
        "title": format!("{} {next_pct}%", i18n::tr("Keyboard backlight")),
        "sub": "",
        "icon": "brightness",
        "ms": Value::Null,
    });
    send_show(&format!("TEXT {payload}"))
}

fn cmd_get_brightness(args: &[String]) -> i32 {
    if args.iter().any(|a| !matches!(a.as_str(), "--json" | "--ddc")) {
        eprintln!("{USAGE_LINE}");
        return USAGE;
    }
    let want_ddc = args.iter().any(|a| a == "--ddc");
    let want_json = args.iter().any(|a| a == "--json");
    let devs = backlight::devices(want_ddc);
    let pref = wire::OsdSettings::load().brightness_device;

    let dflt = if pref != "auto" && !devs.iter().any(|d| d.id == pref) {
        backlight::find(&pref)
    } else {
        None
    }
    .or_else(|| backlight::choose(&devs, &pref).cloned());

    if want_json {
        let data = json!({
            "devices": devs.iter().map(backlight::BrightnessDevice::to_public_json).collect::<Vec<_>>(),
            "default": dflt.as_ref().map(|d| d.id.as_str()),
            "level": dflt.as_ref().map(|d| d.level),
            "preferred": pref,
        });
        safe_println!("{data}");
    } else if devs.is_empty() {
        safe_println!("no brightness device");
    } else {
        for d in &devs {
            let mark = if dflt.as_ref().map(|x| x.id == d.id).unwrap_or(false) {
                "*"
            } else {
                " "
            };
            safe_println!("{mark}{}\t{}\t{}\t{}%", d.id, d.kind, d.dev_type, d.level);
        }
    }
    OK
}

fn split_shell_words(input: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    // `in_word` keeps an empty quoted argument (`''`) like a shell does.
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in input.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        match quote {
            Some(q) if ch == q => quote = None,
            // Backslash escapes only inside double quotes; single quotes are literal.
            Some('"') if ch == '\\' => escape = true,
            Some(_) => cur.push(ch),
            None => match ch {
                '\\' => {
                    escape = true;
                    in_word = true;
                }
                '\'' | '"' => {
                    quote = Some(ch);
                    in_word = true;
                }
                c if c.is_whitespace() => {
                    if in_word {
                        out.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                _ => {
                    cur.push(ch);
                    in_word = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err("unclosed quote".into());
    }
    if escape {
        return Err("trailing backslash".into());
    }
    if in_word {
        out.push(cur);
    }
    Ok(out)
}

/// Pause before DPMS off (lets the key-up event pass). `Duration::from_secs_f64` panics on
/// `inf` / huge / negative values, so bad input falls back to the default and is capped at 10 s.
fn screen_off_delay(raw: Option<&str>) -> Duration {
    let secs = raw
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.5)
        .clamp(0.0, 10.0);
    Duration::from_secs_f64(secs)
}

fn cmd_screen_off(args: &[String]) -> i32 {
    if args.iter().any(|a| a != "--dry-run") {
        eprintln!("{USAGE_LINE}");
        return USAGE;
    }
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let own = wire::OsdSettings::load().screen_off_command;
    let own_trimmed = own.trim();
    let argv: Vec<String> = if !own_trimmed.is_empty() {
        match split_shell_words(own_trimmed) {
            Ok(v) if !v.is_empty() => v,
            Ok(_) => vec!["xset".into(), "dpms".into(), "force".into(), "off".into()],
            Err(e) => {
                eprintln!("{}: screen_off_command: {e}", wire::APP);
                return REFUSED;
            }
        }
    } else {
        let xset = env::var("NFUA_OSD_XSET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "xset".into());
        vec![xset, "dpms".into(), "force".into(), "off".into()]
    };

    if dry_run {
        safe_println!("{}", argv.join(" "));
        return OK;
    }
    let has_xset_stub = env::var("NFUA_OSD_XSET")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if paths::in_automation() && !has_xset_stub {
        eprintln!(
            "{}: screen-off refused from an automation session (--dry-run shows the command)",
            wire::APP
        );
        return REFUSED;
    }
    if !own_trimmed.is_empty() {
        return match spawn_cmd_detached(&argv) {
            Ok(()) => OK,
            Err(e) => {
                eprintln!("{}: cannot start {}: {e}", wire::APP, argv[0]);
                REFUSED
            }
        };
    }

    let delay = screen_off_delay(env::var("NFUA_OSD_SCREEN_OFF_DELAY").ok().as_deref());
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
    match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) if o.status.success() => OK,
        Ok(o) => {
            eprintln!(
                "{}: {} failed: {}",
                wire::APP,
                argv[0],
                String::from_utf8_lossy(&o.stderr).trim()
            );
            REFUSED
        }
        Err(e) => {
            eprintln!("{}: {}: {e}", wire::APP, argv[0]);
            REFUSED
        }
    }
}

fn cmd_nightlight(args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    let valid_sub = matches!(
        sub,
        "on" | "off" | "toggle" | "status" | "--daemon" | "--quit" | "--restore"
    );
    let valid_rest = rest.is_empty() || (sub == "status" && rest.len() == 1 && rest[0] == "--json");
    if !valid_sub || !valid_rest {
        eprintln!("{USAGE_LINE}");
        return USAGE;
    }

    let disp = nightlight::display_id();
    let real_screen = disp.parse::<u32>().map(|n| n < 100).unwrap_or(true);
    if matches!(sub, "on" | "off" | "toggle" | "--daemon" | "--restore")
        && real_screen
        && paths::in_automation()
    {
        eprintln!(
            "{}: night light changes are refused from an automation session on a real screen (tests use :100 and up)",
            wire::APP
        );
        return REFUSED;
    }

    match sub {
        "--daemon" => nightlight::run_daemon(),
        "--quit" => {
            let stopped = matches!(
                nightlight::ask("QUIT", Duration::from_secs(5)),
                AskResult::Reply(_)
            );
            safe_println!(
                "{}: night light {}",
                wire::APP,
                if stopped {
                    "stopped, ramps restored"
                } else {
                    "not running"
                }
            );
            OK
        }
        "--restore" => match nightlight::restore_now() {
            Ok(msg) => {
                safe_println!("{}: night light: {msg}", wire::APP);
                OK
            }
            Err(e) => {
                eprintln!("{}: {e}", wire::APP);
                REFUSED
            }
        },
        "status" => {
            let s = wire::OsdSettings::load();
            let st: Value = match nightlight::ask("STATUS", Duration::from_secs(2)) {
                AskResult::Reply(r) => serde_json::from_str(&r).unwrap_or(Value::Null),
                _ => Value::Null,
            };
            let st = if st.is_object() {
                st
            } else {
                let (on, why, nxt) = nightlight::wanted(&s);
                json!({
                    "running": false,
                    "on": on,
                    "why": why,
                    "level": Value::Null,
                    "strength": s.nightlight_strength,
                    "schedule": s.nightlight_schedule,
                    "next_change": nxt,
                })
            };
            if rest.first().map(String::as_str) == Some("--json") {
                safe_println!("{st}");
            } else {
                let on = st.get("on").and_then(Value::as_bool).unwrap_or(false);
                let why = st.get("why").and_then(Value::as_str).unwrap_or("off");
                let nxt = st.get("next_change").and_then(Value::as_str);
                if let Some(n) = nxt {
                    safe_println!(
                        "night light {} ({why}), next change {n}",
                        if on { "on" } else { "off" }
                    );
                } else {
                    safe_println!("night light {} ({why})", if on { "on" } else { "off" });
                }
            }
            OK
        }
        "on" | "off" | "toggle" => {
            let s = wire::OsdSettings::load();
            let on = match sub {
                "toggle" => !nightlight::wanted(&s).0,
                "on" => true,
                _ => false,
            };
            if let Err(e) = nightlight::write_state(on, &s) {
                eprintln!("{}: night light: {e}", wire::APP);
                return REFUSED;
            }
            if !matches!(
                nightlight::ask("WAKE", Duration::from_secs(2)),
                AskResult::Reply(_)
            ) {
                if let Err(e) = spawn_detached(&["nightlight", "--daemon"]) {
                    eprintln!("{}: cannot start the night light: {e}", wire::APP);
                    return REFUSED;
                }
            }
            safe_println!("{}: night light {}", wire::APP, if on { "on" } else { "off" });
            OK
        }
        _ => USAGE,
    }
}

fn cmd_airplane(args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    let valid_sub = matches!(sub, "key" | "toggle" | "on" | "off" | "status");
    let valid_rest = rest.is_empty() || (sub == "status" && rest.len() == 1 && rest[0] == "--json");
    if !valid_sub || !valid_rest {
        eprintln!("{USAGE_LINE}");
        return USAGE;
    }

    let s = wire::OsdSettings::load();
    if sub == "status" {
        let st = radios::state();
        let key_does = if st.is_some() {
            radios::decide(&s.airplane_key)
        } else {
            "nothing"
        };
        let data = json!({
            "on": st,
            "radios": radios::radios().iter().map(radios::RadioInfo::to_json).collect::<Vec<_>>(),
            "kernel_handles_key": radios::kernel_handles(),
            "key_does": key_does,
            "airplane_key": s.airplane_key,
        });
        if rest.first().map(String::as_str) == Some("--json") {
            safe_println!("{data}");
        } else {
            let state_txt = match st {
                None => "unavailable (no radios)",
                Some(true) => "on",
                Some(false) => "off",
            };
            let key_txt = match key_does {
                "show" => "is handled by the kernel (shown only)",
                "toggle" => "toggles here",
                _ => "does nothing",
            };
            safe_println!("airplane mode {state_txt}; the key {key_txt}");
        }
        return OK;
    }

    let Some(before) = radios::state() else {
        eprintln!(
            "{}: no radios here (no Wi-Fi, Bluetooth or mobile broadband device): airplane mode changes nothing",
            wire::APP
        );
        return REFUSED;
    };

    let how = if sub == "key" {
        radios::decide(&s.airplane_key)
    } else {
        "toggle"
    };
    if how == "show" {
        let now = radios::settle(before);
        let word = if now { "on" } else { "off" };
        show_state(&airplane_osd_title(now), &format!("osd.airplane-{word}"));
        return OK;
    }

    if let Some(rc) = guard_automation("airplane mode") {
        return rc;
    }

    let want = match sub {
        "key" | "toggle" => !before,
        "on" => true,
        _ => false,
    };
    let now = radios::set_mode(want).unwrap_or(before);
    let word = if now { "on" } else { "off" };
    show_state(&airplane_osd_title(now), &format!("osd.airplane-{word}"));
    if now != want {
        eprintln!(
            "{}: airplane mode is still {word} (a radio refused: hardware switch?)",
            wire::APP
        );
        return REFUSED;
    }
    OK
}

fn cmd_touchpad(args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    let valid_sub = matches!(sub, "toggle" | "on" | "off" | "status");
    let valid_rest = rest.is_empty() || (sub == "status" && rest.len() == 1 && rest[0] == "--json");
    if !valid_sub || !valid_rest {
        eprintln!("{USAGE_LINE}");
        return USAGE;
    }

    let pads = match touchpad::touchpads() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}: {e}", wire::APP);
            return REFUSED;
        }
    };

    if sub == "status" {
        let all_on = if pads.is_empty() {
            None
        } else {
            Some(pads.iter().all(|p| p.enabled))
        };
        if rest.first().map(String::as_str) == Some("--json") {
            let data = json!({
                "touchpads": pads.iter().map(touchpad::TouchpadInfo::to_json).collect::<Vec<_>>(),
                "on": all_on,
            });
            safe_println!("{data}");
        } else if pads.is_empty() {
            safe_println!("no touchpad");
        } else {
            for d in &pads {
                safe_println!(
                    "{}\t{}\t{}",
                    d.id,
                    if d.enabled { "on" } else { "off" },
                    d.name
                );
            }
        }
        return OK;
    }

    if pads.is_empty() {
        eprintln!("{}: no touchpad", wire::APP);
        return REFUSED;
    }
    if let Some(rc) = guard_automation("touchpad on / off") {
        return rc;
    }

    let want = match sub {
        "toggle" => !pads.iter().all(|p| p.enabled),
        "on" => true,
        _ => false,
    };
    let (ok, detail, after) = match touchpad::set_enabled(want) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{}: touchpad: {e}", wire::APP);
            return REFUSED;
        }
    };
    let now = if after.is_empty() {
        want
    } else {
        after.iter().all(|p| p.enabled)
    };
    let word = if now { "on" } else { "off" };
    show_state(&touchpad_osd_title(now), &format!("osd.touchpad-{word}"));
    if !ok {
        eprintln!("{}: touchpad: {detail}", wire::APP);
        return REFUSED;
    }
    OK
}

fn cmd_media(args: &[String]) -> i32 {
    if args.len() != 1 {
        eprintln!("{USAGE_LINE}");
        return USAGE;
    }
    let method = match args[0].as_str() {
        "prev" => "Previous",
        "play" => "PlayPause",
        "next" => "Next",
        "stop" => "Stop",
        "pause" => "Pause",
        _ => {
            eprintln!("{USAGE_LINE}");
            return USAGE;
        }
    };
    if media::stub_dir().is_none() {
        if let Some(rc) = guard_automation("media keys") {
            return rc;
        }
    }
    let Some(player) = media::target() else {
        eprintln!("{}: no media player (MPRIS) on the session bus", wire::APP);
        return REFUSED;
    };
    if !media::command(&player.bus, method) {
        eprintln!("{}: {} refused {method}", wire::APP, player.name);
        return REFUSED;
    }
    let s = wire::OsdSettings::load();
    if !s.enabled || !s.show_media {
        return OK;
    }
    if method == "Stop" {
        let sub = format!("{} - {}", player.title, player.name)
            .trim_matches(|c| c == ' ' || c == '-')
            .to_string();
        let payload = json!({
            "title": i18n::tr("Stopped"),
            "sub": sub,
            "icon": "",
            "ms": Value::Null,
        });
        return send_show(&format!("TEXT {payload}"));
    }
    let (level, muted) = audio::read().unwrap_or((0, false));
    send_show(&format!("media {level} {}", if muted { 1 } else { 0 }))
}

fn cmd_text(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        safe_println!("{TEXT_USAGE}");
        return OK;
    }
    let mut title: Option<String> = None;
    let mut sub = String::new();
    let mut icon = String::new();
    let mut ms: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--sub" if i + 1 < args.len() => {
                sub = args[i + 1].clone();
                i += 2;
            }
            "--icon" if i + 1 < args.len() => {
                icon = args[i + 1].clone();
                i += 2;
            }
            "--ms" if i + 1 < args.len() => {
                match args[i + 1].parse::<u64>() {
                    Ok(v) if (200..=60000).contains(&v) => ms = Some(v),
                    _ => {
                        eprintln!("{}: --ms wants 200..60000", wire::APP);
                        return USAGE;
                    }
                }
                i += 2;
            }
            a if title.is_none() && !a.starts_with("--") => {
                title = Some(a.to_string());
                i += 1;
            }
            _ => {
                eprintln!("{TEXT_USAGE}");
                return USAGE;
            }
        }
    }
    let Some(title) = title.filter(|t| !t.trim().is_empty()) else {
        eprintln!("{TEXT_USAGE}");
        return USAGE;
    };
    if !wire::OsdSettings::load().enabled {
        return REFUSED;
    }
    let one_line = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let payload = json!({
        "title": one_line(&title),
        "sub": one_line(&sub),
        "icon": icon.trim(),
        "ms": ms,
    });
    send_show(&format!("TEXT {payload}"))
}

fn cmd_restart() -> i32 {
    if paths::in_automation() || paths::in_test() {
        eprintln!(
            "{}: --restart refused inside an automation or test session",
            wire::APP
        );
        return REFUSED;
    }
    let sock = wire::socket_path();
    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
    let stop_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < stop_deadline {
        if ipc::ask(&sock, ipc::PING, Duration::from_millis(200)) == AskResult::NoServer {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let argv = paths::self_exec_argv(wire::APP);
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--collect",
        &format!("--unit={}", wire::APP),
        "--property=Restart=on-failure",
        "--description=Volume / brightness indicator",
        "--",
    ]);
    cmd.args(&argv);
    cmd.arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let status = cmd.output();

    match status {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            eprintln!(
                "{}: restart failed: {}",
                wire::APP,
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return REFUSED;
        }
        Err(e) => {
            eprintln!("{}: restart failed: systemd-run: {e}", wire::APP);
            return REFUSED;
        }
    }

    let start_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < start_deadline {
        if ipc::ask(&sock, ipc::PING, Duration::from_millis(250)) == AskResult::Reply("PONG".into())
        {
            safe_println!("{}: restarted: systemd user unit {}", wire::APP, wire::APP);
            return OK;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("{}: restart failed: daemon did not answer PING", wire::APP);
    REFUSED
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    // `env::args()` panics on a non-UTF-8 argument; take them lossily so a bad byte gives a
    // usage error instead of an abort.
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        safe_println!("{USAGE_LINE}");
        std::process::exit(if args.is_empty() { USAGE } else { OK });
    }

    let keys = wire::key_table();
    let sock = wire::socket_path();
    let cfg = wire::config_file();

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    if let Some(rc) = cli::run_hooks(
        &args,
        wire::APP,
        &keys,
        Some(&sock),
        &cfg,
        true,
        stopped_fields,
        || ipc::lock_pid(wire::APP),
        &mut stdout,
        &mut stderr,
    ) {
        std::process::exit(rc);
    }

    let rc = match args[0].as_str() {
        "volume" if args.len() == 2 => cmd_volume(&args[1]),
        "brightness" if args.len() >= 2 => cmd_brightness(&args[1..]),
        "kbd-brightness" if args.len() >= 2 => cmd_kbd_brightness(&args[1..]),
        "--get-brightness" => cmd_get_brightness(&args[1..]),
        "airplane" => cmd_airplane(&args[1..]),
        "touchpad" => cmd_touchpad(&args[1..]),
        "media" => cmd_media(&args[1..]),
        "screen-off" => cmd_screen_off(&args[1..]),
        "nightlight" => cmd_nightlight(&args[1..]),
        "text" => cmd_text(&args[1..]),
        "--restart" => cmd_restart(),
        "--quit" => {
            let stopped = matches!(
                ipc::ask(&sock, "QUIT", Duration::from_secs(3)),
                AskResult::Reply(_)
            );
            safe_println!(
                "{}: {}",
                wire::APP,
                if stopped { "stopped" } else { "not running" }
            );
            OK
        }
        "--daemon" => {
            let first = if args.get(1).map(String::as_str) == Some("--show") && args.len() >= 3 {
                Some(args[2..].join(" "))
            } else if args.len() > 1 {
                eprintln!("{USAGE_LINE}");
                std::process::exit(USAGE);
            } else {
                None
            };
            if matches!(
                ipc::ask(&sock, ipc::PING, Duration::from_secs(1)),
                AskResult::Reply(_)
            ) {
                if let Some(ref f) = first {
                    let _ = ipc::ask(&sock, &wire_request(f), Duration::from_millis(2500));
                }
                OK
            } else {
                daemon::run(first.as_deref())
            }
        }
        _ => {
            eprintln!("{USAGE_LINE}");
            USAGE
        }
    };

    std::process::exit(rc);
}

/// Every test in this crate that changes the process environment holds this lock.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_shell_words_quotes_escapes_and_errors() {
        let v = |s: &str| split_shell_words(s).unwrap();
        assert_eq!(v("xset dpms force off"), ["xset", "dpms", "force", "off"]);
        assert_eq!(v("  a   'b c'  \"d e\" "), ["a", "b c", "d e"]);
        assert_eq!(v("cmd '' \"\""), ["cmd", "", ""]);
        assert_eq!(v(r"a\ b"), ["a b"]);
        assert_eq!(v(r#"'a\b' "c\"d""#), [r"a\b", "c\"d"]);
        assert_eq!(v("Їжак 'ґанок'"), ["Їжак", "ґанок"]);
        assert!(v("").is_empty());
        assert!(v(" \t\n ").is_empty());
        assert!(split_shell_words("a 'b").is_err());
        assert!(split_shell_words("a \"b").is_err());
        assert!(split_shell_words("a \\").is_err());
        // `;` and `$(...)` stay literal words: the command is exec'd, never given to a shell.
        assert_eq!(v("echo ; rm -rf $(x)"), ["echo", ";", "rm", "-rf", "$(x)"]);
    }

    #[test]
    fn test_screen_off_delay_never_panics() {
        assert_eq!(screen_off_delay(None), Duration::from_millis(500));
        assert_eq!(screen_off_delay(Some("0")), Duration::ZERO);
        assert_eq!(screen_off_delay(Some(" 1.5 ")), Duration::from_millis(1500));
        assert_eq!(screen_off_delay(Some("-3")), Duration::ZERO);
        assert_eq!(screen_off_delay(Some("1e30")), Duration::from_secs(10));
        for bad in ["inf", "-inf", "NaN", "", "abc"] {
            assert_eq!(screen_off_delay(Some(bad)), Duration::from_millis(500), "{bad}");
        }
    }

    #[test]
    fn test_wire_request_prefixes() {
        assert_eq!(wire_request("volume 40 0"), "SHOW volume 40 0");
        assert_eq!(wire_request("KEY up"), "KEY up");
        assert_eq!(wire_request("TEXT {}"), "TEXT {}");
    }

    #[test]
    fn test_osd_i18n_labels_en_and_uk() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = i18n::active_locale();

        i18n::set_active_locale("en").unwrap();
        assert_eq!(airplane_osd_title(true), "Airplane mode on");
        assert_eq!(airplane_osd_title(false), "Airplane mode off");
        assert_eq!(touchpad_osd_title(true), "Touchpad on");
        assert_eq!(touchpad_osd_title(false), "Touchpad off");
        assert_eq!(i18n::tr("No audio output device"), "No audio output device");
        assert_eq!(i18n::tr("Stopped"), "Stopped");

        i18n::set_active_locale("uk").unwrap();
        assert_eq!(airplane_osd_title(true), "Режим польоту увімкнено");
        assert_eq!(airplane_osd_title(false), "Режим польоту (Вимк.)");
        assert_eq!(touchpad_osd_title(true), "Сенсорну панель увімкнено");
        assert_eq!(touchpad_osd_title(false), "Сенсорна панель (Вимк.)");
        assert_eq!(
            i18n::tr("No audio output device"),
            "Немає пристрою виведення звуку"
        );
        assert_eq!(i18n::tr("Stopped"), "Зупинено");

        let _ = i18n::set_active_locale(&prev);
    }
}
