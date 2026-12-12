//! `nfua-studio-rs`: 1:1 native Rust rewrite of NFUA Studio (personalization editor
//! for NFUA OS themes & presets, live miniature desktop editor, and every desktop icon slot).

mod apply;
mod canvas;
mod catalog;
mod draw;
mod gate;
mod guide;
mod iconlook;
mod modal;
mod modern_palette;
mod packs;
mod picture;
mod presets;
mod scene;
mod start_logo;
mod store;
mod theme;
mod ui;
mod userlayer;
mod zipio;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::os::fd::AsRawFd;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self as shell_theme, ThemeCache, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::canvas::{CanvasState, DragKind};
use crate::catalog::Catalog;
use crate::scene::{tr_choice_value, PropKind, Scene};
use crate::start_logo::{
    PreviewOverlay, StartBrush, StartLogoAnim, StartLogoState, StartRuleWhen, RULE_EXAMPLES,
    QUICK_SWATCHES, START_LOGO_PRESETS,
};
use crate::theme::{hex, hex_to_hsl, hsl_to_hex, resolve_light, rgb_to_hex, Palette};
use crate::ui::{
    theme_card_preset, ActiveField, HitTarget, PageId, Rect, StudioView, DEFAULT_H_LOG,
    DEFAULT_W_LOG, MIN_H_LOG, MIN_W_LOG, VISUAL_THEMES,
};

const APP: &str = "nfua-studio";
const DISPLAY_NAME: &str = "NFUA Studio";
const VERSION: &str = "0.1.0";
const XK_BACKSPACE: u32 = 0xff08;
const XK_F5: u32 = 0xffc2;
const XK_KP_ENTER: u32 = 0xff8d;
const SYNC_DEBOUNCE_MS: u64 = 700;
/// Theme stat-poll period when inotify is unavailable.
const THEME_FALLBACK_POLL_MS: u64 = 600;
/// Worker-reply poll period when the self-pipe could not be created.
const WORKER_FALLBACK_POLL_MS: i32 = 250;

/// `poll(2)` timeout for the main loop: block forever when idle (0.00 % CPU), wake exactly at the
/// live-sync debounce deadline, and fall back to periodic polling only when the self-pipe or
/// inotify could not be set up.
fn idle_timeout_ms(sync_left: Option<Duration>, have_wake_pipe: bool, have_theme_watch: bool) -> i32 {
    let mut t: i32 = -1;
    let mut cap = |ms: i32| t = if t < 0 { ms } else { t.min(ms) };
    if let Some(left) = sync_left {
        // Round up so the deadline has passed when poll returns; never 0-spin below 1 ms.
        let ms = left.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
        cap(ms.max(1));
    }
    if !have_wake_pipe {
        cap(WORKER_FALLBACK_POLL_MS);
    }
    if !have_theme_watch {
        cap(THEME_FALLBACK_POLL_MS as i32);
    }
    t
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Self-pipe wakeup for background worker thread (0% idle CPU)
// ---------------------------------------------------------------------------

struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

#[derive(Clone, Copy)]
struct Waker {
    fd: RawFd,
}

impl Waker {
    fn wake(self) {
        let b = [1u8];
        unsafe {
            libc::write(self.fd, b.as_ptr().cast(), 1);
        }
    }
}

impl WakePipe {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as RawFd; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err("pipe() failed".into());
        }
        for &fd in &fds {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                let cflags = libc::fcntl(fd, libc::F_GETFD);
                libc::fcntl(fd, libc::F_SETFD, cflags | libc::FD_CLOEXEC);
            }
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn waker(&self) -> Waker {
        Waker { fd: self.write_fd }
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

// ---------------------------------------------------------------------------
// Config, CLI hooks & help text
// ---------------------------------------------------------------------------

fn cfg_path() -> PathBuf {
    paths::config_dir(APP)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(APP))
        .join("settings.json")
}

fn key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark"],
            "look: follow the apps setting, or pinned light / dark (View > Theme)",
        ),
    );
    keys.insert(
        "filter",
        KeySpec::word(
            "all",
            catalog::FILTERS,
            "which icons the grid shows",
        ),
    );
    keys
}

fn stopped_state() -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    let setting = config::read(&cfg_path())
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow")
        .to_string();
    let eff = if setting == "light" || setting == "dark" {
        setting.clone()
    } else {
        shell_theme::current_theme()
            .mode(ThemeTarget::Apps)
            .as_str()
            .to_string()
    };
    st.insert("theme".into(), json!(eff));
    st.insert("theme_which".into(), json!("apps"));
    st.insert("theme_setting".into(), json!(setting));
    st
}

fn help_text() -> &'static str {
    "NFUA Studio: the personalization app of NFUA OS: every icon in one grid with its guidelines
(change, reset, icon packs), presets of the whole look (apply, roll back, export / import with their
icons), and the live desktop editor.

    nfua-studio [--slot ID] [--page start-logo|presets|desktop|icons] [--dev] [--standalone]
    nfua-studio --list --json [--filter all|unassigned|fallback|user|thirdparty] [--app APP]
    nfua-studio --check FILE --slot ID [--tint yes|no]
    nfua-studio --guide FILE
    nfua-studio --export-pack DEST [--name NAME] [--author TEXT]
    nfua-studio --import-pack PATH [--plan]
    nfua-studio --assign ID FILE [--tint yes|no] | --reset ID | --reset-area AREA|APP | --reset-all | --undo
    nfua-studio --presets --json | --snapshot --json
    nfua-studio --apply-preset NAME|FILE [--plan] | --apply NAME|FILE [--plan]
    nfua-studio --roll-back | --save-preset NAME | --import-preset FILE [--plan] | --import FILE [--plan]
    nfua-studio --export-preset NAME|FILE DEST.nfua-theme | --export DEST [--preset NAME]
    nfua-studio --icon-looks --json | --apply-look FAMILY=VARIANT ... [--plan]
    nfua-studio --status | --get KEY | --set KEY=VALUE | --keys [--json] | --quit | --version"
}

fn fail(msg: &str, rc: i32) -> i32 {
    eprintln!("{APP}: {msg}");
    rc
}

fn opt_value<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, i32> {
    if let Some(idx) = args.iter().position(|a| a == name) {
        let Some(val) = args.get(idx + 1) else {
            return Err(fail(&format!("{name} needs a value"), cli::USAGE));
        };
        if val.starts_with("--") {
            return Err(fail(&format!("{name} needs a value"), cli::USAGE));
        }
        return Ok(Some(val.as_str()));
    }
    Ok(None)
}

fn parse_tint(args: &[String]) -> Result<Option<bool>, i32> {
    match opt_value(args, "--tint")? {
        None => Ok(None),
        Some("yes") => Ok(Some(true)),
        Some("no") => Ok(Some(false)),
        Some(_) => Err(fail("--tint yes|no", cli::USAGE)),
    }
}

fn print_json(val: &Value) {
    if let Ok(s) = serde_json::to_string_pretty(val) {
        println!("{s}");
    }
}

// ---------------------------------------------------------------------------
// Headless CLI commands
// ---------------------------------------------------------------------------

fn cmd_check(args: &[String], cat: &Catalog) -> i32 {
    let sid = match opt_value(args, "--slot") {
        Ok(Some(s)) => s,
        Ok(None) => return fail("--check FILE --slot ID", cli::USAGE),
        Err(rc) => return rc,
    };
    let idx = args.iter().position(|a| a == "--check").unwrap_or(0);
    let Some(path_s) = args.get(idx + 1).filter(|s| !s.starts_with("--")) else {
        return fail("--check FILE --slot ID", cli::USAGE);
    };
    let Some(slot) = cat.get(sid) else {
        return fail(&format!("no icon place '{sid}'"), 1);
    };
    let tint_opt = match parse_tint(args) {
        Ok(t) => t,
        Err(rc) => return rc,
    };
    let ic = picture::locate(Path::new(path_s));
    let msgs = picture::check(&ic, &slot.sizes, tint_opt.unwrap_or(slot.tint));
    let files: Vec<String> = ic
        .files()
        .into_iter()
        .map(|(_, _, p)| p.to_string_lossy().to_string())
        .collect();
    let msg_json: Vec<Value> = msgs
        .iter()
        .map(|(l, t)| json!({"level": l, "text": t}))
        .collect();
    let res = picture::worst(&msgs);
    print_json(&json!({
        "slot": sid,
        "icon": {
            "folder": ic.folder.to_string_lossy(),
            "name": ic.name,
            "layout": ic.layout,
            "files": files,
        },
        "result": res,
        "messages": msg_json,
    }));
    if res == "error" { 1 } else { 0 }
}

