//! `nfua-welcome-rs` — Native Rust 1:1 drop-in rewrite of NFUA OS Welcome (First Sign-In Setup).

mod draw;
mod extras;
mod finish;
mod gpu;
mod keyboard;
mod marker;
mod network;
mod restore;
mod safety;
mod starter;
mod studio;
mod ui;

use finish::Choice;
use keyboard::KeyboardChoice;
use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::ipc;
use nfua_common_rs::paths;
use safety::{APP, CFG_APP, VERSION};
use serde_json::{json, Value};
use starter::BrowserChoice;
use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use studio::LookChoice;
use ui::UiOptions;

const HELP_TEXT: &str = "\
Welcome (NFUA OS): the first sign-in setup (keyboard, look, optional components).

    nfua-welcome                       open Welcome (also when it was done before)
    nfua-welcome --standalone          open Welcome in a standalone resizable window
    nfua-welcome --first-sign-in       what the autostart entry runs: exits at once when this user
                                       was welcomed already (the marker) or in the live USB session
                                       (boot=casper), else opens Welcome
    nfua-welcome --reset               forget that this user was welcomed (shows at the next sign-in)
    nfua-welcome --plan [CHOICE]       what Finish would do (JSON, nothing changed); CHOICE:
        --layouts us,ua [--variants ,] [--switch keep|none|grp:...] [--system-keyboard]
        --mode light|dark  --accent '#rrggbb'  --accent-surfaces yes|no
        --ui-style classic|modern  --style classic|modern
        --folder-icons classic|esports  --corner-radius 0|4|8|12
        --live-wallpaper off|aurora-silk|starfield
        --extras ID[,ID...]  --apps ID[,ID...]  --browser ID [--default-browser] [--pin-browser]
    nfua-welcome --finish [CHOICE] --yes   do it without the window (refused from an automation session)
    nfua-welcome --list --json         what the steps would show now
    nfua-welcome --status | --quit | --version

Changes are refused from an automation session: the window then opens as a
preview, and --plan shows what would happen.";

fn fail(msg: &str, rc: i32) -> i32 {
    eprintln!("{APP}: {msg}");
    rc
}

fn dump(v: &Value) {
    if let Ok(s) = serde_json::to_string_pretty(v) {
        println!("{s}");
    }
}

fn opt<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    if let Some(pos) = args.iter().position(|a| a == name) {
        let Some(val) = args.get(pos + 1) else {
            return Err(format!("{name} needs a value"));
        };
        return Ok(Some(val.as_str()));
    }
    Ok(None)
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn choice_from(args: &[String]) -> Result<Choice, String> {
    let mut c = Choice::default();
    if let Some(lays_raw) = opt(args, "--layouts")? {
        let layouts: Vec<String> = lays_raw.split(',').map(str::to_string).collect();
        let variants: Vec<String> = opt(args, "--variants")?
            .unwrap_or("")
            .split(',')
            .map(str::to_string)
            .collect();
        let switch = opt(args, "--switch")?.unwrap_or("keep").to_string();
        let system = has_flag(args, "--system-keyboard");
        c.keyboard = Some(KeyboardChoice {
            layouts,
            variants,
            switch,
            system,
        });
    }

    let mut look = LookChoice::default();
    let mut has_look = false;
    if let Some(p) = opt(args, "--preset")? {
        look.preset = p.to_string();
        has_look = true;
    }
    if let Some(m) = opt(args, "--mode")? {
        look.mode = Some(m.to_string());
        has_look = true;
    }
    if let Some(a) = opt(args, "--accent")? {
        look.accent = Some(a.to_string());
        has_look = true;
    }
    if let Some(v) = opt(args, "--accent-surfaces")? {
        match v {
            "yes" => look.accent_surfaces = Some(true),
            "no" => look.accent_surfaces = Some(false),
            _ => return Err("--accent-surfaces yes|no".to_string()),
        }
        has_look = true;
    }
    if let Some(us) = opt(args, "--ui-style")? {
        look.ui_style = Some(us.to_string());
        has_look = true;
    }
    if let Some(s) = opt(args, "--style")? {
        look.style = Some(s.to_string());
        has_look = true;
    }
    if let Some(w) = opt(args, "--wallpaper")? {
        look.wallpaper = Some(w.to_string());
        has_look = true;
    }
    if let Some(lw) = opt(args, "--live-wallpaper")? {
        look.live_wallpaper = Some(lw.to_string());
        has_look = true;
    }
    if let Some(f) = opt(args, "--folder-icons")? {
        look.folder_icons = Some(f.to_string());
        has_look = true;
    }
    if let Some(cr_raw) = opt(args, "--corner-radius")? {
        let cr: i32 = cr_raw
            .trim()
            .parse()
            .map_err(|_| "corner_radius must be one of: 0, 4, 8, 12".to_string())?;
        look.corner_radius = Some(cr);
        has_look = true;
    }
    if has_look {
        c.look = Some(look);
    }

    if let Some(ex_raw) = opt(args, "--extras")? {
        c.extras = Some(vec![ex_raw.to_string()]);
    }
    if let Some(apps_raw) = opt(args, "--apps")? {
        c.apps = Some(vec![apps_raw.to_string()]);
    }

    let has_br = has_flag(args, "--browser")
        || has_flag(args, "--default-browser")
        || has_flag(args, "--pin-browser");
    if has_br {
        let Some(bid) = opt(args, "--browser")? else {
            return Err("--default-browser / --pin-browser needs --browser ID".to_string());
        };
        if bid.is_empty() {
            return Err("--default-browser / --pin-browser needs --browser ID".to_string());
        }
        c.browser = Some(BrowserChoice {
            id: bid.to_string(),
            set_default: has_flag(args, "--default-browser"),
            pin: has_flag(args, "--pin-browser"),
        });
    }
    Ok(c)
}

