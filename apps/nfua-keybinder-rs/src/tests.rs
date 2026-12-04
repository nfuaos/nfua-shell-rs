//! Comprehensive unit & fenced X11 integration tests for `nfua-keybinder-rs`.
//! Strictly isolated to temp dirs and display slice `:525..:529`.

use crate::combo::{self, Mods};
use crate::look::{self, DARK, LIGHT};
use crate::{apply, catalog, gate, journal, kb_view, keyboard, overlay, plan, readers, store, xkb, xkbapply};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = env::temp_dir().join(format!(
            "nfua-rust-lab-kb-{tag}-{}-{}",
            std::process::id(),
            store::now_stamp()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self { path: p }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn test_combo_parse_and_format() {
    let (m, k) = combo::parse_accel("<Primary><Alt>Delete").unwrap();
    assert_eq!(m, Mods::from_names(["ctrl", "alt"]));
    assert_eq!(k, "Delete");
    assert_eq!(combo::text(&m, Some(&k), None), "Ctrl+Alt+Delete");
    assert_eq!(combo::to_accel(&m, Some(&k)), "<Primary><Alt>Delete");
    assert_eq!(combo::layer_name(&m), "Ctrl+Alt");
    assert_eq!(combo::layer_name(&Mods::new()), "none");
    assert_eq!(combo::layer_from_text("alt+ctrl").unwrap(), m);
    assert!(combo::layer_from_text("bogus").is_err());
    assert!(combo::parse_accel("<Bogus>x").is_none());
    assert!(combo::parse_accel("<Alt>").is_none());
    assert_eq!(combo::key_text(Some("XF86AudioRaiseVolume")), "Volume Up");
    assert_eq!(combo::key_text(Some("KP_Enter")), "Num Enter");
    assert_eq!(combo::key_text(Some("a")), "A");
    assert_eq!(combo::all_layers().len(), 16);
}

#[test]
fn test_keyboard_geometry_104_keys() {
    let b = keyboard::board();
    assert_eq!(b.len(), 104);
    let names = keyboard::all_keys();
    assert!(names.contains("ESC"));
    assert!(names.contains("AC02"));
    assert!(names.contains("CAPS"));
    assert!(names.contains("COMP"));
    assert!(names.contains("KPEN"));
}

#[test]
fn test_xkb_compile_and_option_diff() {
    let spec = xkb::parse_env("rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu,compose:menu");
    let km = xkb::keymap(&spec).expect("xkbcommon compiles evdev us,ua");
    assert_eq!(km.layout_names.len(), 2);
    assert_eq!(km.find("s"), vec!["AC02".to_string()]);
    assert_eq!(xkb::keysym_value("Page_Up"), xkb::keysym_value("Prior"));
    assert_eq!(kb_view::key_label("AC02", Some(&km), 0, None), ("S".into(), String::new()));
    let (ua_lbl, _) = kb_view::key_label("AC02", Some(&km), 1, None);
    assert_ne!(ua_lbl, "S");

    let changes = xkb::option_changes(&spec);
    assert!(
        changes
            .iter()
            .any(|c| c.option == "caps:menu" && c.key.as_deref() == Some("CAPS") && c.after.as_deref() == Some("Menu")),
        "caps:menu must remap CAPS -> Menu"
    );
    assert!(
        changes
            .iter()
            .any(|c| c.option == "compose:menu" && c.key.as_deref() == Some("COMP") && c.after.as_deref() == Some("Multi_key")),
        "compose:menu must remap COMP -> Multi_key"
    );
}

#[test]
fn test_catalog_shell_wm_and_shlex() {
    assert_eq!(
        catalog::shlex_split("env FOO=1 python3 /opt/nfua-settings/run.py --project"),
        vec!["env", "FOO=1", "python3", "/opt/nfua-settings/run.py", "--project"]
    );
    let act = catalog::shell_action("nfua-settings --project").unwrap();
    assert_eq!(act.id, "project-switcher");
    let act2 = catalog::shell_action("nfua-settings").unwrap();
    assert_eq!(act2.id, "settings");
    assert_eq!(catalog::wm_label("close_window_key"), "Close window");
    assert_eq!(catalog::wm_label("workspace_3_key"), "Go to desktop 3");
    assert!(catalog::wm_modal("cancel_key"));
    assert!(!catalog::wm_modal("close_window_key"));
}

#[test]
fn test_look_wcag_contrast() {
    // Every light body-text color >= 4.5:1 on board (#f7f9fc), outlines/large-text >= 3.0:1
    for (name, col) in [
        ("text", LIGHT.text),
        ("text_dim", LIGHT.text_dim),
        ("search", LIGHT.search),
        ("layer_mod", LIGHT.layer_mod),
        ("conflict", LIGHT.conflict),
        ("program", LIGHT.program),
        ("shell", LIGHT.shell),
        ("window", LIGHT.window),
        ("remap", LIGHT.remap),
    ] {
        let ratio = look::wcag_contrast_rgb(col, LIGHT.board);
        assert!(ratio >= 4.5, "LIGHT.{name} contrast on board = {ratio:.2} < 4.5");
    }
    assert!(look::wcag_contrast_rgb(LIGHT.select, LIGHT.board) >= 3.0);
    assert!(look::wcag_contrast_rgb(DARK.text, DARK.board) > 10.0);
    assert!(look::wcag_contrast_rgb(DARK.select, DARK.board) > 10.0);
}

#[test]
fn test_gate_blocks_real_allows_standin() {
    let _g = env_lock();
    let tmp = TempDir::new("gate");
    let old_auto = env::var("NFUA_AUTOMATION").ok();
    let old_bus = env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let old_cfg = env::var("XDG_CONFIG_HOME").ok();
    let old_disp = env::var("DISPLAY").ok();

    env::set_var("NFUA_AUTOMATION", "1");
    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("cfg"));
    env::set_var("DISPLAY", ":0");
    assert!(!gate::writes_allowed(false).0, "real bus must be refused");
    assert!(!gate::writes_allowed(true).0, "real display must be refused");

    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/private-test-bus");
    assert!(gate::writes_allowed(false).0, "stand-in bus + cfg allowed when no display needed");
    assert!(!gate::writes_allowed(true).0, ":0 still refused when display needed");

    env::set_var("DISPLAY", ":526");
    assert!(gate::writes_allowed(true).0, "stand-in bus + cfg + :526 allowed");

    match old_auto { Some(v) => env::set_var("NFUA_AUTOMATION", v), None => env::remove_var("NFUA_AUTOMATION") }
    match old_bus { Some(v) => env::set_var("DBUS_SESSION_BUS_ADDRESS", v), None => env::remove_var("DBUS_SESSION_BUS_ADDRESS") }
    match old_cfg { Some(v) => env::set_var("XDG_CONFIG_HOME", v), None => env::remove_var("XDG_CONFIG_HOME") }
    match old_disp { Some(v) => env::set_var("DISPLAY", v), None => env::remove_var("DISPLAY") }
}

fn setup_isolated_fixture(base: &Path) {
    let sys_xml_dir = base.join("sys/xfce4/xfconf/xfce-perchannel-xml");
    let usr_xml_dir = base.join("config/xfce4/xfconf/xfce-perchannel-xml");
    let apps_dir = base.join("share/applications");
    let auto_dir = base.join("config/autostart");
    fs::create_dir_all(&sys_xml_dir).unwrap();
    fs::create_dir_all(&usr_xml_dir).unwrap();
    fs::create_dir_all(&apps_dir).unwrap();
    fs::create_dir_all(&auto_dir).unwrap();

    fs::write(
        sys_xml_dir.join("xfce4-keyboard-shortcuts.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<channel name="xfce4-keyboard-shortcuts" version="1.0">
  <property name="commands" type="empty">
    <property name="default" type="empty">
      <property name="&lt;Alt&gt;F2" type="string" value="xfce4-appfinder"/>
      <property name="&lt;Super&gt;e" type="string" value="exo-open --launch FileManager"/>
    </property>
  </property>
  <property name="xfwm4" type="empty">
    <property name="default" type="empty">
      <property name="&lt;Alt&gt;F4" type="string" value="close_window_key"/>
      <property name="&lt;Alt&gt;F10" type="string" value="maximize_window_key"/>
    </property>
  </property>
</channel>
"#,
    )
    .unwrap();

    fs::write(
        usr_xml_dir.join("xfce4-keyboard-shortcuts.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<channel name="xfce4-keyboard-shortcuts" version="1.0">
  <property name="commands" type="empty">
    <property name="custom" type="empty">
      <property name="override" type="bool" value="true"/>
      <property name="&lt;Alt&gt;F2" type="string" value="nfua-run"/>
      <property name="&lt;Alt&gt;g" type="string" value="game-launcher"/>
      <property name="&lt;Alt&gt;h" type="string" value="xdg-open https://example.org/a%20b"/>
      <property name="&lt;Primary&gt;q" type="string" value=""/>
    </property>
  </property>
  <property name="xfwm4" type="empty">
    <property name="custom" type="empty">
      <property name="override" type="bool" value="true"/>
      <property name="&lt;Alt&gt;F4" type="string" value="close_window_key"/>
      <property name="&lt;Alt&gt;F10" type="string" value="fullscreen_key"/>
    </property>
  </property>
</channel>
"#,
    )
    .unwrap();

    fs::write(
        apps_dir.join("game-launcher.desktop"),
        "[Desktop Entry]\nType=Application\nName=Game Launcher\nExec=game-launcher %u\n",
    )
    .unwrap();

    fs::write(
        auto_dir.join("nfua-keys.desktop"),
        "[Desktop Entry]\nType=Application\nName=nfua-keys\nExec=nfua-keys\n",
    )
    .unwrap();
    fs::write(
        auto_dir.join("ctrl-shift-layout.desktop"),
        "[Desktop Entry]\nType=Application\nName=ctrl-shift-layout\nExec=ctrl-shift-layout\n",
    )
    .unwrap();
    fs::write(
        auto_dir.join("nfua-alttab.desktop"),
        "[Desktop Entry]\nType=Application\nName=nfua-alttab\nExec=nfua-alttab\nHidden=true\n",
    )
    .unwrap();

    fs::write(
        base.join("apps.toml"),
        "[[app]]\nid = \"search\"\nhotkeys = [\"<Super>s\"]\n",
    )
    .unwrap();
}

#[test]
fn test_readers_planner_and_conflicts_on_fixture() {
    let _g = env_lock();
    let tmp = TempDir::new("fx");
    setup_isolated_fixture(&tmp.path);

    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));
    env::set_var("XDG_CONFIG_DIRS", tmp.path.join("sys"));
    env::set_var("XDG_DATA_HOME", tmp.path.join("share"));
    env::set_var("XDG_DATA_DIRS", tmp.path.join("empty_share"));
    env::set_var("NFUA_KEYBINDER_XFCONF", "files");
    env::set_var("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"));
    env::set_var(
        "NFUA_KEYBINDER_XKB",
        "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu,compose:menu",
    );

    let r = readers::collect();
    assert!(r.errors.is_empty(), "errors: {:?}", r.errors);

    // Alt+F2 was overridden from xfce4-appfinder to nfua-run -> shell, changed=true
    let f2 = r
        .bindings
        .iter()
        .find(|b| b.id == "xfconf-commands:custom:<Alt>F2")
        .expect("Alt+F2 binding");
    assert_eq!(f2.kind, "shell");
    assert_eq!(f2.label, "Run box");
    assert!(f2.changed);
    assert_eq!(f2.keys, vec!["FK02".to_string()]);

    // Alt+G -> Game Launcher from .desktop
    let g = r
        .bindings
        .iter()
        .find(|b| b.id == "xfconf-commands:custom:<Alt>g")
        .expect("Alt+G binding");
    assert_eq!(g.kind, "program");
    assert_eq!(g.label, "Game Launcher");

    // Alt+H -> URL decoded xdg-open
    let h = r
        .bindings
        .iter()
        .find(|b| b.id == "xfconf-commands:custom:<Alt>h")
        .expect("Alt+H binding");
    assert_eq!(h.label, "Open https://example.org/a b");

    // Ctrl+Q -> disabled
    let q = r
        .bindings
        .iter()
        .find(|b| b.id == "xfconf-commands:custom:<Primary>q")
        .expect("Ctrl+Q binding");
    assert_eq!(q.kind, "disabled");

    // Super+S -> missing shell expectation
    let miss = r
        .bindings
        .iter()
        .find(|b| b.state == "missing" && b.id.contains("search"))
        .expect("missing Super+S");
    assert_eq!(miss.keys, vec!["AC02".to_string()]);

    // XKB options -> CAPS & COMP
    assert!(r.bindings.iter().any(|b| b.source.id == "xkb" && b.keys == vec!["CAPS".to_string()]));

    // Planner tests
    if !nfua_common_rs::session::cad_rebind_allowed() {
        for spec in ["Ctrl+Alt+Delete=program:xterm", "<Alt><Control>KP_Delete=none", "ctrl+alt+delete=wm:close_window_key"] {
            let why = plan::make(spec, &r).unwrap_err();
            assert!(why.contains("reserved") && why.contains("/etc/nfua/allow-rebind-cad"), "{spec}: {why}");
        }
    }
    assert!(plan::make("Ctrl+Alt+Delete=shell:security-screen", &r).is_ok());
    let p_cad = plan::make("Ctrl+Alt+Delete=default", &r).unwrap();
    assert_eq!(p_cad["safety"]["level"], "red");
    assert_eq!(p_cad["safety"]["keep_or_revert_s"], 15);

    let p_game = plan::make("space=program:xterm", &r).unwrap();
    assert!(p_game["game_warning"].is_string());

    let p_remap = plan::make("Scroll Lock=key:Delete", &r).unwrap();
    assert_eq!(p_remap["safety"]["level"], "red");
    assert_eq!(p_remap["keys"], json!(["SCLK"]));
    assert!(plan::make("Alt+S=key:Delete", &r).is_err());

    let ra = plan::restore_all(&r);
    assert_eq!(ra["safety"]["level"], "red");
    assert!(ra["counts"]["back_to_default"].as_u64().unwrap() >= 2);
}