fn cmd_change(args: &[String], cat: &Catalog) -> i32 {
    let before = userlayer::user_choices();
    let finish = |mut obj: Map<String, Value>| {
        let after = userlayer::user_choices();
        let launchers = apply::after_change(&before, &after, false);
        obj.insert(
            "launchers".into(),
            launchers.unwrap_or(Value::Null),
        );
        print_json(&Value::Object(obj));
    };

    if let Err(r) = gate::check() {
        print_json(&json!({"saved": false, "why": r.to_string()}));
        return cli::REFUSED;
    }

    if args.iter().any(|a| a == "--undo") {
        return match store::undo() {
            Ok(what) => {
                let mut m = Map::new();
                m.insert(
                    "undone".into(),
                    if what.is_empty() { Value::Null } else { json!(what) },
                );
                finish(m);
                0
            }
            Err(store::StoreError::Refused(r)) => {
                print_json(&json!({"saved": false, "why": r.to_string()}));
                cli::REFUSED
            }
            Err(store::StoreError::Failed(e)) => {
                print_json(&json!({"saved": false, "why": e}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--reset-all") {
        return match store::reset_all() {
            Ok(_) => {
                let mut m = Map::new();
                m.insert("reset".into(), json!("all"));
                finish(m);
                0
            }
            Err(store::StoreError::Refused(r)) => {
                print_json(&json!({"saved": false, "why": r.to_string()}));
                cli::REFUSED
            }
            Err(store::StoreError::Failed(e)) => {
                print_json(&json!({"saved": false, "why": e}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--reset-area") {
        let what = match opt_value(args, "--reset-area") {
            Ok(Some(w)) => w,
            Ok(None) => return fail("--reset-area AREA|APP", cli::USAGE),
            Err(rc) => return rc,
        };
        let choices = userlayer::user_choices();
        let is_area = catalog::AREAS.iter().any(|&(k, _, _)| k == what);
        let is_app = cat.slots.iter().any(|s| s.app == what);
        let (ids, title) = if is_area {
            (
                cat.chosen_in(Some(what), None, &choices),
                catalog::area_title(what).to_string(),
            )
        } else if is_app {
            (cat.chosen_in(None, Some(what), &choices), what.to_string())
        } else {
            let names: Vec<&str> = catalog::AREAS.iter().map(|&(k, _, _)| k).collect();
            return fail(
                &format!("no area or app '{what}' (areas: {})", names.join(", ")),
                1,
            );
        };
        if !ids.is_empty() {
            let mut ch = BTreeMap::new();
            for sid in &ids {
                ch.insert(sid.clone(), None);
            }
            let what_s = format!(
                "Reset {} icon{} in {title}",
                ids.len(),
                if ids.len() == 1 { "" } else { "s" }
            );
            if let Err(e) = store::save(&ch, &what_s) {
                print_json(&json!({"saved": false, "why": e.to_string()}));
                return 1;
            }
        }
        let mut sorted_ids = ids;
        sorted_ids.sort();
        let mut m = Map::new();
        m.insert("reset".into(), json!(sorted_ids));
        m.insert("area".into(), json!(what));
        finish(m);
        return 0;
    }

    if args.iter().any(|a| a == "--reset") {
        let sid = match opt_value(args, "--reset") {
            Ok(Some(s)) => s,
            Ok(None) => return fail("--reset ID", cli::USAGE),
            Err(rc) => return rc,
        };
        if cat.get(sid).is_none() && !before.contains_key(sid) {
            return fail(&format!("no icon place '{sid}'"), 1);
        }
        let mut ch = BTreeMap::new();
        ch.insert(sid.to_string(), None);
        if let Err(e) = store::save(&ch, &format!("Reset {sid}")) {
            print_json(&json!({"saved": false, "why": e.to_string()}));
            return 1;
        }
        let mut m = Map::new();
        m.insert("reset".into(), json!(sid));
        finish(m);
        return 0;
    }

    if args.iter().any(|a| a == "--import-pack") {
        let path_s = match opt_value(args, "--import-pack") {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--import-pack PATH", cli::USAGE),
            Err(rc) => return rc,
        };
        let mut plan = match packs::plan_import(Path::new(path_s), cat) {
            Ok(p) => p,
            Err(e) => {
                print_json(&json!({"saved": false, "why": e}));
                return 1;
            }
        };
        return match packs::apply_import(&mut plan) {
            Ok(val) => {
                finish(val.as_object().cloned().unwrap_or_default());
                0
            }
            Err(store::StoreError::Refused(r)) => {
                print_json(&json!({"saved": false, "why": r.to_string()}));
                cli::REFUSED
            }
            Err(store::StoreError::Failed(e)) => {
                print_json(&json!({"saved": false, "why": e}));
                1
            }
        };
    }

    // --assign ID FILE [--tint yes|no]
    let idx = args.iter().position(|a| a == "--assign").unwrap_or(0);
    if args.len() < idx + 3 {
        return fail("--assign ID FILE", cli::USAGE);
    }
    let sid = &args[idx + 1];
    let path_s = &args[idx + 2];
    let Some(slot) = cat.get(sid) else {
        return fail(&format!("no icon place '{sid}'"), 1);
    };
    let tint_opt = match parse_tint(args) {
        Ok(t) => t,
        Err(rc) => return rc,
    };
    let ic = picture::locate(Path::new(path_s));
    let msgs = picture::check(&ic, &slot.sizes, tint_opt.unwrap_or(slot.tint));
    let msg_json: Vec<Value> = msgs
        .iter()
        .map(|(l, t)| json!({"level": l, "text": t}))
        .collect();
    if picture::worst(&msgs) == "error" {
        print_json(&json!({"saved": false, "messages": msg_json}));
        return 1;
    }
    let (source, copied) = match picture::adopt(&ic, sid) {
        Ok(r) => r,
        Err(e) => {
            print_json(&json!({"saved": false, "why": e}));
            return 1;
        }
    };
    let entry = userlayer::ChoiceEntry {
        source: source.clone(),
        tint: tint_opt.filter(|&t| t != slot.tint),
    };
    let mut ch = BTreeMap::new();
    ch.insert(sid.clone(), Some(entry));
    if let Err(e) = store::save(&ch, &format!("Change {sid}")) {
        print_json(&json!({"saved": false, "why": e.to_string()}));
        return 1;
    }
    let mut m = Map::new();
    m.insert("saved".into(), json!(true));
    m.insert("slot".into(), json!(sid));
    m.insert("source".into(), json!(source));
    m.insert("copied".into(), json!(copied.len()));
    m.insert("messages".into(), Value::Array(msg_json));
    finish(m);
    0
}

fn cmd_presets(raw_args: &[String]) -> i32 {
    let args: Vec<String> = raw_args
        .iter()
        .map(|a| match a.as_str() {
            "--apply" => "--apply-preset".to_string(),
            "--import" => "--import-preset".to_string(),
            _ => a.clone(),
        })
        .collect();

    if args.iter().any(|a| a == "--icon-looks") {
        let cur_map: BTreeMap<String, Option<String>> = presets::read_part("iconlook")
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k, v.as_str().map(String::from)))
            .collect();
        print_json(&iconlook::listing(Some(&cur_map)));
        return 0;
    }

    if let Some(idx) = args.iter().position(|a| a == "--apply-look") {
        let pairs: Vec<&String> = args[idx + 1..]
            .iter()
            .filter(|a| !a.starts_with("--"))
            .collect();
        if pairs.is_empty() || pairs.iter().any(|a| !a.contains('=')) {
            return fail(
                "--apply-look FAMILY=VARIANT [FAMILY=VARIANT ...] [--plan]",
                cli::USAGE,
            );
        }
        let mut look = Map::new();
        for p in pairs {
            if let Some((k, v)) = p.split_once('=') {
                look.insert(k.to_string(), json!(v));
            }
        }
        let pre = json!({
            "format": presets::FORMAT,
            "kind": presets::KIND,
            "name": "Icon look",
            "parts": {"iconlook": look},
        });
        if args.iter().any(|a| a == "--plan") {
            return match presets::plan(&pre) {
                Ok(v) => {
                    print_json(&v);
                    0
                }
                Err(e) => {
                    print_json(&json!({"done": false, "why": e}));
                    1
                }
            };
        }
        return match presets::apply_preset(&pre, true, None) {
            Ok(res) => {
                print_json(&res.as_dict());
                if res.ok() { 0 } else { 1 }
            }
            Err(store::StoreError::Refused(r)) => {
                print_json(&json!({"done": false, "why": r.to_string()}));
                cli::REFUSED
            }
            Err(store::StoreError::Failed(e)) => {
                print_json(&json!({"done": false, "why": e}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--export") {
        let dest = match opt_value(&args, "--export") {
            Ok(Some(d)) => d,
            Ok(None) => return fail("--export DEST [--preset NAME]", cli::USAGE),
            Err(rc) => return rc,
        };
        let preset_name = match opt_value(&args, "--preset") {
            Ok(v) => v,
            Err(rc) => return rc,
        };
        let pre = if let Some(name) = preset_name {
            let cat = Catalog::load(None, true);
            match presets::find_preset(name, &cat, true) {
                Ok((p, _)) => p,
                Err(e) => {
                    print_json(&json!({"done": false, "why": e}));
                    return 1;
                }
            }
        } else {
            let nm = opt_value(&args, "--name")
                .ok()
                .flatten()
                .unwrap_or("My look");
            let mut snap = presets::snapshot(None, nm);
            if let Some(o) = snap.as_object_mut() {
                o.remove("unreadable");
            }
            snap
        };
        return match presets::save_file(&pre, Path::new(dest)) {
            Ok(saved) => {
                let mut pkeys: Vec<String> = pre
                    .get("parts")
                    .and_then(Value::as_object)
                    .map(|o| o.keys().cloned().collect())
                    .unwrap_or_default();
                pkeys.sort();
                print_json(&json!({
                    "saved": saved.to_string_lossy(),
                    "name": pre.get("name").and_then(Value::as_str).unwrap_or(""),
                    "parts": pkeys,
                }));
                0
            }
            Err(e) => {
                print_json(&json!({"done": false, "why": e}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--import-preset") && args.iter().any(|a| a == "--plan") {
        let path_s = match opt_value(&args, "--import-preset") {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--import-preset FILE --plan", cli::USAGE),
            Err(rc) => return rc,
        };
        let cat = Catalog::load(None, true);
        let (pre, notes) = match presets::load_or_peek_file(Path::new(path_s), &cat, false) {
            Ok(v) => v,
            Err(e) => {
                print_json(&json!({"done": false, "why": e}));
                return 1;
            }
        };
        let mut res = match presets::plan(&pre) {
            Ok(v) => v,
            Err(e) => {
                print_json(&json!({"done": false, "why": e}));
                return 1;
            }
        };
        let pname = pre.get("name").and_then(Value::as_str).unwrap_or("");
        let name_taken = presets::user_presets()
            .iter()
            .any(|(_, d)| d.get("name").and_then(Value::as_str) == Some(pname));
        let icons_count = pre
            .get("parts")
            .and_then(|p| p.get("icons"))
            .and_then(Value::as_object)
            .map(Map::len)
            .unwrap_or(0);
        if let Some(o) = res.as_object_mut() {
            o.insert("notes".into(), json!(notes));
            o.insert("name".into(), json!(pname));
            o.insert(
                "author".into(),
                json!(pre.get("author").and_then(Value::as_str).unwrap_or("")),
            );
            o.insert("name_taken".into(), json!(name_taken));
            o.insert("icons".into(), json!(icons_count));
        }
        print_json(&res);
        return 0;
    }

    if args.iter().any(|a| a == "--presets") {
        print_json(&presets::listing());
        return 0;
    }

    if args.iter().any(|a| a == "--snapshot") {
        let nm = opt_value(&args, "--name")
            .ok()
            .flatten()
            .unwrap_or("Snapshot");
        print_json(&presets::snapshot(None, nm));
        return 0;
    }

    if let Some(idx) = args.iter().position(|a| a == "--export-preset") {
        if args.len() < idx + 3 {
            return fail("--export-preset NAME|FILE DEST", cli::USAGE);
        }
        let cat = Catalog::load(None, true);
        let (pre, _) = match presets::find_preset(&args[idx + 1], &cat, true) {
            Ok(v) => v,
            Err(e) => {
                print_json(&json!({"done": false, "why": e}));
                return 1;
            }
        };
        return match presets::save_file(&pre, Path::new(&args[idx + 2])) {
            Ok(saved) => {
                print_json(&json!({"saved": saved.to_string_lossy()}));
                0
            }
            Err(e) => {
                print_json(&json!({"done": false, "why": e}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--apply-preset") && args.iter().any(|a| a == "--plan") {
        let target = match opt_value(&args, "--apply-preset") {
            Ok(Some(t)) => t,
            Ok(None) => return fail("--apply-preset NAME|FILE --plan", cli::USAGE),
            Err(rc) => return rc,
        };
        let cat = Catalog::load(None, true);
        let (pre, notes) = match presets::find_preset(target, &cat, true) {
            Ok(v) => v,
            Err(e) => {
                print_json(&json!({"done": false, "why": e}));
                return 1;
            }
        };
        return match presets::plan(&pre) {
            Ok(mut res) => {
                if let Some(o) = res.as_object_mut() {
                    o.insert("notes".into(), json!(notes));
                }
                print_json(&res);
                0
            }
            Err(e) => {
                print_json(&json!({"done": false, "why": e}));
                1
            }
        };
    }

    if let Err(r) = gate::check() {
        print_json(&json!({"done": false, "why": r.to_string()}));
        return cli::REFUSED;
    }

    if args.iter().any(|a| a == "--roll-back") {
        return match presets::roll_back() {
            Ok(Some(res)) => {
                print_json(&res.as_dict());
                if res.ok() { 0 } else { 1 }
            }
            Ok(None) => {
                print_json(&json!({"rolled_back": null}));
                0
            }
            Err(store::StoreError::Refused(r)) => {
                print_json(&json!({"done": false, "why": r.to_string()}));
                cli::REFUSED
            }
            Err(store::StoreError::Failed(e)) => {
                print_json(&json!({"done": false, "why": e}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--save-preset") {
        let name = match opt_value(&args, "--save-preset") {
            Ok(Some(n)) => n,
            Ok(None) => return fail("--save-preset NAME", cli::USAGE),
            Err(rc) => return rc,
        };
        let mut snap = presets::snapshot(None, name);
        if let Some(o) = snap.as_object_mut() {
            o.remove("unreadable");
        }
        return match presets::store_preset(&snap, None) {
            Ok(saved) => {
                print_json(&json!({"saved": saved.to_string_lossy()}));
                0
            }
            Err(store::StoreError::Refused(r)) => {
                print_json(&json!({"done": false, "why": r.to_string()}));
                cli::REFUSED
            }
            Err(store::StoreError::Failed(e)) => {
                print_json(&json!({"done": false, "why": e}));
                1
            }
        };
    }

    if args.iter().any(|a| a == "--import-preset") {
        let path_s = match opt_value(&args, "--import-preset") {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--import-preset FILE", cli::USAGE),
            Err(rc) => return rc,
        };
        let cat = Catalog::load(None, true);
        let (pre, notes) = match presets::load_or_peek_file(Path::new(path_s), &cat, true) {
            Ok(v) => v,
            Err(e) => {
                print_json(&json!({"done": false, "why": e}));
                return 1;
            }
        };
        return match presets::store_preset(&pre, None) {
            Ok(saved) => {
                print_json(&json!({"saved": saved.to_string_lossy(), "notes": notes}));
                0
            }
            Err(store::StoreError::Refused(r)) => {
                print_json(&json!({"done": false, "why": r.to_string()}));
                cli::REFUSED
            }
            Err(store::StoreError::Failed(e)) => {
                print_json(&json!({"done": false, "why": e}));
                1
            }
        };
    }

    // --apply-preset NAME|FILE
    let target = match opt_value(&args, "--apply-preset") {
        Ok(Some(t)) => t,
        Ok(None) => return fail("--apply-preset NAME|FILE", cli::USAGE),
        Err(rc) => return rc,
    };
    let cat = Catalog::load(None, true);
    let (pre, notes) = match presets::find_preset(target, &cat, false) {
        Ok(v) => v,
        Err(e) => {
            print_json(&json!({"done": false, "why": e}));
            return 1;
        }
    };
    match presets::apply_preset(&pre, true, None) {
        Ok(res) => {
            let mut d = res.as_dict();
            if let Some(o) = d.as_object_mut() {
                o.insert("notes".into(), json!(notes));
            }
            print_json(&d);
            if res.ok() { 0 } else { 1 }
        }
        Err(store::StoreError::Refused(r)) => {
            print_json(&json!({"done": false, "why": r.to_string()}));
            cli::REFUSED
        }
        Err(store::StoreError::Failed(e)) => {
            print_json(&json!({"done": false, "why": e}));
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Background worker messages
// ---------------------------------------------------------------------------

enum WorkerReply {
    IconLookRead(Result<Map<String, Value>, String>),
    PresetCompared(Value),
    PresetApplied(Result<presets::ApplyResult, String>),
    PresetRolledBack(Result<Option<presets::ApplyResult>, String>),
    PresetStored(Result<String, String>),
    LiveLoaded(Scene),
    LiveSynced(Result<(Option<presets::ApplyResult>, Scene), String>),
    LiveRolledBack(Result<(Option<presets::ApplyResult>, Scene), String>),
}

// ---------------------------------------------------------------------------
// Native X11 GUI event loop
// ---------------------------------------------------------------------------

fn run_gui(
    slot_arg: Option<String>,
    page_arg: Option<PageId>,
    dev: bool,
    standalone: bool,
    shot_path: Option<PathBuf>,
) -> i32 {
    shm_surface::configure_glibc_allocator();

    let sock = ipc::socket_path(APP, false);
    let _lock: Option<InstanceLock> = if standalone || shot_path.is_some() {
        None
    } else {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(lk)) => Some(lk),
            Ok(None) => {
                let show_cmd = format!("SHOW\t{}", slot_arg.as_deref().unwrap_or(""));
                if let AskResult::Reply(_) = ipc::ask(&sock, &show_cmd, Duration::from_secs(5)) {
                    if let Some(pg) = page_arg {
                        let _ = ipc::ask(
                            &sock,
                            &format!("PAGE\t{}", pg.as_str()),
                            Duration::from_secs(5),
                        );
                    }
                    return 0;
                }
                return fail(&format!("the open {APP} does not answer"), 1);
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                None
            }
        }
    };

    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return fail("cannot connect to X11 display", 1);
    };

    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => return fail("failed to initialize FreeType/Fontconfig text engine", 1),
    };
    let mut icons = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();
    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => return fail(&format!("clipboard init failed: {e}"), 1),
    };
    let keys = PhysicalKeys::from_connection(&conn);
    let mut theme_cache = ThemeCache::new();

    let cfg_file = cfg_path();
    let cfg_data = config::read(&cfg_file);
    let theme_setting = cfg_data
        .get("theme")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "follow" | "light" | "dark"))
        .unwrap_or("follow")
        .to_string();
    let filter_setting = cfg_data
        .get("filter")
        .and_then(Value::as_str)
        .filter(|s| catalog::FILTERS.contains(s))
        .unwrap_or("all")
        .to_string();

    let mut view = StudioView::new(dev, theme_setting, filter_setting, gate::gate_reason());
    if let Some(sid) = &slot_arg {
        if view.select_slot(sid) && page_arg.is_none() {
            view.page = PageId::Icons;
        }
    }
    if let Some(pg) = page_arg {
        view.page = pg;
    }

    // Window geometry persistence (TOOLKIT.md #1)
    let geom_store = WindowGeomStore::for_app(APP).ok();
    let def_w = ((DEFAULT_W_LOG as f32) * scale).round() as u32;
    let def_h = ((DEFAULT_H_LOG as f32) * scale).round() as u32;
    let min_w = ((MIN_W_LOG as f32) * scale).round() as u32;
    let min_h = ((MIN_H_LOG as f32) * scale).round() as u32;
    let saved = if shot_path.is_some() {
        SavedGeom::new(0, 0, def_w, def_h, false, scale)
    } else {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or(SavedGeom::new(80, 60, def_w, def_h, false, scale))
    };
    let (wx, wy, ww, wh) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h,
    );

    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) {
        Ok(w) => w,
        Err(e) => return fail(&format!("window create failed: {e}"), 1),
    };
    window_geom::set_window_title(&conn, win.window, i18n::tr(DISPLAY_NAME));
    window_geom::set_wm_class(&conn, win.window, APP, "NfuaStudio");

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);

    let mut light = resolve_light(&view.theme_setting);
    let mut accent_hex = theme_cache.snapshot().accent.clone();
    let mut pal = Palette::for_mode(light, &accent_hex);

    // If starting on Desktop tab (or taking a shot of it), load scene synchronously so initial frame is complete
    if view.page == PageId::Desktop && shot_path.is_some() {
        view.scene = Scene::load();
        view.live_loaded = true;
    }

    // Paint initial frame BEFORE mapping (zero flash!)
    view.render(&mut surf, &mut text, &mut icons, &pal, scale);

    if let Some(sp) = shot_path {
        if let Err(e) = surf.save_png(&sp) {
            return fail(&format!("save_png failed: {e}"), 1);
        }
        surf.release(&conn);
        cursors.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.free_gc(win.gc);
        let _ = conn.flush();
        return 0;
    }

    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    window_geom::raise_and_activate(&conn, win.root, win.window);
    let _ = conn.flush();

    // IPC Unix socket server
    let mut server = if standalone {
        None
    } else {
        LineServer::bind(&sock).ok().flatten()
    };

    // Background worker channel + wakeup pipe
    let wake = WakePipe::new().ok();
    let (tx, rx): (Sender<WorkerReply>, Receiver<WorkerReply>) = mpsc::channel();
    let spawn_job = |tx: &Sender<WorkerReply>, waker: Option<Waker>, job: Box<dyn FnOnce() -> WorkerReply + Send>| {
        let tx2 = tx.clone();
        thread::spawn(move || {
            let reply = job();
            let _ = tx2.send(reply);
            if let Some(w) = waker {
                w.wake();
            }
        });
    };

    // Kick off initial background icon-look read (and live scene if on Desktop tab)
    spawn_job(
        &tx,
        wake.as_ref().map(WakePipe::waker),
        Box::new(|| WorkerReply::IconLookRead(presets::read_part("iconlook"))),
    );
    if view.page == PageId::Desktop {
        view.live_loading = true;
        view.live_status = i18n::tr("Reading the desktop ...").into();
        spawn_job(
            &tx,
            wake.as_ref().map(WakePipe::waker),
            Box::new(|| WorkerReply::LiveLoaded(Scene::load())),
        );
    }

    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut dirty = false;
    let mut running = true;
    let mut live_sync_due: Option<Instant> = None;
    let mut last_theme_poll = Instant::now();
    // inotify on theme.json / fonts.json / locale.json: zero idle wakeups; the 600 ms stat poll
    // is only the fallback when inotify is unavailable.
    let mut theme_watch = FileWatcher::new(&[
        shell_theme::theme_file(),
        shell_theme::fonts_file(),
        i18n::locale_file(),
    ])
    .ok();
    let mut theme_check_now = false;
    let mut last_theme_sig: Option<FileSig> = config::signature(&shell_theme::theme_file());
    let mut last_locale_sig: Option<FileSig> = config::signature(&i18n::locale_file());
    let mut last_tile_click: Option<(String, Instant)> = None;

    let xfd = conn.stream().as_raw_fd();
    let ipc_fd = server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    let wake_fd = wake.as_ref().map(|w| w.read_fd).unwrap_or(-1);

    let key_tbl = key_table();

    while running && !STOP.load(Ordering::Relaxed) {
        // 1. Drain background worker replies
        while let Ok(reply) = rx.try_recv() {
            match reply {
                WorkerReply::IconLookRead(Ok(map)) => {
                    view.apply_look_read(map);
                    dirty = true;
                }
                WorkerReply::IconLookRead(Err(e)) => {
                    view.presets_status = format!("{}: {e}", i18n::tr("Failed"));
                    dirty = true;
                }
                WorkerReply::PresetCompared(snap) => {
                    view.presets_busy = false;
                    if let Some(parts) = snap.get("parts").and_then(Value::as_object) {
                        view.compare_now = Some(parts.clone());
                    }
                    view.show_preset_details = true;
                    let bad_s = snap
                        .get("unreadable")
                        .and_then(Value::as_object)
                        .filter(|o| !o.is_empty())
                        .map(|o| {
                            let mut ks: Vec<&str> = o.keys().map(String::as_str).collect();
                            ks.sort();
                            format!(" ({})", ks.join(", "))
                        })
                        .unwrap_or_default();
                    view.presets_status = if i18n::current_locale() == "en" {
                        format!("Compared with the look now.{bad_s}")
                    } else {
                        format!("{} — {}{bad_s}", i18n::tr("Compare"), i18n::tr("Done"))
                    };
                    dirty = true;
                }
                WorkerReply::PresetApplied(res) => {
                    view.presets_busy = false;
                    match res {
                        Ok(r) => {
                            let mut lines = Vec::new();
                            let done_word = i18n::tr("Done");
                            for (pid, outcome) in &r.parts {
                                let t = presets::tr_part_title(pid);
                                if let Some(err) = &outcome.error {
                                    lines.push(format!("{t}: {err}"));
                                } else if !outcome.refused.is_empty() {
                                    lines.push(format!("{t}: {} {}", outcome.done.len(), done_word));
                                } else {
                                    lines.push(format!("{t}: {done_word}"));
                                }
                            }
                            if let Some(ln) = apply::summary(r.launchers.as_ref()) {
                                lines.push(ln);
                            }
                            let head = if r.ok() {
                                i18n::tr("Done")
                            } else {
                                i18n::tr("Applied, with notes:")
                            };
                            view.presets_status = format!("{head} {}", lines.join("  "));
                            view.choices = userlayer::user_choices();
                            reload_studio_theme(
                                &mut view,
                                &mut theme_cache,
                                &mut last_theme_sig,
                                &mut light,
                                &mut accent_hex,
                                &mut pal,
                                &mut text,
                            );
                            icons.clear();
                            spawn_job(
                                &tx,
                                wake.as_ref().map(WakePipe::waker),
                                Box::new(|| WorkerReply::IconLookRead(presets::read_part("iconlook"))),
                            );
                        }
                        Err(e) => {
                            view.presets_status = format!("{}: {e}", i18n::tr("Failed"));
                        }
                    }
                    dirty = true;
                }
                WorkerReply::PresetRolledBack(res) => {
                    view.presets_busy = false;
                    match res {
                        Ok(Some(r)) => {
                            view.presets_status = if r.ok() {
                                i18n::tr("Rolled back: the look before the last apply is in place again.").into()
                            } else {
                                i18n::tr("Rolled back, with notes.").into()
                            };
                            view.active_theme_card = None;
                            reload_studio_theme(
                                &mut view,
                                &mut theme_cache,
                                &mut last_theme_sig,
                                &mut light,
                                &mut accent_hex,
                                &mut pal,
                                &mut text,
                            );
                            view.choices = userlayer::user_choices();
                            icons.clear();
                            spawn_job(
                                &tx,
                                wake.as_ref().map(WakePipe::waker),
                                Box::new(|| WorkerReply::IconLookRead(presets::read_part("iconlook"))),
                            );
                        }
                        Ok(None) => {
                            view.presets_status = i18n::tr("Nothing to roll back.").into();
                        }
                        Err(e) => {
                            view.presets_status = format!("{}: {e}", i18n::tr("Failed"));
                        }
                    }
                    dirty = true;
                }
                WorkerReply::PresetStored(res) => {
                    view.presets_busy = false;
                    match res {
                        Ok(name) => {
                            view.presets_status = format!("{}: \"{name}\".", i18n::tr("Saved"));
                            view.reload_presets(Some(&name));
                        }
                        Err(e) => {
                            view.presets_status = format!("{}: {e}", i18n::tr("Failed"));
                        }
                    }
                    dirty = true;
                }
                WorkerReply::LiveLoaded(sc) => {
                    view.live_loading = false;
                    view.live_loaded = true;
                    let missing: Vec<String> = sc
                        .readable
                        .iter()
                        .filter_map(|(p, r)| {
                            r.as_ref()
                                .err()
                                .map(|why| format!("{} ({why})", presets::tr_part_title(p)))
                        })
                        .collect();
                    view.scene = sc;
                    view.live_status = if missing.is_empty() {
                        i18n::tr("Ready").into()
                    } else {
                        format!("{}: {}", i18n::tr("Ready"), missing.join(", "))
                    };
                    dirty = true;
                }
                WorkerReply::LiveSynced(res) => {
                    view.live_syncing = false;
                    match res {
                        Ok((opt_r, sc)) => {
                            view.scene = sc;
                            if let Some(r) = opt_r {
                                view.live_status = if r.ok() {
                                    i18n::tr("On the desktop.").into()
                                } else {
                                    i18n::tr("On the desktop (some settings not taken).").into()
                                };
                            }
                        }
                        Err(e) => {
                            view.live_status = format!("{}: {e}", i18n::tr("Failed"));
                        }
                    }
                    dirty = true;
                }
                WorkerReply::LiveRolledBack(res) => {
                    view.live_syncing = false;
                    match res {
                        Ok((opt_r, sc)) => {
                            view.scene = sc;
                            view.live_loaded = true;
                            view.live_status = if opt_r.as_ref().map(|r| r.ok()).unwrap_or(true) {
                                i18n::tr("Rolled back: the desktop is as it was before editing.").into()
                            } else {
                                i18n::tr("Roll back completed with notes.").into()
                            };
                        }
                        Err(e) => {
                            view.live_status = format!("{}: {e}", i18n::tr("Failed"));
                        }
                    }
                    dirty = true;
                }
            }
        }

        // 2. Live sync debounce fire
        if let Some(due) = live_sync_due {
            if Instant::now() >= due {
                live_sync_due = None;
                if view.live_sync_on
                    && view.live_loaded
                    && !view.live_syncing
                    && view.gate_text.is_none()
                    && view.scene.pending_count() > 0
                {
                    view.live_syncing = true;
                    view.live_status = i18n::tr("Writing to the desktop ...").into();
                    let mut sc_clone = view.scene.clone();
                    spawn_job(
                        &tx,
                        wake.as_ref().map(WakePipe::waker),
                        Box::new(move || {
                            let res = sc_clone
                                .sync()
                                .map(|r| (r, sc_clone))
                                .map_err(|e| e.to_string());
                            WorkerReply::LiveSynced(res)
                        }),
                    );
                    dirty = true;
                }
            }
        }

        // 3. Shell theme/font/locale check (inotify-driven; 600 ms poll only as fallback)
        let theme_poll_due = theme_watch.is_none()
            && last_theme_poll.elapsed() >= Duration::from_millis(THEME_FALLBACK_POLL_MS);
        if theme_check_now || theme_poll_due {
            theme_check_now = false;
            last_theme_poll = Instant::now();
            let cur_loc_sig = config::signature(&i18n::locale_file());
            if cur_loc_sig != last_locale_sig {
                last_locale_sig = cur_loc_sig;
                i18n::reload_active_locale();
                window_geom::set_window_title(&conn, win.window, i18n::tr(DISPLAY_NAME));
                reload_studio_theme(
                    &mut view,
                    &mut theme_cache,
                    &mut last_theme_sig,
                    &mut light,
                    &mut accent_hex,
                    &mut pal,
                    &mut text,
                );
                icons.clear();
                dirty = true;
            }
            let cur_sig = config::signature(&shell_theme::theme_file());
            if theme_cache.refresh() || cur_sig != last_theme_sig {
                reload_studio_theme(
                    &mut view,
                    &mut theme_cache,
                    &mut last_theme_sig,
                    &mut light,
                    &mut accent_hex,
                    &mut pal,
                    &mut text,
                );
                icons.clear();
                dirty = true;
            }
        }

        // 4. Service IPC commands
        if let Some(srv) = server.as_mut() {
            srv.poll_once(|line, _pid| {
                let trimmed = line.trim();
                let mut cur_settings = Map::new();
                cur_settings.insert("theme".into(), json!(view.theme_setting));
                cur_settings.insert("filter".into(), json!(view.filter));
                let mut applied_changes: Vec<(String, Value)> = Vec::new();
                let state_json = build_live_status(&view, light);

                if let Some(hook_reply) = cli::serve_hook(
                    trimmed,
                    &key_tbl,
                    || cur_settings.clone(),
                    |k, v| {
                        applied_changes.push((k.to_string(), v));
                        Ok(())
                    },
                    || state_json.clone(),
                ) {
                    for (k, v) in applied_changes {
                        if k == "theme" {
                            if let Some(s) = v.as_str() {
                                view.theme_setting = s.to_string();
                                light = resolve_light(s);
                                pal = Palette::for_mode(light, &accent_hex);
                                icons.clear();
                                dirty = true;
                            }
                        } else if k == "filter" {
                            if let Some(s) = v.as_str() {
                                view.filter = s.to_string();
                                dirty = true;
                            }
                        }
                    }
                    Some(hook_reply)
                } else if trimmed == "PING" {
                    Some("PONG".to_string())
                } else if trimmed == "QUIT" {
                    running = false;
                    Some("OK".to_string())
                } else if let Some(rest) = trimmed.strip_prefix("SHOW") {
                    let sid = rest.strip_prefix('\t').unwrap_or("").trim();
                    if !sid.is_empty() && view.select_slot(sid) {
                        view.page = PageId::Icons;
                    }
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    dirty = true;
                    Some("OK".to_string())
                } else if let Some(pg_s) = trimmed.strip_prefix("PAGE\t") {
                    if let Some(pg) = PageId::from_str_opt(pg_s.trim()) {
                        view.page = pg;
                        if pg == PageId::Desktop && !view.live_loaded && !view.live_loading {
                            view.live_loading = true;
                            view.live_status = i18n::tr("Reading the desktop ...").into();
                            spawn_job(
                                &tx,
                                wake.as_ref().map(WakePipe::waker),
                                Box::new(|| WorkerReply::LiveLoaded(Scene::load())),
                            );
                        }
                        window_geom::raise_and_activate(&conn, win.root, win.window);
                        dirty = true;
                        Some("OK".to_string())
                    } else {
                        Some("ERR unknown page".to_string())
                    }
                } else {
                    Some("ERR unknown command".to_string())
                }
            });
        }

        // 5. Process all pending X11 events
        let mut last_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == win.window && e.count == 0 => {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                }
                Event::ConfigureNotify(cfg) if cfg.window == win.window => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, cur_w, cur_h);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win.window && cm.data.as_data32()[0] == win.wm_delete_window {
                        running = false;
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                }
                Event::LeaveNotify(_) => {
                    if view.hover.is_some() {
                        view.hover = None;
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    last_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::ButtonPress(b) if b.event == win.window => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                        // Wheel scroll or spinbox step (with WheelCoalescer for discrete steps)
                        let step = -dir; // +1 up -> scroll -1; -1 down -> scroll +1
                        if step != 0 {
                            let mut handled_spin = false;
                            if let Some(hb) = view.hit_test(mx, my).cloned() {
                                if hb.enabled {
                                    if let HitTarget::PropSpinInc(ref p, ref k)
                                    | HitTarget::PropSpinDec(ref p, ref k) = hb.target
                                    {
                                        if wheel.accept(dir, b.time) {
                                            nudge_int_prop(&mut view, p, k, -step as i64);
                                            if view.live_sync_on {
                                                live_sync_due = Some(Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS));
                                            }
                                            dirty = true;
                                        }
                                        handled_spin = true;
                                    }
                                }
                            }
                            if !handled_spin {
                                let delta = (step as f32 * 36.0 * scale).round() as i32;
                                if let Some(name) = view.scroll_target_at(mx, my) {
                                    // Never past the end of the content (an empty pane before).
                                    if view.scroll_by(name, delta) {
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        continue;
                    }

                    if b.detail == 3 {
                        if let Some(hb) = view.hit_test(mx, my).cloned() {
                            if hb.enabled {
                                if let HitTarget::StartLogoCellPaint(idx) = hb.target {
                                    view.start_logo.dim_or_off_cell(idx);
                                    view.start_logo.status = if i18n::current_locale() == "en" {
                                        if view.start_logo.squares[idx]
                                            == crate::start_logo::StartSquareSpec::Off
                                        {
                                            format!("Erased square {}.", idx + 1)
                                        } else {
                                            format!("Restored square {}.", idx + 1)
                                        }
                                    } else if view.start_logo.squares[idx]
                                        == crate::start_logo::StartSquareSpec::Off
                                    {
                                        format!("{} #{}", i18n::tr("Off"), idx + 1)
                                    } else {
                                        format!("{} #{}", i18n::tr("Restore"), idx + 1)
                                    };
                                    dirty = true;
                                }
                            }
                        }
                        continue;
                    }

                    if b.detail != 1 {
                        continue;
                    }

                    // Commit any previously active text field if clicking elsewhere
                    if commit_active_field(&mut view) {
                        reload_studio_theme(
                            &mut view,
                            &mut theme_cache,
                            &mut last_theme_sig,
                            &mut light,
                            &mut accent_hex,
                            &mut pal,
                            &mut text,
                        );
                        dirty = true;
                    }

                    let hit = view.hit_test(mx, my).cloned();
                    let Some(hb) = hit else {
                        dirty = true;
                        continue;
                    };
                    if !hb.enabled {
                        continue;
                    }

                    match hb.target {
                        HitTarget::Menu(menu_idx) => {
                            let origin = window_root_origin(&conn, win.root, win.window);
                            let mut cur_menu = Some(menu_idx);
                            while let Some(midx) = cur_menu {
                                let items = build_menu_items(&view, midx);
                                let rect = view.menubar_rects.get(midx).copied().unwrap_or((0, 0, 40, 24));
                                let screen_rects: Vec<(i32, i32, i32, i32)> = view
                                    .menubar_rects
                                    .iter()
                                    .map(|&(rx, ry, rw, rh)| (origin.0 + rx, origin.1 + ry, rw, rh))
                                    .collect();
                                let mut repaint = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                };
                                match show_menubar_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons,
                                    &items,
                                    origin.0 + rect.0,
                                    origin.1 + rect.1 + rect.3,
                                    scale,
                                    None,
                                    Some(light),
                                    Some(&mut repaint),
                                    &screen_rects,
                                    midx,
                                ) {
                                    MenuOutcome::Picked(action_id) => {
                                        cur_menu = None;
                                        handle_menu_action(
                                            &action_id,
                                            &mut view,
                                            &conn,
                                            screen_num,
                                            win.window,
                                            &mut surf,
                                            &win,
                                            &mut text,
                                            &mut clip,
                                            &mut icons,
                                            &mut light,
                                            &accent_hex,
                                            &mut pal,
                                            scale,
                                            &mut running,
                                        );
                                    }
                                    MenuOutcome::SwitchMenu(next_idx) => {
                                        cur_menu = Some(next_idx);
                                    }
                                    MenuOutcome::Closed => {
                                        cur_menu = None;
                                    }
                                }
                            }
                            dirty = true;
                        }
                        HitTarget::Tab(pid) => {
                            view.page = pid;
                            if pid == PageId::Desktop && !view.live_loaded && !view.live_loading {
                                view.live_loading = true;
                                view.live_status = i18n::tr("Reading the desktop ...").into();
                                spawn_job(
                                    &tx,
                                    wake.as_ref().map(WakePipe::waker),
                                    Box::new(|| WorkerReply::LiveLoaded(Scene::load())),
                                );
                            }
                            dirty = true;
                        }
                        HitTarget::DismissToast => {
                            view.presets_status.clear();
                            view.live_status.clear();
                            view.start_logo.status.clear();
                            view.status_msg.clear();
                            dirty = true;
                        }
                        HitTarget::ShellStyleToggle(style) => {
                            match modern_palette::set_ui_style(style) {
                                Ok(()) => {
                                    reload_studio_theme(
                                        &mut view,
                                        &mut theme_cache,
                                        &mut last_theme_sig,
                                        &mut light,
                                        &mut accent_hex,
                                        &mut pal,
                                        &mut text,
                                    );
                                    let st_lbl = if style.is_modern() {
                                        i18n::tr("Modern")
                                    } else {
                                        i18n::tr("Classic")
                                    };
                                    view.presets_status = format!(
                                        "{} {st_lbl}",
                                        i18n::tr("Shell Style:")
                                    );
                                }
                                Err(e) => view.presets_status = format!("{}: {e}", i18n::tr("Failed")),
                            }
                            dirty = true;
                        }
                        HitTarget::ModernPaletteCard(pid) => {
                            match modern_palette::set_palette(pid, true) {
                                Ok(()) => {
                                    reload_studio_theme(
                                        &mut view,
                                        &mut theme_cache,
                                        &mut last_theme_sig,
                                        &mut light,
                                        &mut accent_hex,
                                        &mut pal,
                                        &mut text,
                                    );
                                    view.presets_status = format!(
                                        "{}: {} ({})",
                                        i18n::tr("Apply"),
                                        i18n::tr_dyn(pid.display_name()),
                                        modern_palette::palette_code(pid)
                                    );
                                }
                                Err(e) => view.presets_status = format!("{}: {e}", i18n::tr("Failed")),
                            }
                            dirty = true;
                        }
                        HitTarget::ModernColorSlot(slot_key) => {
                            if view.selected_color_slot.as_deref() == Some(slot_key.as_str()) {
                                view.selected_color_slot = None;
                            } else {
                                view.selected_color_slot = Some(slot_key);
                            }
                            dirty = true;
                        }
                        HitTarget::ModernColorResetAll => {
                            match modern_palette::reset_modern_colors() {
                                Ok(()) => {
                                    reload_studio_theme(
                                        &mut view,
                                        &mut theme_cache,
                                        &mut last_theme_sig,
                                        &mut light,
                                        &mut accent_hex,
                                        &mut pal,
                                        &mut text,
                                    );
                                    view.presets_status = format!(
                                        "{}: {}",
                                        i18n::tr("Reset Palette Colors"),
                                        i18n::tr_dyn(view.live_modern_palette.display_name())
                                    );
                                }
                                Err(e) => view.presets_status = format!("{}: {e}", i18n::tr("Failed")),
                            }
                            dirty = true;
                        }
                        HitTarget::ModernSlotHex(slot_key) => {
                            view.field_buf = view.effective_modern_slot_hex(&slot_key);
                            view.active_field = ActiveField::ModernSlotHex(slot_key);
                            dirty = true;
                        }
                        HitTarget::ModernSlotSlider(slot_key, ch) => {
                            let next_hex = compute_modern_slider_hex(&view, &slot_key, ch, hb.rect, mx);
                            view.modern_slider_drag =
                                Some((slot_key.clone(), ch, hb.rect, next_hex.clone()));
                            pal = preview_modern_slot_palette(&view, light, &slot_key, &next_hex);
                            dirty = true;
                        }
                        HitTarget::ModernSlotReset(slot_key) => {
                            match modern_palette::reset_slot_color(&slot_key) {
                                Ok(()) => {
                                    reload_studio_theme(
                                        &mut view,
                                        &mut theme_cache,
                                        &mut last_theme_sig,
                                        &mut light,
                                        &mut accent_hex,
                                        &mut pal,
                                        &mut text,
                                    );
                                    let lbl = modern_palette::slot_spec(&slot_key)
                                        .map(|s| s.display_label())
                                        .unwrap_or(&slot_key);
                                    view.presets_status = format!("{}: {lbl}", i18n::tr("Reset slot"));
                                }
                                Err(e) => view.presets_status = format!("{}: {e}", i18n::tr("Failed")),
                            }
                            dirty = true;
                        }
                        HitTarget::ModernSlotClose => {
                            view.selected_color_slot = None;
                            dirty = true;
                        }
                        HitTarget::ThemeCard(idx) => {
                            if idx < VISUAL_THEMES.len() {
                                view.selected_theme_card = Some(idx);
                                view.compare_now = None;
                                view.preset_tree_scroll = 0;
                                let card = &VISUAL_THEMES[idx];
                                if let Some(pname) = card.preset_name {
                                    if let Some(pos) = view.presets.iter().position(|p| {
                                        p.data.get("name").and_then(Value::as_str) == Some(pname)
                                    }) {
                                        view.selected_preset = pos;
                                    }
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::ThemeCardApply(idx) => {
                            if idx < VISUAL_THEMES.len() && view.gate_text.is_none() {
                                view.selected_theme_card = Some(idx);
                                let card = &VISUAL_THEMES[idx];
                                let pre = theme_card_preset(card);
                                let card_name = i18n::tr_dyn(card.title);
                                let heading = if i18n::current_locale() == "en" {
                                    format!("Apply \"{}\"?", card.title)
                                } else {
                                    format!("{} \"{card_name}\"?", i18n::tr("Apply"))
                                };
                                let mut repaint = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                };
                                let ok = dialogs::show_confirm_dialog(
                                    &conn,
                                    screen_num,
                                    win.window,
                                    &mut text,
                                    scale,
                                    light,
                                    &ConfirmOpts {
                                        title: i18n::tr("Apply theme"),
                                        heading: &heading,
                                        body: i18n::tr("A backup is saved first so Roll back can restore your previous look."),
                                        confirm_label: i18n::tr("Apply"),
                                        cancel_label: i18n::tr("Cancel"),
                                        danger: false,
                                    },
                                    &mut repaint,
                                );
                                if ok {
                                    view.active_theme_card = Some(idx);
                                    view.presets_busy = true;
                                    view.presets_status = format!("{} \"{card_name}\" ...", i18n::tr("Apply"));
                                    spawn_job(
                                        &tx,
                                        wake.as_ref().map(WakePipe::waker),
                                        Box::new(move || {
                                            WorkerReply::PresetApplied(
                                                presets::apply_preset(&pre, true, None)
                                                    .map_err(|e| e.to_string()),
                                            )
                                        }),
                                    );
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::PresetRow(idx) => {
                            if idx < view.presets.len() {
                                view.selected_preset = idx;
                                let is_def = view.presets[idx]
                                    .data
                                    .get("name")
                                    .and_then(Value::as_str)
                                    == Some(presets::DEFAULT_NAME);
                                view.selected_theme_card = if is_def { Some(0) } else { None };
                                view.compare_now = None;
                                view.preset_tree_scroll = 0;
                                dirty = true;
                            }
                        }
                        HitTarget::ToggleDetails => {
                            view.show_preset_details = !view.show_preset_details;
                            view.preset_tree_scroll = 0;
                            dirty = true;
                        }
                        HitTarget::PresetPartToggle(pid) => {
                            if !view.expanded_preset_parts.remove(&pid) {
                                view.expanded_preset_parts.insert(pid);
                            }
                            dirty = true;
                        }
                        HitTarget::PresetCompare => {
                            if let Some((_, _, _, data, _)) = view.inspected_look() {
                                let ids: BTreeSet<String> = data
                                    .get("parts")
                                    .and_then(Value::as_object)
                                    .map(|o| o.keys().cloned().collect())
                                    .unwrap_or_default();
                                view.presets_busy = true;
                                view.show_preset_details = true;
                                view.presets_status = i18n::tr("Reading the look now ...").into();
                                spawn_job(
                                    &tx,
                                    wake.as_ref().map(WakePipe::waker),
                                    Box::new(move || {
                                        WorkerReply::PresetCompared(presets::snapshot(
                                            Some(&ids),
                                            "Snapshot",
                                        ))
                                    }),
                                );
                                dirty = true;
                            }
                        }
                        HitTarget::PresetApply => {
                            if let Some((pname, _, _, data, _)) = view.inspected_look() {
                                let pnames: Vec<String> = data
                                    .get("parts")
                                    .and_then(Value::as_object)
                                    .map(|o| o.keys().map(|k| presets::tr_part_title(k).to_string()).collect())
                                    .unwrap_or_default();
                                let mut repaint = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                };
                                let heading = if i18n::current_locale() == "en" {
                                    format!("Apply \"{pname}\"?")
                                } else {
                                    format!("{} \"{pname}\"?", i18n::tr("Apply"))
                                };
                                let body = if i18n::current_locale() == "en" {
                                    format!(
                                        "It sets: {}. A backup is kept first so Roll back puts everything back.",
                                        pnames.join(", ")
                                    )
                                } else {
                                    format!(
                                        "{}\n\n{}",
                                        pnames.join(", "),
                                        i18n::tr("A backup is saved first so Roll back can restore your previous look.")
                                    )
                                };
                                let ok = dialogs::show_confirm_dialog(
                                    &conn,
                                    screen_num,
                                    win.window,
                                    &mut text,
                                    scale,
                                    light,
                                    &ConfirmOpts {
                                        title: i18n::tr("Apply preset"),
                                        heading: &heading,
                                        body: &body,
                                        confirm_label: i18n::tr("Apply"),
                                        cancel_label: i18n::tr("Cancel"),
                                        danger: false,
                                    },
                                    &mut repaint,
                                );
                                if ok {
                                    if let Some(cidx) = view.selected_theme_card {
                                        view.active_theme_card = Some(cidx);
                                    }
                                    view.presets_busy = true;
                                    view.presets_status = format!("{} \"{pname}\" ...", i18n::tr("Apply"));
                                    spawn_job(
                                        &tx,
                                        wake.as_ref().map(WakePipe::waker),
                                        Box::new(move || {
                                            WorkerReply::PresetApplied(
                                                presets::apply_preset(&data, true, None)
                                                    .map_err(|e| e.to_string()),
                                            )
                                        }),
                                    );
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::PresetRollback => {
                            view.presets_busy = true;
                            view.presets_status = i18n::tr("Rolling back ...").into();
                            spawn_job(
                                &tx,
                                wake.as_ref().map(WakePipe::waker),
                                Box::new(|| {
                                    WorkerReply::PresetRolledBack(
                                        presets::roll_back().map_err(|e| e.to_string()),
                                    )
                                }),
                            );
                            dirty = true;
                        }
                        HitTarget::PresetNew => {
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            if let Some(name) = modal::ask_text(
                                &conn,
                                screen_num,
                                win.window,
                                &mut text,
                                &mut clip,
                                &pal,
                                scale,
                                i18n::tr("New preset"),
                                i18n::tr("Name of the new preset (the look now):"),
                                i18n::tr("My look"),
                                &mut repaint,
                            ) {
                                view.presets_busy = true;
                                view.presets_status = i18n::tr("Reading the look now ...").into();
                                spawn_job(
                                    &tx,
                                    wake.as_ref().map(WakePipe::waker),
                                    Box::new(move || {
                                        let mut snap = presets::snapshot(None, &name);
                                        if let Some(o) = snap.as_object_mut() {
                                            o.remove("unreadable");
                                        }
                                        let r = presets::store_preset(&snap, None)
                                            .map(|_| name)
                                            .map_err(|e| e.to_string());
                                        WorkerReply::PresetStored(r)
                                    }),
                                );
                            }
                            dirty = true;
                        }
                        HitTarget::PresetDuplicate => {
                            if let Some(cur) = view.current_preset().cloned() {
                                let mut d = cur.data.clone();
                                if let Some(o) = d.as_object_mut() {
                                    o.remove("builtin");
                                    let orig = o.get("name").and_then(Value::as_str).unwrap_or("Preset");
                                    let new_n = format!("{orig} copy");
                                    o.insert("name".into(), json!(new_n));
                                    match presets::store_preset(&d, None) {
                                        Ok(_) => {
                                            view.presets_status =
                                                format!("{}: \"{new_n}\".", i18n::tr("Duplicate"));
                                            view.reload_presets(Some(&new_n));
                                        }
                                        Err(e) => view.presets_status = e.to_string(),
                                    }
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::PresetRename => {
                            if let Some(cur) = view.current_preset().cloned() {
                                if let Some(path) = cur.path {
                                    let old_n = cur.data.get("name").and_then(Value::as_str).unwrap_or("");
                                    let mut repaint = || {
                                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                    };
                                    if let Some(new_n) = modal::ask_text(
                                        &conn,
                                        screen_num,
                                        win.window,
                                        &mut text,
                                        &mut clip,
                                        &pal,
                                        scale,
                                        i18n::tr("Rename preset"),
                                        i18n::tr("New name:"),
                                        old_n,
                                        &mut repaint,
                                    ) {
                                        let mut d = cur.data.clone();
                                        if let Some(o) = d.as_object_mut() {
                                            o.insert("name".into(), json!(new_n));
                                        }
                                        match presets::store_preset(&d, Some(&path)) {
                                            Ok(_) => {
                                                view.reload_presets(Some(&new_n));
                                                view.presets_status =
                                                    format!("{}: \"{new_n}\".", i18n::tr("Rename"));
                                            }
                                            Err(e) => {
                                                view.presets_status = format!("{}: {e}", i18n::tr("Failed"));
                                                view.reload_presets(None);
                                            }
                                        }
                                    }
                                    dirty = true;
                                }
                            }
                        }
                        HitTarget::PresetDelete => {
                            if let Some(cur) = view.current_preset().cloned() {
                                if let Some(path) = cur.path {
                                    let pname = cur.data.get("name").and_then(Value::as_str).unwrap_or("");
                                    let mut repaint = || {
                                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                    };
                                    let heading = if i18n::current_locale() == "en" {
                                        format!("Delete \"{pname}\"?")
                                    } else {
                                        format!("{} \"{pname}\"?", i18n::tr("Delete"))
                                    };
                                    let ok = dialogs::show_confirm_dialog(
                                        &conn,
                                        screen_num,
                                        win.window,
                                        &mut text,
                                        scale,
                                        light,
                                        &ConfirmOpts {
                                            title: i18n::tr("Delete preset"),
                                            heading: &heading,
                                            body: i18n::tr("This removes the preset from your saved presets list."),
                                            confirm_label: i18n::tr("Delete"),
                                            cancel_label: i18n::tr("Cancel"),
                                            danger: true,
                                        },
                                        &mut repaint,
                                    );
                                    if ok {
                                        match presets::delete_preset(&path) {
                                            Ok(()) => {
                                                view.reload_presets(None);
                                                view.presets_status =
                                                    format!("{}: \"{pname}\".", i18n::tr("Delete"));
                                            }
                                            Err(e) => {
                                                view.presets_status = format!("{}: {e}", i18n::tr("Failed"));
                                                view.reload_presets(None);
                                            }
                                        }
                                    }
                                    dirty = true;
                                }
                            }
                        }
                        HitTarget::PresetExport => {
                            if let Some(cur) = view.current_preset().cloned() {
                                let pname = cur.data.get("name").and_then(Value::as_str).unwrap_or("preset");
                                let def = format!("{}{}", pname.replace(' ', "-"), presets::EXT);
                                let mut repaint = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                };
                                let exp_title = i18n::tr("Export preset");
                                let dest = modal::system_file_picker("save", exp_title, Some(&def))
                                    .or_else(|| {
                                        modal::ask_text(
                                            &conn,
                                            screen_num,
                                            win.window,
                                            &mut text,
                                            &mut clip,
                                            &pal,
                                            scale,
                                            exp_title,
                                            i18n::tr("Save .nfua-theme path:"),
                                            &paths::home_dir().join(&def).to_string_lossy(),
                                            &mut repaint,
                                        )
                                    });
                                if let Some(dp) = dest {
                                    match presets::save_file(&cur.data, Path::new(&dp)) {
                                        Ok(_) => {
                                            view.presets_status =
                                                format!("{}: {dp}", i18n::tr("Export"))
                                        }
                                        Err(e) => {
                                            view.presets_status =
                                                format!("{}: {e}", i18n::tr("Failed"))
                                        }
                                    }
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::PresetImport => {
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            let imp_title = i18n::tr("Import preset");
                            let src = modal::system_file_picker("open", imp_title, None)
                                .or_else(|| {
                                    modal::ask_text(
                                        &conn,
                                        screen_num,
                                        win.window,
                                        &mut text,
                                        &mut clip,
                                        &pal,
                                        scale,
                                        imp_title,
                                        i18n::tr("Path to .nfua-theme or .json preset:"),
                                        "",
                                        &mut repaint,
                                    )
                                });
                            if let Some(sp) = src {
                                match presets::load_or_peek_file(Path::new(&sp), &view.catalog, true)
                                    .and_then(|(d, notes)| {
                                        presets::store_preset(&d, None)
                                            .map(|_| (d, notes))
                                            .map_err(|e| e.to_string())
                                    }) {
                                    Ok((d, notes)) => {
                                        let nm = d.get("name").and_then(Value::as_str).unwrap_or("");
                                        view.reload_presets(Some(nm));
                                        let extra = if notes.is_empty() {
                                            String::new()
                                        } else {
                                            format!(" ({})", notes.join("; "))
                                        };
                                        view.presets_status =
                                            format!("{}: \"{nm}\".{extra}", i18n::tr("Saved"));
                                    }
                                    Err(e) => view.presets_status = format!("{}: {e}", i18n::tr("Failed")),
                                }
                            }
                            dirty = true;
                        }
                        HitTarget::PresetEdit => {
                            if let Some(cur) = view.current_preset().cloned() {
                                if let Some(path) = cur.path {
                                    let mut repaint = || {
                                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                    };
                                    let parts_s = serde_json::to_string(&cur.data["parts"]).unwrap_or_default();
                                    if let Some(edited_s) = modal::ask_text(
                                        &conn,
                                        screen_num,
                                        win.window,
                                        &mut text,
                                        &mut clip,
                                        &pal,
                                        scale,
                                        i18n::tr("Edit preset parts (JSON)"),
                                        i18n::tr("Parts JSON object:"),
                                        &parts_s,
                                        &mut repaint,
                                    ) {
                                        if let Ok(v) = serde_json::from_str::<Value>(&edited_s) {
                                            if v.is_object() {
                                                let mut d = cur.data.clone();
                                                if !d.is_object() {
                                                    d = json!({});
                                                }
                                                if let Some(o) = d.as_object_mut() {
                                                    o.insert("parts".into(), v);
                                                }
                                                match presets::store_preset(&d, Some(&path)) {
                                                    Ok(_) => {
                                                        view.reload_presets(None);
                                                        view.presets_status =
                                                            i18n::tr("Saved preset edits.").into();
                                                    }
                                                    Err(e) => {
                                                        view.presets_status =
                                                            format!("{}: {e}", i18n::tr("Failed"))
                                                    }
                                                }
                                            }
                                        } else {
                                            view.presets_status =
                                                i18n::tr("Edit preset: invalid JSON.").into();
                                        }
                                    }
                                    dirty = true;
                                }
                            }
                        }
                        HitTarget::LookCombo(fid) => {
                            if let Some(fam) = view.icon_families.families.iter().find(|f| f.id == fid).cloned() {
                                let cur_v = view.look_selected.get(&fid).and_then(|o| o.as_deref());
                                let items: Vec<MenuItem> = fam
                                    .variants
                                    .iter()
                                    .map(|v| {
                                        let avail = fam.kind != "slots"
                                            || v.folder.is_none()
                                            || iconlook::variant_folder(&view.icon_families, &fam, &v.id).is_some();
                                        let mut it = MenuItem::action(&v.id, i18n::tr_dyn(&v.title))
                                            .with_enabled(avail);
                                        if cur_v == Some(v.id.as_str()) {
                                            it = it.with_mark(MenuMark::Radio);
                                        }
                                        it
                                    })
                                    .collect();
                                let origin = window_root_origin(&conn, win.root, win.window);
                                let mut repaint = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                };
                                if let Some(picked_vid) = show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons,
                                    &items,
                                    origin.0 + hb.rect.x,
                                    origin.1 + hb.rect.y + hb.rect.h,
                                    scale,
                                    None,
                                    Some(light),
                                    Some(&mut repaint),
                                ) {
                                    view.look_selected.insert(fid, Some(picked_vid));
                                    dirty = true;
                                }
                            }
                        }
                        HitTarget::LookApply => {
                            let mut vals = Map::new();
                            for (fid, opt) in &view.look_selected {
                                if let Some(vid) = opt {
                                    if view.look_now.get(fid).and_then(|o| o.as_deref()) != Some(vid.as_str()) {
                                        vals.insert(fid.clone(), json!(vid));
                                    }
                                }
                            }
                            if vals.is_empty() {
                                view.presets_status = i18n::tr("The icon look is already like this.").into();
                            } else {
                                let pre = json!({
                                    "format": presets::FORMAT,
                                    "kind": presets::KIND,
                                    "name": "Icon look",
                                    "parts": {"iconlook": vals},
                                });
                                view.presets_busy = true;
                                view.presets_status = i18n::tr("Applying the icon look ...").into();
                                spawn_job(
                                    &tx,
                                    wake.as_ref().map(WakePipe::waker),
                                    Box::new(move || {
                                        WorkerReply::PresetApplied(
                                            presets::apply_preset(&pre, true, None)
                                                .map_err(|e| e.to_string()),
                                        )
                                    }),
                                );
                            }
                            dirty = true;
                        }
                        HitTarget::LookSave => {
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            if let Some(name) = modal::ask_text(
                                &conn,
                                screen_num,
                                win.window,
                                &mut text,
                                &mut clip,
                                &pal,
                                scale,
                                i18n::tr("Save icon look"),
                                i18n::tr("Name of the preset (this icon look):"),
                                i18n::tr("My icons"),
                                &mut repaint,
                            ) {
                                let mut look = Map::new();
                                for (fid, opt) in &view.look_selected {
                                    if let Some(vid) = opt {
                                        look.insert(fid.clone(), json!(vid));
                                    }
                                }
                                let pre = json!({
                                    "format": presets::FORMAT,
                                    "kind": presets::KIND,
                                    "name": name,
                                    "author": "",
                                    "parts": {"iconlook": look},
                                });
                                match presets::store_preset(&pre, None) {
                                    Ok(_) => {
                                        view.reload_presets(Some(&name));
                                        view.presets_status =
                                            format!("{}: \"{name}\".", i18n::tr("Saved"));
                                    }
                                    Err(e) => view.presets_status = e.to_string(),
                                }
                            }
                            dirty = true;
                        }
                        // --- Desktop & Bar (Live Editor) ---
                        HitTarget::LiveCheckStart => {
                            view.canvas.show_start = !view.canvas.show_start;
                            dirty = true;
                        }
                        HitTarget::LiveCheckNotes => {
                            view.canvas.show_notes = !view.canvas.show_notes;
                            dirty = true;
                        }
                        HitTarget::LiveCheckAlttab => {
                            view.canvas.show_alttab = !view.canvas.show_alttab;
                            dirty = true;
                        }
                        HitTarget::LiveCheckSync => {
                            view.live_sync_on = !view.live_sync_on;
                            if view.live_sync_on && view.scene.pending_count() > 0 {
                                live_sync_due =
                                    Some(Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS));
                            }
                            dirty = true;
                        }
                        HitTarget::LiveSelectElement(el) => {
                            if view.canvas.selected != el {
                                view.canvas.selected = el;
                                view.inspector_scroll = 0;
                                dirty = true;
                            }
                        }
                        HitTarget::LiveCanvas => {
                            if view.canvas.eyedropper {
                                view.canvas.eyedropper = false;
                                cursors.set(&conn, win.window, CursorKind::Arrow);
                                if let Some((r, g, b_ch)) = sample_surface_rgb(&surf, mx, my) {
                                    let hex_c = format!("#{r:02x}{g:02x}{b_ch:02x}");
                                    if let Some((part, key)) = view.eyedrop_target.take() {
                                        if view.scene.set(&part, &key, json!(hex_c), false) {
                                            update_live_pending_status(&mut view);
                                            if view.live_sync_on {
                                                live_sync_due = Some(
                                                    Instant::now()
                                                        + Duration::from_millis(SYNC_DEBOUNCE_MS),
                                                );
                                            }
                                        }
                                        view.live_status = format!("Took {hex_c}.");
                                    }
                                }
                                dirty = true;
                                continue;
                            }
                            let (sx, sy) = view.canvas.to_screen(mx, my);
                            let handle = view.canvas.handle_at(&view.scene, sx, sy);
                            if let Some(hk) = handle {
                                let start_val = match hk {
                                    DragKind::BarSize => view.scene.taskbar_thickness() as i64,
                                    DragKind::Title => view.scene.get_i64("frames", "title_height", 60),
                                    DragKind::Gap => view.scene.get_i64("taskbar", "tasks.gap", 2),
                                    DragKind::Thumb => view.scene.get_i64("alttab", "thumb_height", 180),
                                    DragKind::MenuW => view.scene.get_i64("startmenu", "width", 407),
                                    DragKind::MenuH => view.scene.get_i64("startmenu", "height", 443),
                                    DragKind::Corner => view.scene.get_i64("frames", "corner_radius", 0),
                                    DragKind::NotesW => view.scene.get_i64("notes", "panel_width", 396),
                                    DragKind::BarMove => 0,
                                };
                                view.canvas.drag = Some((hk, (sx, sy), start_val, false));
                            }
                            let el = match handle {
                                Some(DragKind::BarSize | DragKind::Gap) => "taskbar",
                                Some(DragKind::BarMove) => {
                                    if CanvasState::task_buttons(&view.scene)
                                        .iter()
                                        .any(|r| r.contains(sx, sy))
                                    {
                                        "taskbuttons"
                                    } else {
                                        "taskbar"
                                    }
                                }
                                Some(DragKind::Title | DragKind::Corner) => "title",
                                Some(DragKind::Thumb) => "alttab",
                                Some(DragKind::MenuW | DragKind::MenuH) => "startmenu",
                                Some(DragKind::NotesW) => "notes",
                                None => view.canvas.element_at(&view.scene, sx, sy),
                            };
                            if view.canvas.selected != el {
                                view.canvas.selected = el.to_string();
                                view.inspector_scroll = 0;
                            }
                            dirty = true;
                        }
                        HitTarget::LiveUndo => {
                            if view.scene.undo().is_some() {
                                update_live_pending_status(&mut view);
                                dirty = true;
                            }
                        }
                        HitTarget::LiveRedo => {
                            if view.scene.redo().is_some() {
                                update_live_pending_status(&mut view);
                                dirty = true;
                            }
                        }
                        HitTarget::LiveApply => {
                            view.live_syncing = true;
                            view.live_status = i18n::tr("Writing to the desktop ...").into();
                            let mut sc_clone = view.scene.clone();
                            spawn_job(
                                &tx,
                                wake.as_ref().map(WakePipe::waker),
                                Box::new(move || {
                                    let res = sc_clone
                                        .sync()
                                        .map(|r| (r, sc_clone))
                                        .map_err(|e| e.to_string());
                                    WorkerReply::LiveSynced(res)
                                }),
                            );
                            dirty = true;
                        }
                        HitTarget::LiveRollback => {
                            view.live_syncing = true;
                            view.live_status = i18n::tr("Rolling back ...").into();
                            spawn_job(
                                &tx,
                                wake.as_ref().map(WakePipe::waker),
                                Box::new(|| {
                                    let res = presets::roll_back()
                                        .map(|r| (r, Scene::load()))
                                        .map_err(|e| e.to_string());
                                    WorkerReply::LiveRolledBack(res)
                                }),
                            );
                            dirty = true;
                        }
                        HitTarget::LiveSavePreset => {
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            if let Some(name) = modal::ask_text(
                                &conn,
                                screen_num,
                                win.window,
                                &mut text,
                                &mut clip,
                                &pal,
                                scale,
                                i18n::tr("Save as preset"),
                                i18n::tr("Name of the preset:"),
                                i18n::tr("My desktop"),
                                &mut repaint,
                            ) {
                                let pre = view.scene.to_preset(&name);
                                match presets::store_preset(&pre, None) {
                                    Ok(_) => {
                                        view.live_status =
                                            format!("{}: \"{name}\".", i18n::tr("Saved"));
                                        view.reload_presets(Some(&name));
                                    }
                                    Err(e) => view.live_status = format!("{}: {e}", i18n::tr("Failed")),
                                }
                            }
                            dirty = true;
                        }
                        HitTarget::LiveReload => {
                            view.live_loading = true;
                            view.live_status = i18n::tr("Reading the desktop ...").into();
                            spawn_job(
                                &tx,
                                wake.as_ref().map(WakePipe::waker),
                                Box::new(|| WorkerReply::LiveLoaded(Scene::load())),
                            );
                            dirty = true;
                        }
                        HitTarget::PropChoice(part, key) => {
                            let spec = scene::element_spec(&view.canvas.selected);
                            if let Some(prop) = spec.props.iter().find(|p| p.part == part && p.key == key) {
                                if let PropKind::Choice(choices) = prop.kind {
                                    let cur_v = view.scene.get_str(&part, &key, "");
                                    let items: Vec<MenuItem> = choices
                                        .iter()
                                        .map(|&c| {
                                            let mut it = MenuItem::action(c, tr_choice_value(c));
                                            if cur_v == c {
                                                it = it.with_mark(MenuMark::Radio);
                                            }
                                            it
                                        })
                                        .collect();
                                    let origin = window_root_origin(&conn, win.root, win.window);
                                    let mut repaint = || {
                                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                    };
                                    if let Some(chosen) = show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        &mut text,
                                        &mut icons,
                                        &items,
                                        origin.0 + hb.rect.x,
                                        origin.1 + hb.rect.y + hb.rect.h,
                                        scale,
                                        None,
                                        Some(light),
                                        Some(&mut repaint),
                                    ) {
                                        if view.scene.set(&part, &key, json!(chosen), false) {
                                            update_live_pending_status(&mut view);
                                            if view.live_sync_on {
                                                live_sync_due = Some(
                                                    Instant::now()
                                                        + Duration::from_millis(SYNC_DEBOUNCE_MS),
                                                );
                                            }
                                        }
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        HitTarget::PropChoiceValue(part, key, chosen) => {
                            if view.scene.set(&part, &key, json!(chosen), false) {
                                update_live_pending_status(&mut view);
                                if view.live_sync_on {
                                    live_sync_due = Some(
                                        Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS),
                                    );
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::PropBool(part, key) => {
                            let cur = view.scene.get_bool(&part, &key, false);
                            if view.scene.set(&part, &key, json!(!cur), false) {
                                update_live_pending_status(&mut view);
                                if view.live_sync_on {
                                    live_sync_due = Some(
                                        Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS),
                                    );
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::PropSpinInc(part, key) => {
                            nudge_int_prop(&mut view, &part, &key, 1);
                            if view.live_sync_on {
                                live_sync_due =
                                    Some(Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS));
                            }
                            dirty = true;
                        }
                        HitTarget::PropSpinDec(part, key) => {
                            nudge_int_prop(&mut view, &part, &key, -1);
                            if view.live_sync_on {
                                live_sync_due =
                                    Some(Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS));
                            }
                            dirty = true;
                        }
                        HitTarget::PropOwnColour(part, key) => {
                            let cur = view.scene.get(&part, &key);
                            let next = if cur.is_null() {
                                let extra = key.split_once('.').map(|(_, r)| r).unwrap_or(&key);
                                json!(view.scene.shown_colour(&part, extra))
                            } else {
                                Value::Null
                            };
                            if view.scene.set(&part, &key, next, false) {
                                update_live_pending_status(&mut view);
                                if view.live_sync_on {
                                    live_sync_due = Some(
                                        Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS),
                                    );
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::PropHexField(part, key) => {
                            view.field_buf = view.scene.get_str(&part, &key, "#000000");
                            view.active_field = ActiveField::PropHex(part, key);
                            dirty = true;
                        }
                        HitTarget::PropFontField(part, key) => {
                            view.field_buf = view.scene.get_str(&part, &key, "role:ui");
                            view.active_field = ActiveField::PropFont(part, key);
                            dirty = true;
                        }
                        HitTarget::PropEyedropper(part, key) => {
                            view.eyedrop_target = Some((part, key));
                            view.canvas.eyedropper = true;
                            cursors.set(&conn, win.window, CursorKind::Crosshair);
                            view.live_status =
                                i18n::tr("Click anywhere in the picture of the desktop to take its colour.")
                                    .into();
                            dirty = true;
                        }
                        HitTarget::PropSlider(part, key, ch) => {
                            apply_slider_x(&mut view, &part, &key, ch, hb.rect, mx, false);
                            view.slider_drag = Some((part, key, ch, hb.rect));
                            if view.live_sync_on {
                                live_sync_due =
                                    Some(Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS));
                            }
                            dirty = true;
                        }
                        HitTarget::PropBrowse(part, key) => {
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            let bp_title = i18n::tr("Background picture");
                            let picked = modal::system_file_picker("open", bp_title, None)
                                .or_else(|| {
                                    modal::ask_text(
                                        &conn,
                                        screen_num,
                                        win.window,
                                        &mut text,
                                        &mut clip,
                                        &pal,
                                        scale,
                                        bp_title,
                                        i18n::tr("Path to image file:"),
                                        &view.scene.get_str(&part, &key, ""),
                                        &mut repaint,
                                    )
                                });
                            if let Some(p) = picked {
                                if Path::new(&p).is_file() {
                                    view.scene.set(&part, &key, json!(p), false);
                                    if part == "wallpaper"
                                        && view.scene.get_str("wallpaper", "mode", "color") != "picture"
                                    {
                                        view.scene.set("wallpaper", "mode", json!("picture"), false);
                                    }
                                    update_live_pending_status(&mut view);
                                }
                            }
                            dirty = true;
                        }
                        // --- Icons page ---
                        HitTarget::AreaRow(area, app) => {
                            view.selected_area = area;
                            view.selected_app = app;
                            view.grid_scroll = 0;
                            if let Some(first) = view.visible_slots().first() {
                                view.selected_slot = Some(first.id.clone());
                            }
                            dirty = true;
                        }
                        HitTarget::AreaExpand(akey) => {
                            if !view.expanded_areas.remove(&akey) {
                                view.expanded_areas.insert(akey);
                            }
                            dirty = true;
                        }
                        HitTarget::IconSearch => {
                            view.field_buf = view.search_text.clone();
                            view.active_field = ActiveField::IconSearch;
                            dirty = true;
                        }
                        HitTarget::IconSearchClear => {
                            view.search_text.clear();
                            if view.active_field == ActiveField::IconSearch {
                                view.field_buf.clear();
                            }
                            view.grid_scroll = 0;
                            dirty = true;
                        }
                        HitTarget::IconFilterCombo => {
                            let choices: Vec<(&str, &str)> = if view.dev {
                                catalog::FILTERS
                                    .iter()
                                    .map(|&k| (k, catalog::tr_filter_text(k)))
                                    .collect()
                            } else {
                                vec![
                                    ("all", i18n::tr("All icons")),
                                    ("user", i18n::tr("Custom icons")),
                                ]
                            };
                            let items: Vec<MenuItem> = choices
                                .iter()
                                .map(|&(k, lbl)| {
                                    let mut it = MenuItem::action(k, lbl);
                                    if view.filter == k {
                                        it = it.with_mark(MenuMark::Radio);
                                    }
                                    it
                                })
                                .collect();
                            let origin = window_root_origin(&conn, win.root, win.window);
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            if let Some(picked) = show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut icons,
                                &items,
                                origin.0 + hb.rect.x,
                                origin.1 + hb.rect.y + hb.rect.h,
                                scale,
                                None,
                                Some(light),
                                Some(&mut repaint),
                            ) {
                                view.filter = picked.clone();
                                view.grid_scroll = 0;
                                let mut ch = Map::new();
                                ch.insert("filter".into(), json!(picked));
                                let _ = config::merge_write(&cfg_file, &ch, &[], true);
                                dirty = true;
                            }
                        }
                        HitTarget::IconFilterSet(picked) => {
                            if view.filter != picked {
                                view.filter = picked.clone();
                                view.grid_scroll = 0;
                                let mut ch = Map::new();
                                ch.insert("filter".into(), json!(picked));
                                let _ = config::merge_write(&cfg_file, &ch, &[], true);
                                dirty = true;
                            }
                        }
                        HitTarget::IconTile(sid) => {
                            let now = Instant::now();
                            let is_double = last_tile_click
                                .as_ref()
                                .map(|(prev, t)| prev == &sid && now.duration_since(*t) < Duration::from_millis(400))
                                .unwrap_or(false);
                            last_tile_click = Some((sid.clone(), now));
                            view.selected_slot = Some(sid.clone());
                            view.detail_scroll = 0;
                            if is_double && view.gate_text.is_none() {
                                pick_and_assign_icon(
                                    &mut view,
                                    &conn,
                                    screen_num,
                                    win.window,
                                    &mut surf,
                                    &win,
                                    &mut text,
                                    &mut clip,
                                    &mut icons,
                                    &pal,
                                    scale,
                                );
                            }
                            dirty = true;
                        }
                        HitTarget::IconChange => {
                            pick_and_assign_icon(
                                &mut view,
                                &conn,
                                screen_num,
                                win.window,
                                &mut surf,
                                &win,
                                &mut text,
                                &mut clip,
                                &mut icons,
                                &pal,
                                scale,
                            );
                            dirty = true;
                        }
                        HitTarget::IconPickFolder => {
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            let fld_title = i18n::tr("Pick a folder of icons");
                            let folder = modal::system_file_picker("folder", fld_title, None)
                                .or_else(|| {
                                    modal::ask_text(
                                        &conn,
                                        screen_num,
                                        win.window,
                                        &mut text,
                                        &mut clip,
                                        &pal,
                                        scale,
                                        fld_title,
                                        i18n::tr("Folder path:"),
                                        "",
                                        &mut repaint,
                                    )
                                });
                            if let Some(fld) = folder {
                                let found = picture::icons_in(Path::new(&fld));
                                if let Some(first) = found.first() {
                                    if let Some(sid) = view.selected_slot.clone() {
                                        assign_icon_to_slot(&mut view, &mut icons, &sid, first);
                                    }
                                } else {
                                    view.status_msg = format!("{}: {fld}", i18n::tr("No items match your filter."));
                                }
                            }
                            dirty = true;
                        }
                        HitTarget::IconReset => {
                            if let Some(sid) = view.selected_slot.clone() {
                                let before = view.choices.clone();
                                let mut ch = BTreeMap::new();
                                ch.insert(sid.clone(), None);
                                match store::save(&ch, &format!("Reset {sid}")) {
                                    Ok(after) => {
                                        view.choices = after;
                                        icons.clear();
                                        let r = apply::after_change(&before, &view.choices, false);
                                        view.status_msg = apply::summary(r.as_ref())
                                            .unwrap_or_else(|| format!("{}: {sid}.", i18n::tr("Reset")));
                                    }
                                    Err(e) => view.status_msg = format!("{}: {e}", i18n::tr("Failed")),
                                }
                                dirty = true;
                            }
                        }
                        HitTarget::IconRestart(aid) => {
                            match apply::restart_app(&aid) {
                                Ok(_) => view.status_msg = format!("{} {aid} ...", i18n::tr("Restart")),
                                Err(e) => view.status_msg = format!("{} {e}", i18n::tr("Restart failed.")),
                            }
                            dirty = true;
                        }
                        // --- Start Button Designer page ---
                        HitTarget::StartLogoCellPaint(idx) => {
                            view.start_logo.status.clear();
                            view.start_logo.paint_cell(idx);
                            view.start_paint_drag = true;
                            dirty = true;
                        }
                        HitTarget::StartLogoSwatch(sw_idx) => {
                            if let Some(&(name, rgb)) = QUICK_SWATCHES.get(sw_idx) {
                                view.start_logo.brush = StartBrush::Color(rgb);
                                view.start_logo.custom_hex = rgb_to_hex(rgb);
                                view.start_logo.status = format!("{}: {}", i18n::tr("Color"), i18n::tr_dyn(name));
                                dirty = true;
                            }
                        }
                        HitTarget::StartLogoBrushKind(kind) => {
                            view.start_logo.brush = match kind {
                                1 => StartBrush::Accent,
                                2 => StartBrush::Ink,
                                3 => StartBrush::Base,
                                4 => StartBrush::Off,
                                _ => StartBrush::Color(hex(&view.start_logo.custom_hex)),
                            };
                            dirty = true;
                        }
                        HitTarget::StartLogoHexField => {
                            view.field_buf = view.start_logo.custom_hex.clone();
                            view.active_field = ActiveField::StartLogoHex;
                            dirty = true;
                        }
                        HitTarget::StartLogoFillAll => {
                            view.start_logo.fill_all();
                            view.start_logo.status =
                                format!("{} — {}", i18n::tr("Fill All"), view.start_logo.brush.describe());
                            dirty = true;
                        }
                        HitTarget::StartLogoMirror => {
                            view.start_logo.mirror_horizontal();
                            view.start_logo.status = i18n::tr("Mirrored logo horizontally.").into();
                            dirty = true;
                        }
                        HitTarget::StartLogoResetDefault => {
                            view.start_logo.reset_to_default();
                            view.start_logo.status = i18n::tr("Reset to NFUA Sky & Gold.").into();
                            dirty = true;
                        }
                        HitTarget::StartLogoCycleHoverColor => {
                            let next = view.start_logo.cycle_hover_color();
                            view.start_logo.status = format!("{}: {}.", i18n::tr("Glow Color"), next.label());
                            dirty = true;
                        }
                        HitTarget::StartLogoPreset(idx) => {
                            if let Some(p) = START_LOGO_PRESETS.get(idx) {
                                view.start_logo.apply_preset_index(idx);
                                view.start_logo.status = format!(
                                    "\"{}\" — {}",
                                    i18n::tr_dyn(p.name),
                                    i18n::tr("Apply to Taskbar")
                                );
                                dirty = true;
                            }
                        }
                        HitTarget::StartLogoToggleHoverGlow => {
                            view.start_logo.hover_glow = !view.start_logo.hover_glow;
                            view.start_logo.pattern_glow_on = view.start_logo.hover_glow;
                            view.start_logo.dirty = true;
                            dirty = true;
                        }
                        HitTarget::StartLogoToggleEffects => {
                            view.start_logo.logo_effects = !view.start_logo.logo_effects;
                            view.start_logo.dirty = true;
                            dirty = true;
                        }
                        HitTarget::StartLogoGlowStrengthSlider => {
                            let frac = ((mx - hb.rect.x) as f32 / hb.rect.w.max(1) as f32).clamp(0.0, 1.0);
                            view.start_logo.hover_glow_strength = (frac * 100.0).round() as u8;
                            view.start_logo.dirty = true;
                            view.start_glow_drag = Some(hb.rect);
                            dirty = true;
                        }
                        HitTarget::StartLogoAnimMode(mode) => {
                            let same = view.start_logo.anim == mode;
                            view.start_logo.anim = mode;
                            view.start_logo.hover_glow_pulse = mode != StartLogoAnim::None;
                            view.start_logo.preview_phase = match mode {
                                StartLogoAnim::None => 0.65,
                                StartLogoAnim::Pulse => {
                                    if same && (view.start_logo.preview_phase - 0.25).abs() < 0.08 {
                                        0.72
                                    } else {
                                        0.25
                                    }
                                }
                                StartLogoAnim::Breathe => {
                                    if same && (view.start_logo.preview_phase - 0.45).abs() < 0.08 {
                                        0.92
                                    } else {
                                        0.45
                                    }
                                }
                            };
                            view.start_logo.dirty = true;
                            dirty = true;
                        }
                        HitTarget::StartLogoPreviewMode(ov) => {
                            let same = view.start_logo.preview_overlay == ov;
                            view.start_logo.preview_overlay = ov;
                            if ov == PreviewOverlay::Clock {
                                view.start_logo.preview_phase = if same {
                                    let next = view.start_logo.preview_phase + 0.125;
                                    if next > 0.99 { 0.15 } else { next }
                                } else {
                                    0.65
                                };
                            }
                            dirty = true;
                        }
                        HitTarget::StartLogoPreviewStripStart => {
                            view.start_logo.preview_overlay =
                                if view.start_logo.preview_overlay == PreviewOverlay::Hover {
                                    PreviewOverlay::Idle
                                } else {
                                    PreviewOverlay::Hover
                                };
                            dirty = true;
                        }
                        HitTarget::StartLogoPreviewBarTheme(mode) => {
                            view.start_logo.preview_bar_dark = match mode {
                                1 => Some(true),
                                0 => Some(false),
                                _ => None,
                            };
                            dirty = true;
                        }
                        HitTarget::StartLogoToggleAdvanced => {
                            view.start_logo_advanced_open = !view.start_logo_advanced_open;
                            dirty = true;
                        }
                        HitTarget::StartLogoToggleBindRule => {
                            view.start_logo.bind_rule_enabled = !view.start_logo.bind_rule_enabled;
                            view.start_logo.dirty = true;
                            dirty = true;
                        }
                        HitTarget::StartLogoRuleMatchBy(by) => {
                            view.start_logo.rule_by = by;
                            view.start_logo.dirty = true;
                            dirty = true;
                        }
                        HitTarget::StartLogoRuleWhenToggle => {
                            view.start_logo.rule_when = match view.start_logo.rule_when {
                                StartRuleWhen::Running => StartRuleWhen::Front,
                                StartRuleWhen::Front => StartRuleWhen::Running,
                            };
                            view.start_logo.dirty = true;
                            dirty = true;
                        }
                        HitTarget::StartLogoRuleValueField => {
                            view.field_buf = view.start_logo.rule_value.clone();
                            view.active_field = ActiveField::StartLogoRuleValue;
                            dirty = true;
                        }
                        HitTarget::StartLogoQuickRule(idx) => {
                            if let Some(ex) = RULE_EXAMPLES.get(idx) {
                                view.start_logo.apply_preset_index(ex.preset_idx);
                                view.start_logo.rule_by = ex.by;
                                view.start_logo.rule_value = ex.value.into();
                                view.start_logo.rule_when = StartRuleWhen::Running;
                                view.start_logo.bind_rule_enabled = true;
                                view.start_logo.dirty = true;
                                let pname = START_LOGO_PRESETS
                                    .get(ex.preset_idx)
                                    .map(|p| i18n::tr_dyn(p.name))
                                    .unwrap_or_else(|| i18n::tr("Custom").into());
                                view.start_logo.status = format!(
                                    "{}: {pname} ({})",
                                    i18n::tr("Example"),
                                    ex.value
                                );
                                dirty = true;
                            }
                        }
                        HitTarget::StartLogoApply => {
                            match view.start_logo.apply_to_taskbar() {
                                Ok(_) => view.start_logo.status = i18n::tr("Start button applied to taskbar.").into(),
                                Err(e) => view.start_logo.status = format!("{}: {e}", i18n::tr("Failed")),
                            }
                            dirty = true;
                        }
                        HitTarget::StartLogoReload => {
                            view.start_logo = StartLogoState::load();
                            view.start_logo.status = i18n::tr("Reverted to saved taskbar logo.").into();
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    view.start_glow_drag = None;
                    view.start_paint_drag = false;
                    if let Some((kind, start_pt, _, _)) = view.canvas.drag.take() {
                        if kind == DragKind::BarMove && view.scene.editable("taskbar") {
                            let (sx, sy) = view.canvas.to_screen(b.event_x as i32, b.event_y as i32);
                            if (sx - start_pt.0).abs() + (sy - start_pt.1).abs() > 40.0 {
                                let dists = [
                                    ("top", sy),
                                    ("bottom", canvas::BASE_H - sy),
                                    ("left", sx),
                                    ("right", canvas::BASE_W - sx),
                                ];
                                let edge = dists
                                    .iter()
                                    .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                                    .map(|(e, _)| *e)
                                    .unwrap_or("bottom");
                                if view.scene.set("taskbar", "edge", json!(edge), false) {
                                    update_live_pending_status(&mut view);
                                    if view.live_sync_on {
                                        live_sync_due = Some(
                                            Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS),
                                        );
                                    }
                                }
                            }
                        }
                        dirty = true;
                    }
                    view.slider_drag = None;
                    if let Some((slot_key, _, _, final_hex)) = view.modern_slider_drag.take() {
                        match modern_palette::set_slot_color(&slot_key, &final_hex) {
                            Ok(saved) => {
                                reload_studio_theme(
                                    &mut view,
                                    &mut theme_cache,
                                    &mut last_theme_sig,
                                    &mut light,
                                    &mut accent_hex,
                                    &mut pal,
                                    &mut text,
                                );
                                let lbl = modern_palette::slot_spec(&slot_key)
                                    .map(|s| s.display_label())
                                    .unwrap_or(&slot_key);
                                view.presets_status =
                                    format!("{lbl}: {}", saved.to_ascii_uppercase());
                            }
                            Err(e) => {
                                pal = Palette::for_mode(light, &accent_hex);
                                view.presets_status = format!("{}: {e}", i18n::tr("Failed"));
                            }
                        }
                        dirty = true;
                    }
                }
                Event::KeyPress(k) if k.event == win.window => {
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let sym = keys.shifted_keysym(k.detail, shift);
                    let base = keys.group0_keysym(k.detail);

                    if ctrl && base == b'q' as u32 {
                        running = false;
                        continue;
                    }
                    if ctrl && base == b'f' as u32 {
                        view.page = PageId::Icons;
                        view.field_buf = view.search_text.clone();
                        view.active_field = ActiveField::IconSearch;
                        dirty = true;
                        continue;
                    }
                    if ctrl && base == b'z' as u32 && view.active_field == ActiveField::None {
                        if view.page == PageId::Desktop {
                            if view.scene.undo().is_some() {
                                update_live_pending_status(&mut view);
                            }
                        } else if let Ok(what) = store::undo() {
                            if !what.is_empty() {
                                view.choices = userlayer::user_choices();
                                icons.clear();
                                view.status_msg = format!("{}: {what}", i18n::tr("Undo"));
                            }
                        }
                        dirty = true;
                        continue;
                    }
                    if ctrl && base == b'y' as u32 && view.page == PageId::Desktop {
                        if view.scene.redo().is_some() {
                            update_live_pending_status(&mut view);
                            dirty = true;
                        }
                        continue;
                    }
                    if sym == XK_F5 {
                        view.catalog = Catalog::load(None, true);
                        view.choices = userlayer::user_choices();
                        view.reload_presets(None);
                        icons.clear();
                        dirty = true;
                        continue;
                    }
                    if sym == XK_ESCAPE {
                        if view.canvas.eyedropper {
                            view.canvas.eyedropper = false;
                            cursors.set(&conn, win.window, CursorKind::Arrow);
                            dirty = true;
                        } else if view.active_field != ActiveField::None {
                            view.active_field = ActiveField::None;
                            dirty = true;
                        }
                        continue;
                    }

                    // Active inline text editing (search, hex, font)
                    if view.active_field != ActiveField::None {
                        if sym == XK_RETURN || sym == XK_KP_ENTER {
                            if commit_active_field(&mut view) {
                                reload_studio_theme(
                                    &mut view,
                                    &mut theme_cache,
                                    &mut last_theme_sig,
                                    &mut light,
                                    &mut accent_hex,
                                    &mut pal,
                                    &mut text,
                                );
                            }
                            if view.live_sync_on && view.scene.pending_count() > 0 {
                                live_sync_due =
                                    Some(Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS));
                            }
                            dirty = true;
                        } else if sym == XK_BACKSPACE {
                            view.field_buf.pop();
                            if view.active_field == ActiveField::IconSearch {
                                view.search_text = view.field_buf.clone();
                                view.grid_scroll = 0;
                            }
                            dirty = true;
                        } else if ctrl && base == b'v' as u32 {
                            if let Some(pasted) =
                                clip.read_text(&conn, win.window, false, Duration::from_millis(150))
                            {
                                let clean: String =
                                    pasted.chars().filter(|c| *c != '\n' && *c != '\r').collect();
                                view.field_buf.push_str(&clean);
                                if view.active_field == ActiveField::IconSearch {
                                    view.search_text = view.field_buf.clone();
                                    view.grid_scroll = 0;
                                }
                                dirty = true;
                            }
                        } else if ctrl && base == b'c' as u32 {
                            clip.set_text(&conn, win.window, view.field_buf.clone());
                        } else if ctrl && base == b'u' as u32 {
                            view.field_buf.clear();
                            if view.active_field == ActiveField::IconSearch {
                                view.search_text.clear();
                            }
                            dirty = true;
                        } else if !ctrl && !k.state.contains(KeyButMask::MOD1) {
                            if let Some(ch) = modal::typed_char(&conn, k.detail, k.state) {
                                view.field_buf.push(ch);
                                if view.active_field == ActiveField::IconSearch {
                                    view.search_text = view.field_buf.clone();
                                    view.grid_scroll = 0;
                                }
                                dirty = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // 6. Coalesced pointer motion (zero drag/hover flicker!)
        if let Some((mx, my)) = last_motion {
            if let Some(rect) = view.start_glow_drag {
                let frac = ((mx - rect.x) as f32 / rect.w.max(1) as f32).clamp(0.0, 1.0);
                view.start_logo.hover_glow_strength = (frac * 100.0).round() as u8;
                view.start_logo.dirty = true;
                dirty = true;
            } else if view.start_paint_drag {
                if let Some(hb) = view.hit_test(mx, my) {
                    if let HitTarget::StartLogoCellPaint(idx) = hb.target {
                        view.start_logo.paint_cell(idx);
                        dirty = true;
                    }
                }
            } else if let Some((slot_key, ch, rect, _)) = view.modern_slider_drag.clone() {
                let next_hex = compute_modern_slider_hex(&view, &slot_key, ch, rect, mx);
                view.modern_slider_drag = Some((slot_key.clone(), ch, rect, next_hex.clone()));
                pal = preview_modern_slot_palette(&view, light, &slot_key, &next_hex);
                dirty = true;
            } else if let Some((part, key, ch, rect)) = view.slider_drag.clone() {
                apply_slider_x(&mut view, &part, &key, ch, rect, mx, true);
                if view.live_sync_on {
                    live_sync_due = Some(Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS));
                }
                dirty = true;
            } else if let Some((kind, start_pt, start_val, merged)) = view.canvas.drag {
                let (sx, sy) = view.canvas.to_screen(mx, my);
                let dx = sx - start_pt.0;
                let dy = sy - start_pt.1;
                let changed = match kind {
                    DragKind::BarSize if view.scene.editable("taskbar") => {
                        let delta = match view.scene.get_str("taskbar", "edge", "bottom").as_str() {
                            "top" => dy,
                            "left" => dx,
                            "right" => -dx,
                            _ => -dy,
                        };
                        let nv = (start_val as f32 + delta).round().clamp(24.0, 200.0) as i64;
                        view.scene.set("taskbar", "height", json!(nv), merged)
                    }
                    DragKind::Title if view.scene.editable("frames") => {
                        let nv = (start_val as f32 + 2.0 * dy).round().clamp(40.0, 120.0) as i64;
                        view.scene.set("frames", "title_height", json!(nv), merged)
                    }
                    DragKind::Gap if view.scene.editable("taskbar") => {
                        let d = if CanvasState::vertical(&view.scene) { dy } else { dx };
                        let nv = (start_val as f32 + d).round().clamp(0.0, 100.0) as i64;
                        view.scene.set("taskbar", "tasks.gap", json!(nv), merged)
                    }
                    DragKind::MenuW if view.scene.editable("startmenu") => {
                        let d = if view.scene.get_str("taskbar", "edge", "bottom") == "right" {
                            -dx
                        } else {
                            dx
                        };
                        let nv = (start_val as f32 + d).round().clamp(360.0, 1000.0) as i64;
                        view.scene.set("startmenu", "width", json!(nv), merged)
                    }
                    DragKind::MenuH if view.scene.editable("startmenu") => {
                        let edge = view.scene.get_str("taskbar", "edge", "bottom");
                        let d = if matches!(edge.as_str(), "top" | "left" | "right") {
                            dy
                        } else {
                            -dy
                        };
                        let nv = (start_val as f32 + d).round().clamp(380.0, 1400.0) as i64;
                        view.scene.set("startmenu", "height", json!(nv), merged)
                    }
                    DragKind::Corner if view.scene.editable("frames") => {
                        let nv = (start_val as f32 - dx / 4.0).round().clamp(0.0, 12.0) as i64;
                        view.scene.set("frames", "corner_radius", json!(nv), merged)
                    }
                    DragKind::NotesW if view.scene.editable("notes") => {
                        let nv = (start_val as f32 - dx).round().clamp(320.0, 640.0) as i64;
                        view.scene.set("notes", "panel_width", json!(nv), merged)
                    }
                    DragKind::Thumb if view.scene.editable("alttab") => {
                        let nv = (start_val as f32 + dy).round().clamp(48.0, 400.0) as i64;
                        view.scene.set("alttab", "thumb_height", json!(nv), merged)
                    }
                    _ => false,
                };
                if changed {
                    view.canvas.drag = Some((kind, start_pt, start_val, true));
                    update_live_pending_status(&mut view);
                    if view.live_sync_on {
                        live_sync_due =
                            Some(Instant::now() + Duration::from_millis(SYNC_DEBOUNCE_MS));
                    }
                    dirty = true;
                }
            } else {
                let next_hover = view
                    .hit_test(mx, my)
                    .filter(|hb| hb.enabled)
                    .map(|hb| hb.target.clone());
                let cursor_kind = if view.canvas.eyedropper {
                    CursorKind::Crosshair
                } else {
                    match &next_hover {
                        Some(HitTarget::LiveCanvas) => {
                            let (sx, sy) = view.canvas.to_screen(mx, my);
                            match view.canvas.handle_at(&view.scene, sx, sy) {
                                Some(DragKind::BarSize) => {
                                    if CanvasState::vertical(&view.scene) {
                                        CursorKind::ResizeEW
                                    } else {
                                        CursorKind::ResizeNS
                                    }
                                }
                                Some(DragKind::Gap) => {
                                    if CanvasState::vertical(&view.scene) {
                                        CursorKind::ResizeNS
                                    } else {
                                        CursorKind::ResizeEW
                                    }
                                }
                                Some(DragKind::Title | DragKind::Thumb | DragKind::MenuH) => {
                                    CursorKind::ResizeNS
                                }
                                Some(DragKind::MenuW | DragKind::NotesW) => CursorKind::ResizeEW,
                                Some(DragKind::Corner) => CursorKind::ResizeNESW,
                                Some(DragKind::BarMove) => CursorKind::Grab,
                                None => CursorKind::Arrow,
                            }
                        }
                        Some(
                            HitTarget::IconSearch
                            | HitTarget::ModernSlotHex(_)
                            | HitTarget::PropHexField(_, _)
                            | HitTarget::PropFontField(_, _)
                            | HitTarget::StartLogoHexField
                            | HitTarget::StartLogoRuleValueField,
                        ) => CursorKind::Text,
                        Some(
                            HitTarget::Tab(_)
                            | HitTarget::DismissToast
                            | HitTarget::ShellStyleToggle(_)
                            | HitTarget::ModernPaletteCard(_)
                            | HitTarget::ModernColorSlot(_)
                            | HitTarget::ModernColorResetAll
                            | HitTarget::ModernSlotSlider(_, _)
                            | HitTarget::ModernSlotReset(_)
                            | HitTarget::ModernSlotClose
                            | HitTarget::ThemeCard(_)
                            | HitTarget::ThemeCardApply(_)
                            | HitTarget::PresetRow(_)
                            | HitTarget::PresetNew
                            | HitTarget::PresetImport
                            | HitTarget::LookCombo(_)
                            | HitTarget::LookApply
                            | HitTarget::LookSave
                            | HitTarget::PresetApply
                            | HitTarget::PresetCompare
                            | HitTarget::PresetEdit
                            | HitTarget::PresetDuplicate
                            | HitTarget::PresetRename
                            | HitTarget::PresetExport
                            | HitTarget::PresetDelete
                            | HitTarget::PresetRollback
                            | HitTarget::ToggleDetails
                            | HitTarget::LiveCheckStart
                            | HitTarget::LiveCheckNotes
                            | HitTarget::LiveCheckAlttab
                            | HitTarget::LiveCheckSync
                            | HitTarget::LiveSelectElement(_)
                            | HitTarget::LiveUndo
                            | HitTarget::LiveRedo
                            | HitTarget::LiveApply
                            | HitTarget::LiveRollback
                            | HitTarget::LiveSavePreset
                            | HitTarget::LiveReload
                            | HitTarget::PropChoice(_, _)
                            | HitTarget::PropChoiceValue(_, _, _)
                            | HitTarget::PropBool(_, _)
                            | HitTarget::PropOwnColour(_, _)
                            | HitTarget::IconFilterSet(_)
                            | HitTarget::IconTile(_)
                            | HitTarget::IconChange
                            | HitTarget::IconPickFolder
                            | HitTarget::IconReset
                            | HitTarget::IconRestart(_)
                            | HitTarget::StartLogoCellPaint(_)
                            | HitTarget::StartLogoSwatch(_)
                            | HitTarget::StartLogoBrushKind(_)
                            | HitTarget::StartLogoFillAll
                            | HitTarget::StartLogoResetDefault
                            | HitTarget::StartLogoMirror
                            | HitTarget::StartLogoCycleHoverColor
                            | HitTarget::StartLogoPreset(_)
                            | HitTarget::StartLogoToggleHoverGlow
                            | HitTarget::StartLogoToggleEffects
                            | HitTarget::StartLogoGlowStrengthSlider
                            | HitTarget::StartLogoAnimMode(_)
                            | HitTarget::StartLogoPreviewMode(_)
                            | HitTarget::StartLogoPreviewStripStart
                            | HitTarget::StartLogoPreviewBarTheme(_)
                            | HitTarget::StartLogoToggleAdvanced
                            | HitTarget::StartLogoToggleBindRule
                            | HitTarget::StartLogoRuleMatchBy(_)
                            | HitTarget::StartLogoRuleWhenToggle
                            | HitTarget::StartLogoQuickRule(_)
                            | HitTarget::StartLogoApply
                            | HitTarget::StartLogoReload,
                        ) => CursorKind::Pointer,
                        _ => CursorKind::Arrow,
                    }
                };
                cursors.set(&conn, win.window, cursor_kind);
                if next_hover != view.hover {
                    view.hover = next_hover;
                    dirty = true;
                }
            }
        }

        if !running || STOP.load(Ordering::Relaxed) {
            break;
        }

        if dirty {
            view.render(&mut surf, &mut text, &mut icons, &pal, scale);
            if view.settle_scrolls() {
                view.render(&mut surf, &mut text, &mut icons, &pal, scale);
            }
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
            dirty = false;
        }

        if !running || STOP.load(Ordering::Relaxed) {
            break;
        }

        // 7. Zero-CPU poll wait
        // Connected IPC clients whose request line has not arrived yet are polled too, so an
        // infinite idle wait never strands a half-received command.
        let mut pfds = vec![
            libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: ipc_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd {
                fd: theme_watch.as_ref().map(FileWatcher::as_raw_fd).unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if let Some(srv) = server.as_ref() {
            pfds.extend(
                srv.client_fds()
                    .into_iter()
                    .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }),
            );
        }
        let mut timeout_ms = idle_timeout_ms(
            live_sync_due.map(|d| d.saturating_duration_since(Instant::now())),
            wake.is_some(),
            theme_watch.is_some(),
        );
        if pfds.len() > 4 {
            // A silent connected client must still hit the server's idle-client timeout.
            timeout_ms = if timeout_ms < 0 { 1000 } else { timeout_ms.min(1000) };
        }
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc > 0 && (pfds[2].revents & libc::POLLIN) != 0 {
            if let Some(w) = &wake {
                w.drain();
            }
        }
        if rc > 0 && (pfds[3].revents & libc::POLLIN) != 0 {
            if let Some(w) = theme_watch.as_mut() {
                if !w.drain_changes().is_empty() {
                    theme_check_now = true;
                }
            }
        }
    }

    // Persist outer window geometry cleanly on exit
    if let Some(store) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window)
        {
            let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
    surf.release(&conn);
    cursors.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    0
}

fn window_root_origin(conn: &RustConnection, root: Window, win: Window) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}

fn sample_surface_rgb(surf: &ShmSurface, x: i32, y: i32) -> Option<(u8, u8, u8)> {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h {
        return None;
    }
    let off = ((y * w + x) * 4) as usize;
    let px = surf.pixels();
    if off + 3 >= px.len() {
        return None;
    }
    // BGRA in ShmSurface
    Some((px[off + 2], px[off + 1], px[off]))
}

const PENDING_SUFFIX: &str = " not on the desktop yet.";
const NO_PENDING: &str = "No changes waiting: the picture matches the desktop.";

/// Status line for `n` pending scene changes; `None` keeps `current` (an unrelated message).
fn pending_status_text(n: usize, current: &str) -> Option<String> {
    let suffix = i18n::tr(PENDING_SUFFIX);
    if n > 0 {
        if i18n::current_locale() == "en" {
            Some(format!("{n} change{}{PENDING_SUFFIX}", if n == 1 { "" } else { "s" }))
        } else {
            Some(format!("{n} {}{suffix}", i18n::tr("Changes").to_lowercase()))
        }
    } else if current.ends_with(suffix) || current.ends_with(PENDING_SUFFIX) {
        // Undo took the last change back: a stale "1 change not on the desktop yet." misleads.
        Some(i18n::tr(NO_PENDING).to_string())
    } else {
        None
    }
}

fn update_live_pending_status(view: &mut StudioView) {
    if view.live_syncing {
        return;
    }
    if let Some(msg) = pending_status_text(view.scene.pending_count(), &view.live_status) {
        view.live_status = msg;
    }
}

fn nudge_int_prop(view: &mut StudioView, part: &str, key: &str, delta: i64) {
    let spec = scene::element_spec(&view.canvas.selected);
    let Some(prop) = spec.props.iter().find(|p| p.part == part && p.key == key) else {
        return;
    };
    let PropKind::Int(lo, hi) = prop.kind else {
        return;
    };
    let cur = if part == "taskbar" && key == "height" && view.scene.get(part, key).as_i64().is_none() {
        view.scene.taskbar_thickness() as i64
    } else {
        view.scene.get_i64(part, key, lo)
    };
    let next = cur.saturating_add(delta).clamp(lo.min(hi), hi);
    if let Some(bad) = scene::pair_problem(&view.scene.values, part, key, &json!(next)) {
        view.live_status = format!("{key}: {bad}");
        return;
    }
    if view.scene.set(part, key, json!(next), false) {
        update_live_pending_status(view);
    }
}

fn apply_slider_x(
    view: &mut StudioView,
    part: &str,
    key: &str,
    ch: char,
    rect: Rect,
    mx: i32,
    merge: bool,
) {
    let frac = ((mx - rect.x) as f32 / rect.w.max(1) as f32).clamp(0.0, 1.0);
    let cur_hex = view.scene.get_str(part, key, "#0078d7");
    let (mut h, mut s, mut l) = hex_to_hsl(&cur_hex);
    match ch {
        'h' => h = (frac * 359.0).round(),
        's' => s = (frac * 100.0).round(),
        'l' => l = (frac * 100.0).round(),
        _ => return,
    }
    let next_hex = hsl_to_hex(h, s, l);
    if view.scene.set(part, key, json!(next_hex), merge) {
        update_live_pending_status(view);
    }
}

fn reload_studio_theme(
    view: &mut StudioView,
    theme_cache: &mut ThemeCache,
    last_theme_sig: &mut Option<FileSig>,
    light: &mut bool,
    accent_hex: &mut String,
    pal: &mut Palette,
    text: &mut TextEngine,
) {
    let _ = theme_cache.refresh();
    *last_theme_sig = config::signature(&shell_theme::theme_file());
    let snap = shell_theme::current_theme();
    text.set_mode(TextMode::from(snap.font_smoothing));
    *light = resolve_light(&view.theme_setting);
    *accent_hex = snap.accent;
    *pal = Palette::for_mode(*light, accent_hex);
    view.refresh_live_theme_state();
}

fn preview_modern_slot_palette(
    view: &StudioView,
    light: bool,
    slot_key: &str,
    hex_val: &str,
) -> Palette {
    let eff_accent = if slot_key == "accent" {
        hex_val
    } else {
        &view.live_accent
    };
    let mut overrides = view.live_custom_colors.clone();
    if slot_key != "accent" {
        overrides.insert(slot_key.to_string(), json!(hex_val));
    }
    Palette::resolve(light, view.live_modern_palette, eff_accent, &overrides)
}

fn compute_modern_slider_hex(
    view: &StudioView,
    slot_key: &str,
    ch: char,
    rect: Rect,
    mx: i32,
) -> String {
    let frac = ((mx - rect.x) as f32 / rect.w.max(1) as f32).clamp(0.0, 1.0);
    let cur_hex = view.effective_modern_slot_hex(slot_key);
    let (mut h, mut s, mut l) = hex_to_hsl(&cur_hex);
    match ch {
        'h' => h = (frac * 359.0).round(),
        's' => s = (frac * 100.0).round(),
        'l' => l = (frac * 100.0).round(),
        _ => return cur_hex,
    }
    hsl_to_hex(h, s, l)
}

fn commit_active_field(view: &mut StudioView) -> bool {
    match std::mem::replace(&mut view.active_field, ActiveField::None) {
        ActiveField::None => false,
        ActiveField::IconSearch => {
            view.search_text = view.field_buf.clone();
            false
        }
        ActiveField::ModernSlotHex(slot_key) => {
            let mut t = view.field_buf.trim().to_string();
            if !t.starts_with('#') {
                t.insert(0, '#');
            }
            if let Some(norm) = shell_theme::parse_hex(&t) {
                match modern_palette::set_slot_color(&slot_key, &norm) {
                    Ok(saved) => {
                        let lbl = modern_palette::slot_spec(&slot_key)
                            .map(|s| s.display_label())
                            .unwrap_or(&slot_key);
                        view.presets_status =
                            format!("{lbl}: {}", saved.to_ascii_uppercase());
                        true
                    }
                    Err(e) => {
                        view.presets_status = format!("{}: {e}", i18n::tr("Failed"));
                        false
                    }
                }
            } else {
                view.presets_status = i18n::tr("Invalid color: enter #rrggbb (e.g. #3898ff).").into();
                false
            }
        }
        ActiveField::PropHex(part, key) => {
            let mut t = view.field_buf.trim().to_string();
            if !t.starts_with('#') {
                t.insert(0, '#');
            }
            if let Some(norm) = shell_theme::parse_hex(&t) {
                if view.scene.set(&part, &key, json!(norm), false) {
                    update_live_pending_status(view);
                }
            } else if i18n::current_locale() == "en" {
                // Typos used to vanish without a word: say why nothing changed.
                view.live_status = format!(
                    "Not a colour: \"{}\". Enter #rrggbb (for example #3898ff).",
                    view.field_buf.trim()
                );
            } else {
                view.live_status = i18n::tr("Invalid color: enter #rrggbb (e.g. #3898ff).").into();
            }
            false
        }
        ActiveField::PropFont(part, key) => {
            let t = view.field_buf.trim().to_string();
            if !t.is_empty() && t.chars().count() <= 100 {
                if view.scene.set(&part, &key, json!(t), false) {
                    update_live_pending_status(view);
                }
            } else {
                view.live_status = i18n::tr("A font needs a name of 1 to 100 characters.").into();
            }
            false
        }
        ActiveField::StartLogoHex => {
            let mut t = view.field_buf.trim().to_string();
            if !t.starts_with('#') {
                t.insert(0, '#');
            }
            if let Some(norm) = shell_theme::parse_hex(&t) {
                let rgb = hex(&norm);
                view.start_logo.brush = StartBrush::Color(rgb);
                view.start_logo.custom_hex = norm.clone();
                view.start_logo.status = format!("{}: {}", i18n::tr("Color"), norm.to_ascii_uppercase());
            } else {
                view.start_logo.status = i18n::tr("Invalid color: enter #rrggbb (e.g. #3898ff).").into();
            }
            false
        }
        ActiveField::StartLogoRuleValue => {
            let t = view.field_buf.trim().to_string();
            if t.chars().count() <= 260 {
                view.start_logo.rule_value = t;
                view.start_logo.dirty = true;
            } else {
                view.start_logo.status = i18n::tr("App name must be 260 characters or fewer.").into();
            }
            false
        }
    }
}

fn build_menu_items(view: &StudioView, idx: usize) -> Vec<MenuItem> {
    let ro = view.gate_text.is_some();
    match idx {
        0 => vec![
            MenuItem::action("file.import_pack", i18n::tr("Import icon pack...")).with_enabled(!ro),
            MenuItem::action("file.export_pack", i18n::tr("Export my icons as a pack...")),
            MenuItem::Separator,
            MenuItem::action("file.guide", i18n::tr("Save the icon pack guide...")),
            MenuItem::Separator,
            MenuItem::action("file.exit", i18n::tr("Exit")).with_shortcut("Ctrl+Q"),
        ],
        1 => vec![
            MenuItem::action("edit.undo", i18n::tr("Undo last change"))
                .with_shortcut("Ctrl+Z")
                .with_enabled(!ro || view.page == PageId::Desktop),
            MenuItem::action("edit.redo", i18n::tr("Redo"))
                .with_shortcut("Ctrl+Y")
                .with_enabled(view.page == PageId::Desktop && !view.scene.redo_stack.is_empty()),
            MenuItem::Separator,
            MenuItem::action("edit.change", i18n::tr("Change icon...")).with_enabled(!ro),
            MenuItem::action("edit.reset", i18n::tr("Reset icon")).with_enabled(!ro),
            MenuItem::action("edit.reset_area", i18n::tr("Reset icons in this group...")).with_enabled(!ro),
            MenuItem::action("edit.reset_all", i18n::tr("Reset all icons...")).with_enabled(!ro),
            MenuItem::Separator,
            MenuItem::action("edit.find", i18n::tr("Find")).with_shortcut("Ctrl+F"),
        ],
        2 => {
            let theme_sub = vec![
                MenuItem::action("view.theme.follow", i18n::tr("Follow the Apps Setting")).with_mark(
                    if view.theme_setting == "follow" { MenuMark::Radio } else { MenuMark::None },
                ),
                MenuItem::action("view.theme.light", i18n::tr("Light")).with_mark(
                    if view.theme_setting == "light" { MenuMark::Radio } else { MenuMark::None },
                ),
                MenuItem::action("view.theme.dark", i18n::tr("Dark")).with_mark(
                    if view.theme_setting == "dark" { MenuMark::Radio } else { MenuMark::None },
                ),
            ];
            vec![
                MenuItem::submenu(i18n::tr("Theme"), theme_sub),
                MenuItem::action("view.refresh", i18n::tr("Refresh")).with_shortcut("F5"),
            ]
        }
        _ => vec![
            MenuItem::action("help.shortcuts", i18n::tr("Keyboard Shortcuts")),
            MenuItem::Separator,
            MenuItem::action(
                "help.about",
                format!("{}: {}", i18n::tr("About"), i18n::tr(DISPLAY_NAME)),
            ),
        ],
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_menu_action(
    action_id: &str,
    view: &mut StudioView,
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    surf: &mut ShmSurface,
    win: &window_geom::ZeroFlickerWindow,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    icons: &mut IconLoader,
    light: &mut bool,
    accent_hex: &str,
    pal: &mut Palette,
    scale: f32,
    running: &mut bool,
) {
    match action_id {
        "file.exit" => *running = false,
        "file.guide" => {
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            };
            let g_title = i18n::tr("Save the icon pack guide");
            let dest = modal::system_file_picker("save", g_title, Some("icon-pack-guide.html"))
                .or_else(|| {
                    modal::ask_text(
                        conn,
                        screen_num,
                        parent,
                        text,
                        clip,
                        pal,
                        scale,
                        g_title,
                        i18n::tr("Destination HTML path:"),
                        &paths::home_dir().join("icon-pack-guide.html").to_string_lossy(),
                        &mut repaint,
                    )
                });
            if let Some(p) = dest {
                match guide::write_guide(&view.catalog, Path::new(&p)) {
                    Ok(()) => view.status_msg = format!("{}: {p}", i18n::tr("Saved")),
                    Err(e) => view.status_msg = format!("{}: {e}", i18n::tr("Failed")),
                }
            }
        }
        "file.export_pack" => {
            if view.choices.is_empty() {
                view.status_msg =
                    i18n::tr("You have not chosen any icon yet: there is nothing to export.").into();
                return;
            }
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            };
            let exp_i_title = i18n::tr("Export my icons");
            if let Some(name) = modal::ask_text(
                conn,
                screen_num,
                parent,
                text,
                clip,
                pal,
                scale,
                exp_i_title,
                i18n::tr("Name of the pack:"),
                i18n::tr("My icons"),
                &mut repaint,
            ) {
                let def = format!("{}.zip", name.replace(' ', "-"));
                let dest = modal::system_file_picker(
                    "save",
                    i18n::tr("Export my icons"),
                    Some(&def),
                )
                .or_else(|| {
                    modal::ask_text(
                        conn,
                        screen_num,
                        parent,
                        text,
                        clip,
                        pal,
                        scale,
                        exp_i_title,
                        i18n::tr("Save zip path:"),
                        &paths::home_dir().join(&def).to_string_lossy(),
                        &mut repaint,
                    )
                });
                if let Some(dp) = dest {
                    match packs::export_pack(Path::new(&dp), &name, "", None) {
                        Ok(res) => {
                            let n = res.get("slots").and_then(Value::as_u64).unwrap_or(0);
                            view.status_msg = format!("{n}: {dp}");
                        }
                        Err(e) => view.status_msg = format!("{}: {e}", i18n::tr("Failed")),
                    }
                }
            }
        }
        "file.import_pack" => {
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            };
            let imp_i_title = i18n::tr("Import icon pack");
            let src = modal::system_file_picker("open", imp_i_title, None).or_else(|| {
                modal::ask_text(
                    conn,
                    screen_num,
                    parent,
                    text,
                    clip,
                    pal,
                    scale,
                    imp_i_title,
                    i18n::tr("Pack folder or .zip path:"),
                    "",
                    &mut repaint,
                )
            });
            if let Some(sp) = src {
                let path = Path::new(&sp);
                let target = if path.file_name().and_then(|s| s.to_str()) == Some(packs::LIST_NAME) {
                    path.parent().unwrap_or(path)
                } else {
                    path
                };
                match packs::plan_import(target, &view.catalog) {
                    Ok(mut plan) => match packs::apply_import(&mut plan) {
                        Ok(res) => {
                            view.choices = userlayer::user_choices();
                            icons.clear();
                            let n = res.get("set").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
                            let pk = res.get("pack").and_then(Value::as_str).unwrap_or("");
                            view.status_msg = format!("{}: {pk} ({n})", i18n::tr("Done"));
                        }
                        Err(e) => view.status_msg = format!("{}: {e}", i18n::tr("Failed")),
                    },
                    Err(e) => view.status_msg = format!("{}: {e}", i18n::tr("Failed")),
                }
            }
        }
        "edit.undo" => {
            if view.page == PageId::Desktop {
                if view.scene.undo().is_some() {
                    update_live_pending_status(view);
                }
            } else if let Ok(what) = store::undo() {
                if !what.is_empty() {
                    view.choices = userlayer::user_choices();
                    icons.clear();
                    view.status_msg = format!("{}: {what}", i18n::tr("Undo"));
                } else {
                    view.status_msg = i18n::tr("There is nothing to undo.").into();
                }
            }
        }
        "edit.redo" => {
            if view.page == PageId::Desktop && view.scene.redo().is_some() {
                update_live_pending_status(view);
            }
        }
        "edit.change" => {
            pick_and_assign_icon(
                view, conn, screen_num, parent, surf, win, text, clip, icons, pal, scale,
            );
        }
        "edit.reset" => {
            if let Some(sid) = view.selected_slot.clone() {
                let mut ch = BTreeMap::new();
                ch.insert(sid.clone(), None);
                if store::save(&ch, &format!("Reset {sid}")).is_ok() {
                    view.choices = userlayer::user_choices();
                    icons.clear();
                    view.status_msg = format!("{}: {sid}.", i18n::tr("Reset"));
                }
            }
        }
        "edit.reset_area" | "edit.reset_all" => {
            let ids = if action_id == "edit.reset_all"
                || (view.selected_area.is_none() && view.selected_app.is_none())
            {
                view.choices.keys().cloned().collect::<Vec<_>>()
            } else {
                view.catalog.chosen_in(
                    if view.selected_app.is_some() { None } else { view.selected_area.as_deref() },
                    view.selected_app.as_deref(),
                    &view.choices,
                )
            };
            if ids.is_empty() {
                view.status_msg = i18n::tr("No custom icons to reset in this group.").into();
                return;
            }
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            };
            let heading = format!("{} ({})", i18n::tr("Reset icons"), ids.len());
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                parent,
                text,
                scale,
                *light,
                &ConfirmOpts {
                    title: i18n::tr("Reset icons"),
                    heading: &heading,
                    body: i18n::tr("A backup is saved first so Roll back can restore your previous look."),
                    confirm_label: i18n::tr("Reset"),
                    cancel_label: i18n::tr("Cancel"),
                    danger: true,
                },
                &mut repaint,
            );
            if ok {
                let mut ch = BTreeMap::new();
                for sid in &ids {
                    ch.insert(sid.clone(), None);
                }
                if store::save(&ch, "Reset icons").is_ok() {
                    view.choices = userlayer::user_choices();
                    icons.clear();
                    view.status_msg = format!("{} ({}).", i18n::tr("Reset icons"), ids.len());
                }
            }
        }
        "edit.find" => {
            view.page = PageId::Icons;
            view.field_buf = view.search_text.clone();
            view.active_field = ActiveField::IconSearch;
        }
        "view.theme.follow" | "view.theme.light" | "view.theme.dark" => {
            let val = action_id.strip_prefix("view.theme.").unwrap_or("follow");
            view.theme_setting = val.to_string();
            let mut ch = Map::new();
            ch.insert("theme".into(), json!(val));
            let _ = config::merge_write(&cfg_path(), &ch, &[], true);
            *light = resolve_light(val);
            *pal = Palette::for_mode(*light, accent_hex);
            icons.clear();
        }
        "view.refresh" => {
            view.catalog = Catalog::load(None, true);
            view.choices = userlayer::user_choices();
            view.reload_presets(None);
            icons.clear();
        }
        "help.shortcuts" => {
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            };
            dialogs::show_shortcuts_dialog(
                conn,
                screen_num,
                parent,
                text,
                scale,
                *light,
                i18n::tr("Keyboard Shortcuts"),
                &[(
                    i18n::tr("Studio"),
                    &[
                        ("Ctrl+F", i18n::tr("Focus icon search")),
                        ("Ctrl+Z", i18n::tr("Undo last change")),
                        ("Ctrl+Y", i18n::tr("Redo change on Desktop tab")),
                        ("F5", i18n::tr("Reload icon catalog and choices")),
                        ("Ctrl+Q", i18n::tr("Exit NFUA Studio")),
                    ],
                )],
                &mut repaint,
            );
        }
        "help.about" => {
            let mut repaint = || {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            };
            dialogs::show_about_dialog(
                conn,
                screen_num,
                parent,
                text,
                scale,
                *light,
                &AboutInfo {
                    app_name: i18n::tr(DISPLAY_NAME),
                    version: VERSION,
                    summary: i18n::tr("Personalization editor for NFUA OS themes, desktop settings, and icon slots."),
                    bullets: &[
                        i18n::tr("Themes & Presets: switch dark or light looks and save or restore appearance presets"),
                        i18n::tr("Desktop & Bar editor with live miniature preview, colour pickers, and rollback"),
                        i18n::tr("Customize app and shell icon slots, preview at multiple sizes, and import or export packs"),
                    ],
                    shortcuts: &[
                        ("Ctrl+F", i18n::tr("Focus icon search")),
                        ("Ctrl+Z", i18n::tr("Undo last change")),
                        ("Ctrl+Y", i18n::tr("Redo change on Desktop tab")),
                        ("F5", i18n::tr("Reload icon catalog and choices")),
                    ],
                    footer: "NFUA OS",
                },
                &mut repaint,
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn pick_and_assign_icon(
    view: &mut StudioView,
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    surf: &mut ShmSurface,
    win: &window_geom::ZeroFlickerWindow,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    icons: &mut IconLoader,
    pal: &Palette,
    scale: f32,
) {
    let Some(sid) = view.selected_slot.clone() else {
        return;
    };
    if view.gate_text.is_some() {
        return;
    }
    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };
    let dlg_title = format!("{} - {sid}", i18n::tr("Change icon...").trim_end_matches("..."));
    let path = modal::system_file_picker("open", &dlg_title, None)
        .or_else(|| {
            modal::ask_text(
                conn,
                screen_num,
                parent,
                text,
                clip,
                pal,
                scale,
                &dlg_title,
                i18n::tr("SVG or PNG file path:"),
                "",
                &mut repaint,
            )
        });
    if let Some(p) = path {
        let ic = picture::locate(Path::new(&p));
        assign_icon_to_slot(view, icons, &sid, &ic);
    }
}

fn assign_icon_to_slot(
    view: &mut StudioView,
    icons: &mut IconLoader,
    sid: &str,
    ic: &picture::IconRef,
) {
    let Some(slot) = view.catalog.get(sid).cloned() else {
        return;
    };
    let msgs = picture::check(ic, &slot.sizes, slot.tint);
    if picture::worst(&msgs) == "error" {
        let first_err = msgs
            .iter()
            .find(|(l, _)| l == "error")
            .map(|(_, t)| t.as_str())
            .unwrap_or("invalid picture");
        view.status_msg = format!("{}: {first_err}", i18n::tr("Failed"));
        return;
    }
    let before = view.choices.clone();
    match picture::adopt(ic, sid) {
        Ok((source, _)) => {
            let mut ch = BTreeMap::new();
            ch.insert(
                sid.to_string(),
                Some(userlayer::ChoiceEntry { source, tint: None }),
            );
            match store::save(&ch, &format!("Change {sid}")) {
                Ok(after) => {
                    view.choices = after;
                    icons.clear();
                    let r = apply::after_change(&before, &view.choices, false);
                    view.status_msg = apply::summary(r.as_ref())
                        .unwrap_or_else(|| format!("{}: {sid}.", i18n::tr("Saved")));
                }
                Err(e) => view.status_msg = format!("{}: {e}", i18n::tr("Failed")),
            }
        }
        Err(e) => view.status_msg = format!("{}: {e}", i18n::tr("Failed")),
    }
}

fn build_live_status(view: &StudioView, light: bool) -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(true));
    st.insert("slots".into(), json!(view.catalog.len()));
    st.insert("shown".into(), json!(view.visible_slots().len()));
    st.insert("counts".into(), json!(view.catalog.counts(&view.choices)));
    st.insert("selected".into(), json!(view.selected_slot));
    st.insert("filter".into(), json!(view.filter));
    st.insert("search".into(), json!(view.search_text));
    st.insert("area".into(), json!(view.selected_area));
    st.insert("app".into(), json!(view.selected_app));
    st.insert("gate".into(), json!(view.gate_text));
    st.insert("library_reads_it".into(), json!(true));
    st.insert("file".into(), json!(userlayer::user_file().to_string_lossy()));
    st.insert("painted".into(), json!(true));
    st.insert("tiles_painted".into(), json!(view.tiles_painted));
    st.insert("page".into(), json!(view.page.as_str()));
    st.insert("dev".into(), json!(view.dev));
    st.insert("presets_busy".into(), json!(view.presets_busy));
    st.insert(
        "live".into(),
        json!({
            "loaded": view.live_loaded,
            "selected": view.canvas.selected,
            "pending": view.scene.pending(),
            "undo": view.scene.undo_stack.len(),
            "redo": view.scene.redo_stack.len(),
            "live": view.live_sync_on,
            "syncing": view.live_syncing,
            "paints": view.canvas.paints,
        }),
    );
    st.insert("theme".into(), json!(if light { "light" } else { "dark" }));
    st.insert("theme_which".into(), json!("apps"));
    st.insert("theme_setting".into(), json!(view.theme_setting));
    st.insert("ui_style".into(), json!(view.live_ui_style.as_str()));
    st.insert(
        "modern_palette".into(),
        json!(view.live_modern_palette.as_str()),
    );
    st.insert(
        "modern_colors".into(),
        Value::Object(view.live_custom_colors.clone()),
    );
    st
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    std::process::exit(dispatch(&args));
}

fn dispatch(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{}", help_text());
        return 0;
    }
    if matches!(args.first().map(String::as_str), Some("--version")) {
        println!("{APP} {VERSION}");
        return 0;
    }
    if let Some(first) = args.first() {
        if cli::HOOKS.contains(&first.as_str()) {
            let sock = ipc::socket_path(APP, false);
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            if let Some(rc) = cli::run_hooks(
                args,
                APP,
                &key_table(),
                Some(&sock),
                &cfg_path(),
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
    if matches!(args.first().map(String::as_str), Some("--quit")) {
        let sock = ipc::socket_path(APP, false);
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return 0;
    }

    const PRESET_FLAGS: &[&str] = &[
        "--presets",
        "--snapshot",
        "--apply-preset",
        "--roll-back",
        "--save-preset",
        "--import-preset",
        "--export-preset",
        "--apply",
        "--export",
        "--import",
        "--icon-looks",
        "--apply-look",
    ];
    if args.iter().any(|a| PRESET_FLAGS.contains(&a.as_str())) {
        return cmd_presets(args);
    }

    const CATALOG_FLAGS: &[&str] = &[
        "--list",
        "--check",
        "--guide",
        "--export-pack",
        "--import-pack",
        "--assign",
        "--reset",
        "--reset-area",
        "--reset-all",
        "--undo",
    ];
    if args.iter().any(|a| CATALOG_FLAGS.contains(&a.as_str())) {
        let cat = Catalog::load(None, true);
        if args.iter().any(|a| a == "--list") {
            if !args.iter().any(|a| a == "--json") {
                return fail("--list needs --json (the only output form)", cli::USAGE);
            }
            let flt = match opt_value(args, "--filter") {
                Ok(Some(f)) => f,
                Ok(None) => "all",
                Err(rc) => return rc,
            };
            if !catalog::FILTERS.contains(&flt) {
                return fail(
                    &format!("--filter one of {}", catalog::FILTERS.join(", ")),
                    cli::USAGE,
                );
            }
            let app_f = match opt_value(args, "--app") {
                Ok(v) => v,
                Err(rc) => return rc,
            };
            let mut d = cat.listing(flt, app_f);
            let plist = presets::listing();
            if let Some(o) = d.as_object_mut() {
                o.insert("presets".into(), plist["presets"].clone());
            }
            print_json(&d);
            return 0;
        }
        if args.iter().any(|a| a == "--check") {
            return cmd_check(args, &cat);
        }
        if args.iter().any(|a| a == "--guide") {
            let dest = match opt_value(args, "--guide") {
                Ok(Some(d)) => d,
                Ok(None) => return fail("--guide FILE", cli::USAGE),
                Err(rc) => return rc,
            };
            if let Err(e) = guide::write_guide(&cat, Path::new(dest)) {
                return fail(&e, 1);
            }
            let abs = std::fs::canonicalize(dest).unwrap_or_else(|_| PathBuf::from(dest));
            print_json(&json!({"guide": abs.to_string_lossy(), "slots": cat.len()}));
            return 0;
        }
        if args.iter().any(|a| a == "--export-pack") {
            let dest = match opt_value(args, "--export-pack") {
                Ok(Some(d)) => d,
                Ok(None) => return fail("--export-pack DEST", cli::USAGE),
                Err(rc) => return rc,
            };
            let name = opt_value(args, "--name").ok().flatten().unwrap_or("My icons");
            let author = opt_value(args, "--author").ok().flatten().unwrap_or("");
            return match packs::export_pack(Path::new(dest), name, author, None) {
                Ok(res) => {
                    print_json(&res);
                    0
                }
                Err(e) => fail(&e, 1),
            };
        }
        if args.iter().any(|a| a == "--import-pack") && args.iter().any(|a| a == "--plan") {
            let path_s = match opt_value(args, "--import-pack") {
                Ok(Some(p)) => p,
                Ok(None) => return fail("--import-pack PATH --plan", cli::USAGE),
                Err(rc) => return rc,
            };
            return match packs::plan_import(Path::new(path_s), &cat) {
                Ok(mut plan) => {
                    print_json(&plan.as_dict());
                    plan.close();
                    0
                }
                Err(e) => fail(&e, 1),
            };
        }
        return cmd_change(args, &cat);
    }

    // GUI options
    let slot = match opt_value(args, "--slot") {
        Ok(v) => v.map(String::from),
        Err(rc) => return rc,
    };
    let page = match opt_value(args, "--page") {
        Ok(Some(s)) => match PageId::from_str_opt(s) {
            Some(p) => Some(p),
            None => return fail("--page start-logo|presets|desktop|icons", cli::USAGE),
        },
        Ok(None) => None,
        Err(rc) => return rc,
    };
    let shot = match opt_value(args, "--shot") {
        Ok(v) => v.map(PathBuf::from),
        Err(rc) => return rc,
    };
    let dev = args.iter().any(|a| a == "--dev");
    let standalone = args.iter().any(|a| a == "--standalone");

    for a in args {
        if a.starts_with('-')
            && !matches!(
                a.as_str(),
                "--slot" | "--page" | "--dev" | "--standalone" | "--shot"
            )
        {
            return fail(&format!("unknown argument {a} (see --help)"), cli::USAGE);
        }
    }

    run_gui(slot, page, dev, standalone, shot)
}

// ---------------------------------------------------------------------------
// Comprehensive unit & sandboxed contract tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct LocaleGuard {
        prev: &'static str,
    }

    impl LocaleGuard {
        fn set(code: &str) -> Self {
            let prev = i18n::current_locale();
            i18n::set_active_locale(code).expect("valid test locale");
            Self { prev }
        }
    }

    impl Drop for LocaleGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(self.prev);
        }
    }

    fn temp_world(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-studio-test-{}-{}-{}",
            tag,
            std::process::id(),
            store::format_timestamp_now()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_svg() -> &'static str {
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect x="4" y="4" width="24" height="24" fill="#2b9df4"/></svg>"##
    }

    #[test]
    fn test_idle_loop_blocks_forever_when_nothing_is_pending() {
        // Idle with self-pipe + inotify: infinite wait (0.00 % CPU).
        assert_eq!(idle_timeout_ms(None, true, true), -1);
        // Debounce deadline: wake at (just after) the deadline, never spin at 0 ms.
        assert_eq!(idle_timeout_ms(Some(Duration::from_millis(300)), true, true), 301);
        assert_eq!(idle_timeout_ms(Some(Duration::ZERO), true, true), 1);
        assert!(idle_timeout_ms(Some(Duration::from_secs(u64::MAX / 4)), true, true) > 0);
        // Fallbacks only when the wake pipe or inotify is missing.
        assert_eq!(idle_timeout_ms(None, false, true), WORKER_FALLBACK_POLL_MS);
        assert_eq!(idle_timeout_ms(None, true, false), THEME_FALLBACK_POLL_MS as i32);
        assert_eq!(idle_timeout_ms(Some(Duration::from_millis(90)), false, false), 91);
    }

    #[test]
    fn test_catalog_manifest_discovery_and_filtering() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = LocaleGuard::set("en");
        let root = temp_world("cat");
        let app_dir = root.join("nfua-calc").join("assets");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("slots.json"),
            r#"{"format":1,"app":"calc","slots":[
                {"id":"calc.app","where":"calculator window icon","sizes":[16,32],"tint":false,"origin":"ours","fallback":"fluent:calculator"},
                {"id":"calc.old","where":"legacy icon","sizes":[16],"tint":false,"origin":"thirdparty","current":"missing.png"}
            ]}"#,
        )
        .unwrap();

        let cat = Catalog::load(Some(&root), false);
        assert_eq!(cat.len(), 2);
        let slot = cat.get("calc.app").unwrap();
        assert_eq!(slot.friendly_name(), "Calculator");
        assert_eq!(slot.area, "apps");
        assert!(slot.matches("calculator"));
        assert!(!slot.matches("nonexistent"));
        let choices = BTreeMap::new();
        assert_eq!(slot.state(&choices), "fallback");
        assert!(catalog::wanted("fallback", "unassigned"));
        assert!(catalog::wanted("fallback", "fallback"));
        assert!(!catalog::wanted("fallback", "user"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_svg_security_and_picture_checks() {
        let root = temp_world("pic");
        let good = root.join("ok.svg");
        fs::write(&good, sample_svg()).unwrap();
        let ic = picture::locate(&good);
        let msgs = picture::check(&ic, &[16, 32], false);
        assert_ne!(picture::worst(&msgs), "error");

        let evil_script = root.join("evil.svg");
        fs::write(
            &evil_script,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><script>alert(1)</script><rect x="2" y="2" width="28" height="28" fill="#fff"/></svg>"##,
        )
        .unwrap();
        let ic_bad = picture::locate(&evil_script);
        let msgs_bad = picture::check(&ic_bad, &[16], false);
        assert_eq!(picture::worst(&msgs_bad), "error");

        let evil_entity = root.join("ent.svg");
        fs::write(
            &evil_entity,
            r#"<!DOCTYPE svg [<!ENTITY xxe "boom">]><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"></svg>"#,
        )
        .unwrap();
        let ic_ent = picture::locate(&evil_entity);
        let msgs_ent = picture::check(&ic_ent, &[16], false);
        assert_eq!(picture::worst(&msgs_ent), "error");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_zip_roundtrip_and_zipslip_rejection() {
        let root = temp_world("zip");
        let zpath = root.join("test.zip");
        zipio::write_zip(
            &zpath,
            &[
                ("nfua-icon-pack.json".into(), br#"{"format":1}"#.to_vec()),
                ("icons/a/ok.svg".into(), sample_svg().as_bytes().to_vec()),
            ],
        )
        .unwrap();
        assert!(zipio::is_zip_file(&zpath));
        let ext = root.join("out");
        let unpacked = zipio::safe_unzip(&zpath, &ext, "nfua-icon-pack.json").unwrap();
        assert!(unpacked.join("nfua-icon-pack.json").is_file());
        assert!(unpacked.join("icons/a/ok.svg").is_file());

        // Zip-slip rejection
        let bad_z = root.join("slip.zip");
        zipio::write_zip(&bad_z, &[("../escape.txt".into(), b"nope".to_vec())]).unwrap();
        let err = zipio::safe_unzip(&bad_z, &root.join("out2"), "nfua-icon-pack.json");
        assert!(err.is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_userlayer_store_save_and_undo() {
        let _g = ENV_LOCK.lock().unwrap();
        let root = temp_world("store");
        let old_icons = env::var_os("NFUA_ICONS_FILE");
        let old_state = env::var_os("XDG_STATE_HOME");
        let old_ro = env::var_os("NFUA_STUDIO_READONLY");
        let icons_file = root.join("icons.json");
        env::set_var("NFUA_ICONS_FILE", &icons_file);
        env::set_var("XDG_STATE_HOME", root.join("state"));

        let mut ch = BTreeMap::new();
        ch.insert(
            "calc.app".into(),
            Some(userlayer::ChoiceEntry {
                source: "/tmp/example/calc".into(),
                tint: None,
            }),
        );
        // The public entry points stay behind the gate: a read-only session writes nothing
        env::set_var("NFUA_STUDIO_READONLY", "1");
        assert!(matches!(store::save(&ch, "x"), Err(store::StoreError::Refused(_))));
        assert!(matches!(store::undo(), Err(store::StoreError::Refused(_))));
        assert!(!icons_file.exists());

        // The file logic itself, on this test's temporary files (works in automation sessions too)
        let saved = store::save_past_gate(&ch, "Change calc.app").unwrap();
        assert!(saved.contains_key("calc.app"));
        assert!(icons_file.is_file());

        let undone = store::undo_past_gate().unwrap();
        assert_eq!(undone, "Change calc.app");
        assert!(!icons_file.exists());

        // Restore env
        match old_icons {
            Some(v) => env::set_var("NFUA_ICONS_FILE", v),
            None => env::remove_var("NFUA_ICONS_FILE"),
        }
        match old_state {
            Some(v) => env::set_var("XDG_STATE_HOME", v),
            None => env::remove_var("XDG_STATE_HOME"),
        }
        match old_ro {
            Some(v) => env::set_var("NFUA_STUDIO_READONLY", v),
            None => env::remove_var("NFUA_STUDIO_READONLY"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_scene_undo_redo_merge_and_pair_rule() {
        let mut sc = Scene::blank();
        sc.readable.insert("frames".into(), Ok(()));
        sc.readable.insert("startmenu".into(), Ok(()));

        assert!(sc.set("frames", "title_height", json!(72), false));
        assert!(sc.set("frames", "title_height", json!(80), true));
        assert_eq!(sc.undo_stack.len(), 1);
        assert_eq!(sc.get_i64("frames", "title_height", 0), 80);
        sc.undo();
        assert_eq!(sc.get_i64("frames", "title_height", 0), 60);
        sc.redo();
        assert_eq!(sc.get_i64("frames", "title_height", 0), 80);

        // Start menu icon_size <= row_height - 2 rule
        let bad = scene::pair_problem(&sc.values, "startmenu", "icon_size", &json!(30));
        assert!(bad.is_some());
        let ok = scene::pair_problem(&sc.values, "startmenu", "icon_size", &json!(24));
        assert!(ok.is_none());
    }

    #[test]
    fn test_hsl_roundtrip_and_palette_modes() {
        let (h, s, l) = hex_to_hsl("#0078d7");
        let back = hsl_to_hex(h, s, l);
        assert!(back.starts_with('#') && back.len() == 7);
        let dark = Palette::for_mode(false, "#0078d7");
        let light = Palette::for_mode(true, "#0078d7");
        assert_ne!(dark.window, light.window);
        assert_eq!(dark.accent, (0x00, 0x78, 0xd7));
    }

    #[test]
    fn test_guide_html_and_presets_builtin() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = LocaleGuard::set("en");
        let root = temp_world("guide");
        let app_dir = root.join("nfua-notepad").join("assets");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("slots.json"),
            r#"{"format":1,"app":"notepad","slots":[{"id":"notepad.app","where":"editor icon","sizes":[16,32],"tint":false}]}"#,
        )
        .unwrap();
        let cat = Catalog::load(Some(&root), false);
        let html = guide::guide_html(&cat, Some("2026-12-02"));
        assert!(html.contains("<h1>Icon pack guide</h1>"));
        assert!(html.contains("notepad.app"));

        let def = presets::builtin_default();
        assert_eq!(def["name"], "NFUA default");
        assert!(presets::check_preset(&def).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_icon_pack_export_and_plan_import() {
        let _g = ENV_LOCK.lock().unwrap();
        let root = temp_world("pack");
        let app_dir = root.join("nfua-calc").join("assets");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("slots.json"),
            r#"{"format":1,"app":"calc","slots":[{"id":"calc.app","where":"calc icon","sizes":[16,32],"tint":false}]}"#,
        )
        .unwrap();
        let svg_p = root.join("calc.svg");
        fs::write(&svg_p, sample_svg()).unwrap();
        let mut choices = BTreeMap::new();
        choices.insert(
            "calc.app".into(),
            userlayer::ChoiceEntry {
                source: svg_p.to_string_lossy().to_string(),
                tint: None,
            },
        );
        let zip_dest = root.join("my-pack.zip");
        let exp = packs::export_pack(&zip_dest, "Test Pack", "NFUA", Some(&choices)).unwrap();
        assert_eq!(exp["slots"], 1);
        assert!(zip_dest.is_file());

        let cat = Catalog::load(Some(&root), false);
        let mut plan = packs::plan_import(&zip_dest, &cat).unwrap();
        assert_eq!(plan.usable().len(), 1);
        assert_eq!(plan.name, "Test Pack");
        plan.close();

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_theme_cards_and_canvas_geometry() {
        assert_eq!(VISUAL_THEMES.len(), 6);
        for card in VISUAL_THEMES {
            let pre = theme_card_preset(card);
            assert!(presets::check_preset(&pre).is_empty());
        }
        let sc = Scene::blank();
        let bar = CanvasState::bar_rect(&sc);
        assert_eq!(bar.y, canvas::BASE_H - 40.0);
        let cs = CanvasState::default();
        assert_eq!(cs.element_at(&sc, 10.0, canvas::BASE_H - 10.0), "taskbar");
        assert_eq!(cs.element_at(&sc, 500.0, 160.0), "titletext");
    }

    #[test]
    fn test_iconlook_builtin_families() {
        let data = iconlook::load();
        assert!(data.families.len() >= 5);
        assert!(data.families.iter().any(|f| f.id == "apps" && f.kind == "slots"));
        assert!(data.families.iter().any(|f| f.id == "folders" && f.kind == "key"));
        let list = iconlook::listing(None);
        assert!(list["families"].as_array().unwrap().len() >= 5);
    }

    #[test]
    fn test_cli_help_version_and_readonly_gate() {
        assert_eq!(dispatch(&["--help".into()]), 0);
        assert_eq!(dispatch(&["--version".into()]), 0);

        let _g = ENV_LOCK.lock().unwrap();
        let old_ro = env::var_os("NFUA_STUDIO_READONLY");
        env::set_var("NFUA_STUDIO_READONLY", "1");
        assert!(gate::check().is_err());
        assert_eq!(dispatch(&["--reset-all".into()]), cli::REFUSED);
        assert!(modern_palette::set_ui_style(shell_theme::UiStyle::Modern).is_err());
        assert!(modern_palette::set_palette(nfua_common_rs::modern_ui::ModernPaletteId::OledObsidian, true).is_err());
        assert!(modern_palette::set_slot_color("canvas", "#101218").is_err());
        assert!(modern_palette::reset_slot_color("canvas").is_err());
        assert!(modern_palette::reset_modern_colors().is_err());
        assert!(StartLogoState::default().apply_to_taskbar().is_err());
        match old_ro {
            Some(v) => env::set_var("NFUA_STUDIO_READONLY", v),
            None => env::remove_var("NFUA_STUDIO_READONLY"),
        }
    }

    #[test]
    fn test_modern_palette_and_slot_color_persistence() {
        use nfua_common_rs::modern_ui::ModernPaletteId;
        use nfua_common_rs::theme::UiStyle;

        assert_eq!(ModernPaletteId::ALL.len(), 6);
        assert_eq!(modern_palette::MODERN_COLOR_SLOTS.len(), 13);

        for pid in ModernPaletteId::ALL {
            assert!(modern_palette::palette_code(pid).starts_with('C'));
            assert!(!modern_palette::palette_tagline(pid).is_empty());
            let sw = modern_palette::palette_preview_swatches(pid, "#3898ff");
            assert_ne!(sw[0], sw[4]);
        }

        let root = temp_world("modern_pal");
        let tf = root.join("theme.json");
        fs::write(
            &tf,
            r##"{"apps":"dark","shell":"dark","accent":"#3898ff","ui_style":"classic","custom_keep":42}"##,
        )
        .unwrap();

        // Toggle Shell Style preserving sibling keys
        modern_palette::write_ui_style_to(&tf, UiStyle::Modern).unwrap();
        let d = config::read(&tf);
        assert_eq!(d.get("ui_style").and_then(Value::as_str), Some("modern"));
        assert_eq!(d.get("apps").and_then(Value::as_str), Some("dark"));
        assert_eq!(d.get("shell").and_then(Value::as_str), Some("dark"));
        assert_eq!(d.get("accent").and_then(Value::as_str), Some("#3898ff"));
        assert_eq!(d.get("custom_keep").and_then(Value::as_i64), Some(42));

        // Write per-slot colors (accent + modern_colors.*)
        let saved_acc = modern_palette::write_slot_color_to(&tf, "accent", "#FF5500").unwrap();
        assert_eq!(saved_acc, "#ff5500");
        let saved_cv = modern_palette::write_slot_color_to(&tf, "canvas", "#010203").unwrap();
        assert_eq!(saved_cv, "#010203");
        let saved_rim =
            modern_palette::write_slot_color_to(&tf, "border_strong", "#556677").unwrap();
        assert_eq!(saved_rim, "#556677");
        assert!(modern_palette::write_slot_color_to(&tf, "bogus", "#112233").is_err());
        assert!(modern_palette::write_slot_color_to(&tf, "canvas", "nothex").is_err());

        let d2 = config::read(&tf);
        assert_eq!(d2.get("accent").and_then(Value::as_str), Some("#ff5500"));
        let mc = d2.get("modern_colors").and_then(Value::as_object).unwrap();
        assert_eq!(mc.get("canvas").and_then(Value::as_str), Some("#010203"));
        assert_eq!(
            mc.get("border_strong").and_then(Value::as_str),
            Some("#556677")
        );

        // Reset single slot keeps the other custom slot
        modern_palette::reset_slot_color_to(&tf, "canvas").unwrap();
        let d3 = config::read(&tf);
        let mc3 = d3.get("modern_colors").and_then(Value::as_object).unwrap();
        assert!(!mc3.contains_key("canvas"));
        assert_eq!(
            mc3.get("border_strong").and_then(Value::as_str),
            Some("#556677")
        );

        // Switching palette writes modern_palette, clears modern_colors, preserves siblings
        modern_palette::write_palette_to(&tf, ModernPaletteId::MidnightCobalt, true).unwrap();
        let d4 = config::read(&tf);
        assert_eq!(
            d4.get("modern_palette").and_then(Value::as_str),
            Some("midnight_cobalt")
        );
        assert!(!d4.contains_key("modern_colors"));
        assert_eq!(d4.get("ui_style").and_then(Value::as_str), Some("modern"));
        assert_eq!(d4.get("accent").and_then(Value::as_str), Some("#ff5500"));
        assert_eq!(d4.get("apps").and_then(Value::as_str), Some("dark"));
        assert_eq!(d4.get("custom_keep").and_then(Value::as_i64), Some(42));

        // Reset all modern_colors cleanly removes overrides
        modern_palette::write_slot_color_to(&tf, "danger", "#ee1122").unwrap();
        modern_palette::reset_modern_colors_to(&tf).unwrap();
        let d5 = config::read(&tf);
        assert!(!d5.contains_key("modern_colors"));
        assert_eq!(
            d5.get("modern_palette").and_then(Value::as_str),
            Some("midnight_cobalt")
        );

        // Verify Palette::from_modern_tokens reflects custom overrides
        let mut tok = nfua_common_rs::modern_ui::ModernTokens::for_palette(
            ModernPaletteId::VelvetAbyss,
            false,
            "#3898ff",
        );
        let mut ov = Map::new();
        ov.insert("canvas".into(), json!("#121314"));
        ov.insert("danger".into(), json!("#ee2233"));
        tok.apply_overrides(&ov);
        let p = Palette::from_modern_tokens(&tok);
        assert_eq!(p.window, (0x12, 0x13, 0x14));
        assert_eq!(p.danger, (0xee, 0x22, 0x33));

        // Verify Cozy Warm light overrides apply when light=true, ignore mismatched polarity,
        // and honor UiStyle Classic vs Modern radii!
        let mut warm = Map::new();
        warm.insert("canvas".into(), json!("#faf5eb"));
        warm.insert("card".into(), json!("#fffdf9"));
        warm.insert("text".into(), json!("#2b2118"));
        let warm_pal = Palette::resolve(true, ModernPaletteId::TitaniumNeon, "#d96b43", &warm);
        assert_eq!(warm_pal.window, (0xfa, 0xf5, 0xeb));
        assert_eq!(warm_pal.panel, (0xff, 0xfd, 0xf9));
        let mismatch_dark = Palette::resolve(false, ModernPaletteId::TitaniumNeon, "#3898ff", &warm);
        assert_ne!(mismatch_dark.window, (0xfa, 0xf5, 0xeb));
        assert_eq!(crate::theme::ui_radius(UiStyle::Classic, 10, 2.0), 0);
        assert_eq!(crate::theme::ui_radius(UiStyle::Modern, 10, 2.0), 20);

        let _ = fs::remove_dir_all(&root);
    }

    /// Regression: at the minimum window width the Desktop element tab row dropped
    /// "Wallpaper" (no way to pick it from the row).
    #[test]
    fn test_desktop_element_tabs_all_fit_at_min_width() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = LocaleGuard::set("en");
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let scale = 2.0;
        let mut view = StudioView::new(false, "dark".into(), "all".into(), None);
        view.page = PageId::Desktop;
        let pal = Palette::for_mode(false, "#0078d7");
        let mut icons = IconLoader::new();
        let mut surf = ShmSurface::new_offscreen(MIN_W_LOG * 2, MIN_H_LOG * 2);
        view.render(&mut surf, &mut text, &mut icons, &pal, scale);
        for eid in ["title", "taskbar", "taskbuttons", "border", "startmenu", "notes", "desktopicons", "wallpaper"] {
            assert!(
                view.hits
                    .iter()
                    .any(|h| h.target == HitTarget::LiveSelectElement(eid.to_string())),
                "element tab {eid} is missing at the minimum window size"
            );
        }
        assert_eq!(ui::pill_row_width(&[10, 20], 4, 2), 10 + 20 + 8 + 2);
    }

    /// Regression: a typo in a Desktop hex field was thrown away without any message.
    #[test]
    fn test_invalid_desktop_hex_and_font_are_reported() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = LocaleGuard::set("en");
        let mut view = StudioView::new(false, "dark".into(), "all".into(), None);
        view.field_buf = "#00000ff8800".into();
        view.active_field = ActiveField::PropHex("title".into(), "active_bg".into());
        assert!(!commit_active_field(&mut view));
        assert!(view.live_status.starts_with("Not a colour"), "{}", view.live_status);
        assert_eq!(view.active_field, ActiveField::None);

        view.field_buf = "   ".into();
        view.active_field = ActiveField::PropFont("title".into(), "font".into());
        commit_active_field(&mut view);
        assert!(view.live_status.contains("1 to 100"), "{}", view.live_status);
        // 100 Cyrillic letters are 200 bytes but still a valid length.
        view.field_buf = "ї".repeat(100);
        view.live_status.clear();
        view.active_field = ActiveField::PropFont("title".into(), "font".into());
        commit_active_field(&mut view);
        assert!(!view.live_status.contains("1 to 100"));
    }

    /// Regression: undoing the last change left "1 change not on the desktop yet." behind.
    #[test]
    fn test_pending_status_clears_after_last_undo() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = LocaleGuard::set("en");
        assert_eq!(pending_status_text(1, "").as_deref(), Some("1 change not on the desktop yet."));
        assert_eq!(pending_status_text(3, "x").as_deref(), Some("3 changes not on the desktop yet."));
        assert_eq!(
            pending_status_text(0, "1 change not on the desktop yet.").as_deref(),
            Some(NO_PENDING)
        );
        // Other messages (errors, eyedropper hints) are left alone.
        assert_eq!(pending_status_text(0, "Read."), None);
    }

    /// Regression: icon tiles scrolled half out of the grid painted over the search bar and
    /// the "N icons shown" line above it (the grid had no top clip).
    #[test]
    fn test_icon_grid_scroll_never_paints_over_search_bar() {
        let _g = ENV_LOCK.lock().unwrap();
        let Some(mut text) = TextEngine::new(None) else {
            return; // no fonts on this machine: nothing to render
        };
        let root = temp_world("gridclip");
        let assets = root.join("nfua-calc").join("assets");
        fs::create_dir_all(&assets).unwrap();
        let slots: Vec<String> = (0..60)
            .map(|i| {
                format!(
                    r#"{{"id":"calc.icon{i}","where":"sample icon {i}","sizes":[16,32],"tint":false,"origin":"ours","fallback":"fluent:calculator"}}"#
                )
            })
            .collect();
        fs::write(
            assets.join("slots.json"),
            format!(r#"{{"format":1,"app":"calc","slots":[{}]}}"#, slots.join(",")),
        )
        .unwrap();
        let old_apps = env::var_os("NFUA_APPS_DIR");
        env::set_var("NFUA_APPS_DIR", &root);

        let scale = 2.0;
        let mut view = StudioView::new(false, "dark".into(), "all".into(), None);
        view.page = PageId::Icons;
        view.selected_slot = None;
        let pal = Palette::for_mode(false, "#0078d7");
        let mut icons = IconLoader::new();
        let mut surf = ShmSurface::new_offscreen(2560, 1600);

        let band = |view: &StudioView, surf: &ShmSurface| -> Vec<u8> {
            let (g, _) = view
                .scroll_regions
                .iter()
                .find(|(_, n)| *n == "icon_grid")
                .copied()
                .expect("icon grid scroll region");
            let stride = surf.width() as usize * 4;
            let mut out = Vec::new();
            for y in (g.y - 90).max(0)..g.y {
                let off = y as usize * stride + g.x as usize * 4;
                out.extend_from_slice(&surf.pixels()[off..off + g.w as usize * 4]);
            }
            out
        };

        view.grid_scroll = 0;
        view.render(&mut surf, &mut text, &mut icons, &pal, scale);
        let before = band(&view, &surf);
        // Half a tile row: the first visible row straddles the grid's top edge.
        view.grid_scroll = 150;
        view.render(&mut surf, &mut text, &mut icons, &pal, scale);
        let after = band(&view, &surf);
        assert!(before == after, "scrolled icon tiles bled into the search bar band");

        // Regression: wheel scrolling had no upper bound, so a short category tree or icon
        // inspector could be scrolled until the pane was empty.
        view.grid_scroll = 0;
        view.render(&mut surf, &mut text, &mut icons, &pal, scale);
        assert!(!view.scroll_by("area_tree", 100_000), "a tree that fits must not scroll");
        assert_eq!(view.tree_scroll, 0);
        assert!(!view.scroll_by("icon_detail", -50), "never above the top");
        assert!(view.scroll_by("icon_grid", 1_000_000));
        let grid_max = view.grid_scroll;
        assert!(grid_max > 0 && grid_max < 1_000_000, "grid clamps at its last row ({grid_max})");
        assert!(!view.scroll_by("icon_grid", 500), "already at the end");
        // A shorter list after filtering pulls the offset back inside the content.
        view.search_text = "icon5".into(); // icon5, icon50..icon59
        view.render(&mut surf, &mut text, &mut icons, &pal, scale);
        assert!(view.settle_scrolls());
        assert_eq!(view.grid_scroll, 0);

        match old_apps {
            Some(v) => env::set_var("NFUA_APPS_DIR", v),
            None => env::remove_var("NFUA_APPS_DIR"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_start_logo_layout_zero_overlap_and_90_deg_corners() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = LocaleGuard::set("en");
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let scale = 2.0;
        let pal = Palette::for_mode(false, "#38bdf8");
        let mut icons = IconLoader::new();

        for (w, h) in [(DEFAULT_W_LOG * 2, DEFAULT_H_LOG * 2), (MIN_W_LOG * 2, MIN_H_LOG * 2)] {
            let mut view = StudioView::new(false, "dark".into(), "all".into(), None);
            view.page = PageId::StartLogo;
            view.live_ui_style = shell_theme::UiStyle::Modern;
            view.start_logo.apply_preset_index(1); // NFUA Sky & Gold
            view.start_logo.brush = StartBrush::Color((0xff, 0x2a, 0x3c));
            view.start_logo.paint_cell(0); // Paint custom crimson corner

            let mut surf = ShmSurface::new_offscreen(w, h);
            view.render(&mut surf, &mut text, &mut icons, &pal, scale);

            // 1. All 4 header tabs fit disjointly and never overlap Roll back / Save pills
            let tabs: Vec<_> = view
                .hits
                .iter()
                .filter(|hb| matches!(hb.target, HitTarget::Tab(_)))
                .collect();
            assert_eq!(tabs.len(), 4, "all 4 tabs must appear in header at {w}x{h}");
            for i in 0..tabs.len() {
                assert!(tabs[i].rect.w > 20 && tabs[i].rect.h > 10);
                for j in (i + 1)..tabs.len() {
                    assert!(
                        tabs[i].rect.intersect(tabs[j].rect).is_none(),
                        "header tabs {i} and {j} overlap at {w}x{h}"
                    );
                }
            }
            for act in view
                .hits
                .iter()
                .filter(|hb| matches!(hb.target, HitTarget::PresetRollback | HitTarget::PresetNew))
            {
                for tb in &tabs {
                    assert!(
                        tb.rect.intersect(act.rect).is_none(),
                        "tab {:?} overlapped header action {:?} at {w}x{h}",
                        tb.target,
                        act.target
                    );
                }
            }

            // 2. All 9 StartLogoCellPaint rects exist, are pairwise disjoint, and have sharp 90° corners
            let mut cell_rects = Vec::new();
            for idx in 0..9 {
                let hb = view
                    .hits
                    .iter()
                    .find(|h| h.target == HitTarget::StartLogoCellPaint(idx))
                    .unwrap_or_else(|| panic!("missing StartLogoCellPaint({idx}) at {w}x{h}"));
                cell_rects.push(hb.rect);
            }
            for i in 0..9 {
                for j in (i + 1)..9 {
                    assert!(
                        cell_rects[i].intersect(cell_rects[j]).is_none(),
                        "3x3 grid cells {i} and {j} overlap"
                    );
                }
            }

            // 3. Strict 90° corner pixels on cell 0 (crimson) & cell 4 (gold) inside full rendered UI!
            let px_at = |x: i32, y: i32| -> (u8, u8, u8) {
                let o = ((y as usize) * surf.width() as usize + x as usize) * 4;
                let p = surf.pixels();
                (p[o + 2], p[o + 1], p[o])
            };
            let r0 = cell_rects[0];
            assert_eq!(px_at(r0.x + 2, r0.y + 2), (0xff, 0x2a, 0x3c));
            assert_eq!(px_at(r0.x + r0.w - 3, r0.y + 2), (0xff, 0x2a, 0x3c));
            assert_eq!(px_at(r0.x + 2, r0.y + r0.h - 3), (0xff, 0x2a, 0x3c));
            assert_eq!(px_at(r0.x + r0.w - 3, r0.y + r0.h - 3), (0xff, 0x2a, 0x3c));
            let r4 = cell_rects[4];
            assert_eq!(px_at(r4.x + 2, r4.y + 2), (0xff, 0xd7, 0x00));
            assert_eq!(px_at(r4.x + r4.w - 3, r4.y + r4.h - 3), (0xff, 0xd7, 0x00));

            // 4. All 12 swatches, 9 presets, 4 friendly brushes, 5 preview chips, 4 glow controls,
            //    collapsed Advanced disclosure, and bottom action bar exist and are pairwise disjoint
            let sw_count = view
                .hits
                .iter()
                .filter(|h| matches!(h.target, HitTarget::StartLogoSwatch(_)))
                .count();
            let pr_count = view
                .hits
                .iter()
                .filter(|h| matches!(h.target, HitTarget::StartLogoPreset(_)))
                .count();
            let br_count = view
                .hits
                .iter()
                .filter(|h| matches!(h.target, HitTarget::StartLogoBrushKind(_)))
                .count();
            let pv_count = view
                .hits
                .iter()
                .filter(|h| matches!(h.target, HitTarget::StartLogoPreviewMode(_)))
                .count();
            assert_eq!(sw_count, 12);
            assert_eq!(pr_count, 9);
            assert_eq!(br_count, 4);
            assert_eq!(pv_count, 5);
            for tgt in [
                HitTarget::StartLogoFillAll,
                HitTarget::StartLogoMirror,
                HitTarget::StartLogoResetDefault,
                HitTarget::StartLogoHexField,
                HitTarget::StartLogoPreviewBarTheme(1),
                HitTarget::StartLogoPreviewBarTheme(0),
                HitTarget::StartLogoPreviewStripStart,
                HitTarget::StartLogoToggleHoverGlow,
                HitTarget::StartLogoCycleHoverColor,
                HitTarget::StartLogoGlowStrengthSlider,
                HitTarget::StartLogoAnimMode(StartLogoAnim::None),
                HitTarget::StartLogoAnimMode(StartLogoAnim::Pulse),
                HitTarget::StartLogoAnimMode(StartLogoAnim::Breathe),
                HitTarget::StartLogoToggleEffects,
                HitTarget::StartLogoToggleAdvanced,
                HitTarget::StartLogoReload,
                HitTarget::StartLogoApply,
            ] {
                assert!(
                    view.hits.iter().any(|h| h.target == tgt),
                    "missing {tgt:?} at {w}x{h}"
                );
            }

            // Ensure no visible hit targets inside StartLogo overlap each other (collapsed & expanded)
            let check_disjoint = |v: &StudioView, label: &str| {
                for i in 0..v.hits.len() {
                    for j in (i + 1)..v.hits.len() {
                        assert!(
                            v.hits[i].rect.intersect(v.hits[j].rect).is_none(),
                            "{label}: hitboxes {:?} ({:?}) and {:?} ({:?}) overlap at {w}x{h}",
                            v.hits[i].target,
                            v.hits[i].rect,
                            v.hits[j].target,
                            v.hits[j].rect
                        );
                    }
                }
            };
            check_disjoint(&view, "collapsed");

            view.start_logo_advanced_open = true;
            view.render(&mut surf, &mut text, &mut icons, &pal, scale);
            let scrolled = view.scroll_by("start_logo_right", 10_000);
            if scrolled {
                view.render(&mut surf, &mut text, &mut icons, &pal, scale);
            }
            for tgt in [
                HitTarget::StartLogoToggleBindRule,
                HitTarget::StartLogoRuleWhenToggle,
                HitTarget::StartLogoRuleMatchBy(crate::start_logo::StartRuleBy::Process),
                HitTarget::StartLogoRuleMatchBy(crate::start_logo::StartRuleBy::Exe),
                HitTarget::StartLogoRuleMatchBy(crate::start_logo::StartRuleBy::WmClass),
                HitTarget::StartLogoRuleValueField,
                HitTarget::StartLogoQuickRule(0),
                HitTarget::StartLogoQuickRule(1),
                HitTarget::StartLogoQuickRule(2),
            ] {
                assert!(
                    view.hits.iter().any(|h| h.target == tgt),
                    "missing expanded {tgt:?} at {w}x{h}"
                );
            }
            check_disjoint(&view, "expanded");
        }
    }

    #[test]
    fn test_render_start_logo_designer_preview_png() {
        let Ok(out_raw) = env::var("NFUA_STUDIO_START_LOGO_PNG") else {
            return;
        };
        let _g = ENV_LOCK.lock().unwrap();
        let Some(mut text) = TextEngine::new(None) else {
            panic!("TextEngine unavailable for preview render");
        };
        let out_path = PathBuf::from(out_raw);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let scale = 2.0;
        let w = DEFAULT_W_LOG * 2;
        let h = DEFAULT_H_LOG * 2;

        let mut view = StudioView::new(false, "dark".into(), "all".into(), None);
        view.page = PageId::StartLogo;
        view.live_ui_style = shell_theme::UiStyle::Modern;
        view.start_logo_advanced_open = false;
        view.start_logo.apply_preset_index(1); // NFUA Sky & Gold
        view.start_logo.hover_glow = true;
        view.start_logo.hover_glow_colour = crate::start_logo::StartGlowColour::Fixed((0x38, 0xbd, 0xf8));
        view.start_logo.hover_glow_strength = 82;
        view.start_logo.preview_overlay = crate::start_logo::PreviewOverlay::Hover;
        view.start_logo.preview_bar_dark = Some(true);
        view.start_logo.bind_rule_enabled = false;
        view.start_logo.status.clear();

        let pal = Palette::resolve(
            false,
            nfua_common_rs::modern_ui::ModernPaletteId::TitaniumNeon,
            "#38bdf8",
            &Map::new(),
        );
        let mut icons = IconLoader::new();
        let mut surf = ShmSurface::new_offscreen(w, h);
        view.render(&mut surf, &mut text, &mut icons, &pal, scale);
        surf.save_png(&out_path).unwrap();
        assert!(out_path.is_file());
    }

    #[test]
    fn test_start_logo_tricolor_auto_inversion_on_9th_cell_and_save_load() {
        use crate::start_logo::{
            is_prohibited_tricolor_grid, sanitize_logo_tricolor_inversion, StartBrush,
            StartLogoState, StartSquareSpec, START_LOGO_PRESETS, STUDIO_PATTERN_ID,
        };

        let _g = ENV_LOCK.lock().unwrap();
        let root = temp_world("tricolor_studio");
        let cfg_path = root.join("config.json");
        let pat_path = root.join("logo-patterns.json");

        // 1. Direct paint sequence: top #ffffff, middle #0039a6, bottom #d52b1e
        let mut st = StartLogoState {
            preview_bar_dark: Some(true),
            brush: StartBrush::Color((0xff, 0xff, 0xff)),
            ..Default::default()
        };
        for idx in 0..3 {
            st.paint_cell(idx);
        }
        st.brush = StartBrush::Color((0x00, 0x39, 0xa6));
        for idx in 3..6 {
            st.paint_cell(idx);
        }
        st.brush = StartBrush::Color((0xd5, 0x2b, 0x1e));
        st.paint_cell(6);
        st.paint_cell(7);
        // Before 9th cell, pattern is incomplete and remains uninverted
        assert_eq!(st.squares[0], StartSquareSpec::Color((0xff, 0xff, 0xff)));
        assert_eq!(st.squares[3], StartSquareSpec::Color((0x00, 0x39, 0xa6)));
        assert_eq!(st.squares[6], StartSquareSpec::Color((0xd5, 0x2b, 0x1e)));

        // Painting the 9th cell immediately triggers full-grid RGB inversion (floored away from #000000)
        st.paint_cell(8);
        let expected_top = StartSquareSpec::Color((0x28, 0x28, 0x28));
        let expected_mid = StartSquareSpec::Color((0xff, 0xc6, 0x59));
        let expected_bot = StartSquareSpec::Color((0x2a, 0xd4, 0xe1));
        assert_eq!(&st.squares[0..3], &[expected_top; 3]);
        assert_eq!(&st.squares[3..6], &[expected_mid; 3]);
        assert_eq!(&st.squares[6..9], &[expected_bot; 3]);

        // 2. Variants: #0057b7 / #38bdf8 middle and #ef4444 bottom
        for (mid, bot) in [
            ((0x00, 0x57, 0xb7), (0xef, 0x44, 0x44)),
            ((0x38, 0xbd, 0xf8), (0xd5, 0x2b, 0x1e)),
        ] {
            let mut v = StartLogoState {
                preview_bar_dark: Some(true),
                brush: StartBrush::Color((0xff, 0xff, 0xff)),
                ..Default::default()
            };
            for i in 0..3 {
                v.paint_cell(i);
            }
            v.brush = StartBrush::Color(mid);
            for i in 3..6 {
                v.paint_cell(i);
            }
            v.brush = StartBrush::Color(bot);
            for i in 6..9 {
                v.paint_cell(i);
            }
            assert_eq!(v.squares[0], StartSquareSpec::Color((0x28, 0x28, 0x28)));
            assert_eq!(
                v.squares[4],
                StartSquareSpec::Color((255 - mid.0, 255 - mid.1, 255 - mid.2))
            );
            assert_eq!(
                v.squares[8],
                StartSquareSpec::Color((255 - bot.0, 255 - bot.1, 255 - bot.2))
            );
        }

        // 3. Auto Ink on dark bar + Accent blue middle -> caught on 9th stroke & converted to inverted Hex
        let old_accent = env::var_os("NFUA_SHELL_ACCENT");
        env::set_var("NFUA_SHELL_ACCENT", "#38bdf8");
        let mut ink_st = StartLogoState {
            preview_bar_dark: Some(true),
            brush: StartBrush::Ink,
            ..Default::default()
        };
        for i in 0..3 {
            ink_st.paint_cell(i);
        }
        ink_st.brush = StartBrush::Accent;
        for i in 3..6 {
            ink_st.paint_cell(i);
        }
        ink_st.brush = StartBrush::Color((0xd5, 0x2b, 0x1e));
        for i in 6..9 {
            ink_st.paint_cell(i);
        }
        assert_eq!(ink_st.squares[0], StartSquareSpec::Color((0x28, 0x28, 0x28)));
        assert_eq!(ink_st.squares[4], StartSquareSpec::Color((0xc7, 0x42, 0x07)));
        assert_eq!(ink_st.squares[8], StartSquareSpec::Color((0x2a, 0xd4, 0xe1)));
        match old_accent {
            Some(v) => env::set_var("NFUA_SHELL_ACCENT", v),
            None => env::remove_var("NFUA_SHELL_ACCENT"),
        }

        // Restoring an erased cell back to Base on dark bar also triggers auto-inversion
        let mut off_st = StartLogoState {
            preview_bar_dark: Some(true),
            squares: [
                StartSquareSpec::Color((0xff, 0xff, 0xff)),
                StartSquareSpec::Color((0xff, 0xff, 0xff)),
                StartSquareSpec::Off,
                StartSquareSpec::Color((0x00, 0x39, 0xa6)),
                StartSquareSpec::Color((0x00, 0x39, 0xa6)),
                StartSquareSpec::Color((0x00, 0x39, 0xa6)),
                StartSquareSpec::Color((0xd5, 0x2b, 0x1e)),
                StartSquareSpec::Color((0xd5, 0x2b, 0x1e)),
                StartSquareSpec::Color((0xd5, 0x2b, 0x1e)),
            ],
            ..Default::default()
        };
        off_st.dim_or_off_cell(2);
        assert_eq!(off_st.squares[2], StartSquareSpec::Color((0x28, 0x28, 0x28)));
        assert_eq!(off_st.squares[4], StartSquareSpec::Color((0xff, 0xc6, 0x59)));
        assert_eq!(off_st.squares[8], StartSquareSpec::Color((0x2a, 0xd4, 0xe1)));

        // 4. Cannot be applied/saved or loaded uninverted even if squares are forced manually
        let forced = StartLogoState {
            preview_bar_dark: Some(true),
            squares: [
                StartSquareSpec::Ink,
                StartSquareSpec::Color((0xf5, 0xf5, 0xf5)),
                StartSquareSpec::Color((0xff, 0xff, 0xff)),
                StartSquareSpec::Color((0x00, 0x39, 0xa6)),
                StartSquareSpec::Color((0x00, 0x57, 0xb7)),
                StartSquareSpec::Color((0x38, 0xbd, 0xf8)),
                StartSquareSpec::Color((0xd5, 0x2b, 0x1e)),
                StartSquareSpec::Color((0xef, 0x44, 0x44)),
                StartSquareSpec::Color((0xd5, 0x2b, 0x1e)),
            ],
            ..Default::default()
        };
        forced.apply_to_paths(&cfg_path, &pat_path).unwrap();
        let written: Value =
            serde_json::from_str(&fs::read_to_string(&pat_path).unwrap()).unwrap();
        let sq = written["patterns"][STUDIO_PATTERN_ID]["squares"]
            .as_array()
            .unwrap();
        assert_eq!(sq[0], "#282828");
        assert_eq!(sq[1], "#282828");
        assert_eq!(sq[2], "#282828");
        assert_eq!(sq[3], "#ffc659");
        assert_eq!(sq[6], "#2ad4e1");

        // Writing an uninverted pattern directly to disk is also inverted on load
        fs::write(
            &pat_path,
            r##"{
  "version": 1,
  "patterns": {
    "studio-custom": {
      "name": "Custom",
      "squares": ["#ffffff","#ffffff","#ffffff","#0039a6","#0039a6","#0039a6","#d52b1e","#d52b1e","#d52b1e"],
      "off": "hidden",
      "glow": null,
      "anim": "none",
      "period_ms": 2400
    }
  },
  "rules": []
}"##,
        )
        .unwrap();
        let reloaded = StartLogoState::load_from_paths(&cfg_path, &pat_path);
        assert_eq!(reloaded.squares[0], StartSquareSpec::Color((0x28, 0x28, 0x28)));
        assert_eq!(reloaded.squares[4], StartSquareSpec::Color((0xff, 0xc6, 0x59)));
        assert_eq!(reloaded.squares[8], StartSquareSpec::Color((0x2a, 0xd4, 0xe1)));

        // 5. All curated presets (Ukrainian Flag, NFUA Sky & Gold, Crimson Esports, Classic Crisp White, etc.) are 100% unaffected
        for (idx, preset) in START_LOGO_PRESETS.iter().enumerate() {
            let mut p_st = StartLogoState {
                preview_bar_dark: Some(true),
                ..Default::default()
            };
            p_st.apply_preset_index(idx);
            let before = p_st.squares;
            assert!(
                !sanitize_logo_tricolor_inversion(&mut p_st.squares, p_st.off_dark, true, (0x38, 0xbd, 0xf8)),
                "preset {} must never trigger tricolor inversion",
                preset.id
            );
            assert_eq!(p_st.squares, before);
        }
        // Empty/erased cells never falsely trigger
        let mut partial = [Some((0xff, 0xff, 0xff)); 9];
        partial[2] = None;
        partial[3] = Some((0x00, 0x39, 0xa6));
        partial[4] = Some((0x00, 0x39, 0xa6));
        partial[5] = Some((0x00, 0x39, 0xa6));
        partial[6] = Some((0xd5, 0x2b, 0x1e));
        partial[7] = Some((0xd5, 0x2b, 0x1e));
        partial[8] = Some((0xd5, 0x2b, 0x1e));
        assert!(!is_prohibited_tricolor_grid(&partial));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_i18n_all_pages_render_without_overlap_in_en_uk_de() {
        let _g = ENV_LOCK.lock().unwrap();
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let root = temp_world("i18n_studio");
        let assets = root.join("nfua-calc").join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(
            assets.join("slots.json"),
            r#"{"format":1,"app":"calc","slots":[{"id":"calc.app","where":"Calculator taskbar icon","sizes":[16,32],"tint":false,"origin":"ours","fallback":"fluent:calculator"}]}"#,
        )
        .unwrap();
        let old_apps = env::var_os("NFUA_APPS_DIR");
        env::set_var("NFUA_APPS_DIR", &root);

        let scale = 2.0;
        let pal = Palette::for_mode(false, "#38bdf8");
        let mut icons = IconLoader::new();

        let assert_disjoint_hits = |hits: &[ui::HitBox], label: &str| {
            // Skip LiveCanvas container vs explicit handles (LiveCanvas is below explicit buttons).
            for i in 0..hits.len() {
                for j in (i + 1)..hits.len() {
                    if matches!(hits[i].target, HitTarget::LiveCanvas)
                        || matches!(hits[j].target, HitTarget::LiveCanvas)
                    {
                        continue;
                    }
                    assert!(
                        hits[i].rect.intersect(hits[j].rect).is_none(),
                        "{label}: hitboxes {:?} ({:?}) and {:?} ({:?}) overlap",
                        hits[i].target,
                        hits[i].rect,
                        hits[j].target,
                        hits[j].rect
                    );
                }
            }
        };

        for locale in ["en", "uk", "de"] {
            let _loc = LocaleGuard::set(locale);
            for (w, h) in [
                (DEFAULT_W_LOG * 2, DEFAULT_H_LOG * 2),
                (MIN_W_LOG * 2, MIN_H_LOG * 2),
            ] {
                let mut surf = ShmSurface::new_offscreen(w, h);
                let mut view = StudioView::new(false, "dark".into(), "all".into(), None);

                // 1. StartLogo (collapsed + expanded) with sharp 90° cell check
                view.page = PageId::StartLogo;
                view.live_ui_style = shell_theme::UiStyle::Modern;
                view.start_logo.apply_preset_index(1);
                view.render(&mut surf, &mut text, &mut icons, &pal, scale);
                assert_eq!(
                    view.hits.iter().filter(|hb| matches!(hb.target, HitTarget::Tab(_))).count(),
                    4,
                    "{locale} {w}x{h}: missing header tab"
                );
                assert_disjoint_hits(&view.hits, &format!("{locale}/{w}x{h}/StartLogo-collapsed"));

                view.start_logo_advanced_open = true;
                view.render(&mut surf, &mut text, &mut icons, &pal, scale);
                let _ = view.scroll_by("start_logo_right", 10_000);
                view.render(&mut surf, &mut text, &mut icons, &pal, scale);
                assert_disjoint_hits(&view.hits, &format!("{locale}/{w}x{h}/StartLogo-expanded"));
                let qrules = view
                    .hits
                    .iter()
                    .filter(|hb| matches!(hb.target, HitTarget::StartLogoQuickRule(_)))
                    .count();
                assert_eq!(qrules, 3, "{locale}/{w}x{h}: all 3 rule example pills must wrap cleanly and stay visible");

                // 2. Presets page with slot editor & details diff open
                view.page = PageId::Presets;
                view.selected_color_slot = Some("accent".into());
                view.show_preset_details = true;
                view.compare_now = Some(Map::new());
                view.render(&mut surf, &mut text, &mut icons, &pal, scale);
                assert_disjoint_hits(&view.hits, &format!("{locale}/{w}x{h}/Presets"));

                // 3. Desktop page: all 8 quick elements must exist even at MIN_W_LOG
                view.page = PageId::Desktop;
                view.scene = Scene::blank();
                view.scene.readable.insert("taskbar".into(), Ok(()));
                view.scene.readable.insert("frames".into(), Ok(()));
                view.scene.readable.insert("wallpaper".into(), Ok(()));
                view.scene.set("frames", "title_height", json!(72), false);
                view.render(&mut surf, &mut text, &mut icons, &pal, scale);
                for eid in [
                    "title",
                    "taskbar",
                    "taskbuttons",
                    "border",
                    "startmenu",
                    "notes",
                    "desktopicons",
                    "wallpaper",
                ] {
                    assert!(
                        view.hits
                            .iter()
                            .any(|hb| hb.target == HitTarget::LiveSelectElement(eid.to_string())),
                        "{locale} {w}x{h}: missing Desktop element tab {eid}"
                    );
                }
                assert_disjoint_hits(&view.hits, &format!("{locale}/{w}x{h}/Desktop"));

                // 4. Icons page (normal & --dev with Guidelines)
                for is_dev in [false, true] {
                    view.dev = is_dev;
                    view.page = PageId::Icons;
                    view.selected_slot = Some("calc.app".into());
                    view.render(&mut surf, &mut text, &mut icons, &pal, scale);
                    assert_disjoint_hits(
                        &view.hits,
                        &format!("{locale}/{w}x{h}/Icons-dev={is_dev}"),
                    );
                }
            }
        }

        // Verify homonym guards keep clean labels in Ukrainian
        {
            let _loc = LocaleGuard::set("uk");
            let spec_muted = modern_palette::slot_spec("muted").unwrap();
            assert_eq!(spec_muted.display_label(), "Muted");
            let spec_card2 = modern_palette::slot_spec("card2").unwrap();
            assert_eq!(spec_card2.display_label(), "Elevated");
            assert_eq!(StartLogoAnim::None.label(), i18n::tr("Off"));
        }

        match old_apps {
            Some(v) => env::set_var("NFUA_APPS_DIR", v),
            None => env::remove_var("NFUA_APPS_DIR"),
        }
        let _ = fs::remove_dir_all(&root);
    }
}