fn stopped_state() -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("visible".into(), json!(false));
    m.insert("marker".into(), marker::read().unwrap_or(Value::Null));
    m.insert("gate".into(), json!(safety::gate()));
    m.insert("show_at_startup".into(), json!(!marker::exists()));
    m
}

fn run_cli(args: Vec<String>) -> i32 {
    // Ultra-fast path: `--first-sign-in` exits immediately after a single stat() when marker exists.
    if args.len() == 1 && args[0] == "--first-sign-in" && marker::exists() {
        return 0;
    }

    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return 0;
    }
    if args.first().map(String::as_str) == Some("--version") {
        println!("{APP} {VERSION}");
        return 0;
    }

    let sock = ipc::socket_path(APP, false);
    if let Some(first) = args.first().map(String::as_str) {
        if cli::HOOKS.contains(&first) {
            let cfg_file = paths::config_dir(CFG_APP)
                .unwrap_or_else(|_| marker::folder())
                .join("settings.json");
            let keys = KeyTable::new();
            let mut out = io::stdout();
            let mut err = io::stderr();
            if let Some(rc) = cli::run_hooks(
                &args,
                APP,
                &keys,
                Some(&sock),
                &cfg_file,
                true,
                stopped_state,
                || ipc::lock_pid(APP),
                &mut out,
                &mut err,
            ) {
                return rc;
            }
        }
    }

    if args.first().map(String::as_str) == Some("--quit") {
        match ipc::ask(&sock, "QUIT", Duration::from_secs(2)) {
            ipc::AskResult::Reply(_) => println!("OK"),
            _ => println!("not running"),
        }
        return 0;
    }

    if args.first().map(String::as_str) == Some("--reset") {
        if let Some(why) = safety::gate() {
            dump(&json!({ "done": false, "why": why }));
            return 1;
        }
        match marker::reset() {
            Ok(was_there) => {
                dump(&json!({
                    "done": true,
                    "was_there": was_there,
                    "marker": marker::path().to_string_lossy(),
                }));
                return 0;
            }
            Err(e) => {
                dump(&json!({ "done": false, "why": e.0 }));
                return 1;
            }
        }
    }

    if args.first().map(String::as_str) == Some("--list") {
        if !has_flag(&args, "--json") {
            return fail("--list needs --json (the only output form)", 2);
        }
        let ui_styles: Vec<Value> = studio::UI_STYLES
            .iter()
            .map(|u| {
                json!({
                    "id": u.id,
                    "title": u.title,
                    "desc": u.desc,
                })
            })
            .collect();
        let live_wallpapers: Vec<Value> = studio::LIVE_WALLPAPERS
            .iter()
            .map(|lw| {
                json!({
                    "id": lw.id,
                    "title": lw.title,
                    "subtitle": lw.subtitle,
                })
            })
            .collect();
        let styles: Vec<Value> = studio::STYLES
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "subtitle": s.subtitle,
                    "desc": s.desc,
                    "startmenu_layout": s.startmenu_layout,
                })
            })
            .collect();
        let folder_styles: Vec<Value> = studio::FOLDER_STYLES
            .iter()
            .map(|f| json!({ "id": f.id, "title": f.title, "icon_style": f.icon_style }))
            .collect();
        let corner_radii: Vec<Value> = studio::CORNER_RADII
            .iter()
            .map(|c| json!({ "value": c.value, "title": c.title }))
            .collect();
        let switch_keys: Vec<Value> = keyboard::SWITCH_KEYS
            .iter()
            .map(|(k, n)| json!([k, n]))
            .collect();
        dump(&json!({
            "marker": marker::read(),
            "marker_path": marker::path().to_string_lossy(),
            "gate": safety::gate(),
            "network": network::now(false),
            "keyboard": keyboard::now(),
            "switch_keys": switch_keys,
            "look": studio::now(),
            "ui_styles": ui_styles,
            "styles": styles,
            "folder_styles": folder_styles,
            "corner_radii": corner_radii,
            "wallpapers": studio::wallpapers(),
            "live_wallpapers": live_wallpapers,
            "accents": studio::ACCENTS,
            "extras": extras::now(),
            "starter": starter::now(),
            "restore": restore::now(),
            "gpu": gpu::nvidia_driver_status(None),
        }));
        return 0;
    }

    if matches!(args.first().map(String::as_str), Some("--plan" | "--finish")) {
        let is_finish = args[0] == "--finish";
        let rest = &args[1..];
        let c = match choice_from(rest).and_then(|ch| finish::normal(&ch)) {
            Ok(ch) => ch,
            Err(e) => return fail(&e, 2),
        };
        if !is_finish {
            match finish::plan(&c, None) {
                Ok(mut p) => {
                    let lines = finish::text(&p);
                    p["text"] = json!(lines);
                    dump(&p);
                    return 0;
                }
                Err(e) => return fail(&e, 2),
            }
        }
        if !has_flag(rest, "--yes") {
            return fail("--finish changes your settings: add --yes", 2);
        }
        match finish::run(&c, |_p, _w| {}) {
            Ok(res) => {
                dump(&res);
                return 0;
            }
            Err(e) => {
                dump(&json!({ "done": false, "why": e.0 }));
                return 1;
            }
        }
    }

    // Parse GUI options: --first-sign-in, --standalone, --shot, --step, --theme, --scale
    let mut first_sign_in = false;
    let mut standalone = false;
    let mut initial_step: Option<usize> = None;
    let mut theme_override: Option<bool> = None;
    let mut scale_override: Option<f32> = None;
    let mut shot_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--first-sign-in" => first_sign_in = true,
            "--standalone" => standalone = true,
            "--step" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return fail("--step needs a value", 2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n <= 5 => initial_step = Some(n),
                    _ => return fail("--step must be 0..5", 2),
                }
            }
            "--theme" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return fail("--theme needs dark or light", 2);
                };
                match v.as_str() {
                    "light" => theme_override = Some(true),
                    "dark" => theme_override = Some(false),
                    _ => return fail("--theme must be dark or light", 2),
                }
            }
            "--scale" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return fail("--scale needs a numeric value", 2);
                };
                match v.parse::<f32>() {
                    Ok(s) if s.is_finite() && (0.5..=4.0).contains(&s) => scale_override = Some(s),
                    _ => return fail("--scale must be between 0.5 and 4.0", 2),
                }
            }
            "--shot" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return fail("--shot needs a file path", 2);
                };
                shot_path = Some(PathBuf::from(v));
            }
            other => {
                return fail(&format!("unknown arguments: {other} (see --help)"), 2);
            }
        }
        i += 1;
    }

    if first_sign_in {
        if safety::gate().is_some() {
            println!("{APP}: started from an automation session: no first sign-in setup here.");
            return 0;
        }
        if safety::is_live_session() {
            println!("{APP}: the live session: no first sign-in setup here (it shows after the installation).");
            return 0;
        }
        if env::var("DISPLAY").map(|d| d.is_empty()).unwrap_or(true) {
            return fail("no screen", 1);
        }
    }

    if shot_path.is_none() {
        match ipc::ask(&sock, "SHOW", Duration::from_secs(2)) {
            ipc::AskResult::Reply(_) => return 0,
            ipc::AskResult::NoReply => {
                return fail("the running copy does not answer", 1);
            }
            ipc::AskResult::NoServer => {}
        }
    }

    ui::run_gui(UiOptions {
        first_sign_in,
        standalone,
        initial_step,
        theme_override,
        scale_override,
        shot_path,
    })
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