#[test]
fn test_journal_remaps_symbols_and_profile_validation() {
    let _g = env_lock();
    let tmp = TempDir::new("store");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));

    let mut rem = BTreeMap::new();
    rem.insert("SCLK".to_string(), "Delete".to_string());
    rem.insert("CAPS".to_string(), "Control_L".to_string());
    let sym_txt = store::symbols_text(&rem);
    assert!(sym_txt.contains("key <SCLK> { type= \"ONE_LEVEL\", symbols[Group1]= [ Delete ] };"));
    assert!(sym_txt.contains("modifier_map Control { <CAPS> };"));
    store::write_remaps(&rem).unwrap();
    assert_eq!(store::read_remaps(), rem);

    let desc = "xkb_keymap {\n  xkb_symbols { include \"pc+us+ua:2+inet(evdev)\" };\n};\n";
    let patched = xkbapply::with_remaps(desc, 2).unwrap();
    assert!(patched.contains("+nfua-keybinder(remaps):1+nfua-keybinder(remaps):2"));

    // Journal entries & changed_keys
    let mut e1 = serde_json::Map::new();
    e1.insert("what".into(), json!("bind Alt+K"));
    e1.insert("ops".into(), json!([
        {"kind": "xfconf", "path": "/commands/custom/<Alt>k", "before": Value::Null, "after": "xterm"},
        {"kind": "xfconf", "path": "/commands/custom/override", "before": "false", "after": "true"},
    ]));
    let added = journal::add(e1).unwrap();
    assert_eq!(added["id"], 1);
    assert_eq!(journal::changed_keys(), vec!["/commands/custom/<Alt>k".to_string()]);
    assert!(journal::last_undoable().is_some());

    // Undo entry clears changed_keys
    let mut u1 = serde_json::Map::new();
    u1.insert("what".into(), json!("undo: bind Alt+K"));
    u1.insert("undo_of".into(), json!(1));
    u1.insert("ops".into(), json!([]));
    journal::add(u1).unwrap();
    assert!(journal::changed_keys().is_empty());
    assert!(journal::last_undoable().is_none());

    // Profile validation refuses paths outside shortcut lists
    let bad_prof = tmp.path.join("bad.json");
    fs::write(
        &bad_prof,
        serde_json::to_string(&json!({
            "format": 1,
            "xfconf": {"/evil/path": {"type": "string", "value": "x"}}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(apply::read_profile(&bad_prof).is_err());

    let good_prof = tmp.path.join("good.json");
    fs::write(
        &good_prof,
        serde_json::to_string(&json!({
            "format": 1,
            "xfconf": {"/commands/custom/<Alt>k": {"type": "string", "value": "xterm"}}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(apply::read_profile(&good_prof).is_ok());
}

#[test]
fn test_remap_injection_and_corrupt_inputs_are_refused() {
    let _g = env_lock();
    let tmp = TempDir::new("chaos");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));

    // Plain XKB names pass; anything that could escape the `key <..> { [ .. ] };` line fails.
    assert!(store::valid_remap("CAPS", "Menu"));
    assert!(store::valid_remap("AC01", "XF86AudioMute"));
    assert!(store::valid_remap("LWIN", "U0444"));
    for (k, v) in [
        ("CAPS", "Menu ] }; key <ESC> { [ a"),
        ("CAPS> { [ a ] }; key <ESC", "Menu"),
        ("CAPS", ""),
        ("", "Menu"),
        ("CAPS", "Menu\"x"),
        ("CA PS", "Menu"),
        ("CAPS", "Мену"),
    ] {
        assert!(!store::valid_remap(k, v), "{k:?} -> {v:?} must be refused");
    }
    let long = "A".repeat(65);
    assert!(!store::valid_remap("CAPS", &long));

    // symbols_text never emits a hostile entry, even if handed one directly.
    let mut rem = BTreeMap::new();
    rem.insert("CAPS".to_string(), "Menu ] }; key <ESC> { [ a".to_string());
    rem.insert("SCLK".to_string(), "Delete".to_string());
    let txt = store::symbols_text(&rem);
    assert!(txt.contains("key <SCLK>"));
    assert!(!txt.contains("<ESC>") && !txt.contains("<CAPS>"));

    // Corrupt / truncated / hostile remaps.json -> empty or filtered, never a panic.
    let rf = store::folder().join("remaps.json");
    fs::create_dir_all(rf.parent().unwrap()).unwrap();
    for body in ["", "{", "null", "[]", "{\"remaps\": 5}", "{\"remaps\": {\"CAPS\": 7}}"] {
        fs::write(&rf, body).unwrap();
        assert!(store::read_remaps().is_empty(), "body {body:?}");
    }
    fs::write(&rf, b"\xff\xfe\x00garbage").unwrap();
    assert!(store::read_remaps().is_empty());
    fs::write(&rf, r#"{"remaps": {"CAPS": "Menu ] };", "SCLK": "Delete"}}"#).unwrap();
    let got = store::read_remaps();
    assert_eq!(got.len(), 1);
    assert_eq!(got.get("SCLK").map(String::as_str), Some("Delete"));

    // Profiles: hostile remap refused; corrupt / wrong-shape / missing files are errors.
    let prof = tmp.path.join("evil.json");
    fs::write(
        &prof,
        json!({
            "format": 1,
            "xfconf": {},
            "xkb": {"remaps": {"CAPS": "Menu ] }; key <ESC> { [ a"}}
        })
        .to_string(),
    )
    .unwrap();
    assert!(apply::read_profile(&prof).unwrap_err().contains("invalid key remap"));
    for body in ["", "{", "[]", "{\"format\": 2, \"xfconf\": {}}", "{\"format\": 1}",
                 "{\"format\": 1, \"xfconf\": {\"/commands/custom/x\": 5}}"] {
        fs::write(&prof, body).unwrap();
        assert!(apply::read_profile(&prof).is_err(), "body {body:?}");
    }
    assert!(apply::read_profile(&tmp.path.join("missing.json")).is_err());

    // Journal with garbage lines: bad lines skipped, ids keep counting.
    let jp = journal::path();
    fs::write(&jp, "not json\n{\"id\": 4, \"what\": \"x\", \"ops\": []}\n{trunc").unwrap();
    assert_eq!(journal::entries().len(), 1);
    let added = journal::add(serde_json::Map::new()).unwrap();
    assert_eq!(added["id"], 5);
}

#[test]
fn test_overlay_settings_and_layer_of() {
    let _g = env_lock();
    let tmp = TempDir::new("ov");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));
    env::set_var("NFUA_AUTOMATION", "1");
    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/private-test-bus");

    let saved = overlay::save_settings(&overlay::OverlaySettings {
        mode: "hold".into(),
        idle_s: 9999,
    })
    .unwrap();
    assert_eq!(saved.mode, "hold");
    assert_eq!(saved.idle_s, 600);
    let read_back = overlay::settings();
    assert_eq!(read_back.mode, "hold");
    assert_eq!(read_back.idle_s, 600);

    let spec = xkb::Spec::default();
    let km = xkb::keymap(&spec).unwrap();
    let mut held = std::collections::HashSet::new();
    held.insert(*km.codes.get("LALT").unwrap());
    held.insert(*km.codes.get("LCTL").unwrap());
    assert_eq!(overlay::layer_of(&held, Some(&km)), Mods::from_names(["ctrl", "alt"]));
}

#[test]
fn test_x11_hidpi_render_and_live_input_on_xvfb_527() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let _g = env_lock();
    let tmp = TempDir::new("x11");
    setup_isolated_fixture(&tmp.path);

    let mut xvfb = None;
    let mut disp_str = String::new();
    for d in 525..=529 {
        if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
            && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
        {
            if let Ok(mut ch) = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &format!(":{d}"),
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-noreset",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let dl = Instant::now() + Duration::from_secs(4);
                let mut ok = false;
                while Instant::now() < dl {
                    if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                        ok = true;
                        break;
                    }
                    if ch.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if ok {
                    disp_str = format!(":{d}");
                    xvfb = Some(ch);
                    break;
                }
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
    }
    let Some(mut xvfb_child) = xvfb else {
        panic!("could not start Xvfb on :525..:529");
    };

    let res = std::panic::catch_unwind(|| {
        let exe = env::current_exe().unwrap();
        let mut dir = exe.parent().unwrap();
        let mut bin = dir.join("nfua-keybinder-rs");
        for _ in 0..4 {
            if bin.is_file() {
                break;
            }
            if let Some(p) = dir.parent() {
                dir = p;
                bin = dir.join("nfua-keybinder-rs");
            }
        }
        assert!(bin.is_file(), "compiled nfua-keybinder-rs binary not found near {:?}", exe);
        let run_dir = tmp.path.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let dark_png = tmp.path.join("dark.png");
        let light_png = tmp.path.join("light.png");

        let mk_cmd = |theme: &str, out: &Path| {
            let mut c = Command::new("prlimit");
            c.args(["--core=1:1"])
                .arg(&bin)
                .args([
                    "--standalone",
                    "--layer",
                    "alt",
                    "--theme",
                    theme,
                    "--shot",
                ])
                .arg(out)
                .env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", tmp.path.join("home"))
                .env("XDG_CONFIG_HOME", tmp.path.join("config"))
                .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
                .env("XDG_DATA_HOME", tmp.path.join("share"))
                .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("DISPLAY", &disp_str)
                .env("NFUA_SCALE_FACTOR", "2")
                .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
                .env("NFUA_KEYBINDER_XFCONF", "files")
                .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
                .env(
                    "NFUA_KEYBINDER_XKB",
                    "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu,compose:menu",
                );
            c
        };

        {
            let o1 = mk_cmd("dark", &dark_png).output().unwrap();
            assert!(o1.status.success(), "dark shot failed: {}", String::from_utf8_lossy(&o1.stderr));
            assert!(fs::metadata(&dark_png).unwrap().len() > 20_000);

            let o2 = mk_cmd("light", &light_png).output().unwrap();
            assert!(o2.status.success(), "light shot failed: {}", String::from_utf8_lossy(&o2.stderr));
            assert!(fs::metadata(&light_png).unwrap().len() > 20_000);

            // Also verify --status and --list --json CLI contract
            let st = Command::new(&bin)
                .arg("--status")
                .env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", tmp.path.join("home"))
                .env("XDG_CONFIG_HOME", tmp.path.join("config"))
                .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
                .env("XDG_DATA_HOME", tmp.path.join("share"))
                .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("NFUA_KEYBINDER_XFCONF", "files")
                .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
                .env("NFUA_KEYBINDER_XKB", "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu")
                .env("NFUA_SHELL_THEME", "light")
                .output()
                .unwrap();
            assert!(st.status.success());
            let sv: Value = serde_json::from_slice(&st.stdout).unwrap();
            assert_eq!(sv["app"], "nfua-keybinder");
            assert_eq!(sv["theme"], "light");
            assert_eq!(sv["theme_has_light"], true);
            assert!(sv["bindings"].as_u64().unwrap() > 5);

            // Live interactive X11 test: launch window, send real XTest clicks & keys, close cleanly
            let mut app = Command::new("prlimit")
                .args(["--core=1:1"])
                .arg(&bin)
                .args(["--standalone", "--layer", "alt", "--theme", "dark"])
                .env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", tmp.path.join("home"))
                .env("XDG_CONFIG_HOME", tmp.path.join("config"))
                .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
                .env("XDG_DATA_HOME", tmp.path.join("share"))
                .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("DISPLAY", &disp_str)
                .env("NFUA_SCALE_FACTOR", "2")
                .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
                .env("NFUA_KEYBINDER_XFCONF", "files")
                .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
                .env(
                    "NFUA_KEYBINDER_XKB",
                    "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu,compose:menu",
                )
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();

            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
            use x11rb::protocol::xtest::ConnectionExt as XTestExt;
            let (conn, snum) = x11rb::rust_connection::RustConnection::connect(Some(&disp_str)).unwrap();
            let root = conn.setup().roots[snum].root;

            // Wait for window to map
            let mut app_win = 0u32;
            let dl = Instant::now() + Duration::from_secs(5);
            while Instant::now() < dl {
                if let Some(tree) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()) {
                    if let Some(&w) = tree.children.last() {
                        if let Some(attr) = conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()) {
                            if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                                app_win = w;
                                break;
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            assert!(app_win != 0, "live window failed to map on Xvfb");
            std::thread::sleep(Duration::from_millis(120));

            // Verify top-left pixel is DARK.bg (#090b10)
            let px0 = conn
                .get_image(ImageFormat::Z_PIXMAP, app_win, 6, 6, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!((px0.data[2], px0.data[1], px0.data[0]), DARK.bg);

            // Send real XTest motion + click on Alt modifier pill (left column) & keyboard area
            let geom = conn.get_geometry(app_win).unwrap().reply().unwrap();
            let click_x = geom.x + 120;
            let click_y = geom.y + 620;
            let _ = conn.xtest_fake_input(6, 0, 0, root, click_x, click_y, 0);
            let _ = conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0);
            let _ = conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(120));
            // Process must still be alive & responsive after real X11 input
            assert!(app.try_wait().unwrap().is_none(), "app exited unexpectedly after XTest click");

            unsafe {
                libc::kill(app.id() as libc::pid_t, libc::SIGTERM);
            }
            let _ = app.wait();

            // Live Overlay toggle + STATUS + close test on private Xvfb
            let ov = Command::new("prlimit")
                .args(["--core=1:1"])
                .arg(&bin)
                .arg("--overlay")
                .env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", tmp.path.join("home"))
                .env("XDG_CONFIG_HOME", tmp.path.join("config"))
                .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
                .env("XDG_DATA_HOME", tmp.path.join("share"))
                .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("DISPLAY", &disp_str)
                .env("NFUA_SCALE_FACTOR", "2")
                .env("NFUA_KEYBINDER_XFCONF", "files")
                .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
                .env("NFUA_KEYBINDER_XKB", "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();

            let mut ov_visible = false;
            let ov_dl = Instant::now() + Duration::from_secs(5);
            while Instant::now() < ov_dl {
                let s = Command::new(&bin)
                    .arg("--overlay-status")
                    .env_clear()
                    .env("XDG_RUNTIME_DIR", &run_dir)
                    .env("DISPLAY", &disp_str)
                    .output()
                    .unwrap();
                if let Ok(v) = serde_json::from_slice::<Value>(&s.stdout) {
                    if v["visible"] == json!(true) && v["painted"] == json!(true) {
                        assert_eq!(v["masked"], json!(true));
                        ov_visible = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            assert!(ov_visible, "overlay did not report visible+painted via --overlay-status");

            // Toggle overlay off with second --overlay invocation
            let tog = Command::new(&bin)
                .arg("--overlay")
                .env_clear()
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("DISPLAY", &disp_str)
                .output()
                .unwrap();
            assert!(tog.status.success());
            let ov_out = ov.wait_with_output().unwrap();
            assert!(ov_out.status.success());
            assert!(String::from_utf8_lossy(&ov_out.stdout).contains("overlay closed: toggle"));
        }
    });

    unsafe {
        libc::kill(xvfb_child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = xvfb_child.wait();
    if let Err(e) = res {
        std::panic::resume_unwind(e);
    }
}