/// Command-line arguments as UTF-8; a non-UTF-8 argument is a usage error (exit 2), never
/// a panic like `env::args()`.
fn utf8_args(raw: impl Iterator<Item = std::ffi::OsString>) -> Result<Vec<String>, String> {
    raw.map(|a| {
        a.into_string()
            .map_err(|bad| format!("argument is not valid UTF-8: {}", bad.to_string_lossy()))
    })
    .collect()
}

fn __nfua_orig_main() -> ExitCode {
    let args = match utf8_args(env::args_os().skip(1)) {
        Ok(a) => a,
        Err(bad) => return ExitCode::from(fail(&bad, 2) as u8),
    };
    let code = run_cli(args);
    ExitCode::from((code & 0xff) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyboard::KeyboardState;
    use std::fs;
    use std::sync::Mutex;

    // Serialize env-mutating tests
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_network_terse_and_errors() {
        let parts = network::split_terse(r"*:My\:Home:82:WPA2");
        assert_eq!(parts, vec!["*", "My:Home", "82", "WPA2"]);

        let raw = " :Cafe:45:Open\n*:HomeNet:78:WPA2\n :HomeNet:92:WPA2\n :Strong:95:WPA3\n";
        let rows = network::parse_networks(raw);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].ssid, "HomeNet");
        assert!(rows[0].in_use);
        assert_eq!(rows[1].ssid, "Strong");
        assert_eq!(rows[2].ssid, "Cafe");

        assert!(network::is_secured_security("WPA2"));
        assert!(!network::is_secured_security("Open"));
        assert!(!network::is_secured_security("--"));
        assert!(network::translate_error("802-11-wireless-security.psk: invalid", "Home")
            .contains("Incorrect Wi-Fi password for Home"));
        assert!(network::translate_error("Wi-Fi is disabled", "Home")
            .contains("Wi-Fi is turned off"));
    }

    #[test]
    fn test_gpu_sysfs_detection() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-gpu-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dev = dir.join("sys/bus/pci/devices/0000:01:00.0");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("vendor"), "0x10de\n").unwrap();
        fs::write(dev.join("device"), "0x2782\n").unwrap();
        fs::write(dev.join("class"), "0x030000\n").unwrap();
        let fake_drv = dir.join("sys/bus/pci/drivers/nouveau");
        fs::create_dir_all(&fake_drv).unwrap();
        std::os::unix::fs::symlink(&fake_drv, dev.join("driver")).unwrap();

        let st = gpu::nvidia_driver_status(Some(&dir));
        assert!(st.warning);
        assert_eq!(st.drivers, vec!["nouveau"]);
        assert!(gpu::banner_message(&st).contains("nouveau"));
        assert!(gpu::guide_text(Some(&st)).contains("nvidia-driver-595-open"));

        // Rebind to nvidia -> warning clears
        let _ = fs::remove_file(dev.join("driver"));
        let nv_drv = dir.join("sys/bus/pci/drivers/nvidia");
        fs::create_dir_all(&nv_drv).unwrap();
        std::os::unix::fs::symlink(&nv_drv, dev.join("driver")).unwrap();
        let st2 = gpu::nvidia_driver_status(Some(&dir));
        assert!(!st2.warning);
        assert!(st2.drivers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_keyboard_catalog_and_plan() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-kb-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let rules = dir.join("evdev.lst");
        fs::write(
            &rules,
            "! layout\n  us  English (US)\n  ua  Ukrainian\n  zz  Zzzland\n  custom  A user-defined custom Layout\n\
             ! variant\n  phonetic  ua: Ukrainian (phonetic)\n\
             ! option\n  grp:alt_shift_toggle  Alt+Shift\n",
        )
        .unwrap();
        let cat = keyboard::catalog(Some(&rules));
        assert_eq!(cat.layouts.len(), 3); // custom stripped
        let ord = keyboard::ordered_layouts(&cat.layouts);
        assert_eq!(ord[0].0, "us");
        assert_eq!(ord[1].0, "ua");
        assert_eq!(ord[2].0, "zz");
        assert_eq!(keyboard::layout_name("ua", "phonetic", &cat), "Ukrainian (phonetic)");

        // Test /etc/default/keyboard reader & start_layouts
        let sys_kb = dir.join("keyboard");
        fs::write(&sys_kb, "XKBMODEL=\"pc105\"\nXKBLAYOUT=\"us,ua\"\nXKBVARIANT=\",\"\n").unwrap();
        let sysd = keyboard::system_default(Some(&sys_kb));
        assert_eq!(sysd.layouts, vec!["us", "ua"]);
        let st = KeyboardState {
            xfce_manages: false,
            system: sysd,
            session: keyboard::SessionXkb {
                model: "pc105".into(),
                layouts: vec!["us".into()],
                variants: vec!["".into()],
                options: vec!["compose:menu".into(), "caps:swapescape".into()],
                ok: true,
            },
            ..Default::default()
        };
        let (sl, _sv) = keyboard::start_layouts(&st);
        assert_eq!(sl, vec!["us", "ua"]);

        let ch = KeyboardChoice {
            layouts: vec!["us".into(), "ua".into()],
            variants: vec!["".into(), "".into()],
            switch: "grp:alt_shift_toggle".into(),
            system: true,
        };
        let p = keyboard::plan(&ch, Some(&st)).unwrap();
        assert!(p.steps.iter().any(|s| s.dbus.as_deref() == Some("locale1.SetX11Keyboard")));
        // No bare "Layout variants" line in "What Finish will do"
        assert!(p.steps.iter().any(|s| s.what == "Layout variants: the standard ones"));
        let ch_var = KeyboardChoice {
            layouts: vec!["us".into(), "ua".into()],
            variants: vec!["".into(), "phonetic".into()],
            switch: "keep".into(),
            system: false,
        };
        let pv = keyboard::plan(&ch_var, Some(&st)).unwrap();
        assert!(pv.steps.iter().any(|s| s.what == "Layout variants: standard, phonetic"));
        assert!(p.red.iter().any(|r| r.contains("caps:swapescape")));
        assert!(p.red.iter().any(|r| r.contains("administrator password")));

        // Invalid layout rejected
        let bad = KeyboardChoice {
            layouts: vec!["bad;rm".into()],
            variants: vec![],
            switch: "keep".into(),
            system: false,
        };
        assert!(keyboard::normal(&bad).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_studio_validation_and_mapping() {
        assert_eq!(studio::startmenu_layout_for_style("classic"), Some("classic"));
        assert_eq!(studio::startmenu_layout_for_style("modern"), Some("modern"));
        assert_eq!(studio::icon_style_for_folder_style("classic"), Some("line"));
        assert_eq!(studio::icon_style_for_folder_style("esports"), Some("sharp"));

        let ok = LookChoice {
            mode: Some("dark".into()),
            accent: Some("#0078D7".into()),
            style: Some("modern".into()),
            folder_icons: Some("esports".into()),
            corner_radius: Some(8),
            ..Default::default()
        };
        let norm = studio::normal(&ok).unwrap();
        assert_eq!(norm.accent.as_deref(), Some("#0078d7"));
        assert_eq!(norm.corner_radius, Some(8));

        let bad_hex = LookChoice {
            accent: Some("red".into()),
            ..Default::default()
        };
        assert!(studio::normal(&bad_hex).is_err());

        let bad_cr = LookChoice {
            corner_radius: Some(5),
            ..Default::default()
        };
        assert!(studio::normal(&bad_cr).is_err());
    }

    #[test]
    fn test_extras_and_starter_validation() {
        assert_eq!(
            extras::normal(&["voice,codecs".into(), "voice".into()]).unwrap(),
            vec!["voice", "codecs"]
        );
        assert!(extras::normal(&["bad/id".into()]).is_err());

        let hk = extras::speech_hotkeys_for(&["voice".into()], None);
        assert!(hk.iter().any(|(k, c)| k == "<Super>c" && c == "nfua-voice"));
        assert!(hk.iter().any(|(k, c)| k == "Menu" && c == "nfua-voice"));
        assert!(hk.iter().any(|(k, c)| k == "<Super>h" && c == "nfua-dictate"));

        assert_eq!(
            starter::normal_apps(&["steam,discord".into()]).unwrap(),
            vec!["steam", "discord"]
        );
        assert!(starter::normal_apps(&["not-a-real-app".into()]).is_err());
        let br = starter::normal_browser(Some(&BrowserChoice {
            id: "firefox".into(),
            set_default: true,
            pin: true,
        }))
        .unwrap()
        .unwrap();
        assert_eq!(br.id, "firefox");
        assert!(starter::normal_browser(Some(&BrowserChoice {
            id: "nonexistent".into(),
            set_default: false,
            pin: false,
        }))
        .is_err());
    }

    #[test]
    fn test_cli_choice_parser_and_plan_text() {
        let args: Vec<String> = [
            "--layouts",
            "us,ua",
            "--switch",
            "grp:alt_shift_toggle",
            "--mode",
            "dark",
            "--accent",
            "#0078d7",
            "--accent-surfaces",
            "yes",
            "--style",
            "modern",
            "--folder-icons",
            "esports",
            "--corner-radius",
            "8",
            "--apps",
            "steam,discord",
            "--browser",
            "firefox",
            "--default-browser",
            "--pin-browser",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let ch = choice_from(&args).unwrap();
        let norm = finish::normal(&ch).unwrap();
        assert_eq!(norm.keyboard.as_ref().unwrap().layouts, vec!["us", "ua"]);
        assert_eq!(norm.look.as_ref().unwrap().style.as_deref(), Some("modern"));
        assert_eq!(norm.look.as_ref().unwrap().corner_radius, Some(8));
        assert_eq!(norm.apps.as_ref().unwrap(), &vec!["steam", "discord"]);
        assert!(norm.browser.as_ref().unwrap().set_default);
        assert!(norm.browser.as_ref().unwrap().pin);

        // Plan text formatting for skipped parts
        let empty_plan = json!({
            "parts": {
                "keyboard": { "skipped": true },
                "look": { "skipped": true },
                "extras": { "skipped": true }
            }
        });
        let lines = finish::text(&empty_plan);
        assert_eq!(
            lines,
            vec![
                "Keyboard: left as it is.",
                "Look: left as it is.",
                "Components: none picked."
            ]
        );
    }

    #[test]
    fn test_marker_and_fence_isolation() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = env::temp_dir().join(format!("nfua-rust-lab-marker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let prev_cfg = env::var_os("XDG_CONFIG_HOME");
        let prev_h = env::var_os("NFUA_HARNESS");
        let prev_f = env::var_os("NFUA_WELCOME_FENCE");
        env::set_var("XDG_CONFIG_HOME", tmp.join(".config"));
        env::set_var("NFUA_HARNESS", "1");
        env::set_var("NFUA_WELCOME_FENCE", &tmp);

        assert!(!marker::exists());
        assert!(marker::read().is_none());
        let w = marker::write("shown", None).unwrap();
        assert_eq!(w.get("how").and_then(|v| v.as_str()), Some("shown"));
        assert!(marker::exists());
        assert_eq!(
            marker::read().unwrap().get("how").and_then(|v| v.as_str()),
            Some("shown")
        );
        assert!(marker::reset().unwrap());
        assert!(!marker::exists());

        // Outside fence must be refused
        assert!(safety::check_write(std::path::Path::new("/tmp/outside-fence-check")).is_err());

        // Restore env
        match prev_cfg {
            Some(v) => env::set_var("XDG_CONFIG_HOME", v),
            None => env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_h {
            Some(v) => env::set_var("NFUA_HARNESS", v),
            None => env::remove_var("NFUA_HARNESS"),
        }
        match prev_f {
            Some(v) => env::set_var("NFUA_WELCOME_FENCE", v),
            None => env::remove_var("NFUA_WELCOME_FENCE"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_palette_dark_and_light() {
        let dark = draw::Palette::for_mode(false, Some("#e81123"));
        assert_eq!(dark.accent, (0xe8, 0x11, 0x23));
        assert_eq!(dark.stage, (0x06, 0x07, 0x09));
        assert_eq!(dark.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark.tok.r_card, 12);
        assert_eq!(dark.tok.r_pill, 999);

        let light = draw::Palette::for_mode(true, Some("#0078d7"));
        assert_eq!(light.accent, (0x00, 0x78, 0xd7));
        assert_eq!(light.stage, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.card, (0xff, 0xff, 0xff));
    }

    #[test]
    fn test_ui_style_and_live_wallpaper_roundtrip_preserves_siblings() {
        use nfua_common_rs::theme::UiStyle;

        let _g = ENV_LOCK.lock().unwrap();
        let tmp = env::temp_dir().join(format!(
            "nfua-rust-lab-welcome-uistyle-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let prev_cfg = env::var_os("XDG_CONFIG_HOME");
        let prev_h = env::var_os("NFUA_HARNESS");
        let prev_f = env::var_os("NFUA_WELCOME_FENCE");
        let prev_ro = env::var_os("NFUA_WELCOME_READONLY");
        let prev_th = env::var_os("NFUA_SHELL_THEME_FILE");
        let prev_us = env::var_os("NFUA_SHELL_UI_STYLE");

        let cfg_home = tmp.join(".config");
        let shell_dir = cfg_home.join("nfua/shell");
        let desk_dir = cfg_home.join("nfua/desktop");
        fs::create_dir_all(&shell_dir).unwrap();
        fs::create_dir_all(&desk_dir).unwrap();
        let theme_path = shell_dir.join("theme.json");
        let desk_path = desk_dir.join("config.json");

        env::set_var("XDG_CONFIG_HOME", &cfg_home);
        env::set_var("NFUA_HARNESS", "1");
        env::set_var("NFUA_WELCOME_FENCE", &tmp);
        env::set_var("NFUA_SHELL_THEME_FILE", &theme_path);
        env::remove_var("NFUA_SHELL_UI_STYLE");

        // Seed theme.json with apps, shell, accent, and an extra sibling key
        fs::write(
            &theme_path,
            r##"{"apps":"dark","shell":"dark","accent":"#e81123","custom_flag":true}"##,
        )
        .unwrap();
        assert_eq!(nfua_common_rs::theme::read_ui_style_from(&theme_path), UiStyle::Classic);

        // Switch to Modern and verify all sibling keys are preserved
        studio::merge_ui_style_file(&theme_path, UiStyle::Modern).unwrap();
        assert_eq!(nfua_common_rs::theme::read_ui_style_from(&theme_path), UiStyle::Modern);
        let raw: Value = serde_json::from_str(&fs::read_to_string(&theme_path).unwrap()).unwrap();
        assert_eq!(raw.get("ui_style"), Some(&json!("modern")));
        assert_eq!(raw.get("apps"), Some(&json!("dark")));
        assert_eq!(raw.get("shell"), Some(&json!("dark")));
        assert_eq!(raw.get("accent"), Some(&json!("#e81123")));
        assert_eq!(raw.get("custom_flag"), Some(&json!(true)));

        // Switch back to Classic and verify sibling keys remain intact
        studio::merge_ui_style_file(&theme_path, UiStyle::Classic).unwrap();
        assert_eq!(nfua_common_rs::theme::read_ui_style_from(&theme_path), UiStyle::Classic);
        let raw2: Value = serde_json::from_str(&fs::read_to_string(&theme_path).unwrap()).unwrap();
        assert_eq!(raw2.get("ui_style"), Some(&json!("classic")));
        assert_eq!(raw2.get("accent"), Some(&json!("#e81123")));
        assert_eq!(raw2.get("custom_flag"), Some(&json!(true)));

        // Outside fence must be refused
        assert!(
            studio::merge_ui_style_file(std::path::Path::new("/tmp/outside-fence-theme.json"), UiStyle::Modern)
                .is_err()
        );

        // Read-only gate must refuse gated write_ui_style
        env::set_var("NFUA_WELCOME_READONLY", "1");
        assert!(studio::write_ui_style(UiStyle::Modern).is_err());
        assert_eq!(nfua_common_rs::theme::read_ui_style_from(&theme_path), UiStyle::Classic);

        // Live wallpaper roundtrip preserves nested wallpaper siblings in desktop/config.json
        fs::write(
            &desk_path,
            r#"{"wallpaper":{"mode":"picture","image":"/tmp/a.png"},"show_icons":true}"#,
        )
        .unwrap();
        assert_eq!(studio::read_live_wallpaper_from(&desk_path), "off");
        studio::merge_live_wallpaper_file(&desk_path, "aurora-silk").unwrap();
        assert_eq!(studio::read_live_wallpaper_from(&desk_path), "aurora-silk");
        let draw_cfg: Value = serde_json::from_str(&fs::read_to_string(&desk_path).unwrap()).unwrap();
        assert_eq!(draw_cfg["wallpaper"]["live"], json!("aurora-silk"));
        assert_eq!(draw_cfg["wallpaper"]["mode"], json!("picture"));
        assert_eq!(draw_cfg["wallpaper"]["image"], json!("/tmp/a.png"));
        assert_eq!(draw_cfg["show_icons"], json!(true));

        // CLI parser & validation for --ui-style and --live-wallpaper
        let cli_args: Vec<String> = [
            "--ui-style",
            "modern",
            "--live-wallpaper",
            "starfield",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let parsed = finish::normal(&choice_from(&cli_args).unwrap()).unwrap();
        let lk = parsed.look.unwrap();
        assert_eq!(lk.ui_style.as_deref(), Some("modern"));
        assert_eq!(lk.live_wallpaper.as_deref(), Some("starfield"));

        // Restore env
        let restore = |k: &str, v: Option<std::ffi::OsString>| match v {
            Some(val) => env::set_var(k, val),
            None => env::remove_var(k),
        };
        restore("XDG_CONFIG_HOME", prev_cfg);
        restore("NFUA_HARNESS", prev_h);
        restore("NFUA_WELCOME_FENCE", prev_f);
        restore("NFUA_WELCOME_READONLY", prev_ro);
        restore("NFUA_SHELL_THEME_FILE", prev_th);
        restore("NFUA_SHELL_UI_STYLE", prev_us);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wifi_password_never_on_the_command_line() {
        let (argv, input) = network::connect_command("Home Net", Some("s3cr3t pass"));
        assert!(argv.iter().all(|a| !a.contains("s3cr3t")), "{argv:?}");
        assert!(!argv.contains(&"password"));
        assert!(argv.contains(&"--ask"));
        assert_eq!(argv.last(), Some(&"Home Net"));
        assert_eq!(input.as_deref(), Some("s3cr3t pass\n"));

        // Open network (or an empty field): plain connect, nothing on stdin, no prompt.
        for pw in [None, Some("")] {
            let (argv, input) = network::connect_command("Cafe", pw);
            assert_eq!(argv, vec!["nmcli", "dev", "wifi", "connect", "Cafe"]);
            assert!(input.is_none());
        }
    }

    #[test]
    fn test_run_with_input_feeds_stdin_and_never_hangs() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if safety::which("cat").is_none() || safety::which("true").is_none() {
            return;
        }
        let r = safety::run_with_input(&["cat"], Some(b"secret-line\n"), 5, true).unwrap();
        assert_eq!(r.code, 0);
        assert_eq!(r.stdout, "secret-line\n");

        // A child that never reads its stdin, fed more than a pipe buffer: no deadlock.
        let big = vec![b'x'; 1 << 20];
        let t0 = std::time::Instant::now();
        let r = safety::run_with_input(&["true"], Some(&big), 5, true).unwrap();
        assert_eq!(r.code, 0);
        assert!(t0.elapsed() < Duration::from_secs(4));

        // Plain `run` keeps stdin closed (EOF at once).
        let r = safety::run(&["cat"], 5, true).unwrap();
        assert_eq!(r.code, 0);
        assert!(r.stdout.is_empty());
    }

    #[test]
    fn test_non_utf8_arguments_are_a_usage_error_not_a_panic() {
        use std::os::unix::ffi::OsStringExt;
        let good = vec![std::ffi::OsString::from("--status")];
        assert_eq!(utf8_args(good.into_iter()).unwrap(), vec!["--status"]);
        let bad = vec![
            std::ffi::OsString::from("--layouts"),
            std::ffi::OsString::from_vec(vec![b'u', b's', 0xff, 0xfe]),
        ];
        let err = utf8_args(bad.into_iter()).unwrap_err();
        assert!(err.contains("not valid UTF-8"), "{err}");
    }

    #[test]
    fn test_catalog_offers_no_russian_language_layouts() {
        let dir = env::temp_dir().join(format!("nfua-welcome-ru-filter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let rules = dir.join("evdev.lst");
        fs::write(
            &rules,
            "! layout\n  us              English (US)\n  ua              Ukrainian\n  ru              Russian\n  by              Belarusian\n\n! variant\n  rus             us: Russian (US, phonetic)\n  phonetic        ua: Ukrainian (phonetic)\n  ru              by: Russian (Belarus)\n  latin           by: Belarusian (Latin)\n  tt              ru: Tatar\n",
        )
        .unwrap();
        let cat = keyboard::catalog(Some(&rules));
        let ids: Vec<&str> = cat.layouts.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(ids, vec!["us", "ua", "by"]);
        let all_names = cat
            .layouts
            .iter()
            .map(|(_, n)| n.clone())
            .chain(cat.variants.values().flatten().map(|(_, n)| n.clone()))
            .collect::<Vec<_>>();
        assert!(all_names.iter().all(|n| !n.to_ascii_lowercase().contains("russian")), "{all_names:?}");
        assert_eq!(cat.variants.get("ua").map(Vec::len), Some(1));
        assert_eq!(cat.variants.get("by").map(Vec::len), Some(1));
        assert!(keyboard::is_russian_language("  Russian (legacy)"));
        assert!(!keyboard::is_russian_language("Belarusian"));
        assert!(!keyboard::is_russian_language("Rus"));
        assert!(!keyboard::is_russian_language(""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_marker_survives_corrupt_empty_and_non_object_files() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = env::temp_dir().join(format!("nfua-welcome-marker-chaos-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let prev = env::var_os("XDG_CONFIG_HOME");
        env::set_var("XDG_CONFIG_HOME", &tmp);
        fs::create_dir_all(marker::folder()).unwrap();
        for body in ["", "{", "[1,2]", "null", "\u{0}\u{ff}garbage"] {
            fs::write(marker::path(), body).unwrap();
            let v = marker::read().expect("a present marker file always reads as Some");
            assert!(v.is_object(), "{body:?} -> {v}");
        }
        fs::write(marker::path(), [0xffu8, 0xfe, 0x00]).unwrap();
        assert_eq!(marker::read().unwrap()["how"], "unknown");
        match prev {
            Some(v) => env::set_var("XDG_CONFIG_HOME", v),
            None => env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }
}
