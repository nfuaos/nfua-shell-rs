//! Live system readers and sandbox-gated writers for NFUA Settings.
//!
//! Every mutating command (`xinput`, `xfconf-query -s`, `pactl set-*`, `timedatectl set-*`,
//! `xdg-mime default`, `nfua-install --updates`, `nfua-sysprop --set-mitigations`,
//! `nfua-accounts --autologin`, `brightness-toggle`, `nfua-osd brightness`, `powerprofilesctl`,
//! wheel helper settings (`nfua-scroll-watch` config / `nfua-scroll --set`),
//! `dbus-update-activation-environment`, `gdbus`)
//! checks `crate::backends::is_sandboxed()` and refuses/dry-runs in test or automation sessions.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::session;
use serde_json::{json, Map, Value};

use crate::{accessx, backends, default_lock};

// ---------------------------------------------------------------------------
// Helpers: root prefix (for NFUA_SETTINGS_ROOT tests) & command runners
// ---------------------------------------------------------------------------

fn sys_root(p: &str) -> PathBuf {
    if let Ok(r) = env::var("NFUA_SETTINGS_ROOT") {
        if !r.is_empty() {
            return PathBuf::from(format!("{r}{p}"));
        }
    }
    PathBuf::from(p)
}

fn read_sys(p: &str) -> String {
    fs::read_to_string(sys_root(p)).unwrap_or_default()
}

pub fn run_capture(prog: &str, args: &[&str]) -> Option<(i32, String, String)> {
    let out = Command::new(prog)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let code = out.status.code().unwrap_or(-1);
    Some((
        code,
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn run_capture_owned(prog: &str, args: &[String]) -> Option<(i32, String, String)> {
    let out = Command::new(prog)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let code = out.status.code().unwrap_or(-1);
    Some((
        code,
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

pub fn has_tool(prog: &str) -> bool {
    if prog.contains('/') {
        return Path::new(prog).is_file();
    }
    let path_var = env::var("PATH").unwrap_or_default();
    for dir in path_var.split(':') {
        if dir.is_empty() {
            continue;
        }
        let cand = Path::new(dir).join(prog);
        if cand.is_file() {
            return true;
        }
    }
    false
}

fn last_line(err: &str, out: &str, code: i32) -> String {
    let src = if !err.trim().is_empty() { err } else { out };
    src.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .unwrap_or_else(|| format!("exit {code}"))
}

// ---------------------------------------------------------------------------
// Live xfconf-query helper (used by visual-effects, a11y-keyboard, mouse, touchpad)
// ---------------------------------------------------------------------------

/// What the running window manager says about itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WmInfo {
    pub name: String,
    pub composited: bool,
}

impl WmInfo {
    /// The shell's own window manager: it has no xfconf channel.
    pub fn is_own(&self) -> bool {
        self.name == "nfua-wm"
    }
}

/// Read the window manager's name and whether a compositing manager runs, straight from X.
pub fn wm_info() -> WmInfo {
    wm_info_on(None).unwrap_or_default()
}

fn wm_info_on(display: Option<&str>) -> Option<WmInfo> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
    let (conn, screen) = x11rb::rust_connection::RustConnection::connect(display).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let atom = |name: &str| Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom);
    let cm = atom(&format!("_NET_WM_CM_S{screen}"))?;
    let composited = conn.get_selection_owner(cm).ok()?.reply().ok()?.owner != 0;
    let name = || {
        let prop = atom("_NET_SUPPORTING_WM_CHECK")?;
        let check = conn.get_property(false, root, prop, AtomEnum::WINDOW, 0, 1).ok()?.reply().ok()?;
        let win = check.value32()?.next()?;
        let name = conn.get_property(false, win, atom("_NET_WM_NAME")?, AtomEnum::ANY, 0, 64).ok()?.reply().ok()?;
        Some(String::from_utf8_lossy(&name.value).into_owned())
    };
    Some(WmInfo { name: name().unwrap_or_default(), composited })
}

/// Every `xfconf-query` goes through here. It starts the old desktop's settings daemon, which nothing in
/// an NFUA session needs, so it only runs while that desktop's session manager does. `None` otherwise.
fn xfconf_query(args: &[&str]) -> Option<(i32, String, String)> {
    #[cfg(test)]
    if let Some(answer) = tests::fake_xfconf(args) {
        return answer;
    }
    xfconf_in_use().then(|| run_capture("xfconf-query", args)).flatten()
}

/// Whether the settings of the old desktop are the ones in use.
pub fn xfconf_in_use() -> bool {
    #[cfg(test)]
    if let Some(f) = tests::fake_facts() {
        return f.old_session;
    }
    // Pages ask several times in a row, and each look walks the process list.
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match *last {
        Some((at, known)) if at.elapsed() < Duration::from_secs(2) => known,
        _ => {
            let now = session::Facts::gather().old_session;
            *last = Some((Instant::now(), now));
            now
        }
    }
}

const NO_XFCONF: &str = "xfconf-query is not available in this session";

pub fn xfconf_get(channel: &str, prop: &str) -> Option<String> {
    let (rc, out, _) = xfconf_query(&["-c", channel, "-p", prop])?;
    if rc != 0 {
        return None;
    }
    Some(out.trim().to_string())
}

pub fn xfconf_get_bool(channel: &str, prop: &str, default: bool) -> bool {
    match xfconf_get(channel, prop).as_deref() {
        Some("true") | Some("1") => true,
        Some("false") | Some("0") => false,
        _ => default,
    }
}

pub fn xfconf_list(channel: &str) -> Vec<String> {
    let Some((rc, out, _)) = xfconf_query(&["-c", channel, "-l"]) else {
        return Vec::new();
    };
    if rc != 0 {
        return Vec::new();
    }
    out.split_whitespace().map(str::to_string).collect()
}

pub fn xfconf_set_bool(channel: &str, prop: &str, val: bool) -> Result<String, String> {
    let v = if val { "true" } else { "false" };
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run xfconf-query -c {channel} -p {prop} -n -t bool -s {v}"
        ));
    }
    let Some((rc, out, err)) =
        xfconf_query(&["-c", channel, "-p", prop, "-n", "-t", "bool", "-s", v])
    else {
        return Err(NO_XFCONF.into());
    };
    if rc != 0 {
        return Err(format!("xfconf-query failed: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Updated {channel} {prop} = {v}."))
}

pub fn xfconf_set_int(channel: &str, prop: &str, val: i64) -> Result<String, String> {
    let v = val.to_string();
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run xfconf-query -c {channel} -p {prop} -n -t int -s {v}"
        ));
    }
    let Some((rc, out, err)) =
        xfconf_query(&["-c", channel, "-p", prop, "-n", "-t", "int", "-s", &v])
    else {
        return Err(NO_XFCONF.into());
    };
    if rc != 0 {
        return Err(format!("xfconf-query failed: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Updated {channel} {prop} = {v}."))
}

pub fn xfconf_set_string(channel: &str, prop: &str, val: &str) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run xfconf-query -c {channel} -p {prop} -n -t string -s {val}"
        ));
    }
    let Some((rc, out, err)) =
        xfconf_query(&["-c", channel, "-p", prop, "-n", "-t", "string", "-s", val])
    else {
        return Err(NO_XFCONF.into());
    };
    if rc != 0 {
        return Err(format!("xfconf-query failed: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Updated {channel} {prop} = {val}."))
}

pub fn xfconf_set_double(channel: &str, prop: &str, val: f64) -> Result<String, String> {
    let v = format!("{val:.6}");
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run xfconf-query -c {channel} -p {prop} -n -t double -s {v}"
        ));
    }
    let Some((rc, out, err)) = xfconf_query(&["-c", channel, "-p", prop, "-n", "-t", "double", "-s", &v]) else {
        return Err(NO_XFCONF.into());
    };
    if rc != 0 {
        return Err(format!("xfconf-query failed: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Updated {channel} {prop} = {v}."))
}

pub fn xfconf_set_ints(channel: &str, prop: &str, vals: &[i64]) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run xfconf-query -c {channel} -p {prop} -n (ints: {vals:?})"
        ));
    }
    let mut args = vec![
        "-c".to_string(),
        channel.to_string(),
        "-p".to_string(),
        prop.to_string(),
        "-n".to_string(),
    ];
    for v in vals {
        args.push("-t".into());
        args.push("int".into());
        args.push("-s".into());
        args.push(v.to_string());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let Some((rc, out, err)) = xfconf_query(&args) else {
        return Err(NO_XFCONF.into());
    };
    if rc != 0 {
        return Err(format!("xfconf-query failed: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Updated {channel} {prop}."))
}

/// Visual Effects live xfconf state (`xfwm4` `/general/box_move`, `/general/box_resize`).
#[derive(Debug, Clone)]
pub struct VisualEffectsState {
    pub show_drag: bool,
    pub show_resize: bool,
    /// The shell's own window manager runs: the two switches do not exist there.
    pub own_wm: bool,
}

impl Default for VisualEffectsState {
    fn default() -> Self {
        Self {
            show_drag: true,
            show_resize: true,
            own_wm: false,
        }
    }
}

pub fn load_visual_effects() -> VisualEffectsState {
    load_visual_effects_for(&wm_info())
}

fn load_visual_effects_for(wm: &WmInfo) -> VisualEffectsState {
    if wm.is_own() {
        return VisualEffectsState { own_wm: true, ..Default::default() };
    }
    VisualEffectsState {
        show_drag: !xfconf_get_bool("xfwm4", "/general/box_move", false),
        show_resize: !xfconf_get_bool("xfwm4", "/general/box_resize", false),
        own_wm: false,
    }
}

pub fn set_visual_effect_box(prop: &str, show_contents: bool) -> Result<String, String> {
    if !backends::is_sandboxed() && wm_info().is_own() {
        return Err("The NFUA window manager always shows window contents.".into());
    }
    xfconf_set_bool("xfwm4", prop, !show_contents)
}

/// Whether `nfua-sessiond` looks after this session and sets the input settings at sign-in.
fn nfua_session() -> bool {
    if xfconf_in_use() {
        return false;
    }
    #[cfg(test)]
    if let Some(f) = tests::fake_facts() {
        return f.sessiond || f.nfua_desktop;
    }
    let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    session::sessiond_running() || desktop.split(':').any(|d| d.eq_ignore_ascii_case("nfua"))
}

/// Keep an input setting for the next sign-in. Nothing to do outside an NFUA session.
fn keep_in_session(key: &str, value: Value) -> Result<(), String> {
    if nfua_session() { keep_in(&session_conf_path(), key, value) } else { Ok(()) }
}

fn keep_in(session_conf: &Path, key: &str, value: Value) -> Result<(), String> {
    // A dragged slider asks for the same value many times.
    if config::read(session_conf).get(key) == Some(&value) {
        return Ok(());
    }
    config::merge_write(session_conf, &Map::from_iter([(key.to_string(), value)]), &[], false)
        .map(|_| ())
        .map_err(|e| format!("Not saved for the next sign-in: {e}"))
}

fn on_off(on: bool) -> Value {
    json!(if on { "on" } else { "off" })
}

/// The key of `nfua-sessiond` for an accessibility switch.
fn a11y_session_key(prop: &str) -> Option<&'static str> {
    Some(match prop {
        "/StickyKeys" => "a11y_sticky_keys",
        "/SlowKeys" => "a11y_slow_keys",
        "/BounceKeys" => "a11y_bounce_keys",
        "/MouseKeys" => "a11y_mouse_keys",
        _ => return None,
    })
}

/// Accessibility Keyboard live state (`accessibility` channel, or the X server's own controls).
#[derive(Debug, Clone, Default)]
pub struct A11yKeyboardState {
    pub sticky_keys: bool,
    pub slow_keys: bool,
    pub bounce_keys: bool,
    pub mouse_keys: bool,
    /// Set in the X server only, nothing brings it back after the next sign-in.
    pub until_sign_out: bool,
}

pub fn load_a11y_keyboard() -> A11yKeyboardState {
    if !xfconf_in_use() {
        let live = accessx::read().unwrap_or_default();
        return A11yKeyboardState { until_sign_out: !nfua_session(), ..live };
    }
    A11yKeyboardState {
        sticky_keys: xfconf_get_bool("accessibility", "/StickyKeys", false),
        slow_keys: xfconf_get_bool("accessibility", "/SlowKeys", false),
        bounce_keys: xfconf_get_bool("accessibility", "/BounceKeys", false),
        mouse_keys: xfconf_get_bool("accessibility", "/MouseKeys", false),
        until_sign_out: false,
    }
}

pub fn set_a11y_key(prop: &str, on: bool) -> Result<String, String> {
    if backends::is_sandboxed() || xfconf_in_use() {
        return xfconf_set_bool("accessibility", prop, on);
    }
    accessx::set(prop, on)?;
    if let Some(key) = a11y_session_key(prop) {
        keep_in_session(key, on_off(on))?;
    }
    Ok(format!(
        "{} {}{}.",
        prop.trim_start_matches('/').replace("Keys", " Keys"),
        if on { "on" } else { "off" },
        if nfua_session() { "" } else { " until you sign out" }
    ))
}

// ---------------------------------------------------------------------------
// 1. MOUSE (xinput + xfconf pointers + mouse-flat-guard.conf + primary paste + nfua-scroll)
// ---------------------------------------------------------------------------

pub const SPEED_PROP: &str = "libinput Accel Speed";
pub const PROFILE_PROP: &str = "libinput Accel Profile Enabled";
pub const LEFT_PROP: &str = "libinput Left Handed Enabled";
pub const MOUSE_NOTCHES: i64 = 11;

pub fn speed_to_notch(speed: f64) -> i64 {
    ((speed * 5.0).round() as i64 + 6).clamp(1, MOUSE_NOTCHES)
}

pub fn notch_to_speed(notch: i64) -> f64 {
    (notch.clamp(1, MOUSE_NOTCHES) - 6) as f64 / 5.0
}

/// Device name sanitization matching xfce4-settings `pointers` channel rule.
pub fn xf_pointer_name(device_name: &str) -> String {
    let mut out = String::with_capacity(device_name.len());
    for ch in device_name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if ch == ' ' {
            out.push('_');
        }
    }
    out
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct XinputPointer {
    pub id: String,
    pub name: String,
    pub props: HashMap<String, String>,
    pub floating: bool,
}

pub fn list_xinput_pointers() -> Vec<XinputPointer> {
    let Some((rc, out, _)) = run_capture("xinput", &["list"]) else {
        return Vec::new();
    };
    if rc != 0 {
        return Vec::new();
    }
    let mut devs = Vec::new();
    for line in out.lines() {
        let Some((left, right)) = line.split_once("id=") else {
            continue;
        };
        let is_slave_ptr = right.contains("slave") && right.contains("pointer");
        let is_floating = right.contains("floating") && right.contains("slave");
        if !is_slave_ptr && !is_floating {
            continue;
        }
        let id: String = right.chars().take_while(|c| c.is_ascii_digit()).collect();
        if id.is_empty() {
            continue;
        }
        let name = left
            .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
            .trim()
            .to_string();
        if name.is_empty() || name.contains("XTEST") {
            continue;
        }
        let mut props = HashMap::new();
        if let Some((rc2, ptxt, _)) = run_capture("xinput", &["list-props", &id]) {
            if rc2 == 0 {
                for pl in ptxt.lines() {
                    if let Some((lhs, rhs)) = pl.split_once("):") {
                        if let Some((pname, _)) = lhs.rsplit_once('(') {
                            props.insert(pname.trim().to_string(), rhs.trim().to_string());
                        }
                    }
                }
            }
        }
        if is_floating
            && !props.contains_key(SPEED_PROP)
            && !props.contains_key("libinput Tapping Enabled")
            && !props.contains_key("Device Accel Profile")
        {
            continue;
        }
        devs.push(XinputPointer {
            id,
            name,
            props,
            floating: is_floating,
        });
    }
    devs
}

fn known_xfconf_pointer_names() -> Vec<String> {
    let mut out = Vec::new();
    for p in xfconf_list("pointers") {
        let trimmed = p.trim_start_matches('/');
        if let Some((dev, rest)) = trimmed.split_once("/Properties/") {
            if !dev.is_empty() && !rest.is_empty() && !out.iter().any(|x| x == dev) {
                out.push(dev.to_string());
            }
        }
    }
    out
}

fn parse_first_f64(s: &str) -> Option<f64> {
    s.replace(',', " ")
        .split_whitespace()
        .next()
        .and_then(|t| t.parse::<f64>().ok())
}

fn parse_ints_csv(s: &str) -> Vec<i64> {
    s.replace(',', " ")
        .split_whitespace()
        .filter_map(|t| t.parse::<f64>().ok().map(|f| f.round() as i64))
        .collect()
}

fn mouse_flat_guard_conf_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("mouse-flat-guard.conf")
}

fn read_guard_conf() -> Option<(String, f64)> {
    let txt = fs::read_to_string(mouse_flat_guard_conf_path()).ok()?;
    let mut prof = None;
    let mut speed = None;
    for l in txt.lines() {
        if let Some(v) = l.strip_prefix("profile=") {
            prof = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("speed=") {
            speed = v.trim().parse::<f64>().ok();
        }
    }
    Some((prof?, speed?))
}

#[derive(Debug, Clone)]
pub struct MouseState {
    pub left_handed: bool,
    pub speed: f64,
    pub notch: i64,
    pub adaptive_profile: bool,
    pub middle_paste: bool,
    pub scroll_enabled: bool,
    pub scroll_lines: i64,
    pub scroll_modifier_once: bool,
    pub scroll_status: String,
    pub scroll_available: bool,
    /// The wheel helper is running and scaling the wheel right now.
    pub scroll_active: bool,
    pub mouse_count: usize,
    pub mouse_names: Vec<String>,
}

impl Default for MouseState {
    fn default() -> Self {
        Self {
            left_handed: false,
            speed: 0.0,
            notch: 6,
            adaptive_profile: false,
            middle_paste: false,
            scroll_enabled: true,
            scroll_lines: 3,
            scroll_modifier_once: true,
            scroll_status: String::new(),
            scroll_available: false,
            scroll_active: false,
            mouse_count: 0,
            mouse_names: Vec::new(),
        }
    }
}

pub fn load_mouse_state() -> MouseState {
    let mut st = MouseState::default();
    let devs = list_xinput_pointers();
    let mice: Vec<&XinputPointer> = devs
        .iter()
        .filter(|d| d.props.contains_key(SPEED_PROP))
        .collect();
    st.mouse_count = mice.len();
    st.mouse_names = mice.iter().map(|d| d.name.clone()).collect();

    if let Some(first) = mice.first() {
        st.speed = first
            .props
            .get(SPEED_PROP)
            .and_then(|v| parse_first_f64(v))
            .unwrap_or(0.0)
            .clamp(-1.0, 1.0);
        st.adaptive_profile = first
            .props
            .get(PROFILE_PROP)
            .map(|v| parse_ints_csv(v).first().copied() == Some(1))
            .unwrap_or(false);
        st.left_handed = mice.iter().any(|m| {
            m.props
                .get(LEFT_PROP)
                .map(|v| v.trim() == "1")
                .unwrap_or(false)
        });
    } else if let Some((prof, spd)) = read_guard_conf() {
        st.adaptive_profile = prof.starts_with('1');
        st.speed = spd.clamp(-1.0, 1.0);
    }
    st.notch = speed_to_notch(st.speed);
    st.middle_paste = if xfconf_in_use() {
        xfconf_get_bool("xsettings", "/Gtk/EnablePrimaryPaste", false)
    } else {
        session_middle_paste(&session_conf_path(), &gtk3_ini_path())
    };

    // Wheel helper (nfua-scroll-watch): settings file + live status file, no subprocess unless
    // only the old `nfua-scroll` command-line tool is installed.
    let has_factor = devs.iter().any(|d| d.props.contains_key(WHEEL_FACTOR_PROP));
    let wheel = detect_wheel_helper(&WheelHelperEnv::live(has_factor), || {
        has_tool(LEGACY_SCROLL_CLI)
            .then(|| run_capture(LEGACY_SCROLL_CLI, &["--status"]))
            .flatten()
    });
    st.scroll_enabled = wheel.enabled;
    st.scroll_lines = wheel.lines;
    st.scroll_modifier_once = wheel.modifier_once;
    st.scroll_available = wheel.available();
    st.scroll_active = wheel.active();
    st.scroll_status = wheel.status;

    st
}

// ---------------------------------------------------------------------------
// Wheel helper (nfua-scroll-watch)
// ---------------------------------------------------------------------------
//
// `nfua-scroll-watch` (XDG autostart `nfua-scroll.desktop`, started by nfua-sessiond) sets the
// patched libinput driver's wheel factor per window. It reads its settings from
// `<config>/nfua/scroll/config.json` (`enabled`, `lines`, `modifier_once`, `rules`) and reloads
// them on change (inotify, atomic replace included). While it runs it publishes
// `$XDG_RUNTIME_DIR/nfua-scroll_<display>.status.json` (`pid`, `driver`, ...) and removes the file
// on a clean exit. The old `nfua-scroll` command-line tool is only used when it is installed.

/// Wheel-factor property of the patched libinput X driver.
pub const WHEEL_FACTOR_PROP: &str = "libinput Scroll Wheel Factor";
/// The wheel helper daemon.
pub const WHEEL_HELPER_BIN: &str = "nfua-scroll-watch";
/// Older command-line front end (`--status`, `--set`, `--enable`, `--disable`).
const LEGACY_SCROLL_CLI: &str = "nfua-scroll";
const WHEEL_LINES_MIN: i64 = 1;
const WHEEL_LINES_MAX: i64 = 20;

/// Where the wheel helper keeps its pieces. Tests point every path at a fake tree.
#[derive(Debug, Clone)]
pub struct WheelHelperEnv {
    /// Directory of the live status file (`$NFUA_SCROLL_RUN`, else `$XDG_RUNTIME_DIR`).
    pub runtime_dir: Option<PathBuf>,
    /// `$DISPLAY` of this session (`:0` -> `nfua-scroll_0.status.json`).
    pub display: String,
    /// The helper's settings file.
    pub config_file: PathBuf,
    /// Every place the helper binary may be installed.
    pub bin_paths: Vec<PathBuf>,
    /// `/proc`, to tell a running helper from a stale status file.
    pub proc_dir: PathBuf,
    /// Some pointer already exposes [`WHEEL_FACTOR_PROP`] (the driver is patched).
    pub driver_has_factor: bool,
}

fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// `$NFUA_SCROLL_CONFIG`, else `<config>/nfua/scroll/config.json`.
pub fn wheel_config_path() -> PathBuf {
    env_nonempty("NFUA_SCROLL_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Config).join(paths::ROOT).join("scroll").join("config.json"))
}

impl WheelHelperEnv {
    pub fn live(driver_has_factor: bool) -> Self {
        let mut bin_paths: Vec<PathBuf> = env::var("PATH")
            .unwrap_or_default()
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| Path::new(d).join(WHEEL_HELPER_BIN))
            .collect();
        let home = paths::home_dir();
        bin_paths.push(home.join(".local/bin").join(WHEEL_HELPER_BIN));
        bin_paths.push(home.join(".local/libexec/nfua").join(WHEEL_HELPER_BIN));
        for sys in [
            "/usr/lib/nfua/nfua-scroll/nfua-scroll-watch",
            "/usr/libexec/nfua/nfua-scroll-watch",
            "/usr/lib/nfua/nfua-scroll-watch",
            "/usr/bin/nfua-scroll-watch",
        ] {
            bin_paths.push(sys_root(sys));
        }
        Self {
            runtime_dir: env_nonempty("NFUA_SCROLL_RUN")
                .or_else(|| env_nonempty("XDG_RUNTIME_DIR"))
                .map(PathBuf::from),
            display: env::var("DISPLAY").unwrap_or_default(),
            config_file: wheel_config_path(),
            bin_paths,
            proc_dir: sys_root("/proc"),
            driver_has_factor,
        }
    }
}

/// What the wheel helper is doing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WheelHelper {
    pub installed: bool,
    pub running: bool,
    pub patched: bool,
    pub enabled: bool,
    pub lines: i64,
    pub modifier_once: bool,
    pub status: String,
}

impl WheelHelper {
    /// The wheel controls can work: the helper is installed and the driver has the factor.
    pub fn available(&self) -> bool {
        self.installed && self.patched
    }

    /// The helper is really scaling the wheel at this moment.
    pub fn active(&self) -> bool {
        self.running && self.patched && self.enabled
    }
}

fn json_flag(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|n| n != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn json_lines(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .map(|n| n.clamp(WHEEL_LINES_MIN, WHEEL_LINES_MAX))
}

/// Status-file names the helper may use for `display` (`:0`, `host:0.0`, ...).
fn wheel_status_names(display: &str) -> Vec<String> {
    let num = display.rsplit(':').next().unwrap_or("").trim();
    let mut out = Vec::new();
    for cand in [num, num.split('.').next().unwrap_or("")] {
        if !cand.is_empty() && !cand.contains('/') {
            let name = format!("nfua-scroll_{cand}.status.json");
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// The `driver` field of a status file whose helper process is still alive.
fn live_wheel_status(env: &WheelHelperEnv) -> Option<String> {
    let dir = env.runtime_dir.as_ref()?;
    let mut files: Vec<PathBuf> = wheel_status_names(&env.display).iter().map(|n| dir.join(n)).collect();
    // Another display name format: any status file whose helper is alive still counts.
    if let Ok(rd) = fs::read_dir(dir) {
        let mut extra: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("nfua-scroll_") && n.ends_with(".status.json"))
            })
            .filter(|p| !files.contains(p))
            .collect();
        extra.sort();
        files.extend(extra);
    }
    files.iter().find_map(|f| {
        let val: Value = serde_json::from_str(&fs::read_to_string(f).ok()?).ok()?;
        let pid = val.get("pid").and_then(Value::as_i64).filter(|p| *p > 0)?;
        let comm = fs::read_to_string(env.proc_dir.join(pid.to_string()).join("comm")).ok()?;
        comm.trim()
            .starts_with("nfua-scroll")
            .then(|| val.get("driver").and_then(Value::as_str).unwrap_or("").to_string())
    })
}

/// The old `nfua-scroll --status` JSON (`settings`, `system.driver_file`, `running`).
fn wheel_from_legacy_status(rc: i32, out: &str, err: &str) -> WheelHelper {
    let mut w = WheelHelper {
        installed: true,
        running: false,
        patched: false,
        enabled: true,
        lines: 3,
        modifier_once: true,
        status: String::new(),
    };
    if rc != 0 {
        w.status = last_line(err, out, rc);
        return w;
    }
    let Ok(val) = serde_json::from_str::<Value>(out) else {
        w.status = last_line(err, out, rc);
        return w;
    };
    if let Some(s) = val.get("settings") {
        w.enabled = json_flag(s.get("enabled")).unwrap_or(true);
        w.lines = json_lines(s.get("lines")).unwrap_or(3);
        w.modifier_once = json_flag(s.get("modifier_once")).unwrap_or(true);
    }
    let driver = val
        .get("system")
        .and_then(|x| x.get("driver_file"))
        .and_then(Value::as_str)
        .or_else(|| val.get("driver").and_then(Value::as_str))
        .unwrap_or("");
    w.patched = driver == "patched";
    w.running = json_flag(val.get("running")).unwrap_or(false);
    w.status = wheel_status_text(&w);
    w
}

fn wheel_status_text(w: &WheelHelper) -> String {
    if !w.installed {
        "Wheel helper (nfua-scroll-watch) is not installed".into()
    } else if !w.patched {
        "X input driver has no wheel-factor property".into()
    } else if !w.enabled {
        "Wheel scaling is off (1 step per notch)".into()
    } else if w.running {
        format!("Helper running · {} lines/notch · driver patched", w.lines)
    } else {
        "Helper stopped (values saved for next start)".into()
    }
}

/// Find the wheel helper and read its state. `legacy` runs `nfua-scroll --status` and is only
/// called when `nfua-scroll-watch` is neither running nor installed.
pub fn detect_wheel_helper(
    env: &WheelHelperEnv,
    legacy: impl FnOnce() -> Option<(i32, String, String)>,
) -> WheelHelper {
    let live = live_wheel_status(env);
    let installed = live.is_some() || env.bin_paths.iter().any(|p| p.is_file());
    if !installed {
        if let Some((rc, out, err)) = legacy() {
            return wheel_from_legacy_status(rc, &out, &err);
        }
    }
    let cfg = config::read(&env.config_file);
    let mut w = WheelHelper {
        installed,
        running: live.is_some(),
        patched: env.driver_has_factor || live.as_deref() == Some("patched"),
        enabled: json_flag(cfg.get("enabled")).unwrap_or(true),
        lines: json_lines(cfg.get("lines")).unwrap_or(3),
        modifier_once: json_flag(cfg.get("modifier_once")).unwrap_or(true),
        status: String::new(),
    };
    w.status = wheel_status_text(&w);
    w
}

/// JSON value saved for a wheel helper setting (`enabled`, `lines`, `modifier_once`).
fn wheel_setting_value(key: &str, val: &str) -> Result<Value, String> {
    match key {
        "enabled" | "modifier_once" => json_flag(Some(&Value::String(val.into())))
            .map(Value::Bool)
            .ok_or_else(|| format!("{key} must be true or false, not {val:?}")),
        "lines" => val
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|n| (WHEEL_LINES_MIN..=WHEEL_LINES_MAX).contains(n))
            .map(Value::from)
            .ok_or_else(|| format!("lines must be {WHEEL_LINES_MIN}..{WHEEL_LINES_MAX}, not {val:?}")),
        _ => Err(format!("unknown wheel setting {key:?}")),
    }
}

/// Merge one setting into the helper's settings file; the running helper reloads it at once.
/// Other keys (per-program `rules`) stay as they are.
fn save_wheel_setting(path: &Path, key: &str, val: &str) -> Result<(), String> {
    let mut changes = Map::new();
    changes.insert(key.to_string(), wheel_setting_value(key, val)?);
    config::merge_write(path, &changes, &[], false).map(|_| ())
}

pub fn set_mouse_left_handed(left_handed: bool) -> Result<String, String> {
    let val_i = if left_handed { 1 } else { 0 };
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would set libinput Left Handed Enabled = {val_i} via xinput + xfconf pointers"
        ));
    }
    let devs = list_xinput_pointers();
    let mice: Vec<&XinputPointer> = devs
        .iter()
        .filter(|d| d.props.contains_key(LEFT_PROP) && d.props.contains_key(SPEED_PROP))
        .collect();
    let mut names = known_xfconf_pointer_names();
    for m in &mice {
        let xn = xf_pointer_name(&m.name);
        if !xn.is_empty() && !names.contains(&xn) {
            names.push(xn);
        }
    }
    let prop_xf = LEFT_PROP.replace(' ', "_");
    for n in &names {
        let _ = xfconf_set_int("pointers", &format!("/{n}/Properties/{prop_xf}"), val_i);
    }
    for m in &mice {
        let _ = run_capture("xinput", &["set-prop", &m.id, LEFT_PROP, &val_i.to_string()]);
    }
    keep_in_session("mouse_left_handed", on_off(left_handed))?;
    Ok(format!(
        "Primary button set to {}.",
        if left_handed { "Right" } else { "Left" }
    ))
}

pub fn set_mouse_speed_notch(notch: i64, adaptive: bool) -> Result<String, String> {
    let clamped = notch.clamp(1, MOUSE_NOTCHES);
    let speed = notch_to_speed(clamped);
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would set mouse speed notch {clamped}/11 ({speed:.2}) via xinput + xfconf + mouse-flat-guard.conf"
        ));
    }
    let devs = list_xinput_pointers();
    let mice: Vec<&XinputPointer> = devs
        .iter()
        .filter(|d| d.props.contains_key(SPEED_PROP))
        .collect();
    let mut names = known_xfconf_pointer_names();
    for m in &mice {
        let xn = xf_pointer_name(&m.name);
        if !xn.is_empty() && !names.contains(&xn) {
            names.push(xn);
        }
    }
    let spd_prop_xf = SPEED_PROP.replace(' ', "_");
    let prof_prop_xf = PROFILE_PROP.replace(' ', "_");
    let prof_ints: &[i64] = if adaptive { &[1, 0, 0] } else { &[0, 1, 0] };
    for n in &names {
        let _ = xfconf_set_ints("pointers", &format!("/{n}/Properties/{prof_prop_xf}"), prof_ints);
        let _ = xfconf_set_double("pointers", &format!("/{n}/Properties/{spd_prop_xf}"), speed);
    }
    let spd_s = format!("{speed:.6}");
    for m in &mice {
        if let Some(raw_prof) = m.props.get(PROFILE_PROP) {
            let count = raw_prof.split(',').count().clamp(2, prof_ints.len());
            let mut xargs = vec!["set-prop".to_string(), m.id.clone(), PROFILE_PROP.to_string()];
            for &pv in &prof_ints[..count] {
                xargs.push(pv.to_string());
            }
            let _ = run_capture_owned("xinput", &xargs);
        }
        let _ = run_capture("xinput", &["set-prop", &m.id, SPEED_PROP, &spd_s]);
    }
    keep_in_session("pointer_speed", json!(clamped))?;
    // Keep mouse-flat-guard.conf synchronized if guard exists or config exists
    let guard_bin = paths::home_dir().join(".local/bin/mouse-flat-guard");
    let guard_cfg = mouse_flat_guard_conf_path();
    if guard_bin.is_file() || guard_cfg.is_file() {
        let prof_s = if adaptive { "1 0 0" } else { "0 1 0" };
        let body = format!(
            "# written by nfua-settings; read by ~/.local/bin/mouse-flat-guard\nprofile={prof_s}\nspeed={speed:.6}\n"
        );
        if let Some(par) = guard_cfg.parent() {
            let _ = fs::create_dir_all(par);
        }
        let tmp = guard_cfg.with_extension("conf.tmp");
        if fs::write(&tmp, body).is_ok() {
            let _ = fs::rename(&tmp, &guard_cfg);
        }
        wake_mouse_flat_guard(&guard_bin);
    }
    Ok(format!("Cursor speed set to {clamped}/11 ({speed:+.1})."))
}

fn wake_mouse_flat_guard(guard_bin: &Path) {
    let target = guard_bin.to_string_lossy().into_owned();
    let my_uid = unsafe { libc::geteuid() };
    let Ok(rd) = fs::read_dir("/proc") else {
        return;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(ps) = fname.to_str() else { continue };
        let Ok(pid) = ps.parse::<i32>() else { continue };
        let pdir = ent.path();
        if let Ok(meta) = fs::metadata(&pdir) {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != my_uid {
                continue;
            }
        }
        if let Ok(raw) = fs::read(pdir.join("cmdline")) {
            let parts: Vec<String> = raw
                .split(|&b| b == 0)
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            if parts.iter().any(|a| a == &target) {
                unsafe {
                    libc::kill(pid, libc::SIGUSR1);
                }
            }
        }
    }
}

/// Settings of `nfua-sessiond`. It watches the file and publishes `xsettings_extra` at once.
fn session_conf_path() -> PathBuf {
    backends::app_cfg_path("session", "config.json")
}

fn gtk3_ini_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("gtk-3.0/settings.ini")
}

/// GTK settings files that carry `gtk-enable-primary-paste` (GTK 3 and GTK 4 read their own).
pub const PRIMARY_PASTE_INI_DIRS: [&str; 2] = ["gtk-3.0", "gtk-4.0"];

/// Write `gtk-enable-primary-paste=0/1` into both `gtk-3.0/settings.ini` and
/// `gtk-4.0/settings.ini` under the config root `cfg_root` (other keys are kept).
pub fn write_primary_paste_ini_files(cfg_root: &Path, on: bool) -> Result<(), String> {
    for dir in PRIMARY_PASTE_INI_DIRS {
        update_ini_key(
            &cfg_root.join(dir).join("settings.ini"),
            "Settings",
            "gtk-enable-primary-paste",
            if on { "1" } else { "0" },
        )?;
    }
    Ok(())
}

/// What programs go by: XSETTINGS, then their own file, then the toolkit's default.
fn session_middle_paste(session_conf: &Path, gtk3_ini: &Path) -> bool {
    let published = config::read(session_conf)
        .get("xsettings_extra")
        .and_then(|x| x.get("Gtk/EnablePrimaryPaste"))
        .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)));
    let own_file = || {
        let text = fs::read_to_string(gtk3_ini).ok()?;
        let value = text.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == "gtk-enable-primary-paste").then(|| v.trim().to_ascii_lowercase())
        })?;
        Some(value == "1" || value == "true")
    };
    published.or_else(own_file).unwrap_or(false)
}

fn set_session_middle_paste(session_conf: &Path, on: bool) -> Result<(), String> {
    let mut changes = Map::new();
    changes.insert("xsettings_extra.Gtk/EnablePrimaryPaste".into(), json!(on));
    config::merge_write(session_conf, &changes, &[], false).map(|_| ())
}

pub fn set_mouse_middle_paste(on: bool) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would set /Gtk/EnablePrimaryPaste={on} and gtk-3.0/gtk-4.0 settings.ini"
        ));
    }
    if xfconf_in_use() {
        xfconf_set_bool("xsettings", "/Gtk/EnablePrimaryPaste", on)?;
    } else {
        set_session_middle_paste(&session_conf_path(), on)?;
    }
    write_primary_paste_ini_files(&paths::xdg_base(XdgKind::Config), on)?;
    Ok(format!(
        "Middle-click paste {}.",
        if on { "enabled" } else { "disabled" }
    ))
}

pub fn update_ini_key(path: &Path, section: &str, key: &str, value: &str) -> Result<(), String> {
    let existing = fs::read_to_string(path).unwrap_or_default();
    let sec_hdr = format!("[{section}]");
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    let mut in_sec = false;
    let mut found_sec = false;
    let mut replaced = false;
    let mut insert_at = lines.len();

    for (idx, l) in lines.iter_mut().enumerate() {
        let tr = l.trim();
        if tr.starts_with('[') && tr.ends_with(']') {
            if in_sec && !replaced {
                insert_at = idx;
            }
            in_sec = tr == sec_hdr;
            if in_sec {
                found_sec = true;
            }
            continue;
        }
        if in_sec {
            if let Some((k, _)) = tr.split_once('=') {
                if k.trim() == key {
                    *l = format!("{key}={value}");
                    replaced = true;
                }
            }
            if !replaced {
                insert_at = idx + 1;
            }
        }
    }

    if !found_sec {
        if !lines.is_empty() && !lines.last().is_some_and(|l| l.is_empty()) {
            lines.push(String::new());
        }
        lines.push(sec_hdr);
        lines.push(format!("{key}={value}"));
    } else if !replaced {
        lines.insert(insert_at, format!("{key}={value}"));
    }

    if let Some(par) = path.parent() {
        fs::create_dir_all(par).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("ini.tmp");
    let mut out = lines.join("\n");
    out.push('\n');
    fs::write(&tmp, out).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Turn wheel scaling on or off: `nfua-scroll --enable|--disable` when that tool is installed,
/// otherwise `enabled` in the helper's settings file (nfua-scroll-watch reloads it).
pub fn set_scroll_enabled(on: bool) -> Result<String, String> {
    let arg = if on { "--enable" } else { "--disable" };
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would save enabled={on} for the wheel helper ({arg})"));
    }
    if has_tool(LEGACY_SCROLL_CLI) {
        let Some((rc, out, err)) = run_capture(LEGACY_SCROLL_CLI, &[arg]) else {
            return Err("nfua-scroll failed: could not start it".into());
        };
        if rc != 0 {
            return Err(format!("nfua-scroll failed: {}", last_line(&err, &out, rc)));
        }
    } else {
        save_wheel_setting(&wheel_config_path(), "enabled", if on { "true" } else { "false" })
            .map_err(|e| format!("nfua-scroll failed: {e}"))?;
    }
    Ok(format!("Wheel scaling {}.", if on { "enabled" } else { "disabled" }))
}

/// Save one wheel helper setting (`lines`, `modifier_once`, `enabled`).
pub fn set_scroll_key(key: &str, val: &str) -> Result<String, String> {
    let pair = format!("{key}={val}");
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would save {pair} for the wheel helper"));
    }
    if has_tool(LEGACY_SCROLL_CLI) {
        let Some((rc, out, err)) = run_capture(LEGACY_SCROLL_CLI, &["--set", &pair]) else {
            return Err("nfua-scroll failed: could not start it".into());
        };
        if rc != 0 {
            return Err(format!("nfua-scroll failed: {}", last_line(&err, &out, rc)));
        }
    } else {
        save_wheel_setting(&wheel_config_path(), key, val).map_err(|e| format!("nfua-scroll failed: {e}"))?;
    }
    Ok(format!("Scroll {key} set to {val}."))
}

// ---------------------------------------------------------------------------
// 2. UPDATE (real nfua-install --updates list/auto/check)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UpdateAutoState {
    pub available: bool,
    pub enabled: bool,
    pub installed: bool,
    pub schedule: String,
    pub day: i64,
    pub time: String,
    pub what: String,
    pub mode: String,
    pub nfua_count: usize,
    pub ubuntu_count: usize,
    pub security_count: usize,
    pub total_count: usize,
    pub last_checked_text: String,
}

impl Default for UpdateAutoState {
    fn default() -> Self {
        Self {
            available: false,
            enabled: false,
            installed: false,
            schedule: "daily".into(),
            day: 0,
            time: "03:30".into(),
            what: "security".into(),
            mode: "notify".into(),
            nfua_count: 0,
            ubuntu_count: 0,
            security_count: 0,
            total_count: 0,
            last_checked_text: String::new(),
        }
    }
}

pub fn load_update_auto_state() -> UpdateAutoState {
    let mut st = UpdateAutoState::default();
    let Some((rc, out, _)) = run_capture("nfua-install", &["--updates", "list", "--json"]) else {
        return st;
    };
    if rc != 0 {
        return st;
    }
    let start = out.find('{').unwrap_or(0);
    let Ok(val) = serde_json::from_str::<Value>(&out[start..]) else {
        return st;
    };
    st.available = true;
    if let Some(auto) = val.get("auto").and_then(Value::as_object) {
        st.enabled = auto.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        st.installed = auto.get("installed").and_then(Value::as_bool).unwrap_or(false);
        if let Some(s) = auto.get("schedule").and_then(Value::as_str) {
            if matches!(s, "daily" | "weekly") {
                st.schedule = s.to_string();
            }
        }
        if let Some(d) = auto.get("day").and_then(Value::as_i64) {
            st.day = d.clamp(0, 6);
        }
        if let Some(t) = auto.get("time").and_then(Value::as_str) {
            if !t.is_empty() {
                st.time = t.to_string();
            }
        }
        if let Some(w) = auto.get("what").and_then(Value::as_str) {
            if matches!(w, "security" | "all") {
                st.what = w.to_string();
            }
        }
        if let Some(m) = auto.get("mode").and_then(Value::as_str) {
            if matches!(m, "notify" | "install") {
                st.mode = m.to_string();
            }
        }
    }
    if let Some(cnt) = val.get("counts").and_then(Value::as_object) {
        st.nfua_count = cnt.get("nfua").and_then(Value::as_u64).unwrap_or(0) as usize;
        st.ubuntu_count = cnt.get("ubuntu").and_then(Value::as_u64).unwrap_or(0) as usize;
        st.security_count = cnt.get("security").and_then(Value::as_u64).unwrap_or(0) as usize;
        st.total_count = cnt.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
    }
    if let Some(ts) = val.get("last_checked").and_then(Value::as_u64) {
        if ts > 0 {
            st.last_checked_text = format_unix_ts(ts);
        }
    }
    st
}

fn format_unix_ts(secs: u64) -> String {
    let s = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&s, &mut tm);
    }
    format!(
        "{:02}.{:02}.{:04} {:02}:{:02}",
        tm.tm_mday,
        tm.tm_mon + 1,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

pub fn set_update_auto_enabled(on: bool) -> Result<String, String> {
    let arg = if on { "on" } else { "off" };
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run nfua-install --updates auto {arg}"));
    }
    let Some((rc, out, err)) = run_capture("nfua-install", &["--updates", "auto", arg]) else {
        return Err("nfua-install is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Automatic updates: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Automatic updates turned {arg}."))
}

pub fn set_update_auto_option(key: &str, value: &str) -> Result<String, String> {
    let kv = format!("{key}={value}");
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run nfua-install --updates auto set {kv}"));
    }
    let Some((rc, out, err)) = run_capture("nfua-install", &["--updates", "auto", "set", &kv])
    else {
        return Err("nfua-install is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Automatic updates: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Automatic updates {key} set to {value}."))
}

pub fn run_update_check_now() -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok("Dry-run: would run nfua-install --updates check".into());
    }
    let Some((rc, out, err)) = run_capture("nfua-install", &["--updates", "check"]) else {
        return Err("nfua-install is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Update check failed: {}", last_line(&err, &out, rc)));
    }
    Ok("Update check complete.".into())
}

// ---------------------------------------------------------------------------
// 3. DISPLAY BRIGHTNESS + GPU POWER LIMIT + SCALE ENV PROPAGATION
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BrightnessState {
    pub level: Option<i64>,
    pub min_pct: i64,
    pub panel_id: Option<String>,
    pub ddc_bus: Option<String>,
    pub label: String,
}

impl Default for BrightnessState {
    fn default() -> Self {
        Self {
            level: None,
            min_pct: 0,
            panel_id: None,
            ddc_bus: None,
            label: "Reading monitor brightness…".into(),
        }
    }
}

impl BrightnessState {
    /// A brightness slider has something to drive: a level was read, or a backlight panel or a
    /// DDC/CI bus was found. With none of these the brightness is "not reported" and no live
    /// slider is shown (it would send values to nothing and show a made-up level).
    pub fn has_target(&self) -> bool {
        self.level.is_some() || self.panel_id.is_some() || self.ddc_bus.is_some()
    }
}

fn cached_ddc_bus() -> Option<String> {
    let rt = paths::runtime_dir();
    let p = rt.join("brightness-toggle.bus");
    if let Ok(s) = fs::read_to_string(&p) {
        let t = s.trim();
        if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
            return Some(t.to_string());
        }
    }
    None
}

pub fn load_brightness_state() -> BrightnessState {
    // 1. Check nfua-osd --get-brightness --json (laptop internal backlight or DDC device)
    if let Some((rc, out, _)) = run_capture("nfua-osd", &["--get-brightness", "--json"]) {
        if rc == 0 {
            if let Ok(val) = serde_json::from_str::<Value>(&out) {
                let def_id = val.get("default").and_then(Value::as_str).unwrap_or("");
                if let Some(devs) = val.get("devices").and_then(Value::as_array) {
                    if let Some(dev) = devs
                        .iter()
                        .find(|d| d.get("id").and_then(Value::as_str) == Some(def_id))
                    {
                        if dev.get("kind").and_then(Value::as_str) == Some("internal") {
                            let lvl = dev
                                .get("level")
                                .or_else(|| val.get("level"))
                                .and_then(Value::as_i64)
                                .map(|v| v.clamp(0, 100));
                            let min_pct = dev
                                .get("min")
                                .and_then(Value::as_i64)
                                .unwrap_or(5)
                                .clamp(0, 100);
                            return BrightnessState {
                                level: lvl,
                                min_pct,
                                panel_id: Some(def_id.to_string()),
                                ddc_bus: None,
                                label: format!("Built-in display ({def_id})"),
                            };
                        }
                    }
                }
            }
        }
    }

    // 2. Desktop DDC/CI via cached bus
    if let Some(bus) = cached_ddc_bus() {
        let mut level = None;
        if has_tool("ddcutil") {
            if let Some((rc, out, _)) = run_capture(
                "ddcutil",
                &[
                    "--bus",
                    &bus,
                    "--skip-ddc-checks",
                    "--brief",
                    "--terse",
                    "getvcp",
                    "10",
                ],
            ) {
                if rc == 0 {
                    // Format: VCP 10 C 65 100
                    for line in out.lines() {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 4 && parts[0] == "VCP" {
                            if let Ok(v) = parts[3].parse::<i64>() {
                                level = Some(v.clamp(0, 100));
                                break;
                            }
                        }
                    }
                }
            }
        }
        return BrightnessState {
            level,
            min_pct: 0,
            panel_id: None,
            ddc_bus: Some(bus.clone()),
            label: match level {
                Some(l) => format!("External monitor ({l}%, DDC/CI bus {bus})"),
                None => format!("External monitor (DDC/CI bus {bus})"),
            },
        };
    }

    // 3. Fallback: probe DDC/CI monitors directly via `nfua-osd --get-brightness --ddc --json`
    if let Some((rc, out, _)) = run_capture("nfua-osd", &["--get-brightness", "--ddc", "--json"]) {
        if rc == 0 {
            if let Ok(val) = serde_json::from_str::<Value>(&out) {
                if let Some(devs) = val.get("devices").and_then(Value::as_array) {
                    if let Some(dev) = devs
                        .iter()
                        .find(|d| d.get("type").and_then(Value::as_str) == Some("ddc"))
                        .or_else(|| devs.first())
                    {
                        let lvl = dev
                            .get("level")
                            .or_else(|| val.get("level"))
                            .and_then(Value::as_i64)
                            .map(|v| v.clamp(0, 100));
                        let bus = dev
                            .get("bus")
                            .and_then(Value::as_i64)
                            .map(|b| b.to_string());
                        let label = match (lvl, bus.as_deref()) {
                            (Some(l), Some(b)) => format!("External monitor ({l}%, DDC/CI bus {b})"),
                            (Some(l), None) => format!("External monitor ({l}%, DDC/CI)"),
                            (None, Some(b)) => format!("External monitor (DDC/CI bus {b})"),
                            (None, None) => "External monitor (DDC/CI)".into(),
                        };
                        return BrightnessState {
                            level: lvl,
                            min_pct: 0,
                            panel_id: None,
                            ddc_bus: bus,
                            label,
                        };
                    }
                }
            }
        }
    }

    BrightnessState {
        level: None,
        min_pct: 0,
        panel_id: None,
        ddc_bus: None,
        label: "Monitor brightness not reported (DDC/CI or backlight)".into(),
    }
}

pub fn set_brightness(st: &BrightnessState, pct: i64) -> Result<String, String> {
    let clamped = pct.clamp(st.min_pct, 100);
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would set display brightness to {clamped}%"));
    }
    let pct_s = clamped.to_string();
    if let Some(ref pid) = st.panel_id {
        backends::run_detached_owned(
            "nfua-osd".into(),
            vec![
                "brightness".into(),
                pct_s,
                "--device".into(),
                pid.clone(),
                "--no-show".into(),
            ],
        );
        return Ok(format!("Brightness set to {clamped}%."));
    }
    if has_tool("brightness-toggle") {
        backends::run_detached_owned("brightness-toggle".into(), vec![pct_s]);
        return Ok(format!("Brightness set to {clamped}%."));
    }
    if has_tool("nfua-osd") {
        let mut args = vec!["brightness".to_string(), pct_s];
        if let Some(ref bus) = st.ddc_bus {
            args.push("--device".into());
            args.push(format!("ddc:{bus}"));
        }
        args.push("--no-show".into());
        backends::run_detached_owned("nfua-osd".into(), args);
        return Ok(format!("Brightness set to {clamped}%."));
    }
    Err("Neither brightness-toggle nor nfua-osd is installed".into())
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct GpuPowerLimitState {
    pub current_w: f64,
    pub default_w: f64,
    pub min_w: f64,
    pub max_w: f64,
    pub boot_w: Option<f64>,
    pub helper_ready: bool,
}

/// `current, default, min, max` watts from one `nvidia-smi --format=csv,noheader,nounits` line.
/// Fields are positional: a `[N/A]` / `[Not Supported]` column or a non-finite, negative or
/// inverted min/max range makes the whole reading unusable (no shifted columns, and the
/// slider's `clamp(min, max)` can never see `min > max`).
pub fn parse_gpu_power_csv(line: &str) -> Option<[f64; 4]> {
    let mut vals = [0.0f64; 4];
    let mut parts = line.split(',');
    for v in &mut vals {
        let f = parts.next()?.trim().parse::<f64>().ok()?;
        if !f.is_finite() || f < 0.0 {
            return None;
        }
        *v = f;
    }
    if vals[2] > vals[3] || vals[2].ceil() > vals[3].floor() {
        return None;
    }
    Some(vals)
}

pub fn load_gpu_power_limit() -> Option<GpuPowerLimitState> {
    // A sleeping (RTD3) hybrid-laptop card is never woken up just to be shown.
    if !sys_root("/proc/driver/nvidia/version").is_file() || crate::gpu_tuning::all_nvidia_suspended() {
        return None;
    }
    let (rc, out, _) = run_capture(
        "nvidia-smi",
        &[
            "--query-gpu=power.limit,power.default_limit,power.min_limit,power.max_limit",
            "--format=csv,noheader,nounits",
        ],
    )?;
    if rc != 0 {
        return None;
    }
    let line = out.lines().find(|l| !l.trim().is_empty())?;
    let vals = parse_gpu_power_csv(line)?;
    let unit_txt = read_sys("/etc/systemd/system/gpu-power-limit.service");
    let boot_w = unit_txt.lines().find_map(|l| {
        let l = l.trim();
        if l.starts_with("ExecStart=") && l.contains("nvidia-smi") {
            let parts: Vec<&str> = l.split_whitespace().collect();
            for w in parts.windows(2) {
                if w[0] == "-pl" {
                    return w[1].parse::<f64>().ok();
                }
            }
        }
        None
    });
    let helper_ready = sys_root("/usr/share/dbus-1/system-services/io.github.nfuaos.Gpu1.service")
        .is_file();
    Some(GpuPowerLimitState {
        current_w: vals[0],
        default_w: vals[1],
        min_w: vals[2],
        max_w: vals[3],
        boot_w,
        helper_ready,
    })
}

pub fn set_gpu_power_limit(watts: u32) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would call io.github.nfuaos.Gpu1.SetPowerLimit({watts} W)"
        ));
    }
    let Some((rc, out, err)) = run_capture(
        "gdbus",
        &[
            "call",
            "--system",
            "--dest",
            "io.github.nfuaos.Gpu1",
            "--object-path",
            "/io/github/nfuaos/Gpu1",
            "--method",
            "io.github.nfuaos.Gpu1.SetPowerLimit",
            &watts.to_string(),
        ],
    ) else {
        return Err("gdbus is not installed".into());
    };
    if rc != 0 {
        return Err(format!("GPU power limit: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("GPU power limit set to {watts} W."))
}

fn format_scale_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Exact X11/GTK/Qt scaling environment pairs for `display.scale`.
///
/// Never exports `GDK_SCALE=2` at fractional scales (GTK gets `GDK_SCALE=1` + `GDK_DPI_SCALE=<scale>`)
/// and never exports `QT_SCALE_FACTOR` alongside `QT_SCREEN_SCALE_FACTORS` (avoids `1.5*1.5=2.25x`).
pub fn scale_env_pairs(scale: f64) -> Vec<String> {
    let scale_s = format_scale_num(scale);
    let gdk_int = (scale.floor() as i64).max(1);
    let gdk_dpi = (scale / gdk_int as f64).max(0.5);
    let dpi_s = format_scale_num(gdk_dpi);
    let qt_factors = std::iter::repeat_n(scale_s.as_str(), 8)
        .collect::<Vec<_>>()
        .join(";");
    vec![
        format!("WINIT_X11_SCALE_FACTOR={scale_s}"),
        format!("QT_SCREEN_SCALE_FACTORS={qt_factors}"),
        format!("GDK_SCALE={gdk_int}"),
        format!("GDK_DPI_SCALE={dpi_s}"),
    ]
}

/// Propagate `WINIT_X11_SCALE_FACTOR` / `QT_SCREEN_SCALE_FACTORS` / `GDK_SCALE` / `GDK_DPI_SCALE`
/// to D-Bus / systemd activation environment when `display.scale` is saved. Strictly no-op when sandboxed!
pub fn propagate_scale_env(scale: f64) -> Result<String, String> {
    let pairs = scale_env_pairs(scale);
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run dbus-update-activation-environment --systemd {}",
            pairs.join(" ")
        ));
    }
    let mut args = vec!["--systemd".to_string()];
    args.extend(pairs);
    backends::run_detached_owned("dbus-update-activation-environment".into(), args);
    backends::run_detached_owned(
        "systemctl".into(),
        vec![
            "--user".into(),
            "unset-environment".into(),
            "QT_SCALE_FACTOR".into(),
        ],
    );
    Ok(format!("Saved scale ({:.0}%) and updated activation environment.", scale * 100.0))
}

// ---------------------------------------------------------------------------
// 4. SOUND (real pactl JSON sinks/sources/default/volume/mute)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AudioDevice {
    pub name: String,
    pub title: String,
    pub volume: i64,
    pub mute: bool,
    pub is_default: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SoundState {
    pub server: String,
    pub outputs: Vec<AudioDevice>,
    pub inputs: Vec<AudioDevice>,
    pub error: String,
}

impl SoundState {
    pub fn current_output(&self) -> Option<&AudioDevice> {
        self.outputs
            .iter()
            .find(|d| d.is_default)
            .or_else(|| self.outputs.first())
    }

    pub fn current_input(&self) -> Option<&AudioDevice> {
        self.inputs
            .iter()
            .find(|d| d.is_default)
            .or_else(|| self.inputs.first())
    }
}

pub fn parse_pactl_volume_pct(vol_obj: Option<&Value>) -> i64 {
    let Some(map) = vol_obj.and_then(Value::as_object) else {
        return 0;
    };
    let mut best = 0i64;
    for ch in map.values() {
        if let Some(v) = ch.get("value").and_then(Value::as_i64) {
            best = best.max(v);
        }
    }
    ((best as f64) * 100.0 / 65536.0).round().clamp(0.0, 150.0) as i64
}

pub fn parse_pactl_state(info_json: &str, sinks_json: &str, sources_json: &str) -> Result<SoundState, String> {
    let info: Value = serde_json::from_str(info_json).map_err(|e| e.to_string())?;
    let sinks: Value = serde_json::from_str(sinks_json).map_err(|e| e.to_string())?;
    let sources: Value = serde_json::from_str(sources_json).map_err(|e| e.to_string())?;

    let server = info
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let def_sink = info
        .get("default_sink_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let def_source = info
        .get("default_source_name")
        .and_then(Value::as_str)
        .unwrap_or("");

    let parse_dev = |v: &Value, def_name: &str| -> Option<AudioDevice> {
        let obj = v.as_object()?;
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        if name.is_empty() {
            return None;
        }
        let title = obj
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&name)
            .to_string();
        let volume = parse_pactl_volume_pct(obj.get("volume"));
        let mute = obj.get("mute").and_then(Value::as_bool).unwrap_or(false);
        Some(AudioDevice {
            is_default: name == def_name,
            name,
            title,
            volume,
            mute,
        })
    };

    let outputs = sinks
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| parse_dev(v, def_sink)).collect())
        .unwrap_or_default();

    let inputs = sources
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|v| {
                    let is_mon_src = v
                        .get("monitor_source")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    let dev_class = v
                        .get("properties")
                        .and_then(|p| p.get("device.class"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let name = v.get("name").and_then(Value::as_str).unwrap_or("");
                    !is_mon_src && dev_class != "monitor" && !name.ends_with(".monitor")
                })
                .filter_map(|v| parse_dev(v, def_source))
                .collect()
        })
        .unwrap_or_default();

    Ok(SoundState {
        server,
        outputs,
        inputs,
        error: String::new(),
    })
}

pub fn load_sound_state() -> SoundState {
    let Some((rc1, info_s, err1)) = run_capture("pactl", &["-f", "json", "info"]) else {
        return SoundState {
            error: "pactl is not installed".into(),
            ..Default::default()
        };
    };
    if rc1 != 0 {
        return SoundState {
            error: format!("Sound server did not answer ({})", last_line(&err1, &info_s, rc1)),
            ..Default::default()
        };
    }
    let sinks_s = run_capture("pactl", &["-f", "json", "list", "sinks"])
        .filter(|(rc, _, _)| *rc == 0)
        .map(|(_, o, _)| o)
        .unwrap_or_else(|| "[]".into());
    let sources_s = run_capture("pactl", &["-f", "json", "list", "sources"])
        .filter(|(rc, _, _)| *rc == 0)
        .map(|(_, o, _)| o)
        .unwrap_or_else(|| "[]".into());
    parse_pactl_state(&info_s, &sinks_s, &sources_s).unwrap_or_else(|e| SoundState {
        error: format!("Could not parse pactl JSON: {e}"),
        ..Default::default()
    })
}

pub fn set_sound_default(is_input: bool, name: &str) -> Result<String, String> {
    let sub = if is_input { "set-default-source" } else { "set-default-sink" };
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run pactl {sub} {name}"));
    }
    let Some((rc, out, err)) = run_capture("pactl", &[sub, name]) else {
        return Err("pactl is not installed".into());
    };
    if rc != 0 {
        return Err(format!("pactl {sub}: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Default {} device updated.", if is_input { "input" } else { "output" }))
}

pub fn set_sound_volume(is_input: bool, name: &str, pct: i64) -> Result<String, String> {
    let clamped = pct.clamp(0, 100);
    let sub = if is_input { "set-source-volume" } else { "set-sink-volume" };
    let val = format!("{clamped}%");
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run pactl {sub} {name} {val}"));
    }
    backends::run_detached_owned("pactl".into(), vec![sub.into(), name.into(), val]);
    Ok(format!("{} volume set to {clamped}%.", if is_input { "Input" } else { "Output" }))
}

pub fn set_sound_mute(is_input: bool, name: &str, mute: bool) -> Result<String, String> {
    let sub = if is_input { "set-source-mute" } else { "set-sink-mute" };
    let flag = if mute { "1" } else { "0" };
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run pactl {sub} {name} {flag}"));
    }
    let Some((rc, out, err)) = run_capture("pactl", &[sub, name, flag]) else {
        return Err("pactl is not installed".into());
    };
    if rc != 0 {
        return Err(format!("pactl {sub}: {}", last_line(&err, &out, rc)));
    }
    Ok(format!(
        "{} {}.",
        if is_input { "Input" } else { "Output" },
        if mute { "muted" } else { "unmuted" }
    ))
}

// ---------------------------------------------------------------------------
// 5. BATTERY & CHARGE LIMIT (conditional laptop page)
// ---------------------------------------------------------------------------

pub fn has_battery() -> bool {
    !find_battery_dirs().is_empty()
}

fn find_battery_dirs() -> Vec<PathBuf> {
    let base = sys_root("/sys/class/power_supply");
    let Ok(rd) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let typ = fs::read_to_string(p.join("type")).unwrap_or_default();
            let scope = fs::read_to_string(p.join("scope")).unwrap_or_default();
            typ.trim() == "Battery" && !scope.trim().eq_ignore_ascii_case("device")
        })
        .collect();
    dirs.sort();
    dirs
}

fn read_sys_i64(p: &Path, name: &str) -> Option<i64> {
    fs::read_to_string(p.join(name))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct BatteryState {
    pub present: bool,
    pub level: i64,
    pub status: String,
    pub summary: String,
    pub health_text: String,
    pub watts_text: String,
    pub saver_on: Option<bool>,
    pub charge_limit_current: Option<i64>,
    pub charge_limit_choices: Vec<i64>,
}

pub fn load_battery_state() -> BatteryState {
    let bats = find_battery_dirs();
    if bats.is_empty() {
        return BatteryState::default();
    }
    let mut now_e = 0.0_f64;
    let mut full_e = 0.0_f64;
    let mut design_e = 0.0_f64;
    let mut rate_w = 0.0_f64;
    let mut unreliable = false;
    let mut statuses = Vec::new();

    for d in &bats {
        let cyc = read_sys_i64(d, "cycle_count");
        let e_now = read_sys_i64(d, "energy_now").map(|x| x as f64);
        let e_full = read_sys_i64(d, "energy_full").map(|x| x as f64);
        let e_des = read_sys_i64(d, "energy_full_design").map(|x| x as f64);
        let p_now = read_sys_i64(d, "power_now").map(|x| x.abs() as f64);

        if let (Some(en), Some(ef)) = (e_now, e_full) {
            now_e += en;
            full_e += ef;
            if let Some(ed) = e_des {
                design_e += ed;
                if cyc == Some(0) && ef == ed && ef > 0.0 {
                    unreliable = true;
                }
            }
            rate_w += p_now.unwrap_or(0.0);
        } else {
            let v = read_sys_i64(d, "voltage_now").unwrap_or(0) as f64 / 1e6;
            if let (Some(cn), Some(cf)) = (read_sys_i64(d, "charge_now"), read_sys_i64(d, "charge_full")) {
                now_e += (cn as f64) * v;
                full_e += (cf as f64) * v;
                if let Some(cd) = read_sys_i64(d, "charge_full_design") {
                    design_e += (cd as f64) * v;
                    if cyc == Some(0) && cf == cd && cf > 0 {
                        unreliable = true;
                    }
                }
                if let Some(cur) = read_sys_i64(d, "current_now") {
                    rate_w += (cur.abs() as f64) * v;
                }
            }
        }
        let st = fs::read_to_string(d.join("status"))
            .unwrap_or_else(|_| "Unknown".into())
            .trim()
            .to_string();
        if !statuses.contains(&st) {
            statuses.push(st);
        }
    }

    let level = if full_e > 0.0 {
        (100.0 * now_e / full_e).round().clamp(0.0, 100.0) as i64
    } else {
        read_sys_i64(&bats[0], "capacity").unwrap_or(0).clamp(0, 100)
    };
    let status = statuses.join(", ");
    let status_lbl = match status.as_str() {
        "Discharging" => "on battery",
        "Charging" => "charging",
        "Full" => "fully charged",
        "Not charging" => "plugged in, not charging",
        other => other,
    };
    let mut summary = format!("{level}%   {status_lbl}");
    if rate_w > 0.0 {
        if status == "Discharging" {
            let mins = (60.0 * now_e / rate_w).round() as i64;
            let (h, m) = (mins / 60, mins % 60);
            if h > 0 {
                summary.push_str(&format!("   ({h} h {m} min left)"));
            } else {
                summary.push_str(&format!("   ({m} min left)"));
            }
        } else if status == "Charging" && full_e > 0.0 && !unreliable {
            let mins = (60.0 * (full_e - now_e).max(0.0) / rate_w).round() as i64;
            let (h, m) = (mins / 60, mins % 60);
            if h > 0 {
                summary.push_str(&format!("   ({h} h {m} min to full)"));
            } else {
                summary.push_str(&format!("   ({m} min to full)"));
            }
        }
    }
    let health_text = if !unreliable && design_e > 0.0 && full_e > 0.0 {
        format!("Health: {}%", (100.0 * full_e / design_e).round() as i64)
    } else {
        "Health: Unknown".into()
    };
    let watts_text = if rate_w > 0.0 {
        format!("Power draw now: {:.1} W", rate_w / 1e6)
    } else {
        "Power draw now: not reported".into()
    };

    let saver_on = run_capture("powerprofilesctl", &["get"])
        .filter(|(rc, _, _)| *rc == 0)
        .map(|(_, o, _)| o.trim() == "power-saver");

    // Standard thresholds and the vendor drivers the helper knows (same rules as the Laptop page).
    let lc = lt_charge(&laptop_root());
    let charge_limit_current = lc.percent.map(i64::from);
    let charge_limit_choices: Vec<i64> = lc.choices.iter().rev().map(|&c| i64::from(c)).collect();

    BatteryState {
        present: true,
        level,
        status,
        summary,
        health_text,
        watts_text,
        saver_on,
        charge_limit_current,
        charge_limit_choices,
    }
}

pub fn set_battery_saver(on: bool) -> Result<String, String> {
    let target = if on { "power-saver" } else { "balanced" };
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run powerprofilesctl set {target}"));
    }
    let Some((rc, out, err)) = run_capture("powerprofilesctl", &["set", target]) else {
        return Err("powerprofilesctl is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Battery saver: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Power profile set to {target}."))
}

pub fn set_charge_limit(pct: i64) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would call io.github.nfuaos.ChargeLimit1.SetChargeLimit({pct}%)"
        ));
    }
    let Some((rc, out, err)) = run_capture(
        "gdbus",
        &[
            "call",
            "--system",
            "--dest",
            "io.github.nfuaos.ChargeLimit1",
            "--object-path",
            "/io/github/nfuaos/ChargeLimit1",
            "--method",
            "io.github.nfuaos.ChargeLimit1.SetChargeLimit",
            &pct.to_string(),
        ],
    ) else {
        return Err("gdbus is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Charge limit: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Charge limit set to {pct}%."))
}

// ---------------------------------------------------------------------------
// 6. PERFORMANCE (CPU Mitigations + Memory & ZRAM)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct MitigationsState {
    pub current_boot: bool,
    pub current_label: String,
    pub next_boot: bool,
    pub next_label: String,
    pub pending_reboot: bool,
    pub external_off: Vec<String>,
    pub mitigated: usize,
    pub vulnerable: usize,
    pub not_affected: usize,
    pub total_vulns: usize,
    pub has_sysprop: bool,
}

impl Default for MitigationsState {
    fn default() -> Self {
        Self {
            current_boot: true,
            current_label: "Reading…".into(),
            next_boot: true,
            next_label: "Reading…".into(),
            pending_reboot: false,
            external_off: Vec::new(),
            mitigated: 0,
            vulnerable: 0,
            not_affected: 0,
            total_vulns: 0,
            has_sysprop: false,
        }
    }
}

pub fn parse_mitigations_cmdline(cmdline: &str) -> bool {
    let mut tok: Option<&str> = None;
    for part in cmdline.split_whitespace() {
        if let Some(v) = part.strip_prefix("mitigations=") {
            tok = Some(v);
        }
    }
    !tok.is_some_and(|v| v.eq_ignore_ascii_case("off"))
}

pub fn load_mitigations_state() -> MitigationsState {
    let has_sp = has_tool("nfua-sysprop");
    if has_sp {
        if let Some((rc, out, _)) = run_capture("nfua-sysprop", &["--mitigations", "--json"]) {
            if rc == 0 {
                if let Ok(val) = serde_json::from_str::<Value>(&out) {
                    if let Some(cur) = val.get("current_boot").and_then(Value::as_bool) {
                        let nxt = val.get("next_boot").and_then(Value::as_bool).unwrap_or(cur);
                        let cur_lbl = val
                            .get("current_label")
                            .and_then(Value::as_str)
                            .unwrap_or(if cur { "On — Safe Default" } else { "Off — Max Performance" })
                            .to_string();
                        let nxt_lbl = val
                            .get("next_label")
                            .and_then(Value::as_str)
                            .unwrap_or(if nxt { "On — Safe Default" } else { "Off — Max Performance" })
                            .to_string();
                        let external_off = val
                            .get("external_off")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let (mut mit, mut vuln, mut na, mut tot) = (0, 0, 0, 0);
                        if let Some(arr) = val.get("vulnerabilities").and_then(Value::as_array) {
                            for item in arr {
                                tot += 1;
                                match item.get("state").and_then(Value::as_str).unwrap_or("") {
                                    "mitigated" => mit += 1,
                                    "vulnerable" => vuln += 1,
                                    "not_affected" => na += 1,
                                    _ => {}
                                }
                            }
                        }
                        return MitigationsState {
                            current_boot: cur,
                            current_label: cur_lbl,
                            next_boot: nxt,
                            next_label: nxt_lbl,
                            pending_reboot: val
                                .get("pending_reboot")
                                .and_then(Value::as_bool)
                                .unwrap_or(cur != nxt),
                            external_off,
                            mitigated: mit,
                            vulnerable: vuln,
                            not_affected: na,
                            total_vulns: tot,
                            has_sysprop: true,
                        };
                    }
                }
            }
        }
    }

    // Native fallback from /proc/cmdline + /sys/devices/system/cpu/vulnerabilities
    let cmdline = read_sys("/proc/cmdline");
    let cur = parse_mitigations_cmdline(&cmdline);
    let (mut mit, mut vuln, mut na, mut tot) = (0, 0, 0, 0);
    if let Ok(rd) = fs::read_dir(sys_root("/sys/devices/system/cpu/vulnerabilities")) {
        for ent in rd.flatten() {
            let txt = fs::read_to_string(ent.path()).unwrap_or_default();
            let low = txt.trim().to_ascii_lowercase();
            tot += 1;
            if low.starts_with("vulnerable") {
                vuln += 1;
            } else if low.starts_with("not affected") {
                na += 1;
            } else if low.starts_with("mitigation:") {
                mit += 1;
            }
        }
    }
    let lbl = if cur {
        "On — Safe Default"
    } else {
        "Off — Max Performance"
    };
    MitigationsState {
        current_boot: cur,
        current_label: lbl.into(),
        next_boot: cur,
        next_label: lbl.into(),
        pending_reboot: false,
        external_off: Vec::new(),
        mitigated: mit,
        vulnerable: vuln,
        not_affected: na,
        total_vulns: tot,
        has_sysprop: has_sp,
    }
}

pub fn set_mitigations(on: bool) -> Result<String, String> {
    let mode = if on { "on" } else { "off" };
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run nfua-sysprop --set-mitigations {mode}"
        ));
    }
    let Some((rc, out, err)) = run_capture("nfua-sysprop", &["--set-mitigations", mode]) else {
        return Err("nfua-sysprop is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Mitigations: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("CPU mitigations set to {mode} for next reboot."))
}

#[derive(Debug, Clone, Default)]
pub struct MemoryZramState {
    pub ram_total_gb: f64,
    pub ram_used_gb: f64,
    pub ram_avail_gb: f64,
    pub swap_total_gb: f64,
    pub swap_used_gb: f64,
    pub zram_devices: Vec<String>,
    pub swappiness: String,
    pub page_cluster: String,
}

pub fn load_memory_zram() -> MemoryZramState {
    let mem = read_sys("/proc/meminfo");
    let mut vals: HashMap<&str, u64> = HashMap::new();
    for l in mem.lines() {
        if let Some((k, rest)) = l.split_once(':') {
            if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                vals.insert(k.trim(), n);
            }
        }
    }
    let kb_to_gb = |k: u64| (k as f64) / (1024.0 * 1024.0);
    let total_kb = vals.get("MemTotal").copied().unwrap_or(0);
    let avail_kb = vals.get("MemAvailable").copied().unwrap_or(0);
    let swap_tot_kb = vals.get("SwapTotal").copied().unwrap_or(0);
    let swap_free_kb = vals.get("SwapFree").copied().unwrap_or(0);

    let mut zram_devices = Vec::new();
    if let Ok(rd) = fs::read_dir(sys_root("/sys/block")) {
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| e.file_name());
        for ent in ents {
            let nm = ent.file_name().to_string_lossy().into_owned();
            if !nm.starts_with("zram") {
                continue;
            }
            let p = ent.path();
            let disksize = fs::read_to_string(p.join("disksize"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            if disksize == 0 {
                continue;
            }
            let algo_raw = fs::read_to_string(p.join("comp_algorithm")).unwrap_or_default();
            let algo = algo_raw
                .split_whitespace()
                .find(|w| w.starts_with('[') && w.ends_with(']'))
                .map(|w| w.trim_matches(|c| c == '[' || c == ']'))
                .unwrap_or("zstd");
            let mm = fs::read_to_string(p.join("mm_stat")).unwrap_or_default();
            let mm_nums: Vec<u64> = mm
                .split_whitespace()
                .filter_map(|t| t.parse::<u64>().ok())
                .collect();
            let size_gb = (disksize as f64) / 1_073_741_824.0;
            if mm_nums.len() >= 3 && mm_nums[0] > 0 {
                let orig_mb = (mm_nums[0] as f64) / 1_048_576.0;
                let comp_mb = (mm_nums[1] as f64) / 1_048_576.0;
                let ratio = (mm_nums[0] as f64) / (mm_nums[1].max(1) as f64);
                zram_devices.push(format!(
                    "{nm}: {size_gb:.1} GB ({algo}) · {orig_mb:.0} MB → {comp_mb:.0} MB ({ratio:.1}×)"
                ));
            } else {
                zram_devices.push(format!("{nm}: {size_gb:.1} GB ({algo}) · idle"));
            }
        }
    }

    let swappiness = read_sys("/proc/sys/vm/swappiness").trim().to_string();
    let page_cluster = read_sys("/proc/sys/vm/page-cluster").trim().to_string();

    MemoryZramState {
        ram_total_gb: kb_to_gb(total_kb),
        ram_used_gb: kb_to_gb(total_kb.saturating_sub(avail_kb)),
        ram_avail_gb: kb_to_gb(avail_kb),
        swap_total_gb: kb_to_gb(swap_tot_kb),
        swap_used_gb: kb_to_gb(swap_tot_kb.saturating_sub(swap_free_kb)),
        zram_devices,
        swappiness: if swappiness.is_empty() { "N/A".into() } else { swappiness },
        page_cluster: if page_cluster.is_empty() { "N/A".into() } else { page_cluster },
    }
}

// ---------------------------------------------------------------------------
// 7. ACCOUNTS (nfua-accounts --list --json + --autologin)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct UserAccountEntry {
    pub username: String,
    pub real_name: String,
    pub role: String,
    pub has_picture: bool,
    pub is_current: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct AccountsState {
    pub loaded: bool,
    pub me: Option<UserAccountEntry>,
    pub others: Vec<UserAccountEntry>,
    pub autologin_user: String,
    pub autologin_from: String,
    pub autologin_blockers: Vec<String>,
    pub has_tool: bool,
}

impl AccountsState {
    pub fn autologin_on_for_me(&self) -> bool {
        let Some(ref me) = self.me else {
            return !self.autologin_user.is_empty();
        };
        !self.autologin_user.is_empty() && self.autologin_user == me.username
    }
}

pub fn load_accounts_state() -> AccountsState {
    let has_acc = has_tool("nfua-accounts");
    if has_acc {
        if let Some((rc, out, _)) = run_capture("nfua-accounts", &["--list", "--json"]) {
            if rc == 0 {
                if let Some(idx) = out.find('{') {
                    if let Ok(val) = serde_json::from_str::<Value>(&out[idx..]) {
                        let me_name = val.get("me").and_then(Value::as_str).unwrap_or("");
                        let mut me_entry = None;
                        let mut others = Vec::new();
                        if let Some(users) = val.get("users").and_then(Value::as_array) {
                            for u in users {
                                let uname = u.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                                if uname.is_empty() {
                                    continue;
                                }
                                let is_cur = u
                                    .get("is_current_user")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(uname == me_name);
                                let is_sys = u.get("system").and_then(Value::as_bool).unwrap_or(false);
                                if is_sys && !is_cur {
                                    continue;
                                }
                                let real = u
                                    .get("real_name")
                                    .or_else(|| u.get("full_name"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(&uname)
                                    .to_string();
                                let role = if u.get("type").and_then(Value::as_str) == Some("administrator") {
                                    "Administrator".to_string()
                                } else {
                                    "Standard user".to_string()
                                };
                                let pic = u
                                    .get("icon_file")
                                    .or_else(|| u.get("picture"))
                                    .and_then(Value::as_str)
                                    .is_some_and(|p| !p.is_empty() && Path::new(p).is_file());
                                let entry = UserAccountEntry {
                                    username: uname,
                                    real_name: real,
                                    role,
                                    has_picture: pic,
                                    is_current: is_cur,
                                };
                                if is_cur {
                                    me_entry = Some(entry);
                                } else {
                                    others.push(entry);
                                }
                            }
                        }
                        let auto = val.get("autologin").and_then(Value::as_object);
                        let autologin_user = auto
                            .and_then(|a| a.get("effective_user"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let autologin_from = auto
                            .and_then(|a| a.get("from"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let autologin_blockers = auto
                            .and_then(|a| a.get("blockers"))
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        return AccountsState {
                            loaded: true,
                            me: me_entry,
                            others,
                            autologin_user,
                            autologin_from,
                            autologin_blockers,
                            has_tool: true,
                        };
                    }
                }
            }
        }
    }

    // Fallback: lightdm --show-config + current USER
    let uname = env::var("USER").unwrap_or_else(|_| "user".into());
    let mut auto_user = String::new();
    if let Some((rc, out, _)) = run_capture("lightdm", &["--show-config"]) {
        if rc == 0 {
            for line in out.lines() {
                let tr = line.trim();
                if let Some(rest) = tr.split_once("autologin-user=").map(|(_, v)| v.trim()) {
                    auto_user = rest.to_string();
                }
            }
        }
    }
    AccountsState {
        loaded: true,
        me: Some(UserAccountEntry {
            username: uname.clone(),
            real_name: uname,
            role: "Local Account".into(),
            has_picture: false,
            is_current: true,
        }),
        others: Vec::new(),
        autologin_user: auto_user,
        autologin_from: "/etc/lightdm/lightdm.conf".into(),
        autologin_blockers: Vec::new(),
        has_tool: has_acc,
    }
}

pub fn set_autologin(on: bool, username: &str) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(if on {
            format!("Dry-run: would run nfua-accounts --autologin on {username} --yes")
        } else {
            "Dry-run: would run nfua-accounts --autologin off --yes".into()
        });
    }
    let args: Vec<&str> = if on {
        vec!["--autologin", "on", username, "--yes"]
    } else {
        vec!["--autologin", "off", "--yes"]
    };
    let Some((rc, out, err)) = run_capture("nfua-accounts", &args) else {
        return Err("nfua-accounts is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Automatic sign-in: {}", last_line(&err, &out, rc)));
    }
    Ok(if on {
        format!("Automatic sign-in turned on for {username}.")
    } else {
        "Automatic sign-in turned off.".into()
    })
}

// ---------------------------------------------------------------------------
// 8. TIME & LANGUAGE (timedatectl + shell/region.json + localectl + setxkbmap)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TimeLangState {
    pub current_time: String,
    pub timezone: String,
    pub ntp: bool,
    pub can_ntp: bool,
    pub ntp_synced: bool,
    pub local_rtc: bool,
    pub clock_mode: String,      // "system" | "24" | "12"
    pub week_start: String,      // "system" | "monday".."sunday"
    pub region_country: String,  // e.g. "UA", "US", "GB", "DE", "PL", "system"
    pub region_date_fmt: String, // "DD.MM.YYYY" | "YYYY-MM-DD" | "MM/DD/YYYY" | "DD/MM/YYYY"
    pub region_units: String,    // "metric" | "imperial"
    pub region_numbers: String,
    pub region_dates: String,
    pub display_language: String,
    pub system_lang: String,
    pub installed_locales: Vec<String>,
    pub xkb_layout: String,
    pub xkb_variant: String,
    pub xkb_options: String,
    pub xkb_model: String,
    /// The switch key: `ctrl_shift_release`, `alt_shift_release`, `grp:…` or empty (none), from
    /// keyboard.json or, without it, what the session does by default.
    pub xkb_switch: String,
    /// keyboard.json exists.
    pub keyboard_saved: bool,
    pub numlock_login: bool,
    pub numlock_source: NumlockSource,
}

impl Default for TimeLangState {
    fn default() -> Self {
        Self {
            current_time: String::new(),
            timezone: "UTC".into(),
            ntp: true,
            can_ntp: true,
            ntp_synced: false,
            local_rtc: false,
            clock_mode: "system".into(),
            week_start: "system".into(),
            region_country: "UA".into(),
            region_date_fmt: "DD.MM.YYYY".into(),
            region_units: "metric".into(),
            region_numbers: "system".into(),
            region_dates: "system".into(),
            display_language: "en_US.UTF-8".into(),
            system_lang: "en_US.UTF-8".into(),
            installed_locales: Vec::new(),
            xkb_layout: "us,ua".into(),
            xkb_variant: String::new(),
            xkb_options: String::new(),
            xkb_model: String::new(),
            xkb_switch: DEFAULT_LAYOUT_SWITCH.into(),
            keyboard_saved: false,
            numlock_login: true,
            numlock_source: NumlockSource::Default,
        }
    }
}

pub fn load_timelang_state() -> TimeLangState {
    let mut st = TimeLangState::default();

    // Local wall time
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    st.current_time = format!(
        "{:04}-{:02}-{:02}  {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );

    if let Some((rc, out, _)) = run_capture("timedatectl", &["show"]) {
        if rc == 0 {
            for line in out.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    match k.trim() {
                        "Timezone" => st.timezone = v.trim().to_string(),
                        "NTP" => st.ntp = v.trim() == "yes",
                        "CanNTP" => st.can_ntp = v.trim() == "yes",
                        "NTPSynchronized" => st.ntp_synced = v.trim() == "yes",
                        "LocalRTC" => st.local_rtc = v.trim() == "yes",
                        _ => {}
                    }
                }
            }
        }
    }

    // ~/.config/nfua/shell/region.json
    let reg_path = paths::shell_file("region.json");
    let reg_map = config::read(&reg_path);
    if let Some(c) = reg_map.get("clock").and_then(Value::as_str) {
        if matches!(c, "system" | "12" | "24") {
            st.clock_mode = c.to_string();
        }
    }
    if let Some(w) = reg_map.get("week_start").and_then(Value::as_str) {
        if !w.is_empty() {
            st.week_start = w.to_string();
        }
    }
    if let Some(c) = reg_map.get("country").and_then(Value::as_str) {
        if !c.is_empty() {
            st.region_country = c.to_string();
        }
    }
    if let Some(df) = reg_map.get("date_format").and_then(Value::as_str) {
        if !df.is_empty() {
            st.region_date_fmt = df.to_string();
        }
    }
    if let Some(u) = reg_map.get("units").and_then(Value::as_str) {
        if matches!(u, "metric" | "imperial") {
            st.region_units = u.to_string();
        }
    }
    if let Some(n) = reg_map.get("numbers").and_then(Value::as_str) {
        if !n.is_empty() {
            st.region_numbers = n.to_string();
        }
    }
    if let Some(d) = reg_map.get("dates").and_then(Value::as_str) {
        if !d.is_empty() {
            st.region_dates = d.to_string();
        }
    }

    // System locale
    st.system_lang = env::var("LANG")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "en_US.UTF-8".into());
    if let Some((rc, out, _)) = run_capture("localectl", &["status"]) {
        if rc == 0 {
            for l in out.lines() {
                if let Some(rest) = l.trim().strip_prefix("System Locale:") {
                    for part in rest.split_whitespace() {
                        if let Some(lv) = part.strip_prefix("LANG=") {
                            st.system_lang = lv.trim().to_string();
                        }
                    }
                }
            }
        }
    }
    st.display_language = reg_map
        .get("display_language")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| st.system_lang.clone());
    if let Some((rc, out, _)) = run_capture("locale", &["-a"]) {
        if rc == 0 {
            let mut locs: Vec<String> = out
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && l != "C" && l != "POSIX" && l != "C.utf8")
                .map(|l| l.replace(".utf8", ".UTF-8"))
                .collect();
            locs.sort();
            locs.dedup();
            locs.truncate(24);
            st.installed_locales = locs;
        }
    }

    fill_keyboard_state(&mut st);

    (st.numlock_login, st.numlock_source) = read_numlock_at_login();
    st
}

/// The live XKB names (`setxkbmap -query`) and the saved switch key of keyboard.json.
fn fill_keyboard_state(st: &mut TimeLangState) {
    if let Some((rc, out, _)) = run_capture("setxkbmap", &["-query"]) {
        if rc == 0 {
            for l in out.lines() {
                if let Some((k, v)) = l.split_once(':') {
                    match k.trim() {
                        "model" => st.xkb_model = v.trim().to_string(),
                        "layout" => st.xkb_layout = v.trim().to_string(),
                        "variant" => st.xkb_variant = v.trim().to_string(),
                        "options" => st.xkb_options = v.trim().to_string(),
                        _ => {}
                    }
                }
            }
        }
    }
    let kb_path = keyboard_json_path();
    let doc = if kb_path.exists() { Some(config::read(&kb_path)) } else { None };
    st.keyboard_saved = doc.is_some();
    let file_switch = doc.as_ref().map(|d| d.get("switch").and_then(Value::as_str).unwrap_or(DEFAULT_LAYOUT_SWITCH));
    st.xkb_switch = effective_switch(file_switch, &st.xkb_options);
}

fn keyboard_state() -> TimeLangState {
    let mut st = TimeLangState::default();
    fill_keyboard_state(&mut st);
    st
}

pub fn set_region_format(key: &str, value: &str) -> Result<String, String> {
    let reg_path = paths::shell_file("region.json");
    let mut changes = Map::new();
    changes.insert(key.to_string(), json!(value));
    config::merge_write(&reg_path, &changes, &[], true).map_err(|e| e.to_string())?;
    let tb_path = backends::app_cfg_path("taskbar", "config.json");
    match key {
        "clock" => {
            let fmt = match value {
                "12" => "%I:%M %p",
                _ => "%H:%M",
            };
            let _ = backends::write_dotted(&tb_path, "clock.time", json!(fmt));
            backends::run_detached_owned(
                "nfua-taskbar".into(),
                vec!["--set".into(), format!("clock.time={fmt}")],
            );
        }
        "week_start" => {
            let day: i64 = match value.to_ascii_lowercase().as_str() {
                "monday" => 0,
                "tuesday" => 1,
                "wednesday" => 2,
                "thursday" => 3,
                "friday" => 4,
                "saturday" => 5,
                "sunday" => 6,
                _ => 0,
            };
            let _ = backends::write_dotted(&tb_path, "clock.week_start", json!(day));
            backends::run_detached_owned(
                "nfua-taskbar".into(),
                vec!["--set".into(), format!("clock.week_start={day}")],
            );
        }
        _ => {}
    }
    Ok(format!("Saved shell region {key} = {value}."))
}

pub fn set_region_locale(locale: &str) -> Result<String, String> {
    let reg_path = paths::shell_file("region.json");
    let mut changes = Map::new();
    changes.insert("dates".into(), json!(locale));
    changes.insert("numbers".into(), json!(locale));
    config::merge_write(&reg_path, &changes, &[], true).map_err(|e| e.to_string())?;
    Ok(format!("Regional format locale set to {locale}."))
}

pub fn set_display_language(locale: &str) -> Result<String, String> {
    let reg_path = paths::shell_file("region.json");
    let mut changes = Map::new();
    changes.insert("display_language".into(), json!(locale));
    config::merge_write(&reg_path, &changes, &[], true).map_err(|e| e.to_string())?;
    if backends::is_sandboxed() || cfg!(test) {
        return Ok(format!(
            "Dry-run: saved display_language={locale} and would run localectl set-locale LANG={locale}"
        ));
    }
    // Sync systemd-localed asynchronously so switching languages in the GUI is instant (< 1 ms)
    // and never stalls waiting on D-Bus activation or polkit prompts.
    let pair = format!("LANG={locale}");
    let _ = std::thread::Builder::new()
        .name("nfua-localectl".into())
        .spawn(move || {
            let _ = Command::new("localectl")
                .args(["--no-ask-password", "set-locale", &pair])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    Ok(format!("Display language set to {locale} (takes full effect at next sign-in)."))
}

// ---------------------------------------------------------------------------
// Keyboard layouts: ~/.config/nfua/session/keyboard.json, set at every sign-in by nfua-sessiond
// ---------------------------------------------------------------------------

/// Switch key choices of the Keyboard page: (value in keyboard.json, label).
pub const KEYBOARD_SWITCH_CHOICES: &[(&str, &str)] = &[
    ("ctrl_shift_release", "Ctrl + Shift (on release)"),
    ("alt_shift_release", "Alt + Shift (on release)"),
    ("grp:win_space_toggle", "Win + Space"),
    ("grp:caps_toggle", "Caps Lock"),
    ("none", "None (taskbar only)"),
];

/// Layout sets of the Keyboard page: (layouts, label).
pub const KEYBOARD_LAYOUT_CHOICES: &[(&str, &str)] = &[
    ("us,ua", "English (US) + Ukrainian"),
    ("us", "English (US) only"),
    ("ua,us", "Ukrainian + English (US)"),
    ("gb,ua", "English (UK) + Ukrainian"),
    ("us,ua,de", "English (US) + Ukrainian + German"),
    ("us,ua,pl", "English (US) + Ukrainian + Polish"),
    ("us,de", "English (US) + German"),
    ("us,pl", "English (US) + Polish"),
    ("us,fr", "English (US) + French"),
    ("us,es", "English (US) + Spanish"),
    ("us,gb", "English (US) + English (UK)"),
    ("us,cz", "English (US) + Czech"),
    ("us,it", "English (US) + Italian"),
    ("us,pt", "English (US) + Portuguese"),
    ("us,nl", "English (US) + Dutch"),
    ("us,se", "English (US) + Swedish"),
    ("us,ro", "English (US) + Romanian"),
    ("us,tr", "English (US) + Turkish"),
    ("us,gr", "English (US) + Greek"),
    ("us,lt", "English (US) + Lithuanian"),
];

/// The session's switch value when keyboard.json says nothing.
pub const DEFAULT_LAYOUT_SWITCH: &str = "ctrl_shift_release";

pub fn keyboard_json_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join(paths::ROOT).join("session").join("keyboard.json")
}

/// A layout, variant or option name `setxkbmap` takes as one argument.
fn xkb_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '(' | ')' | '+' | '.'))
}

/// `grp:` and a name of lowercase letters, digits and `_`.
fn is_grp_option(s: &str) -> bool {
    s.strip_prefix("grp:").is_some_and(|n| {
        !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    })
}

/// A switch value keyboard.json may hold (`""` = no switch key).
pub fn normal_switch(v: &str) -> Option<String> {
    match v.trim() {
        "" | "none" => Some(String::new()),
        s @ ("ctrl_shift_release" | "alt_shift_release") => Some(s.into()),
        s if is_grp_option(s) => Some(s.into()),
        _ => None,
    }
}

/// The switch in force: the file's value, or what the live XKB options imply without one.
pub fn effective_switch(file_switch: Option<&str>, options: &str) -> String {
    if let Some(sw) = file_switch {
        return normal_switch(sw).unwrap_or_default();
    }
    options
        .split(',')
        .map(str::trim)
        .find(|o| o.starts_with("grp:"))
        .map_or_else(|| DEFAULT_LAYOUT_SWITCH.to_string(), str::to_string)
}

fn str_list(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).collect())
}

/// keyboard.json as read, or seeded from the live layouts when there is none yet.
fn keyboard_doc(st: &TimeLangState) -> Map<String, Value> {
    let path = keyboard_json_path();
    let mut doc = if path.exists() { config::read(&path) } else { Map::new() };
    if !doc.contains_key("layouts") {
        let lays: Vec<&str> = st.xkb_layout.split(',').map(str::trim).filter(|l| !l.is_empty()).collect();
        let mut vars: Vec<&str> = st.xkb_variant.split(',').map(str::trim).collect();
        vars.resize(lays.len(), "");
        doc.insert("layouts".into(), json!(lays));
        doc.insert("variants".into(), json!(vars));
    }
    if !doc.contains_key("switch") {
        doc.insert("switch".into(), json!(effective_switch(None, &st.xkb_options)));
    }
    doc
}

/// `setxkbmap` arguments for keyboard.json (`live_options`: the X server's options, kept when the
/// file has none, without `grp:`). `None` when the file names no layouts.
pub fn keyboard_setxkbmap_args(doc: &Map<String, Value>, live_options: &str) -> Option<Vec<String>> {
    let lays: Vec<String> = str_list(doc.get("layouts"))?.into_iter().filter(|l| xkb_token(l)).take(4).collect();
    if lays.is_empty() {
        return None;
    }
    let mut vars = str_list(doc.get("variants")).unwrap_or_default();
    vars.resize(lays.len(), String::new());
    for v in &mut vars {
        if !xkb_token(v) {
            v.clear();
        }
    }
    let mut args = Vec::new();
    if let Some(m) = doc.get("model").and_then(Value::as_str).map(str::trim).filter(|m| xkb_token(m)) {
        args.extend(["-model".to_string(), m.to_string()]);
    }
    args.extend(["-layout".into(), lays.join(","), "-variant".into(), vars.join(","), "-option".into(), String::new()]);
    let mut opts: Vec<String> = match str_list(doc.get("options")) {
        Some(list) => list,
        None => live_options.split(',').map(|o| o.trim().to_string()).collect(),
    };
    opts.retain(|o| xkb_token(o) && !o.starts_with("grp:"));
    opts.dedup();
    let sw = doc.get("switch").and_then(Value::as_str).unwrap_or(DEFAULT_LAYOUT_SWITCH);
    if let Some(grp) = normal_switch(sw).filter(|s| s.starts_with("grp:")) {
        opts.push(grp);
    }
    if !opts.is_empty() {
        args.extend(["-option".into(), opts.join(",")]);
    }
    Some(args)
}

/// Ask a running `nfua-sessiond` to set the layouts again and update its release switch. Waits a
/// moment at most; without the daemon the file is read at the next sign-in.
fn tell_sessiond_keyboard() -> bool {
    matches!(
        nfua_common_rs::ipc::ask(&session::sessiond_socket(), "RELOAD-KEYBOARD", Duration::from_millis(1500)),
        nfua_common_rs::ipc::AskResult::Reply(r) if r.starts_with("OK")
    )
}

/// Save keyboard.json, set it live and tell the session.
fn save_keyboard(doc: &Map<String, Value>, st: &TimeLangState, what: &str) -> Result<String, String> {
    let path = keyboard_json_path();
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would save {what} to {} and run setxkbmap", path.display()));
    }
    config::atomic_write_json(&path, doc).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(args) = keyboard_setxkbmap_args(doc, &st.xkb_options) {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match run_capture("setxkbmap", &refs) {
            Some((0, _, _)) => {}
            Some((rc, out, err)) => return Err(format!("Saved, but setxkbmap failed: {}", last_line(&err, &out, rc))),
            None => return Err("Saved; setxkbmap is not installed, so it applies at the next sign-in.".into()),
        }
    }
    let told = tell_sessiond_keyboard();
    Ok(if told { format!("{what}: saved and in use.") } else { format!("{what}: saved and in use (kept for every sign-in).") })
}

pub fn set_xkb_layouts(layouts: &str) -> Result<String, String> {
    let lays: Vec<&str> = layouts.split(',').map(str::trim).filter(|l| !l.is_empty()).collect();
    if lays.is_empty()
        || lays.len() > 4
        || !lays.iter().all(|l| xkb_token(l) && !excluded_layout(l, ""))
    {
        return Err(format!("Not a supported layout list: {layouts}"));
    }
    let st = keyboard_state();
    let mut doc = keyboard_doc(&st);
    // A layout keeps its variant when it stays in the same place.
    let old_l = str_list(doc.get("layouts")).unwrap_or_default();
    let old_v = str_list(doc.get("variants")).unwrap_or_default();
    let vars: Vec<String> = lays
        .iter()
        .enumerate()
        .map(|(i, l)| if old_l.get(i).map(String::as_str) == Some(*l) { old_v.get(i).cloned().unwrap_or_default() } else { String::new() })
        .collect();
    doc.insert("layouts".into(), json!(lays));
    doc.insert("variants".into(), json!(vars));
    save_keyboard(&doc, &st, &format!("Keyboard layouts {}", lays.join(",")))
}

pub fn set_xkb_switch_option(opt: &str) -> Result<String, String> {
    let Some(sw) = normal_switch(opt) else {
        return Err(format!("Not a switch key: {opt}"));
    };
    let st = keyboard_state();
    let mut doc = keyboard_doc(&st);
    doc.insert("switch".into(), json!(sw));
    save_keyboard(&doc, &st, &format!("Switch layouts with {}", switch_label(&sw)))
}

/// The label of a switch value.
pub fn switch_label(sw: &str) -> String {
    let key = if sw.is_empty() { "none" } else { sw };
    KEYBOARD_SWITCH_CHOICES
        .iter()
        .find(|(k, _)| *k == key)
        .map_or_else(|| describe_layout_switch("us,ua", sw), |(_, l)| (*l).to_string())
}

/// The label of a layout set.
pub fn layouts_label(layouts: &str) -> String {
    KEYBOARD_LAYOUT_CHOICES
        .iter()
        .find(|(k, _)| *k == layouts)
        .map_or_else(|| describe_xkb_layouts(layouts, ""), |(_, l)| format!("{l} ({layouts})"))
}

// ---------------------------------------------------------------------------
// Free-form layout list: the XKB catalog (evdev.lst) and add / remove / reorder
// ---------------------------------------------------------------------------

/// Most layouts X11 keeps at once (XKB groups).
pub const MAX_XKB_GROUPS: usize = 4;

/// Where the X server lists every layout it knows.
pub const EVDEV_LST: &str = "/usr/share/X11/xkb/rules/evdev.lst";

/// One layout the Add picker offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XkbLayoutInfo {
    pub code: String,
    pub name: String,
}

/// The picker's list when `evdev.lst` is missing (a bare test sandbox): (code, name).
pub const FALLBACK_XKB_LAYOUTS: &[(&str, &str)] = &[
    ("us", "English (US)"),
    ("gb", "English (UK)"),
    ("ua", "Ukrainian"),
    ("de", "German"),
    ("fr", "French"),
    ("es", "Spanish"),
    ("latam", "Spanish (Latin America)"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("br", "Portuguese (Brazil)"),
    ("pl", "Polish"),
    ("cz", "Czech"),
    ("sk", "Slovak"),
    ("nl", "Dutch"),
    ("be", "Belgian"),
    ("ch", "Swiss"),
    ("se", "Swedish"),
    ("no", "Norwegian"),
    ("dk", "Danish"),
    ("fi", "Finnish"),
    ("ee", "Estonian"),
    ("lv", "Latvian"),
    ("lt", "Lithuanian"),
    ("hu", "Hungarian"),
    ("ro", "Romanian"),
    ("bg", "Bulgarian"),
    ("hr", "Croatian"),
    ("si", "Slovenian"),
    ("rs", "Serbian"),
    ("gr", "Greek"),
    ("tr", "Turkish"),
    ("ge", "Georgian"),
    ("am", "Armenian"),
    ("il", "Hebrew"),
    ("ara", "Arabic"),
    ("jp", "Japanese"),
    ("kr", "Korean"),
    ("cn", "Chinese"),
    ("th", "Thai"),
    ("vn", "Vietnamese"),
    ("in", "Indian"),
    ("pk", "Urdu"),
    ("ir", "Persian"),
    ("az", "Azerbaijani"),
    ("kz", "Kazakh"),
    ("uz", "Uzbek"),
    ("ca", "Canadian"),
];

/// Layouts the picker never offers: the user's no-Russian rule and evdev.lst's empty template.
fn excluded_layout(code: &str, name: &str) -> bool {
    let lc = code.trim().to_ascii_lowercase();
    let ln = name.trim().to_ascii_lowercase();
    lc == "ru"
        || lc == "rus"
        || lc.starts_with("ru_")
        || lc.starts_with("ru-")
        || lc == "custom"
        || ln.contains("russia")
        || ln.contains("рус")
}

/// The `! layout` section of an `evdev.lst`, sorted by name, without excluded layouts.
pub fn parse_evdev_layouts(src: &str) -> Vec<XkbLayoutInfo> {
    let mut out = Vec::new();
    let mut in_layouts = false;
    for line in src.lines() {
        let t = line.trim();
        if let Some(sec) = t.strip_prefix('!') {
            in_layouts = sec.trim() == "layout";
            continue;
        }
        if !in_layouts || t.is_empty() {
            continue;
        }
        let Some((code, name)) = t.split_once(char::is_whitespace) else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || !xkb_token(code) || code.contains(['(', ')', ':', '+']) || excluded_layout(code, name) {
            continue;
        }
        if !out.iter().any(|l: &XkbLayoutInfo| l.code == code) {
            out.push(XkbLayoutInfo { code: code.to_string(), name: name.to_string() });
        }
    }
    sort_catalog(&mut out);
    out
}

fn sort_catalog(v: &mut [XkbLayoutInfo]) {
    v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.code.cmp(&b.code)));
}

/// The built-in list, sorted like a parsed one.
pub fn fallback_xkb_layouts() -> Vec<XkbLayoutInfo> {
    let mut v: Vec<XkbLayoutInfo> = FALLBACK_XKB_LAYOUTS
        .iter()
        .map(|(c, n)| XkbLayoutInfo { code: (*c).into(), name: (*n).into() })
        .collect();
    sort_catalog(&mut v);
    v
}

/// The catalog from `evdev.lst` text (`None` = no file): the built-in list when it yields nothing.
pub fn xkb_catalog_from(src: Option<&str>) -> Vec<XkbLayoutInfo> {
    let parsed = src.map(parse_evdev_layouts).unwrap_or_default();
    if parsed.is_empty() {
        fallback_xkb_layouts()
    } else {
        parsed
    }
}

/// Every layout the system knows, read once on first use.
pub fn xkb_layout_catalog() -> &'static [XkbLayoutInfo] {
    static CAT: std::sync::OnceLock<Vec<XkbLayoutInfo>> = std::sync::OnceLock::new();
    CAT.get_or_init(|| xkb_catalog_from(std::fs::read_to_string(EVDEV_LST).ok().as_deref()))
}

/// The catalog's name of a code (built-in list first, so tests read the same names everywhere).
fn catalog_layout_name(code: &str) -> Option<&'static str> {
    FALLBACK_XKB_LAYOUTS
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, n)| *n)
        .or_else(|| xkb_layout_catalog().iter().find(|l| l.code == code).map(|l| l.name.as_str()))
}

/// One active layout row: the code and its variant (`""` = default).
pub type LayoutPair = (String, String);

/// `setxkbmap -query` layout + variant strings as rows (variants padded to the layouts).
pub fn active_layout_pairs(layout: &str, variant: &str) -> Vec<LayoutPair> {
    let vars: Vec<&str> = variant.split(',').map(str::trim).collect();
    layout
        .split(',')
        .map(str::trim)
        .enumerate()
        .filter(|(_, l)| !l.is_empty())
        .map(|(i, l)| (l.to_string(), vars.get(i).copied().unwrap_or("").to_string()))
        .collect()
}

/// A row label: `1. English (US) [us]`, `2. German (nodeadkeys) [de]`.
pub fn layout_row_label(pos: usize, pair: &LayoutPair) -> String {
    format!("{}. {} [{}]", pos + 1, xkb_layout_name(&pair.0, &pair.1), pair.0)
}

/// One change to the active list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutEdit {
    Up(usize),
    Down(usize),
    Remove(usize),
    Add(String),
}

/// Parse a hit / dropdown suffix: `up:1`, `down:0`, `rm:2`, `add:de`.
pub fn parse_layout_edit(s: &str) -> Option<LayoutEdit> {
    let (op, arg) = s.split_once(':')?;
    match op {
        "up" => arg.parse().ok().map(LayoutEdit::Up),
        "down" => arg.parse().ok().map(LayoutEdit::Down),
        "rm" => arg.parse().ok().map(LayoutEdit::Remove),
        "add" => Some(LayoutEdit::Add(arg.to_string())),
        _ => None,
    }
}

/// The list after `edit`, or why it cannot change (a variant always moves with its layout).
pub fn edit_layout_pairs(pairs: &[LayoutPair], edit: &LayoutEdit) -> Result<Vec<LayoutPair>, String> {
    let mut v = pairs.to_vec();
    let n = v.len();
    match edit {
        LayoutEdit::Up(i) if *i > 0 && *i < n => v.swap(*i - 1, *i),
        LayoutEdit::Down(i) if *i + 1 < n => v.swap(*i, *i + 1),
        LayoutEdit::Up(_) | LayoutEdit::Down(_) => return Err("That layout cannot move further.".into()),
        LayoutEdit::Remove(_) if n <= 1 => return Err("Keep at least one keyboard layout.".into()),
        LayoutEdit::Remove(i) if *i < n => {
            v.remove(*i);
        }
        LayoutEdit::Remove(_) => return Err("No such layout.".into()),
        LayoutEdit::Add(code) => {
            let code = code.trim();
            if !xkb_token(code) || code.contains(',') || excluded_layout(code, "") {
                return Err(format!("Not a supported layout: {code}"));
            }
            if v.iter().any(|(l, _)| l == code) {
                return Err(format!("{} is already in the list.", xkb_layout_name(code, "")));
            }
            if n >= MAX_XKB_GROUPS {
                return Err(format!("X11 keeps at most {MAX_XKB_GROUPS} layouts: remove one first."));
            }
            v.push((code.to_string(), String::new()));
        }
    }
    Ok(v)
}

/// Save an edited list (layouts + their variants) to keyboard.json and set it live.
pub fn set_xkb_layout_pairs(pairs: &[LayoutPair]) -> Result<String, String> {
    if pairs.is_empty()
        || pairs.len() > MAX_XKB_GROUPS
        || !pairs
            .iter()
            .all(|(l, v)| xkb_token(l) && !excluded_layout(l, "") && (v.is_empty() || xkb_token(v)))
    {
        return Err("Not a supported layout list.".into());
    }
    let st = keyboard_state();
    let mut doc = keyboard_doc(&st);
    let lays: Vec<&str> = pairs.iter().map(|(l, _)| l.as_str()).collect();
    let vars: Vec<&str> = pairs.iter().map(|(_, v)| v.as_str()).collect();
    doc.insert("layouts".into(), json!(lays));
    doc.insert("variants".into(), json!(vars));
    save_keyboard(&doc, &st, &format!("Keyboard layouts {}", lays.join(",")))
}

/// Picker options for the Add dropdown: (code, `Name (code)`), without the active ones.
pub fn add_layout_options(active: &[LayoutPair]) -> Vec<(String, String)> {
    xkb_layout_catalog()
        .iter()
        .filter(|l| !active.iter().any(|(a, _)| *a == l.code))
        .map(|l| (l.code.clone(), format!("{} ({})", l.name, l.code)))
        .collect()
}

pub fn set_ntp(on: bool) -> Result<String, String> {
    let v = if on { "true" } else { "false" };
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run timedatectl set-ntp {v}"));
    }
    let Some((rc, out, err)) = run_capture("timedatectl", &["set-ntp", v]) else {
        return Err("timedatectl is not installed".into());
    };
    if rc != 0 {
        return Err(format!("NTP: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Automatic time (NTP) {}.", if on { "enabled" } else { "disabled" }))
}

pub fn set_local_rtc(on: bool) -> Result<String, String> {
    let v = if on { "1" } else { "0" };
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run timedatectl set-local-rtc {v}"));
    }
    let Some((rc, out, err)) = run_capture("timedatectl", &["set-local-rtc", v]) else {
        return Err("timedatectl is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Hardware clock: {}", last_line(&err, &out, rc)));
    }
    Ok(format!(
        "Hardware clock set to {}.",
        if on { "local time (dual-boot)" } else { "UTC" }
    ))
}

// ---------------------------------------------------------------------------
// 8b. TIME ZONE PICKER + TYPING (live layouts, NumLock at sign-in)
// ---------------------------------------------------------------------------

/// Parse `timedatectl list-timezones` (one zone per line), keeping only valid names, sorted, no repeats.
pub fn parse_timezone_list(out: &str) -> Vec<String> {
    let mut v: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|l| is_valid_timezone_name(l))
        .map(str::to_string)
        .collect();
    v.sort();
    v.dedup();
    v
}

/// A zone name as the time zone database spells it (`Europe/Kyiv`, `UTC`, `Etc/GMT+3`): no paths that
/// climb out of the zone folder, no spaces, no option-looking names.
pub fn is_valid_timezone_name(tz: &str) -> bool {
    !tz.is_empty()
        && tz.len() <= 64
        && !tz.starts_with(['/', '-', '.'])
        && !tz.ends_with('/')
        && !tz.contains("..")
        && !tz.contains("//")
        && tz
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
}

/// Every time zone the system knows, read once on first use (`timedatectl list-timezones`).
pub fn list_timezones() -> &'static [String] {
    static ZONES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    ZONES.get_or_init(|| {
        let mut v = run_capture("timedatectl", &["list-timezones", "--no-pager"])
            .filter(|(rc, _, _)| *rc == 0)
            .map(|(_, out, _)| parse_timezone_list(&out))
            .unwrap_or_default();
        if v.is_empty() {
            v.push("UTC".into());
        }
        v
    })
}

/// Dropdown rows for the time zone picker: the current zone is always offered, even when the list
/// could not be read.
pub fn timezone_options(zones: &[String], current: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = zones
        .iter()
        .map(|z| (z.clone(), z.replace('_', " ")))
        .collect();
    if !current.is_empty() && !zones.iter().any(|z| z == current) {
        v.insert(0, (current.to_string(), current.replace('_', " ")));
    }
    v
}

pub fn set_timezone(tz: &str) -> Result<String, String> {
    if !is_valid_timezone_name(tz) {
        return Err(format!("\"{tz}\" is not a time zone name."));
    }
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run timedatectl set-timezone {tz}"));
    }
    let Some((rc, out, err)) = run_capture("timedatectl", &["set-timezone", tz]) else {
        return Err("timedatectl is not installed".into());
    };
    if rc != 0 {
        return Err(format!("Time zone: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Time zone set to {}.", tz.replace('_', " ")))
}

/// Readable name of one XKB layout code (plus its variant, when there is one).
pub fn xkb_layout_name(code: &str, variant: &str) -> String {
    let name = match code {
        "us" => "English (US)",
        "gb" => "English (UK)",
        "ua" => "Ukrainian",
        "de" => "German",
        "fr" => "French",
        "es" => "Spanish",
        "it" => "Italian",
        "pl" => "Polish",
        "cz" => "Czech",
        "sk" => "Slovak",
        "pt" => "Portuguese",
        "br" => "Portuguese (Brazil)",
        "nl" => "Dutch",
        "se" => "Swedish",
        "no" => "Norwegian",
        "dk" => "Danish",
        "fi" => "Finnish",
        "hu" => "Hungarian",
        "ro" => "Romanian",
        "bg" => "Bulgarian",
        "gr" => "Greek",
        "tr" => "Turkish",
        "lt" => "Lithuanian",
        "lv" => "Latvian",
        "ee" => "Estonian",
        "by" => "Belarusian",
        "kz" => "Kazakh",
        "ge" => "Georgian",
        "il" => "Hebrew",
        "ara" => "Arabic",
        "jp" => "Japanese",
        "kr" => "Korean",
        "cn" => "Chinese",
        "in" => "Indian",
        "ch" => "Swiss",
        "be" => "Belgian",
        "ca" => "Canadian",
        "latam" => "Spanish (Latin America)",
        "" => "",
        other => catalog_layout_name(other).unwrap_or(other),
    };
    match variant.trim() {
        "" => name.to_string(),
        v => format!("{name} ({v})"),
    }
}

/// `setxkbmap -query` layouts and variants as one readable line, e.g. "English (US) + Ukrainian".
pub fn describe_xkb_layouts(layout: &str, variant: &str) -> String {
    let variants: Vec<&str> = variant.split(',').collect();
    let names: Vec<String> = layout
        .split(',')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .enumerate()
        .map(|(i, l)| xkb_layout_name(l, variants.get(i).copied().unwrap_or("")))
        .collect();
    if names.is_empty() {
        "Not reported by the X server".into()
    } else {
        names.join(" + ")
    }
}

/// The key combination that switches between layouts, from the switch value of keyboard.json
/// (see [`effective_switch`]).
pub fn describe_layout_switch(layout: &str, switch: &str) -> String {
    if !layout.contains(',') {
        return "None (one layout)".into();
    }
    match switch.trim() {
        "" | "none" => "None (taskbar only)".into(),
        "ctrl_shift_release" => "Ctrl + Shift (on release)".into(),
        "alt_shift_release" => "Alt + Shift (on release)".into(),
        other => match other.strip_prefix("grp:") {
            Some("alt_shift_toggle") => "Alt + Shift".into(),
            Some("lalt_lshift_toggle") => "Left Alt + Left Shift".into(),
            Some("ctrl_shift_toggle") => "Ctrl + Shift".into(),
            Some("lctrl_lshift_toggle") => "Left Ctrl + Left Shift".into(),
            Some("win_space_toggle") => "Win + Space".into(),
            Some("alt_space_toggle") => "Alt + Space".into(),
            Some("ctrl_space_toggle") => "Ctrl + Space".into(),
            Some("caps_toggle") => "Caps Lock".into(),
            Some("shift_caps_toggle") => "Shift + Caps Lock".into(),
            Some("menu_toggle") => "Menu key".into(),
            Some("rwin_toggle") => "Right Win".into(),
            Some("toggle") => "Right Alt".into(),
            Some(g) => format!("XKB grp:{g}"),
            None => format!("Unknown ({other})"),
        },
    }
}

/// What the Caps Lock key does, from the XKB `caps:` / `ctrl:` options.
pub fn describe_caps_lock(options: &str) -> String {
    for o in options.split(',').map(str::trim) {
        let role = match o {
            "caps:menu" => "Menu key",
            "caps:escape" | "caps:escape_shifted_capslock" => "Escape",
            "caps:backspace" => "Backspace",
            "caps:super" => "Win key",
            "caps:hyper" => "Hyper",
            "caps:none" => "Turned off",
            "caps:swapescape" => "Escape (swapped with Esc)",
            "ctrl:nocaps" | "caps:ctrl_modifier" => "Ctrl",
            "ctrl:swapcaps" => "Ctrl (swapped with Left Ctrl)",
            _ => continue,
        };
        return role.into();
    }
    "Caps Lock".into()
}

/// Where the "NumLock at sign-in" value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumlockSource {
    /// `numlock` in `~/.config/nfua/session/config.json`.
    Session,
    /// `keyboards /Default/Numlock` + `/Default/RestoreNumlock` of the old desktop's settings.
    Xfconf,
    /// The login screen's own `numlock` setting (system file, read-only here).
    LoginScreen,
    Default,
}

impl NumlockSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Session => "session settings (~/.config/nfua/session/config.json → numlock)",
            Self::Xfconf => "xfconf keyboards /Default/Numlock",
            Self::LoginScreen => "login screen settings (nfua-greeter.conf → numlock)",
            Self::Default => "default (on)",
        }
    }
}

/// `numlock` from the login screen's INI text (`[greeter]` section).
pub fn greeter_numlock(text: &str) -> Option<bool> {
    let mut in_greeter = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_greeter = line == "[greeter]";
            continue;
        }
        if !in_greeter {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == "numlock" {
                return match v.trim().to_ascii_lowercase().as_str() {
                    "true" | "yes" | "on" | "1" => Some(true),
                    "false" | "no" | "off" | "0" => Some(false),
                    _ => None,
                };
            }
        }
    }
    None
}

fn bool_like(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "1" => Some(true),
            "off" | "false" | "no" | "0" => Some(false),
            _ => None,
        },
        Value::Number(n) => n.as_i64().map(|i| i != 0),
        _ => None,
    }
}

/// Pick the NumLock-at-sign-in value: the session setting wins, then xfconf, then the login screen.
pub fn resolve_numlock(
    session: Option<&Value>,
    xfconf: Option<bool>,
    login_screen: Option<bool>,
) -> (bool, NumlockSource) {
    if let Some(b) = session.and_then(bool_like) {
        return (b, NumlockSource::Session);
    }
    if let Some(b) = xfconf {
        return (b, NumlockSource::Xfconf);
    }
    if let Some(b) = login_screen {
        return (b, NumlockSource::LoginScreen);
    }
    (true, NumlockSource::Default)
}

const GREETER_CONFS: [&str; 2] = [
    "/usr/local/share/nfua-greeter/nfua-greeter.conf",
    "/etc/xdg/nfua/greeter/nfua-greeter.conf",
];

pub fn read_numlock_at_login() -> (bool, NumlockSource) {
    let session = config::read(&session_conf_path()).get("numlock").cloned();
    let xf = if xfconf_in_use() {
        let restore = xfconf_get("keyboards", "/Default/RestoreNumlock");
        let on = xfconf_get("keyboards", "/Default/Numlock");
        match (restore.as_deref(), on.as_deref()) {
            (Some("false"), _) => Some(false),
            (_, Some(v)) => Some(v == "true"),
            _ => None,
        }
    } else {
        None
    };
    let greeter = GREETER_CONFS
        .iter()
        .find_map(|p| fs::read_to_string(p).ok())
        .and_then(|t| greeter_numlock(&t));
    resolve_numlock(session.as_ref(), xf, greeter)
}

/// Save "NumLock at sign-in" to the session settings, and to xfconf while the old desktop runs.
pub fn set_numlock_at_login(on: bool) -> Result<String, String> {
    let mut changes = Map::new();
    changes.insert("numlock".into(), json!(on));
    config::merge_write(&session_conf_path(), &changes, &[], true).map_err(|e| e.to_string())?;
    let mut note = String::new();
    if xfconf_in_use() {
        for prop in ["/Default/RestoreNumlock", "/Default/Numlock"] {
            if let Err(e) = xfconf_set_bool("keyboards", prop, on) {
                note = format!(" ({e})");
            }
        }
    }
    Ok(format!(
        "NumLock at sign-in turned {}{note}.",
        if on { "on" } else { "off" }
    ))
}

// ---------------------------------------------------------------------------
// 9. DEFAULT APPS (gio mime + xdg-mime default for 7 categories)
// ---------------------------------------------------------------------------

pub struct DefaultAppCategorySpec {
    pub id: &'static str,
    pub label: &'static str,
    pub mimes: &'static [&'static str],
}

pub const DEFAULT_APP_CATEGORIES: [DefaultAppCategorySpec; 7] = [
    DefaultAppCategorySpec {
        id: "browser",
        label: "Web browser",
        mimes: &["x-scheme-handler/http", "x-scheme-handler/https", "text/html"],
    },
    DefaultAppCategorySpec {
        id: "text",
        label: "Text editor",
        mimes: &["text/plain", "text/markdown"],
    },
    DefaultAppCategorySpec {
        id: "photo",
        label: "Photo viewer",
        mimes: &[
            "image/jpeg",
            "image/png",
            "image/gif",
            "image/bmp",
            "image/webp",
            "image/tiff",
            "image/svg+xml",
        ],
    },
    DefaultAppCategorySpec {
        id: "files",
        label: "File manager",
        mimes: &["inode/directory"],
    },
    DefaultAppCategorySpec {
        id: "video",
        label: "Video player",
        mimes: &[
            "video/mp4",
            "video/x-matroska",
            "video/webm",
            "video/x-msvideo",
            "video/quicktime",
        ],
    },
    DefaultAppCategorySpec {
        id: "music",
        label: "Music player",
        mimes: &["audio/mpeg", "audio/flac", "audio/x-wav", "audio/ogg", "audio/mp4"],
    },
    DefaultAppCategorySpec {
        id: "pdf",
        label: "PDF viewer",
        mimes: &["application/pdf"],
    },
];

const NEVER_DEFAULT_DESKTOPS: [&str; 1] = ["nfua-paint.desktop"];

#[derive(Debug, Clone)]
pub struct DefaultAppRow {
    pub id: &'static str,
    pub label: &'static str,
    pub current_desktop: String,
    pub current_name: String,
    pub options: Vec<(String, String)>,
    pub mimes: &'static [&'static str],
}

fn resolve_desktop_display_name(desktop_id: &str) -> String {
    let candidates = [
        paths::xdg_base(XdgKind::Data).join("applications").join(desktop_id),
        PathBuf::from("/usr/local/share/applications").join(desktop_id),
        PathBuf::from("/usr/share/applications").join(desktop_id),
    ];
    for path in &candidates {
        if let Ok(txt) = fs::read_to_string(path) {
            let mut in_entry = false;
            for line in txt.lines() {
                let tr = line.trim();
                if tr.starts_with('[') {
                    in_entry = tr == "[Desktop Entry]";
                    continue;
                }
                if in_entry {
                    if let Some(name) = tr.strip_prefix("Name=") {
                        let n = name.trim();
                        if !n.is_empty() {
                            return n.to_string();
                        }
                    }
                }
            }
        }
    }
    desktop_id
        .strip_suffix(".desktop")
        .unwrap_or(desktop_id)
        .to_string()
}

pub fn parse_gio_mime_output(out: &str) -> (String, Vec<String>) {
    let mut default = String::new();
    let mut apps = Vec::new();
    for line in out.lines() {
        if line.starts_with("Default application") {
            if let Some((_, rhs)) = line.rsplit_once(':') {
                default = rhs.trim().to_string();
            }
        } else if line.starts_with('\t') && line.trim().ends_with(".desktop") {
            let a = line.trim().to_string();
            if !apps.contains(&a) {
                apps.push(a);
            }
        }
    }
    (default, apps)
}

pub fn load_default_apps() -> Vec<DefaultAppRow> {
    let mut rows = Vec::with_capacity(DEFAULT_APP_CATEGORIES.len());
    for cat in &DEFAULT_APP_CATEGORIES {
        let (cur, registered) = run_capture("gio", &["mime", cat.mimes[0]])
            .filter(|(rc, _, _)| *rc == 0)
            .map(|(_, o, _)| parse_gio_mime_output(&o))
            .unwrap_or_default();
        let mut options: Vec<(String, String)> = registered
            .into_iter()
            .filter(|d| !NEVER_DEFAULT_DESKTOPS.contains(&d.as_str()))
            .map(|d| {
                let title = resolve_desktop_display_name(&d);
                (d, title)
            })
            .collect();
        if !cur.is_empty() && !options.iter().any(|(k, _)| k == &cur) {
            options.insert(0, (cur.clone(), resolve_desktop_display_name(&cur)));
        }
        let current_name = if cur.is_empty() {
            "(Not set)".into()
        } else {
            resolve_desktop_display_name(&cur)
        };
        rows.push(DefaultAppRow {
            id: cat.id,
            label: cat.label,
            current_desktop: cur,
            current_name,
            options,
            mimes: cat.mimes,
        });
    }
    rows
}

pub fn set_default_app(desktop_id: &str, mimes: &[&str]) -> Result<String, String> {
    if NEVER_DEFAULT_DESKTOPS.contains(&desktop_id) {
        return Err("Paint is never a default app (Open with only)".into());
    }
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run xdg-mime default {desktop_id} {}",
            mimes.join(" ")
        ));
    }
    let mut args = vec!["default".to_string(), desktop_id.to_string()];
    args.extend(mimes.iter().map(|m| (*m).to_string()));
    default_lock::with_choice(desktop_id, mimes, || {
        let Some((rc, out, err)) = run_capture_owned("xdg-mime", &args) else {
            return Err("xdg-mime is not installed".to_string());
        };
        if rc != 0 {
            return Err(format!("xdg-mime default: {}", last_line(&err, &out, rc)));
        }
        Ok(())
    })?;
    Ok(format!("Default app set to {}.", resolve_desktop_display_name(desktop_id)))
}

// ---------------------------------------------------------------------------
// 10. NETWORK STATUS (real /sys/class/net + nmcli / ip -j)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct NetworkAdapterInfo {
    pub name: String,
    pub kind: String,
    pub state: String,
    pub connected: bool,
    pub speed: String,
    pub ipv4: String,
    pub gateway: String,
    pub dns: String,
    pub mac: String,
}

#[derive(Debug, Clone, Default)]
pub struct NetworkStatusState {
    pub summary: String,
    pub connected: bool,
    pub adapters: Vec<NetworkAdapterInfo>,
}

fn net_sys(dev: &str, file: &str) -> String {
    read_sys(&format!("/sys/class/net/{dev}/{file}")).trim().to_string()
}

fn format_link_speed(mbps: i64) -> String {
    if mbps <= 0 {
        String::new()
    } else if mbps >= 1000 {
        format!("{:.1} Gbps", (mbps as f64) / 1000.0)
    } else {
        format!("{mbps} Mbps")
    }
}

pub fn load_network_status() -> NetworkStatusState {
    let mut adapters = Vec::new();
    let mut summary = String::new();

    if let Some((rc, out, _)) = run_capture(
        "nmcli",
        &[
            "-t",
            "-f",
            "GENERAL.DEVICE,GENERAL.TYPE,GENERAL.STATE,GENERAL.HWADDR,IP4.ADDRESS,IP4.GATEWAY,IP4.DNS",
            "device",
            "show",
        ],
    ) {
        if rc == 0 {
            for block in out.split("\n\n") {
                let mut dev = String::new();
                let mut kind = String::new();
                let mut state_raw = String::new();
                let mut mac = String::new();
                let mut ipv4s = Vec::new();
                let mut gws = Vec::new();
                let mut dnss = Vec::new();
                for l in block.lines() {
                    let Some((k, v)) = l.split_once(':') else {
                        continue;
                    };
                    let base_k = k.split('[').next().unwrap_or(k).trim();
                    let v = v.trim();
                    if v.is_empty() || v == "--" {
                        continue;
                    }
                    match base_k {
                        "GENERAL.DEVICE" => dev = v.to_string(),
                        "GENERAL.TYPE" => {
                            kind = match v {
                                "ethernet" | "802-3-ethernet" => "Ethernet".into(),
                                "wifi" | "802-11-wireless" => "Wi-Fi".into(),
                                _ => String::new(),
                            };
                        }
                        "GENERAL.STATE" => state_raw = v.to_string(),
                        "GENERAL.HWADDR" => mac = v.to_ascii_uppercase(),
                        "IP4.ADDRESS" => ipv4s.push(v.to_string()),
                        "IP4.GATEWAY" => gws.push(v.to_string()),
                        "IP4.DNS" => dnss.push(v.to_string()),
                        _ => {}
                    }
                }
                if dev.is_empty() || kind.is_empty() {
                    continue;
                }
                if !sys_root(&format!("/sys/class/net/{dev}/device")).exists() {
                    continue;
                }
                let code: Option<i32> = state_raw
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse().ok());
                let carrier = net_sys(&dev, "carrier");
                let connected = code == Some(100);
                let state = match code {
                    Some(100) => "Connected".into(),
                    Some(20) if kind == "Ethernet" && carrier == "0" => "Cable unplugged".into(),
                    Some(30) => "Disconnected".into(),
                    _ => state_raw.clone(),
                };
                let speed = if carrier == "1" {
                    net_sys(&dev, "speed")
                        .parse::<i64>()
                        .ok()
                        .map(format_link_speed)
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                if mac.is_empty() {
                    mac = net_sys(&dev, "address").to_ascii_uppercase();
                }
                adapters.push(NetworkAdapterInfo {
                    name: dev,
                    kind,
                    state,
                    connected,
                    speed,
                    ipv4: ipv4s.join(", "),
                    gateway: gws.join(", "),
                    dns: dnss.join(", "),
                    mac,
                });
            }
            if let Some((rc2, conn_out, _)) =
                run_capture("nmcli", &["-t", "-f", "CONNECTIVITY", "general"])
            {
                if rc2 == 0 {
                    summary = match conn_out.trim().to_ascii_lowercase().as_str() {
                        "full" => "You're connected to the Internet".into(),
                        "limited" => "Connected to local network (no Internet)".into(),
                        "portal" => "Sign-in required (captive portal)".into(),
                        "none" => "Not connected".into(),
                        _ => String::new(),
                    };
                }
            }
        }
    }

    // Fallback to `ip -j addr` if nmcli yielded no adapters
    if adapters.is_empty() {
        let dns_list: Vec<String> = read_sys("/etc/resolv.conf")
            .lines()
            .filter_map(|l| l.trim().strip_prefix("nameserver "))
            .map(|s| s.trim().to_string())
            .collect();
        let gw_map: HashMap<String, String> = run_capture("ip", &["-j", "route", "show", "default"])
            .filter(|(rc, _, _)| *rc == 0)
            .and_then(|(_, o, _)| serde_json::from_str::<Value>(&o).ok())
            .and_then(|v| v.as_array().cloned())
            .map(|arr| {
                arr.into_iter()
                    .filter_map(|r| {
                        let d = r.get("dev")?.as_str()?.to_string();
                        let g = r.get("gateway")?.as_str()?.to_string();
                        Some((d, g))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some((rc, out, _)) = run_capture("ip", &["-j", "addr"]) {
            if rc == 0 {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&out) {
                    for ln in arr {
                        let dev = ln.get("ifname").and_then(Value::as_str).unwrap_or("").to_string();
                        if dev.is_empty() || !sys_root(&format!("/sys/class/net/{dev}/device")).exists() {
                            continue;
                        }
                        let kind = if sys_root(&format!("/sys/class/net/{dev}/wireless")).is_dir() {
                            "Wi-Fi".into()
                        } else {
                            "Ethernet".into()
                        };
                        let carrier = net_sys(&dev, "carrier");
                        let mut ipv4s = Vec::new();
                        if let Some(addrs) = ln.get("addr_info").and_then(Value::as_array) {
                            for ad in addrs {
                                if ad.get("family").and_then(Value::as_str) == Some("inet") {
                                    if let (Some(loc), Some(pfx)) = (
                                        ad.get("local").and_then(Value::as_str),
                                        ad.get("prefixlen").and_then(Value::as_i64),
                                    ) {
                                        ipv4s.push(format!("{loc}/{pfx}"));
                                    }
                                }
                            }
                        }
                        let connected = carrier == "1" && !ipv4s.is_empty();
                        let gw = gw_map.get(&dev).cloned().unwrap_or_default();
                        let speed = if carrier == "1" {
                            net_sys(&dev, "speed")
                                .parse::<i64>()
                                .ok()
                                .map(format_link_speed)
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                        let mac = ln
                            .get("address")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_uppercase();
                        adapters.push(NetworkAdapterInfo {
                            name: dev,
                            kind,
                            state: if connected { "Connected".into() } else { "Not connected".into() },
                            connected,
                            speed,
                            ipv4: ipv4s.join(", "),
                            dns: if gw.is_empty() { String::new() } else { dns_list.join(", ") },
                            gateway: gw,
                            mac,
                        });
                    }
                }
            }
        }
    }

    adapters.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| a.name.cmp(&b.name))
    });
    let connected = adapters.iter().any(|a| a.connected);
    if summary.is_empty() {
        summary = if connected {
            "Connected to a network".into()
        } else {
            "Not connected".into()
        };
    }
    NetworkStatusState {
        summary,
        connected,
        adapters,
    }
}

// ---------------------------------------------------------------------------
// 11. GAMING LIVE READERS (Steam Shader Pre-Caching, Game Mode, Presets)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct SteamShaderState {
    pub installed: bool,
    pub running: bool,
    pub enabled: bool,
    pub path: String,
}

pub fn load_steam_shader_state() -> SteamShaderState {
    let home = paths::home_dir();
    let candidates = [
        home.join(".local/share/Steam/config/config.vdf"),
        home.join(".steam/steam/config/config.vdf"),
        home.join(".steam/debian-installation/config/config.vdf"),
    ];
    let Some(cfg) = candidates.into_iter().find(|p| p.is_file()) else {
        return SteamShaderState::default();
    };
    let running = is_process_named_running("steam");
    let txt = fs::read_to_string(&cfg).unwrap_or_default();
    // Disabled when "DisableShaderCache" "1" appears in config.vdf
    let disabled = txt.lines().any(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("\"disableshadercache\"") && low.contains("\"1\"")
    });
    SteamShaderState {
        installed: true,
        running,
        enabled: !disabled,
        path: cfg.display().to_string(),
    }
}

fn is_process_named_running(name: &str) -> bool {
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    for ent in rd.flatten() {
        let fnm = ent.file_name();
        let Some(s) = fnm.to_str() else { continue };
        if !s.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(ent.path().join("comm")) {
            if comm.trim() == name {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, Default)]
pub struct GamingLiveStatus {
    pub gamemode_summary: String,
    pub presets_summary: String,
}

pub fn load_gaming_live_status() -> GamingLiveStatus {
    let gamemode_summary = run_capture("nfua-gamemode", &["--status"])
        .filter(|(rc, _, _)| *rc == 0)
        .and_then(|(_, o, _)| serde_json::from_str::<Value>(&o).ok())
        .map(|v| {
            let on = v.get("on").and_then(Value::as_bool).unwrap_or(false);
            let game = v.get("game_running").and_then(Value::as_bool).unwrap_or(false);
            let frozen = v.get("frozen").and_then(Value::as_i64).unwrap_or(0);
            let split = v.get("split").and_then(Value::as_bool).unwrap_or(false);
            format!(
                "State: {} · Game detected: {} · Frozen apps: {} · CPU split: {}",
                if on { "On" } else { "Off" },
                if game { "Yes" } else { "No" },
                frozen,
                if split { "Active" } else { "Idle" }
            )
        })
        .unwrap_or_else(|| "nfua-gamemode status unavailable".into());

    let presets_summary = run_capture("nfua-presets", &["--status"])
        .filter(|(rc, _, _)| *rc == 0)
        .and_then(|(_, o, _)| serde_json::from_str::<Value>(&o).ok())
        .map(|v| {
            let active = v
                .get("active")
                .and_then(Value::as_str)
                .or_else(|| {
                    v.get("applied")
                        .and_then(|a| a.get("name").or_else(|| a.get("id")).and_then(Value::as_str))
                })
                .or_else(|| {
                    v.get("wheel")
                        .and_then(|w| w.get("last"))
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.last())
                        .and_then(Value::as_str)
                })
                .unwrap_or("normal");
            let running = v.get("running").and_then(Value::as_bool).unwrap_or(false);
            format!(
                "Active preset: {} · Service: {}",
                active,
                if running { "Running" } else { "Not running" }
            )
        })
        .unwrap_or_else(|| "nfua-presets status unavailable".into());

    GamingLiveStatus {
        gamemode_summary,
        presets_summary,
    }
}

// ---------------------------------------------------------------------------
// 12. CONDITIONAL HARDWARE: TOUCHPAD & BLUETOOTH
// ---------------------------------------------------------------------------

pub const TP_ENABLED: &str = "Device Enabled";
pub const TP_TAP: &str = "libinput Tapping Enabled";
pub const TP_NATURAL: &str = "libinput Natural Scrolling Enabled";
pub const TP_DWT: &str = "libinput Disable While Typing Enabled";

fn touchpad_session_key(prop: &str) -> Option<&'static str> {
    match prop {
        TP_ENABLED => Some("touchpad_enabled"),
        TP_TAP => Some("touchpad_tap_to_click"),
        TP_NATURAL => Some("touchpad_natural_scroll"),
        TP_DWT => Some("touchpad_disable_while_typing"),
        _ => None,
    }
}

fn is_udev_touchpad_at(root: &Path, props: &HashMap<String, String>) -> Option<bool> {
    let node_raw = props.get("Device Node")?;
    let node = node_raw.trim().trim_matches('"').trim();
    let ev_name = node.strip_prefix("/dev/input/")?;
    if ev_name.is_empty() || ev_name.contains('/') || ev_name == "." || ev_name == ".." {
        return None;
    }
    let dev_num = fs::read_to_string(root.join("sys/class/input").join(ev_name).join("dev")).ok()?;
    let maj_min = dev_num.trim();
    if maj_min.is_empty() || maj_min.contains('/') {
        return None;
    }
    let udev_txt = fs::read_to_string(root.join("run/udev/data").join(format!("c{maj_min}"))).ok()?;
    Some(udev_txt.lines().any(|l| l.trim() == "E:ID_INPUT_TOUCHPAD=1"))
}

fn is_touchpad_pointer_at(root: &Path, dev: &XinputPointer) -> bool {
    match is_udev_touchpad_at(root, &dev.props) {
        Some(flag) => flag,
        None => dev.props.contains_key(TP_TAP),
    }
}

fn is_touchpad_pointer(dev: &XinputPointer) -> bool {
    is_touchpad_pointer_at(&sys_root("/"), dev)
}

pub fn has_touchpad() -> bool {
    let base = sys_root("/run/udev/data");
    let Ok(rd) = fs::read_dir(base) else {
        return false;
    };
    for ent in rd.flatten() {
        let nm = ent.file_name();
        let Some(s) = nm.to_str() else { continue };
        if !s.starts_with("c13:") {
            continue;
        }
        if let Ok(txt) = fs::read_to_string(ent.path()) {
            if txt.contains("E:ID_INPUT_TOUCHPAD=1") {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, Default)]
pub struct TouchpadState {
    pub present: bool,
    pub device_name: String,
    pub enabled: bool,
    pub tap_to_click: bool,
    pub natural_scroll: bool,
    pub disable_while_typing: bool,
}

pub fn load_touchpad_state() -> TouchpadState {
    let devs = list_xinput_pointers();
    let Some(tp) = devs.iter().find(|d| is_touchpad_pointer(d)) else {
        return TouchpadState::default();
    };
    let flag = |prop: &str, def: bool| -> bool {
        tp.props
            .get(prop)
            .and_then(|s| parse_ints_csv(s).first().copied())
            .map(|v| v == 1)
            .unwrap_or(def)
    };
    TouchpadState {
        present: true,
        device_name: tp.name.clone(),
        enabled: flag(TP_ENABLED, true),
        tap_to_click: flag(TP_TAP, true),
        natural_scroll: flag(TP_NATURAL, false),
        disable_while_typing: flag(TP_DWT, true),
    }
}

pub fn set_touchpad_prop(prop: &str, on: bool) -> Result<String, String> {
    let v = if on { 1 } else { 0 };
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would set touchpad {prop} = {v} via xinput + xfconf pointers"
        ));
    }
    let devs = list_xinput_pointers();
    let pads: Vec<&XinputPointer> = devs
        .iter()
        .filter(|d| is_touchpad_pointer(d))
        .collect();
    if pads.is_empty() {
        return Err("No touchpad is connected".into());
    }
    let prop_xf = prop.replace(' ', "_");
    for tp in &pads {
        let _ = run_capture("xinput", &["set-prop", &tp.id, prop, &v.to_string()]);
        let xn = xf_pointer_name(&tp.name);
        if !xn.is_empty() {
            let _ = xfconf_set_int("pointers", &format!("/{xn}/Properties/{prop_xf}"), v);
        }
    }
    if let Some(key) = touchpad_session_key(prop) {
        keep_in_session(key, on_off(on))?;
    }
    Ok(format!("Touchpad updated ({prop})."))
}

#[derive(Debug, Clone)]
pub struct BluetoothAdapterInfo {
    pub hci: String,
    pub blocked: Option<String>, // "soft" | "hard" | None
}

#[derive(Debug, Clone, Default)]
pub struct BluetoothState {
    pub adapters: Vec<BluetoothAdapterInfo>,
}

pub fn has_bluetooth() -> bool {
    !load_bluetooth_state().adapters.is_empty()
}

pub fn load_bluetooth_state() -> BluetoothState {
    let mut adapters = Vec::new();
    let mut rfkill_blocked: Option<String> = None;

    if let Ok(rd) = fs::read_dir(sys_root("/sys/class/rfkill")) {
        for ent in rd.flatten() {
            let p = ent.path();
            let typ = fs::read_to_string(p.join("type")).unwrap_or_default();
            if typ.trim() != "bluetooth" {
                continue;
            }
            let hard = fs::read_to_string(p.join("hard")).unwrap_or_default();
            let soft = fs::read_to_string(p.join("soft")).unwrap_or_default();
            if hard.trim() == "1" {
                rfkill_blocked = Some("hard".into());
            } else if soft.trim() == "1" && rfkill_blocked.is_none() {
                rfkill_blocked = Some("soft".into());
            }
        }
    }

    let mut seen = HashSet::new();
    if let Ok(rd) = fs::read_dir(sys_root("/sys/class/bluetooth")) {
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| e.file_name());
        for ent in ents {
            let nm = ent.file_name().to_string_lossy().into_owned();
            if nm.starts_with("hci") && !nm.contains(':') && seen.insert(nm.clone()) {
                adapters.push(BluetoothAdapterInfo {
                    hci: nm,
                    blocked: rfkill_blocked.clone(),
                });
            }
        }
    }

    BluetoothState { adapters }
}

// ---------------------------------------------------------------------------
// Per-App Notification Senders (Action Center history + quiet_apps/muted_apps)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifSenderMode {
    On,
    Quiet,
    Off,
}

#[derive(Debug, Clone, Default)]
pub struct NotifSendersState {
    pub senders: Vec<String>,
    pub quiet_apps: Vec<String>,
    pub muted_apps: Vec<String>,
}

fn actioncenter_config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_AC_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    backends::app_cfg_path("actioncenter", "config.json")
}

fn actioncenter_history_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = env::var("NFUA_AC_DATA") {
        if !p.is_empty() {
            out.push(PathBuf::from(p).join("history.json"));
        }
    }
    let data_dir = paths::xdg_base(XdgKind::Data).join("nfua").join("actioncenter");
    out.push(data_dir.join("history.json"));
    let cfg_dir = paths::xdg_base(XdgKind::Config).join("nfua").join("actioncenter");
    out.push(cfg_dir.join("history.json"));
    out.push(cfg_dir.join("notifications.json"));
    out
}

fn parse_str_array(val: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return out;
    };
    for item in arr {
        if let Some(s) = item.as_str() {
            let t = s.trim();
            if !t.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(t)) {
                out.push(t.to_string());
            }
        }
    }
    out
}

fn collect_sender_names_from_history(path: &Path, into: &mut Vec<String>) {
    let Ok(txt) = fs::read_to_string(path) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<Value>(&txt) else {
        return;
    };
    let arr = val
        .get("entries")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array());
    let Some(entries) = arr else {
        return;
    };
    for ent in entries {
        let name = ent
            .get("app")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                ent.get("key")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(n) = name {
            if !into.iter().any(|x| x.eq_ignore_ascii_case(n)) {
                into.push(n.to_string());
            }
        }
    }
}

/// Determine the current notification mode (`On`, `Quiet`, or `Off`) for `app`.
pub fn notif_sender_mode(app: &str, quiet_apps: &[String], muted_apps: &[String]) -> NotifSenderMode {
    let a = app.trim();
    if muted_apps.iter().any(|m| m.trim().eq_ignore_ascii_case(a)) {
        NotifSenderMode::Off
    } else if quiet_apps.iter().any(|q| q.trim().eq_ignore_ascii_case(a)) {
        NotifSenderMode::Quiet
    } else {
        NotifSenderMode::On
    }
}

/// Transition `app` cleanly between `On`, `Quiet`, and `Off`, keeping `quiet_apps` and `muted_apps`
/// mutually exclusive and deduplicated (case-insensitive).
pub fn set_notif_sender_mode(
    app: &str,
    mode: NotifSenderMode,
    quiet_apps: &mut Vec<String>,
    muted_apps: &mut Vec<String>,
) {
    let target = app.trim();
    if target.is_empty() {
        return;
    }
    quiet_apps.retain(|x| !x.trim().eq_ignore_ascii_case(target));
    muted_apps.retain(|x| !x.trim().eq_ignore_ascii_case(target));
    match mode {
        NotifSenderMode::On => {}
        NotifSenderMode::Quiet => quiet_apps.push(target.to_string()),
        NotifSenderMode::Off => muted_apps.push(target.to_string()),
    }
}

/// Load known notification senders from Action Center's history and config files.
pub fn load_notif_senders_state() -> NotifSendersState {
    let cfg_path = actioncenter_config_path();
    let cfg_map = nfua_common_rs::config::read(&cfg_path);
    let quiet_apps = parse_str_array(cfg_map.get("quiet_apps"));
    let muted_apps = parse_str_array(cfg_map.get("muted_apps"));

    let mut senders: Vec<String> = Vec::new();
    for cand in actioncenter_history_candidates() {
        collect_sender_names_from_history(&cand, &mut senders);
    }
    for name in quiet_apps.iter().chain(muted_apps.iter()) {
        if !senders.iter().any(|x| x.eq_ignore_ascii_case(name)) {
            senders.push(name.clone());
        }
    }
    senders.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));

    NotifSendersState {
        senders,
        quiet_apps,
        muted_apps,
    }
}

/// Apply a sender mode transition, persisting and invoking `nfua-actioncenter --set` when live
/// (or returning a dry-run notice in automation/sandboxed sessions).
pub fn apply_notif_sender_mode(
    app: &str,
    mode: NotifSenderMode,
    state: &mut NotifSendersState,
) -> Result<String, String> {
    set_notif_sender_mode(app, mode, &mut state.quiet_apps, &mut state.muted_apps);
    let quiet_json = serde_json::to_string(&state.quiet_apps).unwrap_or_else(|_| "[]".into());
    let muted_json = serde_json::to_string(&state.muted_apps).unwrap_or_else(|_| "[]".into());

    if backends::is_sandboxed() || paths::in_automation() {
        return Ok(format!(
            "Dry-run: would run nfua-actioncenter --set quiet_apps={quiet_json} muted_apps={muted_json}"
        ));
    }

    let cfg_path = actioncenter_config_path();
    let _ = backends::write_dotted(&cfg_path, "quiet_apps", json!(state.quiet_apps));
    let _ = backends::write_dotted(&cfg_path, "muted_apps", json!(state.muted_apps));
    backends::run_detached_owned(
        "nfua-actioncenter".into(),
        vec![
            "--set".into(),
            format!("quiet_apps={quiet_json}"),
            format!("muted_apps={muted_json}"),
        ],
    );
    let label = match mode {
        NotifSenderMode::On => "On",
        NotifSenderMode::Quiet => "Quiet (no pop-ups)",
        NotifSenderMode::Off => "Off (muted)",
    };
    Ok(format!("Notifications for {app}: {label}"))
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// LAPTOP (System > Laptop): fan profile, CPU power limit, charge limit, Intel PSR fix, vendor
// switches. Read straight from sysfs (same detection rules as the helper's ChargeLimit1 service);
// every change goes through io.github.nfuaos.ChargeLimit1 and its single polkit action.
// ---------------------------------------------------------------------------

const LT_LG: &str = "sys/devices/platform/lg-laptop";
const LT_NB_WMI: &str = "sys/devices/platform/asus-nb-wmi";
const LT_IDEAPAD: &str = "sys/bus/platform/drivers/ideapad_acpi";
const LT_ACER: &str = "sys/bus/platform/drivers/acer-wmi";
const LT_HUAWEI: &str = "sys/devices/platform/huawei-wmi/charge_control_thresholds";
const LT_RAPL_MMIO: &str = "sys/class/powercap/intel-rapl-mmio:0";
const LT_RAPL_MSR: &str = "sys/class/powercap/intel-rapl:0";
const LT_PSR_CONF: &str = "etc/modprobe.d/99-nfua-intel-no-psr.conf";
const LT_PSR_PARAM: &str = "sys/module/i915/parameters/enable_psr";
const LT_CPU_STATE: &str = "etc/nfua-settings/cpu-power-unlock";
const LT_PORTABLE_CHASSIS: &[u32] = &[8, 9, 10, 11, 14, 30, 31, 32];
/// The vendor switches the helper accepts.
pub const LAPTOP_EXTRA_KEYS: &[&str] = &["fn_lock", "usb_charge", "reader_mode"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuPowerInfo {
    pub supported: bool,
    pub unlocked: bool,
    pub pl1_watts: Option<u32>,
    pub max_watts: Option<u32>,
    pub mmio_present: bool,
    pub thermald_active: bool,
    pub thermald_installed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanChoice {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanProfileInfo {
    pub supported: bool,
    pub backend: String,
    pub label: String,
    pub current: String,
    pub choices: Vec<FanChoice>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaptopChargeInfo {
    pub supported: bool,
    /// `standard`, `lg-laptop`, `ideapad-acpi`, `acer-wmi` or `huawei-wmi`.
    pub kind: String,
    pub percent: Option<u32>,
    /// The values the driver offers, highest first.
    pub choices: Vec<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntelPsrInfo {
    pub supported: bool,
    pub disabled: bool,
    pub active_now: bool,
    pub needs_reboot: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaptopExtraInfo {
    pub key: String,
    pub label: String,
    pub description: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaptopState {
    pub is_laptop: bool,
    pub vendor: String,
    pub product: String,
    pub cpu_power: CpuPowerInfo,
    pub fan: FanProfileInfo,
    pub charge_limit: LaptopChargeInfo,
    pub intel_psr: IntelPsrInfo,
    pub extras: Vec<LaptopExtraInfo>,
}

impl LaptopState {
    /// e.g. `lg-laptop · Intel RAPL · Intel i915`.
    pub fn capabilities(&self) -> String {
        let mut v: Vec<String> = Vec::new();
        if self.fan.supported {
            v.push(self.fan.backend.clone());
        }
        if self.charge_limit.supported && !v.contains(&self.charge_limit.kind) && self.charge_limit.kind != "standard" {
            v.push(self.charge_limit.kind.clone());
        }
        if self.charge_limit.supported && self.charge_limit.kind == "standard" {
            v.push("charge threshold".into());
        }
        if self.cpu_power.supported {
            v.push("Intel RAPL".into());
        }
        if self.intel_psr.supported {
            v.push("Intel i915".into());
        }
        v.join(" · ")
    }

    /// Whether the page has anything to switch.
    pub fn has_controls(&self) -> bool {
        self.fan.supported
            || self.cpu_power.supported
            || self.charge_limit.supported
            || self.intel_psr.supported
            || !self.extras.is_empty()
    }
}

/// Root of the laptop files: `NFUA_SYSROOT`, else `NFUA_SETTINGS_ROOT`, else `/`.
fn laptop_root() -> PathBuf {
    for var in ["NFUA_SYSROOT", "NFUA_SETTINGS_ROOT"] {
        if let Ok(r) = env::var(var) {
            if !r.is_empty() {
                return PathBuf::from(r);
            }
        }
    }
    PathBuf::from("/")
}

fn lt_text(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|t| t.trim().to_string())
}

fn lt_num(p: &Path) -> Option<u64> {
    lt_text(p)?.parse().ok()
}

fn lt_list(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    v.sort();
    v
}

/// The first `dir/<prefix>*/file` that exists.
fn lt_in_device(dir: &Path, prefix: &str, file: &str) -> Option<PathBuf> {
    lt_list(dir)
        .into_iter()
        .filter(|d| d.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix)))
        .map(|d| d.join(file))
        .find(|f| f.is_file())
}

fn lt_batteries(root: &Path) -> Vec<PathBuf> {
    lt_list(&root.join("sys/class/power_supply"))
        .into_iter()
        .filter(|d| {
            lt_text(&d.join("type")).as_deref() == Some("Battery")
                && !lt_text(&d.join("scope")).is_some_and(|s| s.eq_ignore_ascii_case("device"))
        })
        .collect()
}

/// A laptop: a system battery, or a portable DMI chassis type.
pub fn is_laptop_at(root: &Path) -> bool {
    !lt_batteries(root).is_empty()
        || lt_num(&root.join("sys/class/dmi/id/chassis_type"))
            .is_some_and(|c| LT_PORTABLE_CHASSIS.contains(&(c as u32)))
}

pub fn is_laptop() -> bool {
    is_laptop_at(&laptop_root())
}

fn lt_nice(id: &str) -> String {
    let t = id.replace(['-', '_'], " ");
    let mut c = t.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn lt_fan(root: &Path) -> FanProfileInfo {
    let fixed = |backend: &str, label: &str, f: &Path, t: &[(&str, &str, &str)]| {
        let raw = lt_text(f).unwrap_or_default();
        FanProfileInfo {
            supported: true,
            backend: backend.into(),
            label: label.into(),
            current: t.iter().find(|c| c.2 == raw).map_or(raw.clone(), |c| c.0.to_string()),
            choices: t.iter().map(|c| FanChoice { id: c.0.into(), label: c.1.into() }).collect(),
        }
    };
    let lg = root.join(LT_LG).join("fan_mode");
    if lg.is_file() {
        return fixed(
            "lg-laptop",
            "Vendor fan controller (lg-laptop)",
            &lg,
            &[
                ("normal", "Normal", "0"),
                ("silent", "Silent", "1"),
                ("performance", "Performance (High Fan)", "2"),
                ("no-noise", "No-Noise", "3"),
            ],
        );
    }
    let policy = root.join(LT_NB_WMI).join("throttle_thermal_policy");
    if policy.is_file() {
        return fixed(
            "asus-wmi",
            "Thermal policy (asus-nb-wmi)",
            &policy,
            &[("balanced", "Balanced", "0"), ("performance", "Performance / Overboost", "1"), ("silent", "Silent", "2")],
        );
    }
    if let Some(f) = lt_in_device(&root.join(LT_IDEAPAD), "VPC", "fan_mode") {
        return fixed(
            "ideapad-acpi",
            "Fan mode (ideapad_acpi)",
            &f,
            &[("auto", "Auto", "0"), ("performance", "Performance", "1"), ("silent", "Silent", "2")],
        );
    }
    let profile = root.join("sys/firmware/acpi/platform_profile");
    let listed = lt_text(&root.join("sys/firmware/acpi/platform_profile_choices")).unwrap_or_default();
    if profile.is_file() && !listed.is_empty() {
        return FanProfileInfo {
            supported: true,
            backend: "acpi-platform".into(),
            label: "ACPI platform profile".into(),
            current: lt_text(&profile).unwrap_or_default(),
            choices: listed.split_whitespace().map(|c| FanChoice { id: c.into(), label: lt_nice(c) }).collect(),
        };
    }
    let pwm = lt_list(&root.join("sys/class/hwmon")).into_iter().flat_map(|d| lt_list(&d)).find(|f| {
        f.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("pwm") && n.ends_with("_enable"))
            && f.is_file()
    });
    match pwm {
        Some(f) => fixed("hwmon-pwm", "Fan boost (hwmon PWM)", &f, &[("auto", "Auto", "2"), ("max", "Full Speed", "0")]),
        None => FanProfileInfo::default(),
    }
}

fn lt_charge(root: &Path) -> LaptopChargeInfo {
    let mk = |kind: &str, percent: Option<u32>, choices: &[u32]| LaptopChargeInfo {
        supported: true,
        kind: kind.into(),
        percent,
        choices: choices.to_vec(),
    };
    let lg = root.join(LT_LG).join("battery_care_limit");
    if lg.is_file() {
        return mk("lg-laptop", lt_num(&lg).map(|n| n as u32), &[100, 80]);
    }
    if let Some(f) = lt_batteries(root).into_iter().map(|d| d.join("charge_control_end_threshold")).find(|f| f.is_file()) {
        return mk("standard", lt_num(&f).map(|n| n as u32), &[100, 90, 80, 70, 60]);
    }
    let switch = |f: &Path, on: u32| match lt_text(f).as_deref() {
        Some("1") => Some(on),
        Some("0") => Some(100),
        _ => None,
    };
    if let Some(f) = lt_in_device(&root.join(LT_IDEAPAD), "VPC", "conservation_mode") {
        return mk("ideapad-acpi", switch(&f, 60), &[100, 60]);
    }
    if let Some(f) = lt_in_device(&root.join(LT_ACER), "", "health_mode") {
        return mk("acer-wmi", switch(&f, 80), &[100, 80]);
    }
    let hw = root.join(LT_HUAWEI);
    if hw.is_file() {
        let end = lt_text(&hw)
            .and_then(|t| t.split_whitespace().last().and_then(|n| n.parse::<u32>().ok()))
            .map(|n| if n == 0 { 100 } else { n });
        return mk("huawei-wmi", end, &[100, 90, 80, 70, 60]);
    }
    LaptopChargeInfo::default()
}

fn lt_cpu(root: &Path, is_laptop: bool, thermald_active: bool) -> CpuPowerInfo {
    let pl = |d: &str| Some(root.join(d).join("constraint_0_power_limit_uw")).filter(|f| f.is_file());
    let (mmio, msr) = (pl(LT_RAPL_MMIO), pl(LT_RAPL_MSR));
    let supported = is_laptop && (mmio.is_some() || msr.is_some());
    let thermald_installed = [
        "usr/lib/systemd/system/thermald.service",
        "lib/systemd/system/thermald.service",
        "etc/systemd/system/thermald.service",
        "usr/sbin/thermald",
    ]
    .iter()
    .any(|f| root.join(f).exists());
    if !supported {
        return CpuPowerInfo { mmio_present: mmio.is_some(), thermald_installed, ..Default::default() };
    }
    let watts = |uw: u64| ((uw + 500_000) / 1_000_000) as u32;
    let max = [LT_RAPL_MSR, LT_RAPL_MMIO]
        .iter()
        .filter_map(|d| lt_num(&root.join(d).join("constraint_0_max_power_uw")))
        .find(|n| *n > 0)
        .map_or(28, watts)
        .clamp(15, 125);
    let pl1 = mmio.as_deref().or(msr.as_deref()).and_then(lt_num).map(watts);
    let saved = lt_text(&root.join(LT_CPU_STATE)).is_some_and(|t| t.lines().any(|l| l.trim() == "enabled=1"));
    let at_max = mmio.as_deref().and_then(lt_num).is_some_and(|n| n >= u64::from(max) * 1_000_000);
    CpuPowerInfo {
        supported,
        unlocked: saved || (!thermald_active && at_max),
        pl1_watts: pl1,
        max_watts: Some(max),
        mmio_present: mmio.is_some(),
        thermald_active,
        thermald_installed,
    }
}

fn lt_psr(root: &Path) -> IntelPsrInfo {
    let supported = root.join("sys/module/i915").exists()
        || lt_list(&root.join("sys/class/drm")).iter().any(|c| {
            c.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("card"))
                && fs::read_link(c.join("device/driver"))
                    .ok()
                    .is_some_and(|t| t.file_name().is_some_and(|n| n == "i915"))
        });
    let disabled = lt_text(&root.join(LT_PSR_CONF)).is_some_and(|t| {
        t.lines().any(|l| !l.trim_start().starts_with('#') && l.split_whitespace().any(|w| w == "enable_psr=0"))
    });
    let param = lt_text(&root.join(LT_PSR_PARAM));
    let active_now = param.as_deref() == Some("0");
    IntelPsrInfo { supported, disabled, active_now, needs_reboot: param.is_some() && disabled != active_now }
}

fn lt_extras(root: &Path) -> Vec<LaptopExtraInfo> {
    let (lg, vpc, wmi) = (root.join(LT_LG), root.join(LT_IDEAPAD), root.join(LT_NB_WMI));
    LAPTOP_EXTRA_KEYS
        .iter()
        .filter_map(|key| {
            let mut cand = vec![lg.join(key)];
            match *key {
                "fn_lock" => {
                    cand.extend(lt_in_device(&vpc, "VPC", "fn_lock"));
                    cand.push(wmi.join("fn_lock"));
                }
                "usb_charge" => {
                    cand.extend(lt_in_device(&vpc, "VPC", "usb_charging"));
                    cand.push(wmi.join("usb_charging"));
                }
                _ => {}
            }
            let f = cand.into_iter().find(|f| f.is_file())?;
            let (label, description) = match *key {
                "fn_lock" => ("Fn Lock", "Use the top-row keys as F1-F12 without holding Fn."),
                "usb_charge" => ("USB charging while off", "Keep powering the USB ports while the laptop is off or asleep."),
                _ => ("Hardware reader mode", "Lower the screen's blue light in the display hardware (eye care)."),
            };
            Some(LaptopExtraInfo {
                key: (*key).into(),
                label: label.into(),
                description: description.into(),
                enabled: lt_text(&f).as_deref() == Some("1"),
            })
        })
        .collect()
}

/// Everything the Laptop page shows, from the files under `root`. `thermald_active` comes from
/// systemd on the real system.
pub fn load_laptop_state_at(root: &Path, thermald_active: bool) -> LaptopState {
    let is_laptop = is_laptop_at(root);
    let dmi = |n: &str| lt_text(&root.join("sys/class/dmi/id").join(n)).unwrap_or_default();
    LaptopState {
        is_laptop,
        vendor: dmi("sys_vendor"),
        product: dmi("product_name"),
        cpu_power: lt_cpu(root, is_laptop, thermald_active),
        fan: lt_fan(root),
        charge_limit: lt_charge(root),
        intel_psr: lt_psr(root),
        extras: lt_extras(root),
    }
}

pub fn load_laptop_state() -> LaptopState {
    let root = laptop_root();
    let thermald = root == Path::new("/")
        && run_capture("systemctl", &["is-active", "thermald.service"]).is_some_and(|(_, o, _)| o.trim() == "active");
    load_laptop_state_at(&root, thermald)
}

/// `gdbus call` on io.github.nfuaos.ChargeLimit1; the helper's JSON answer's `message`, if any.
fn call_charge_limit(method: &str, args: &[String], what: &str) -> Result<String, String> {
    let mut words: Vec<String> = [
        "call",
        "--system",
        "--dest",
        "io.github.nfuaos.ChargeLimit1",
        "--object-path",
        "/io/github/nfuaos/ChargeLimit1",
        "--method",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    words.push(format!("io.github.nfuaos.ChargeLimit1.{method}"));
    words.extend(args.iter().cloned());
    let Some((rc, out, err)) = run_capture_owned("gdbus", &words) else {
        return Err("gdbus is not installed".into());
    };
    if rc != 0 {
        return Err(format!("{what}: {}", last_line(&err, &out, rc)));
    }
    Ok(helper_message(&out).unwrap_or_else(|| format!("{what}: done.")))
}

/// The `message` of a `('{"ok": true, "message": "..."}',)` gdbus answer.
fn helper_message(out: &str) -> Option<String> {
    let start = out.find('{')?;
    let end = out.rfind('}')?;
    let v: Value = serde_json::from_str(&out[start..=end].replace("\\'", "'")).ok()?;
    v.get("message")?.as_str().map(str::to_string)
}

pub fn set_cpu_power_unlock(enabled: bool) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would call io.github.nfuaos.ChargeLimit1.SetCpuPowerUnlock({enabled})"));
    }
    call_charge_limit("SetCpuPowerUnlock", &[enabled.to_string()], "CPU power limit")
}

fn plain_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

pub fn set_fan_profile(mode: &str) -> Result<String, String> {
    if !plain_id(mode) {
        return Err(format!("Fan profile: {mode:?} is not a profile name"));
    }
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would call io.github.nfuaos.ChargeLimit1.SetFanProfile({mode})"));
    }
    call_charge_limit("SetFanProfile", &[format!("'{mode}'")], "Fan profile")
}

pub fn set_intel_psr_fix(disabled: bool) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would call io.github.nfuaos.ChargeLimit1.SetIntelPsrFix({disabled})"));
    }
    call_charge_limit("SetIntelPsrFix", &[disabled.to_string()], "Display fix")
}

pub fn set_laptop_extra(key: &str, enabled: bool) -> Result<String, String> {
    if !LAPTOP_EXTRA_KEYS.contains(&key) {
        return Err(format!("Laptop switch: unknown key {key:?}"));
    }
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would call io.github.nfuaos.ChargeLimit1.SetLaptopExtra({key}, {enabled})"));
    }
    call_charge_limit("SetLaptopExtra", &[format!("'{key}'"), enabled.to_string()], "Laptop switch")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_brightness_slider_needs_something_to_drive() {
        let not_reported = BrightnessState {
            label: "Monitor brightness not reported (DDC/CI or backlight)".into(),
            ..BrightnessState::default()
        };
        assert!(!not_reported.has_target());
        assert!(BrightnessState { level: Some(40), ..BrightnessState::default() }.has_target());
        assert!(BrightnessState { ddc_bus: Some("6".into()), ..BrightnessState::default() }.has_target());
        assert!(BrightnessState { panel_id: Some("intel_backlight".into()), ..BrightnessState::default() }.has_target());
    }

    struct FakeSys(PathBuf);
    impl FakeSys {
        fn new(tag: &str) -> Self {
            let d = env::temp_dir().join(format!("nfua-settings-laptop-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn put(&self, p: &str, t: &str) {
            let f = self.0.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, t).unwrap();
        }
    }
    impl Drop for FakeSys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_laptop_state_on_a_fake_vendor_laptop() {
        let r = FakeSys::new("lg");
        r.put("sys/class/power_supply/BAT0/type", "Battery\n");
        r.put("sys/class/dmi/id/sys_vendor", "Vendor Inc.\n");
        r.put("sys/class/dmi/id/product_name", "Laptop 16\n");
        r.put("sys/devices/platform/lg-laptop/fan_mode", "2\n");
        r.put("sys/devices/platform/lg-laptop/battery_care_limit", "80\n");
        r.put("sys/devices/platform/lg-laptop/fn_lock", "1\n");
        r.put("sys/devices/platform/lg-laptop/usb_charge", "0\n");
        r.put("sys/devices/platform/lg-laptop/reader_mode", "0\n");
        r.put("sys/class/powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw", "15000000\n");
        r.put("sys/class/powercap/intel-rapl:0/constraint_0_power_limit_uw", "64000000\n");
        r.put("sys/class/powercap/intel-rapl:0/constraint_0_max_power_uw", "28000000\n");
        r.put("usr/lib/systemd/system/thermald.service", "");
        r.put("sys/module/i915/parameters/enable_psr", "1\n");
        r.put("etc/modprobe.d/99-nfua-intel-no-psr.conf", "# managed\noptions i915 enable_psr=0\n");

        let s = load_laptop_state_at(&r.0, true);
        assert!(s.is_laptop && s.has_controls());
        assert_eq!((s.vendor.as_str(), s.product.as_str()), ("Vendor Inc.", "Laptop 16"));
        assert_eq!((s.fan.backend.as_str(), s.fan.current.as_str()), ("lg-laptop", "performance"));
        assert_eq!(s.fan.choices.len(), 4);
        let c = &s.cpu_power;
        assert_eq!((c.supported, c.unlocked, c.pl1_watts, c.max_watts), (true, false, Some(15), Some(28)));
        assert!(c.mmio_present && c.thermald_active && c.thermald_installed);
        assert_eq!((s.charge_limit.kind.as_str(), s.charge_limit.percent), ("lg-laptop", Some(80)));
        assert_eq!(s.charge_limit.choices, vec![100, 80]);
        assert_eq!(s.intel_psr, IntelPsrInfo { supported: true, disabled: true, active_now: false, needs_reboot: true });
        let keys: Vec<(&str, bool)> = s.extras.iter().map(|e| (e.key.as_str(), e.enabled)).collect();
        assert_eq!(keys, [("fn_lock", true), ("usb_charge", false), ("reader_mode", false)]);
        assert_eq!(s.capabilities(), "lg-laptop · Intel RAPL · Intel i915");

        // Unlocked: the saved state, or thermald stopped with MMIO at the rated power.
        r.put("sys/class/powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw", "28000000\n");
        assert!(load_laptop_state_at(&r.0, false).cpu_power.unlocked);
        assert!(!load_laptop_state_at(&r.0, true).cpu_power.unlocked);
        r.put("etc/nfua-settings/cpu-power-unlock", "enabled=1\nwatts=28\n");
        assert!(load_laptop_state_at(&r.0, true).cpu_power.unlocked);
    }

    #[test]
    fn test_laptop_state_other_drivers_and_desktops() {
        let r = FakeSys::new("acpi");
        r.put("sys/class/power_supply/BAT0/type", "Battery\n");
        r.put("sys/class/power_supply/BAT0/charge_control_end_threshold", "90\n");
        r.put("sys/firmware/acpi/platform_profile", "balanced\n");
        r.put("sys/firmware/acpi/platform_profile_choices", "low-power balanced performance\n");
        let s = load_laptop_state_at(&r.0, false);
        assert_eq!((s.fan.backend.as_str(), s.fan.current.as_str()), ("acpi-platform", "balanced"));
        assert_eq!(s.fan.choices[0], FanChoice { id: "low-power".into(), label: "Low power".into() });
        assert_eq!((s.charge_limit.kind.as_str(), s.charge_limit.percent), ("standard", Some(90)));
        assert!(!s.cpu_power.supported && !s.intel_psr.supported && s.extras.is_empty());

        let r = FakeSys::new("vpc");
        r.put("sys/class/dmi/id/chassis_type", "10\n");
        r.put("sys/bus/platform/drivers/ideapad_acpi/VPC2004:00/conservation_mode", "1\n");
        r.put("sys/bus/platform/drivers/ideapad_acpi/VPC2004:00/fan_mode", "1\n");
        r.put("sys/bus/platform/drivers/ideapad_acpi/VPC2004:00/usb_charging", "1\n");
        let s = load_laptop_state_at(&r.0, false);
        assert!(s.is_laptop, "a notebook chassis without a battery file");
        assert_eq!((s.charge_limit.kind.as_str(), s.charge_limit.percent), ("ideapad-acpi", Some(60)));
        assert_eq!(s.charge_limit.choices, vec![100, 60]);
        assert_eq!((s.fan.backend.as_str(), s.fan.current.as_str()), ("ideapad-acpi", "performance"));
        assert_eq!(s.extras.len(), 1);
        assert_eq!((s.extras[0].key.as_str(), s.extras[0].enabled), ("usb_charge", true));

        let r = FakeSys::new("desktop");
        r.put("sys/class/dmi/id/chassis_type", "3\n");
        r.put("sys/class/power_supply/hid-mouse/type", "Battery\n");
        r.put("sys/class/power_supply/hid-mouse/scope", "Device\n");
        r.put("sys/class/powercap/intel-rapl:0/constraint_0_power_limit_uw", "125000000\n");
        assert!(!is_laptop_at(&r.0), "a desktop with a wireless mouse");
        let s = load_laptop_state_at(&r.0, true);
        assert!(!s.is_laptop && !s.cpu_power.supported && !s.has_controls());
        assert_eq!(s.cpu_power.max_watts, None);
        r.put("sys/class/dmi/id/chassis_type", "9\n");
        assert!(is_laptop_at(&r.0));
    }

    #[test]
    fn test_helper_message_reads_the_gdbus_answer() {
        let out = "('{\"ok\":true,\"message\":\"Fan profile set to silent.\"}',)\n";
        assert_eq!(helper_message(out).as_deref(), Some("Fan profile set to silent."));
        assert_eq!(helper_message("()"), None);
    }

    #[test]
    fn gpu_power_csv_is_positional_and_never_inverted() {
        assert_eq!(parse_gpu_power_csv("240.00, 285.00, 100.00, 320.00"), Some([240.0, 285.0, 100.0, 320.0]));
        // `[N/A]` used to be skipped, shifting max into min and panicking the slider clamp.
        assert_eq!(parse_gpu_power_csv("[N/A], 285.00, 300.00, 320.00, 99"), None);
        assert_eq!(parse_gpu_power_csv("240, [Not Supported], 100, 320"), None);
        assert_eq!(parse_gpu_power_csv("240, 285, 320, 100"), None, "min > max");
        assert_eq!(parse_gpu_power_csv("240, 285, 100.4, 100.6"), None, "no whole watt inside");
        assert_eq!(parse_gpu_power_csv("240, 285, NaN, 320"), None);
        assert_eq!(parse_gpu_power_csv("240, 285, -5, 320"), None);
        assert_eq!(parse_gpu_power_csv("240, 285, 100"), None, "truncated");
        assert_eq!(parse_gpu_power_csv(""), None);
        assert_eq!(parse_gpu_power_csv("garbage\u{fffd}"), None);
    }

    #[test]
    fn timezone_list_is_parsed_validated_and_offered_with_the_current_zone() {
        let out = "Europe/Kyiv\nAmerica/New_York\n\nUTC\nEtc/GMT+3\n../../etc/shadow\n-u\nbad zone\nEurope/Kyiv\n";
        assert_eq!(parse_timezone_list(out), ["America/New_York", "Etc/GMT+3", "Europe/Kyiv", "UTC"]);
        for ok in ["UTC", "Europe/Kyiv", "America/Argentina/Buenos_Aires", "Etc/GMT-14"] {
            assert!(is_valid_timezone_name(ok), "{ok}");
        }
        for bad in ["", "/etc/localtime", "../x", "Europe/../x", "-h", ".x", "Europe/", "a//b", "a b", "a;b", &"x".repeat(65)] {
            assert!(!is_valid_timezone_name(bad), "{bad:?}");
        }
        let zones = parse_timezone_list(out);
        let o = timezone_options(&zones, "America/New_York");
        assert_eq!(o.len(), 4);
        assert!(o.contains(&("America/New_York".into(), "America/New York".into())));
        let o = timezone_options(&zones, "Asia/Tokyo");
        assert_eq!(o[0], ("Asia/Tokyo".into(), "Asia/Tokyo".into()), "the current zone is always offered");
        assert_eq!(o.len(), 5);
        assert!(set_timezone("../../etc/passwd").is_err(), "refused before anything runs");
        assert!(set_timezone("").is_err());
    }

    #[test]
    fn typing_readout_describes_layouts_switch_and_caps_lock_from_xkb() {
        assert_eq!(describe_xkb_layouts("us,ua", ""), "English (US) + Ukrainian");
        assert_eq!(describe_xkb_layouts("us,de", ",nodeadkeys"), "English (US) + German (nodeadkeys)");
        assert_eq!(describe_xkb_layouts("xx", ""), "xx", "unknown codes stay readable");
        assert_eq!(describe_xkb_layouts("", ""), "Not reported by the X server");
        assert_eq!(describe_layout_switch("us", "grp:alt_shift_toggle"), "None (one layout)");
        assert_eq!(describe_layout_switch("us,ua", "ctrl_shift_release"), "Ctrl + Shift (on release)");
        assert_eq!(describe_layout_switch("us,ua", "alt_shift_release"), "Alt + Shift (on release)");
        assert_eq!(describe_layout_switch("us,ua", ""), "None (taskbar only)");
        assert_eq!(describe_layout_switch("us,ua", "grp:alt_shift_toggle"), "Alt + Shift");
        assert_eq!(describe_layout_switch("us,ua", "grp:win_space_toggle"), "Win + Space");
        assert_eq!(describe_layout_switch("us,ua", "grp:sclk_toggle"), "XKB grp:sclk_toggle");
        // Without keyboard.json the live options decide; no grp: option = the session's release switch.
        assert_eq!(effective_switch(None, "caps:menu,grp:alt_shift_toggle"), "grp:alt_shift_toggle");
        assert_eq!(effective_switch(None, "compose:menu"), "ctrl_shift_release");
        assert_eq!(effective_switch(Some("alt_shift_release"), "grp:caps_toggle"), "alt_shift_release");
        assert_eq!(effective_switch(Some(""), ""), "");
        assert_eq!(effective_switch(Some("bogus;x"), ""), "", "unknown = none");
        assert_eq!(switch_label("ctrl_shift_release"), "Ctrl + Shift (on release)");
        assert_eq!(switch_label(""), "None (taskbar only)");
        assert_eq!(switch_label("grp:sclk_toggle"), "XKB grp:sclk_toggle");
        assert_eq!(layouts_label("us,ua"), "English (US) + Ukrainian (us,ua)");
        assert_eq!(layouts_label("us,ee"), "English (US) + Estonian");
        assert_eq!(describe_caps_lock("caps:menu"), "Menu key");
        for (sw, label) in KEYBOARD_SWITCH_CHOICES {
            assert!(normal_switch(sw).is_some(), "{sw}");
            assert!(!label.is_empty());
        }
        assert_eq!(normal_switch("none"), Some(String::new()));
        assert_eq!(normal_switch("grp:-x"), None);
        assert_eq!(normal_switch("ctrl-shift-layout"), None);
        assert_eq!(describe_caps_lock("grp:alt_shift_toggle, ctrl:nocaps"), "Ctrl");
        assert_eq!(describe_caps_lock(""), "Caps Lock");
        assert_eq!(TimeLangState::default().numlock_source, NumlockSource::Default);
    }

    #[test]
    fn numlock_at_sign_in_prefers_session_then_xfconf_then_login_screen() {
        let conf = "[other]\nnumlock=false\n[greeter]\n# comment\nclock-24h = true\nnumlock = false\n";
        assert_eq!(greeter_numlock(conf), Some(false));
        assert_eq!(greeter_numlock("[greeter]\nnumlock=yes\n"), Some(true));
        assert_eq!(greeter_numlock("[greeter]\nnumlock=maybe\n"), None);
        assert_eq!(greeter_numlock("numlock=false\n"), None, "only the [greeter] section counts");
        assert_eq!(resolve_numlock(Some(&json!(false)), Some(true), Some(true)), (false, NumlockSource::Session));
        assert_eq!(resolve_numlock(Some(&json!("on")), None, Some(false)), (true, NumlockSource::Session));
        assert_eq!(resolve_numlock(Some(&json!([1])), Some(false), Some(true)), (false, NumlockSource::Xfconf));
        assert_eq!(resolve_numlock(None, None, Some(false)), (false, NumlockSource::LoginScreen));
        assert_eq!(resolve_numlock(None, None, None), (true, NumlockSource::Default));
        for src in [NumlockSource::Session, NumlockSource::Xfconf, NumlockSource::LoginScreen, NumlockSource::Default] {
            assert!(!src.label().is_empty());
        }
    }

    #[test]
    fn own_window_manager_reports_visual_effects_without_xfconf() {
        let wm = WmInfo { name: "nfua-wm".into(), composited: true };
        let v = load_visual_effects_for(&wm);
        assert!(v.own_wm && v.show_drag && v.show_resize);
        assert!(!WmInfo::default().is_own());
        assert!(wm_info_on(Some(":59000")).is_none(), "no X server is no error");
    }

    thread_local! {
        /// Pretended session and the `xfconf-query` calls made in it; nothing is started.
        static XFCONF: std::cell::RefCell<Option<(session::Facts, Vec<String>)>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn fake_facts() -> Option<session::Facts> {
        XFCONF.with_borrow(|x| x.as_ref().map(|x| x.0))
    }

    /// `Some(answer)` inside [`in_session`].
    pub(super) fn fake_xfconf(args: &[&str]) -> Option<Option<(i32, String, String)>> {
        let in_use = fake_facts()?.old_session;
        XFCONF.with_borrow_mut(|x| {
            if in_use {
                x.as_mut()?.1.push(args.join(" "));
            }
            Some(in_use.then(|| (0, "true".into(), String::new())))
        })
    }

    fn in_session(f: session::Facts, run: impl FnOnce()) -> Vec<String> {
        XFCONF.set(Some((f, Vec::new())));
        run();
        XFCONF.take().unwrap().1
    }

    #[test]
    fn no_xfconf_query_in_an_nfua_session() {
        let pages = || {
            let foreign_wm = WmInfo { name: "Other".into(), composited: true };
            assert!(!load_visual_effects_for(&foreign_wm).own_wm);
            load_mouse_state();
            load_touchpad_state();
            load_a11y_keyboard();
            known_xfconf_pointer_names();
            // The calls behind the mouse, touchpad and keyboard switches.
            let _ = xfconf_query(&["-c", "pointers", "-p", "/Mouse/Properties/x", "-n", "-t", "int", "-s", "1"]);
        };
        let own = session::Facts { sessiond: true, nfua_desktop: true, ..Default::default() };
        for f in [own, session::Facts { nfua_desktop: true, ..Default::default() }, session::Facts::default()] {
            assert_eq!(in_session(f, pages), Vec::<String>::new(), "{f:?}");
        }
        // While the old session manager runs its store is the right place.
        let calls = in_session(session::Facts { old_session: true, ..Default::default() }, pages);
        for channel in ["xfwm4", "xsettings", "accessibility", "pointers"] {
            assert!(calls.iter().any(|c| c.starts_with(&format!("-c {channel} "))), "{channel}: {calls:?}");
        }
    }

    #[test]
    fn input_settings_are_kept_for_the_next_sign_in_under_nfua() {
        let dir = env::temp_dir().join(format!("nfua-settings-input-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("config.json");
        fs::write(&conf, r#"{"animations": false, "mouse_left_handed": "off"}"#).unwrap();
        keep_in(&conf, "mouse_left_handed", on_off(true)).unwrap();
        keep_in(&conf, "pointer_speed", json!(8)).unwrap();
        keep_in(&conf, a11y_session_key("/StickyKeys").unwrap(), on_off(false)).unwrap();
        let now = config::read(&conf);
        assert_eq!(Value::Object(now), json!({"animations": false, "mouse_left_handed": "on", "pointer_speed": 8, "a11y_sticky_keys": "off"}));
        let written = config::signature(&conf);
        keep_in(&conf, "pointer_speed", json!(8)).unwrap();
        assert_eq!(config::signature(&conf), written, "the same value is not written again");
        fs::write(&conf, "{").unwrap();
        assert!(keep_in(&conf, "pointer_speed", json!(9)).is_err(), "a broken file is not replaced");
        for prop in ["/StickyKeys", "/SlowKeys", "/BounceKeys", "/MouseKeys"] {
            assert!(a11y_session_key(prop).is_some());
        }
        assert!(a11y_session_key("/Nope").is_none());
        fs::remove_dir_all(&dir).unwrap();

        let own = session::Facts { sessiond: true, ..Default::default() };
        in_session(own, || assert!(nfua_session() && !load_a11y_keyboard().until_sign_out));
        in_session(session::Facts { old_session: true, ..own }, || assert!(!nfua_session()));
        in_session(session::Facts::default(), || assert!(!nfua_session() && load_a11y_keyboard().until_sign_out));
    }

    #[test]
    fn middle_paste_syncs_gtk3_and_gtk4_settings_ini() {
        let dir = env::temp_dir().join(format!("nfua-settings-paste-gtk4-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("gtk-4.0")).unwrap();
        // Existing GTK4 file keeps its other keys
        fs::write(dir.join("gtk-4.0/settings.ini"), "[Settings]\ngtk-theme-name=Adwaita\n").unwrap();
        write_primary_paste_ini_files(&dir, false).unwrap();
        for sub in PRIMARY_PASTE_INI_DIRS {
            let t = fs::read_to_string(dir.join(sub).join("settings.ini")).unwrap();
            assert!(t.contains("gtk-enable-primary-paste=0"), "{sub}: {t}");
        }
        let g4 = fs::read_to_string(dir.join("gtk-4.0/settings.ini")).unwrap();
        assert!(g4.contains("gtk-theme-name=Adwaita"));
        write_primary_paste_ini_files(&dir, true).unwrap();
        for sub in PRIMARY_PASTE_INI_DIRS {
            let t = fs::read_to_string(dir.join(sub).join("settings.ini")).unwrap();
            assert!(t.contains("gtk-enable-primary-paste=1") && !t.contains("gtk-enable-primary-paste=0"));
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn middle_paste_lives_in_the_session_daemons_settings() {
        let dir = env::temp_dir().join(format!("nfua-settings-paste-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (conf, ini) = (dir.join("config.json"), dir.join("settings.ini"));
        assert!(!session_middle_paste(&conf, &ini), "middle-click paste off by default");
        fs::write(&ini, "[Settings]\ngtk-enable-primary-paste = 1\n").unwrap();
        assert!(session_middle_paste(&conf, &ini));
        fs::write(&conf, r#"{"animations": false, "xsettings_extra": {"Gtk/MenuImages": 1}}"#).unwrap();
        set_session_middle_paste(&conf, false).unwrap();
        assert!(!session_middle_paste(&conf, &ini), "XSETTINGS win over the file");
        let now = config::read(&conf);
        assert_eq!((&now["animations"], &now["xsettings_extra"]["Gtk/MenuImages"]), (&json!(false), &json!(1)));
        set_session_middle_paste(&conf, true).unwrap();
        assert!(session_middle_paste(&conf, &ini));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_mouse_speed_notch_roundtrip_and_xf_name() {
        assert_eq!(speed_to_notch(0.0), 6);
        assert_eq!(speed_to_notch(-1.0), 1);
        assert_eq!(speed_to_notch(1.0), 11);
        for n in 1..=11 {
            let s = notch_to_speed(n);
            assert_eq!(speed_to_notch(s), n, "notch {n} -> speed {s}");
        }
        assert_eq!(
            xf_pointer_name("Endgame Gear HS Dongle (USB)"),
            "Endgame_Gear_HS_Dongle_USB"
        );
    }

    #[test]
    fn test_pactl_json_parser_filters_monitors_and_computes_pct() {
        let info = r#"{"server_name":"PipeWire","default_sink_name":"sink1","default_source_name":"mic1"}"#;
        let sinks = r#"[
            {"name":"sink1","description":"USB Headphones","mute":false,"volume":{"front-left":{"value":32768},"front-right":{"value":65536}}}
        ]"#;
        let sources = r#"[
            {"name":"sink1.monitor","description":"Monitor of USB","monitor_source":"sink1","mute":false,"volume":{"front-left":{"value":65536}}},
            {"name":"mic1","description":"USB Microphone","mute":true,"volume":{"mono":{"value":49152}}}
        ]"#;
        let st = parse_pactl_state(info, sinks, sources).unwrap();
        assert_eq!(st.server, "PipeWire");
        assert_eq!(st.outputs.len(), 1);
        assert_eq!(st.outputs[0].volume, 100);
        assert!(st.outputs[0].is_default);
        assert_eq!(st.inputs.len(), 1);
        assert_eq!(st.inputs[0].name, "mic1");
        assert_eq!(st.inputs[0].volume, 75);
        assert!(st.inputs[0].mute);
    }

    #[test]
    fn test_gio_mime_parser_and_mitigations_cmdline() {
        let sample = "Default application for 'text/plain': nfua-notepad.desktop\n\
                      Registered applications:\n\
                      \tnfua-notepad.desktop\n\
                      \torg.xfce.mousepad.desktop\n";
        let (def, apps) = parse_gio_mime_output(sample);
        assert_eq!(def, "nfua-notepad.desktop");
        assert_eq!(apps, vec!["nfua-notepad.desktop", "org.xfce.mousepad.desktop"]);

        assert!(parse_mitigations_cmdline("quiet splash"));
        assert!(!parse_mitigations_cmdline("quiet mitigations=off splash"));
        assert!(parse_mitigations_cmdline("mitigations=off mitigations=auto"));
    }

    #[test]
    fn test_ini_update_preserves_siblings() {
        let tmp = env::temp_dir().join(format!("nfua-settings-ini-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let ini = tmp.join("settings.ini");
        fs::write(&ini, "[Settings]\ngtk-theme-name=Dark\n").unwrap();
        update_ini_key(&ini, "Settings", "gtk-enable-primary-paste", "0").unwrap();
        let t = fs::read_to_string(&ini).unwrap();
        assert!(t.contains("gtk-theme-name=Dark"));
        assert!(t.contains("gtk-enable-primary-paste=0"));
        update_ini_key(&ini, "Settings", "gtk-enable-primary-paste", "1").unwrap();
        let t2 = fs::read_to_string(&ini).unwrap();
        assert!(t2.contains("gtk-enable-primary-paste=1"));
        assert!(!t2.contains("gtk-enable-primary-paste=0"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_sandbox_gate_blocks_all_system_mutations() {
        let prev = env::var("NFUA_SETTINGS_DRY_RUN").ok();
        env::set_var("NFUA_SETTINGS_DRY_RUN", "1");

        assert!(set_mouse_left_handed(true).unwrap().starts_with("Dry-run:"));
        assert!(set_mouse_speed_notch(7, false).unwrap().starts_with("Dry-run:"));
        assert!(set_mouse_middle_paste(true).unwrap().starts_with("Dry-run:"));
        assert!(set_scroll_enabled(true).unwrap().starts_with("Dry-run:"));
        assert!(set_scroll_key("lines", "4").unwrap().starts_with("Dry-run:"));
        assert!(set_update_auto_enabled(true).unwrap().starts_with("Dry-run:"));
        assert!(set_update_auto_option("schedule", "weekly").unwrap().starts_with("Dry-run:"));
        assert!(run_update_check_now().unwrap().starts_with("Dry-run:"));
        assert!(set_brightness(&BrightnessState::default(), 70).unwrap().starts_with("Dry-run:"));
        assert!(set_gpu_power_limit(240).unwrap().starts_with("Dry-run:"));
        assert!(propagate_scale_env(2.0).unwrap().starts_with("Dry-run:"));
        assert!(set_sound_default(false, "sink1").unwrap().starts_with("Dry-run:"));
        assert!(set_sound_volume(false, "sink1", 50).unwrap().starts_with("Dry-run:"));
        assert!(set_sound_mute(false, "sink1", true).unwrap().starts_with("Dry-run:"));
        assert!(set_visual_effect_box("/general/box_move", true).unwrap().starts_with("Dry-run:"));
        assert!(set_a11y_key("/StickyKeys", true).unwrap().starts_with("Dry-run:"));
        assert!(set_battery_saver(true).unwrap().starts_with("Dry-run:"));
        assert!(set_charge_limit(80).unwrap().starts_with("Dry-run:"));
        assert!(set_cpu_power_unlock(true).unwrap().starts_with("Dry-run:"));
        assert!(set_fan_profile("performance").unwrap().starts_with("Dry-run:"));
        assert!(set_intel_psr_fix(true).unwrap().starts_with("Dry-run:"));
        assert!(set_laptop_extra("fn_lock", true).unwrap().starts_with("Dry-run:"));
        // Malformed values never reach the bus, dry run or not.
        assert!(set_fan_profile("x'; rm").is_err());
        assert!(set_laptop_extra("battery_care_limit", true).is_err());
        assert!(set_mitigations(true).unwrap().starts_with("Dry-run:"));
        assert!(set_autologin(true, "alice").unwrap().starts_with("Dry-run:"));
        assert!(set_ntp(true).unwrap().starts_with("Dry-run:"));
        assert!(set_local_rtc(true).unwrap().starts_with("Dry-run:"));
        assert!(set_default_app("nfua-notepad.desktop", &["text/plain"]).unwrap().starts_with("Dry-run:"));
        assert!(set_default_app("nfua-paint.desktop", &["image/png"]).is_err());
        assert!(set_touchpad_prop(TP_TAP, true).unwrap().starts_with("Dry-run:"));

        match prev {
            Some(v) => env::set_var("NFUA_SETTINGS_DRY_RUN", v),
            None => env::remove_var("NFUA_SETTINGS_DRY_RUN"),
        }
    }

    #[test]
    fn test_conditional_sysfs_battery_touchpad_bluetooth() {
        let tmp = env::temp_dir().join(format!("nfua-settings-sysfs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sys/class/power_supply/BAT0")).unwrap();
        fs::write(tmp.join("sys/class/power_supply/BAT0/type"), "Battery\n").unwrap();
        fs::write(tmp.join("sys/class/power_supply/BAT0/status"), "Discharging\n").unwrap();
        fs::write(tmp.join("sys/class/power_supply/BAT0/energy_now"), "40000000\n").unwrap();
        fs::write(tmp.join("sys/class/power_supply/BAT0/energy_full"), "50000000\n").unwrap();
        fs::write(tmp.join("sys/class/power_supply/BAT0/energy_full_design"), "55000000\n").unwrap();
        fs::write(tmp.join("sys/class/power_supply/BAT0/power_now"), "10000000\n").unwrap();
        fs::write(tmp.join("sys/class/power_supply/BAT0/cycle_count"), "42\n").unwrap();
        fs::write(tmp.join("sys/class/power_supply/BAT0/charge_control_end_threshold"), "80\n").unwrap();

        fs::create_dir_all(tmp.join("run/udev/data")).unwrap();
        fs::write(tmp.join("run/udev/data/c13:64"), "E:ID_INPUT_TOUCHPAD=1\n").unwrap();

        fs::create_dir_all(tmp.join("sys/class/bluetooth/hci0")).unwrap();
        fs::create_dir_all(tmp.join("sys/class/rfkill/rfkill0")).unwrap();
        fs::write(tmp.join("sys/class/rfkill/rfkill0/type"), "bluetooth\n").unwrap();
        fs::write(tmp.join("sys/class/rfkill/rfkill0/hard"), "0\n").unwrap();
        fs::write(tmp.join("sys/class/rfkill/rfkill0/soft"), "0\n").unwrap();

        let prev = env::var("NFUA_SETTINGS_ROOT").ok();
        env::set_var("NFUA_SETTINGS_ROOT", &tmp);

        assert!(has_battery());
        let bs = load_battery_state();
        assert!(bs.present);
        assert_eq!(bs.level, 80);
        assert!(bs.health_text.contains("91%"));
        assert_eq!(bs.charge_limit_current, Some(80));
        assert!(has_touchpad());
        assert!(has_bluetooth());
        let bt = load_bluetooth_state();
        assert_eq!(bt.adapters.len(), 1);
        assert_eq!(bt.adapters[0].hci, "hci0");
        assert_eq!(bt.adapters[0].blocked, None);

        match prev {
            Some(v) => env::set_var("NFUA_SETTINGS_ROOT", v),
            None => env::remove_var("NFUA_SETTINGS_ROOT"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_notif_sender_state_transitions_and_dry_run() {
        let mut st = NotifSendersState {
            senders: vec!["AlphaApp".into(), "BetaMail".into()],
            quiet_apps: Vec::new(),
            muted_apps: Vec::new(),
        };
        assert_eq!(
            notif_sender_mode("AlphaApp", &st.quiet_apps, &st.muted_apps),
            NotifSenderMode::On
        );

        // On -> Quiet
        set_notif_sender_mode(
            "AlphaApp",
            NotifSenderMode::Quiet,
            &mut st.quiet_apps,
            &mut st.muted_apps,
        );
        assert_eq!(
            notif_sender_mode("AlphaApp", &st.quiet_apps, &st.muted_apps),
            NotifSenderMode::Quiet
        );
        assert_eq!(st.quiet_apps, vec!["AlphaApp".to_string()]);
        assert!(st.muted_apps.is_empty());

        // Quiet -> Off
        set_notif_sender_mode(
            "AlphaApp",
            NotifSenderMode::Off,
            &mut st.quiet_apps,
            &mut st.muted_apps,
        );
        assert_eq!(
            notif_sender_mode("AlphaApp", &st.quiet_apps, &st.muted_apps),
            NotifSenderMode::Off
        );
        assert!(st.quiet_apps.is_empty());
        assert_eq!(st.muted_apps, vec!["AlphaApp".to_string()]);

        // Off -> On
        set_notif_sender_mode(
            "AlphaApp",
            NotifSenderMode::On,
            &mut st.quiet_apps,
            &mut st.muted_apps,
        );
        assert_eq!(
            notif_sender_mode("AlphaApp", &st.quiet_apps, &st.muted_apps),
            NotifSenderMode::On
        );
        assert!(st.quiet_apps.is_empty());
        assert!(st.muted_apps.is_empty());

        // Dry-run respects sandbox gate and emits nfua-actioncenter --set command
        let prev = env::var("NFUA_SETTINGS_DRY_RUN").ok();
        env::set_var("NFUA_SETTINGS_DRY_RUN", "1");
        let msg = apply_notif_sender_mode("BetaMail", NotifSenderMode::Quiet, &mut st).unwrap();
        assert!(msg.starts_with("Dry-run:"));
        assert!(msg.contains("nfua-actioncenter --set"));
        assert!(msg.contains("quiet_apps=[\"BetaMail\"]"));
        assert!(msg.contains("muted_apps=[]"));
        match prev {
            Some(v) => env::set_var("NFUA_SETTINGS_DRY_RUN", v),
            None => env::remove_var("NFUA_SETTINGS_DRY_RUN"),
        }
    }

    #[test]
    fn evdev_layout_section_parses_sorted_and_filtered() {
        let src = "! model\n  pc105   Generic 105-key PC\n\n! layout\n  us   English (US)\n  ua   Ukrainian\n  de   German\n  ru   Ru\n  by   Belarusian\n  xx   Some Russian-based layout\n  custom   A user-defined custom Layout\n  bad(x)   Junk\n  us   English (US) again\n\n! variant\n  nodeadkeys   de: German (no dead keys)\n";
        let cat = parse_evdev_layouts(src);
        let codes: Vec<&str> = cat.iter().map(|l| l.code.as_str()).collect();
        assert_eq!(codes, ["by", "us", "de", "ua"], "sorted by name, variants and models ignored");
        assert!(!codes.contains(&"ru") && !codes.contains(&"custom") && !codes.contains(&"xx"));
        assert_eq!(cat[1].name, "English (US)", "first entry of a repeated code wins");
        assert!(parse_evdev_layouts("! model\n  pc105 Generic\n").is_empty());
    }

    #[test]
    fn missing_evdev_lst_falls_back_to_a_clean_international_list() {
        let fb = xkb_catalog_from(None);
        assert!(fb.len() >= 30, "{} layouts", fb.len());
        assert_eq!(xkb_catalog_from(Some("garbage")), fb, "an unreadable file also falls back");
        for l in &fb {
            assert!(!excluded_layout(&l.code, &l.name), "{l:?}");
            assert!(xkb_token(&l.code) && l.code.len() <= 5, "{l:?}");
        }
        for want in ["us", "ua", "de", "es", "fr", "pl", "cz", "it", "pt", "gb", "nl", "se", "no", "fi", "tr", "jp", "kr", "il", "gr", "ro", "hu", "sk", "bg", "lt", "lv", "ee", "ca", "ch"] {
            assert!(fb.iter().any(|l| l.code == want), "{want} missing");
        }
        // The real system list, when present, never offers the excluded layouts either.
        assert!(xkb_layout_catalog().iter().all(|l| !excluded_layout(&l.code, &l.name)));
    }

    #[test]
    fn add_picker_search_finds_layouts_by_name_or_code() {
        let opts: Vec<(String, String)> =
            fallback_xkb_layouts().into_iter().map(|l| (l.code.clone(), format!("{} ({})", l.name, l.code))).collect();
        let hit = |q: &str| crate::dropdown::filter(&opts, q).into_iter().map(|i| opts[i].0.as_str()).collect::<Vec<_>>();
        for (q, code) in [("sp", "es"), ("es", "es"), ("ger", "de"), ("de", "de"), ("pol", "pl"), ("pl", "pl"), ("UKR", "ua")] {
            assert!(hit(q).contains(&code), "{q} should find {code}: {:?}", hit(q));
        }
        let active = vec![("us".to_string(), String::new()), ("ua".to_string(), String::new())];
        let add = add_layout_options(&active);
        assert!(!add.iter().any(|(c, _)| c == "us" || c == "ua"), "active layouts are not offered again");
        assert!(add.iter().all(|(c, l)| !excluded_layout(c, l)));
    }

    #[test]
    fn layout_rows_are_numbered_and_keep_their_variants() {
        let pairs = active_layout_pairs("us,de,ua", ",nodeadkeys");
        assert_eq!(pairs, [("us".into(), "".into()), ("de".into(), "nodeadkeys".into()), ("ua".into(), "".into())]);
        assert_eq!(layout_row_label(0, &pairs[0]), "1. English (US) [us]");
        assert_eq!(layout_row_label(1, &pairs[1]), "2. German (nodeadkeys) [de]");
        assert_eq!(layout_row_label(2, &pairs[2]), "3. Ukrainian [ua]");
        assert_eq!(xkb_layout_name("hr", ""), "Croatian", "names beyond the old table come from the catalog");
        assert!(active_layout_pairs("", "").is_empty());
    }

    #[test]
    fn layout_edits_add_remove_reorder_within_one_to_four() {
        let p = |v: &[(&str, &str)]| v.iter().map(|(l, x)| (l.to_string(), x.to_string())).collect::<Vec<LayoutPair>>();
        let cur = p(&[("us", ""), ("de", "nodeadkeys"), ("ua", "")]);
        assert_eq!(edit_layout_pairs(&cur, &LayoutEdit::Up(1)).unwrap(), p(&[("de", "nodeadkeys"), ("us", ""), ("ua", "")]), "variant moves along");
        assert_eq!(edit_layout_pairs(&cur, &LayoutEdit::Down(1)).unwrap(), p(&[("us", ""), ("ua", ""), ("de", "nodeadkeys")]));
        assert!(edit_layout_pairs(&cur, &LayoutEdit::Up(0)).is_err());
        assert!(edit_layout_pairs(&cur, &LayoutEdit::Down(2)).is_err());
        assert_eq!(edit_layout_pairs(&cur, &LayoutEdit::Remove(0)).unwrap(), p(&[("de", "nodeadkeys"), ("ua", "")]));
        assert!(edit_layout_pairs(&cur, &LayoutEdit::Remove(9)).is_err());
        assert!(edit_layout_pairs(&p(&[("ua", "")]), &LayoutEdit::Remove(0)).is_err(), "never zero layouts");
        let four = edit_layout_pairs(&cur, &LayoutEdit::Add("pl".into())).unwrap();
        assert_eq!(four.last().unwrap(), &("pl".to_string(), String::new()));
        assert!(edit_layout_pairs(&four, &LayoutEdit::Add("es".into())).is_err(), "X11 keeps four groups");
        assert!(edit_layout_pairs(&cur, &LayoutEdit::Add("de".into())).is_err(), "no duplicates");
        assert!(edit_layout_pairs(&cur, &LayoutEdit::Add("us,ua".into())).is_err());
        assert!(edit_layout_pairs(&cur, &LayoutEdit::Add("-x".into())).is_err());
        assert!(edit_layout_pairs(&cur, &LayoutEdit::Add("ru".into())).is_err(), "zero Russian XKB");
        assert!(set_xkb_layouts("us,ru").is_err(), "zero Russian XKB");
        assert!(set_xkb_layout_pairs(&p(&[("us", ""), ("ru", "")])).is_err());
        assert_eq!(parse_layout_edit("up:2"), Some(LayoutEdit::Up(2)));
        assert_eq!(parse_layout_edit("rm:0"), Some(LayoutEdit::Remove(0)));
        assert_eq!(parse_layout_edit("add:fr"), Some(LayoutEdit::Add("fr".into())));
        assert_eq!(parse_layout_edit("up:x"), None);
        assert_eq!(parse_layout_edit("zap:1"), None);
        assert!(set_xkb_layout_pairs(&[]).is_err());
        assert!(set_xkb_layout_pairs(&p(&[("us", ""), ("ua", ""), ("de", ""), ("pl", ""), ("fr", "")])).is_err());
    }

    #[test]
    fn keyboard_json_becomes_setxkbmap_arguments() {
        let doc = |v: Value| v.as_object().unwrap().clone();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let release = doc(json!({"layouts": ["us", "ua"], "variants": ["", ""], "switch": "ctrl_shift_release", "options": ["compose:menu"], "model": ""}));
        assert_eq!(
            keyboard_setxkbmap_args(&release, "grp:alt_shift_toggle,caps:menu").unwrap(),
            s(&["-layout", "us,ua", "-variant", ",", "-option", "", "-option", "compose:menu"]),
            "release switch: no grp: option, the file's options replace the live ones"
        );
        let grp = doc(json!({"layouts": ["us", "de"], "variants": ["", "nodeadkeys"], "switch": "grp:win_space_toggle", "model": "pc105"}));
        assert_eq!(
            keyboard_setxkbmap_args(&grp, "caps:menu,grp:alt_shift_toggle").unwrap(),
            s(&["-model", "pc105", "-layout", "us,de", "-variant", ",nodeadkeys", "-option", "", "-option", "caps:menu,grp:win_space_toggle"]),
            "no options in the file: the live ones stay, the grp: one is replaced"
        );
        let none = doc(json!({"layouts": ["us"], "switch": "", "options": []}));
        assert_eq!(keyboard_setxkbmap_args(&none, "caps:menu").unwrap(), s(&["-layout", "us", "-variant", "", "-option", ""]));
        assert_eq!(keyboard_setxkbmap_args(&doc(json!({"layouts": []})), ""), None, "no layouts: XKB untouched");
        let junk = doc(json!({"layouts": ["us", "-display", "ua"], "switch": "grp:x;y", "options": ["a b"]}));
        assert_eq!(keyboard_setxkbmap_args(&junk, "").unwrap(), s(&["-layout", "us,ua", "-variant", ",", "-option", ""]));
        for (lays, _) in KEYBOARD_LAYOUT_CHOICES {
            assert!(lays.split(',').all(|l| l.len() == 2 && xkb_token(l)), "{lays}");
        }
    }

    #[test]
    fn scale_env_pairs_avoids_gtk_and_qt_fractional_double_scaling() {
        assert_eq!(
            scale_env_pairs(1.5),
            vec![
                "WINIT_X11_SCALE_FACTOR=1.5",
                "QT_SCREEN_SCALE_FACTORS=1.5;1.5;1.5;1.5;1.5;1.5;1.5;1.5",
                "GDK_SCALE=1",
                "GDK_DPI_SCALE=1.5",
            ]
        );
        assert_eq!(
            scale_env_pairs(1.75),
            vec![
                "WINIT_X11_SCALE_FACTOR=1.75",
                "QT_SCREEN_SCALE_FACTORS=1.75;1.75;1.75;1.75;1.75;1.75;1.75;1.75",
                "GDK_SCALE=1",
                "GDK_DPI_SCALE=1.75",
            ]
        );
        assert_eq!(
            scale_env_pairs(2.0),
            vec![
                "WINIT_X11_SCALE_FACTOR=2",
                "QT_SCREEN_SCALE_FACTORS=2;2;2;2;2;2;2;2",
                "GDK_SCALE=2",
                "GDK_DPI_SCALE=1",
            ]
        );
        assert!(scale_env_pairs(1.25).iter().all(|p| !p.starts_with("QT_SCALE_FACTOR=")));
    }

    #[test]
    fn touchpad_session_keys_udev_detection_and_lg_charge_priority() {
        assert_eq!(touchpad_session_key(TP_ENABLED), Some("touchpad_enabled"));
        assert_eq!(touchpad_session_key(TP_TAP), Some("touchpad_tap_to_click"));
        assert_eq!(touchpad_session_key(TP_NATURAL), Some("touchpad_natural_scroll"));
        assert_eq!(touchpad_session_key(TP_DWT), Some("touchpad_disable_while_typing"));
        assert_eq!(touchpad_session_key("Other"), None);

        let r = FakeSys::new("tp-udev");
        r.put("sys/class/input/event7/dev", "13:71\n");
        r.put("run/udev/data/c13:71", "E:ID_INPUT=1\nE:ID_INPUT_TOUCHPAD=1\n");
        r.put("sys/class/input/event8/dev", "13:72\n");
        r.put("run/udev/data/c13:72", "E:ID_INPUT=1\nE:ID_INPUT_MOUSE=1\n");

        let tp = XinputPointer {
            id: "10".into(),
            name: "SynPS/2".into(),
            props: HashMap::from([("Device Node".into(), "\"/dev/input/event7\"".into())]),
            floating: false,
        };
        let mouse_with_tap_prop = XinputPointer {
            id: "11".into(),
            name: "Gaming Mouse".into(),
            props: HashMap::from([
                ("Device Node".into(), "\"/dev/input/event8\"".into()),
                (TP_TAP.into(), "0".into()),
            ]),
            floating: false,
        };
        assert!(is_touchpad_pointer_at(&r.0, &tp));
        assert!(!is_touchpad_pointer_at(&r.0, &mouse_with_tap_prop));

        // LG Gram exposes both lg-laptop/battery_care_limit and generic charge_control_end_threshold:
        // lg-laptop MUST win so only [100, 80] are offered.
        r.put("sys/class/power_supply/BAT0/type", "Battery\n");
        r.put("sys/class/power_supply/BAT0/charge_control_end_threshold", "80\n");
        r.put("sys/devices/platform/lg-laptop/battery_care_limit", "80\n");
        let lg = lt_charge(&r.0);
        assert_eq!(lg.kind, "lg-laptop");
        assert_eq!(lg.choices, vec![100, 80]);
    }

    /// A fake home + runtime dir + /proc for the wheel helper.
    struct WheelTree(FakeSys);
    impl WheelTree {
        fn new(tag: &str) -> Self {
            Self(FakeSys::new(&format!("wheel-{tag}")))
        }
        fn p(&self, rel: &str) -> PathBuf {
            self.0 .0.join(rel)
        }
        fn env(&self, display: &str, factor: bool) -> WheelHelperEnv {
            WheelHelperEnv {
                runtime_dir: Some(self.p("run")),
                display: display.into(),
                config_file: self.p("home/.config/nfua/scroll/config.json"),
                bin_paths: vec![
                    self.p("usr/bin/nfua-scroll-watch"),
                    self.p("home/.local/bin/nfua-scroll-watch"),
                    self.p("home/.local/libexec/nfua/nfua-scroll-watch"),
                    self.p("usr/lib/nfua/nfua-scroll/nfua-scroll-watch"),
                ],
                proc_dir: self.p("proc"),
                driver_has_factor: factor,
            }
        }
        /// A running helper: its status file plus a live `/proc/<pid>/comm`.
        fn running(&self, display_num: &str, pid: u32, driver: &str) {
            self.0.put(
                &format!("run/nfua-scroll_{display_num}.status.json"),
                &format!(r#"{{"pid": {pid}, "worker_pid": {}, "display": ":{display_num}", "driver": "{driver}", "enabled": true, "lines": 3}}"#, pid + 1),
            );
            self.0.put(&format!("proc/{pid}/comm"), "nfua-scroll-wat\n");
        }
    }

    fn no_legacy() -> Option<(i32, String, String)> {
        panic!("the old nfua-scroll tool must not run while nfua-scroll-watch is found")
    }

    #[test]
    fn wheel_helper_running_from_its_status_file_is_active() {
        let t = WheelTree::new("running");
        t.running("0", 4242, "patched");
        t.0.put("home/.config/nfua/scroll/config.json", r#"{"lines": 5, "rules": ["mpv=leave"]}"#);
        let w = detect_wheel_helper(&t.env(":0", false), no_legacy);
        assert!(w.installed && w.running && w.patched && w.enabled, "{w:?}");
        assert!(w.available() && w.active());
        assert_eq!(w.lines, 5, "lines come from the settings file the helper reloads");
        assert_eq!(w.status, "Helper running · 5 lines/notch · driver patched");
        // Another display string format still finds the helper of this session.
        let w = detect_wheel_helper(&t.env("localhost:0.0", false), no_legacy);
        assert!(w.active(), "{w:?}");
        let w = detect_wheel_helper(&t.env(":7", false), no_legacy);
        assert!(w.active(), "any live status file counts: {w:?}");
    }

    #[test]
    fn wheel_helper_found_at_every_install_path() {
        let rels = [
            "usr/bin/nfua-scroll-watch",
            "home/.local/bin/nfua-scroll-watch",
            "home/.local/libexec/nfua/nfua-scroll-watch",
            "usr/lib/nfua/nfua-scroll/nfua-scroll-watch",
        ];
        for rel in rels {
            let t = WheelTree::new(&format!("bin-{}", rel.replace('/', "_")));
            t.0.put(rel, "\x7fELF");
            let w = detect_wheel_helper(&t.env(":0", true), no_legacy);
            assert!(w.installed && !w.running && w.available() && !w.active(), "{rel}: {w:?}");
            assert_eq!(w.status, "Helper stopped (values saved for next start)", "{rel}");
            assert!(!w.status.contains("not installed"), "{rel}");
        }
        // The usual layout: ~/.local/bin/nfua-scroll-watch -> ../libexec/nfua/nfua-scroll-watch.
        let t = WheelTree::new("symlink");
        t.0.put("home/.local/libexec/nfua/nfua-scroll-watch", "\x7fELF");
        fs::create_dir_all(t.p("home/.local/bin")).unwrap();
        std::os::unix::fs::symlink(
            t.p("home/.local/libexec/nfua/nfua-scroll-watch"),
            t.p("home/.local/bin/nfua-scroll-watch"),
        )
        .unwrap();
        fs::remove_file(t.p("home/.local/libexec/nfua/nfua-scroll-watch")).unwrap();
        let w = detect_wheel_helper(&t.env(":0", true), || None);
        assert!(!w.installed, "a dangling symlink is not an install: {w:?}");
        t.0.put("home/.local/libexec/nfua/nfua-scroll-watch", "\x7fELF");
        let w = detect_wheel_helper(&t.env(":0", true), no_legacy);
        assert!(w.installed && w.available(), "{w:?}");
    }

    #[test]
    fn wheel_helper_absent_gives_the_honest_warning() {
        let t = WheelTree::new("absent");
        let w = detect_wheel_helper(&t.env(":0", true), || None);
        assert!(!w.installed && !w.running && !w.available() && !w.active(), "{w:?}");
        assert_eq!(w.status, "Wheel helper (nfua-scroll-watch) is not installed");
        assert_ne!(
            crate::l10n::tr_scroll_status("uk", &w.status),
            w.status,
            "the warning has a Ukrainian translation"
        );
        // A stale status file (helper gone, or the pid now belongs to another program) is ignored.
        t.0.put("run/nfua-scroll_0.status.json", r#"{"pid": 999, "driver": "patched"}"#);
        let w = detect_wheel_helper(&t.env(":0", false), || None);
        assert!(!w.installed && !w.running, "{w:?}");
        t.0.put("proc/999/comm", "bash\n");
        let w = detect_wheel_helper(&t.env(":0", false), || None);
        assert!(!w.installed && !w.running, "{w:?}");
        // No runtime dir at all.
        let mut env = t.env(":0", false);
        env.runtime_dir = None;
        assert!(!detect_wheel_helper(&env, || None).installed);
    }

    #[test]
    fn wheel_helper_warns_when_disabled_or_driver_unpatched() {
        let t = WheelTree::new("states");
        t.running("0", 77, "without the property");
        let w = detect_wheel_helper(&t.env(":0", false), no_legacy);
        assert!(w.running && !w.patched && !w.available() && !w.active(), "{w:?}");
        assert_eq!(w.status, "X input driver has no wheel-factor property");
        // xinput shows the factor property: the driver is patched after all.
        assert!(detect_wheel_helper(&t.env(":0", true), no_legacy).active());

        t.running("0", 77, "patched");
        t.0.put("home/.config/nfua/scroll/config.json", r#"{"enabled": false, "lines": 3}"#);
        let w = detect_wheel_helper(&t.env(":0", false), no_legacy);
        assert!(w.available() && !w.active() && !w.enabled, "{w:?}");
        assert_eq!(w.status, "Wheel scaling is off (1 step per notch)");
    }

    #[test]
    fn wheel_helper_falls_back_to_the_old_command_line_tool() {
        let t = WheelTree::new("legacy");
        let out = r#"{"settings": {"enabled": true, "lines": 4, "modifier_once": false}, "system": {"driver_file": "patched"}, "running": true}"#;
        let w = detect_wheel_helper(&t.env(":0", false), || Some((0, out.into(), String::new())));
        assert!(w.installed && w.active() && !w.modifier_once, "{w:?}");
        assert_eq!(w.status, "Helper running · 4 lines/notch · driver patched");
        let w = detect_wheel_helper(&t.env(":0", false), || Some((2, String::new(), "no display\n".into())));
        assert!(!w.available());
        assert_eq!(w.status, "no display");
    }

    #[test]
    fn wheel_settings_are_saved_where_the_helper_reloads_them() {
        let t = WheelTree::new("save");
        let cfg = t.p("home/.config/nfua/scroll/config.json");
        t.0.put("home/.config/nfua/scroll/config.json", r#"{"rules": ["mpv=leave"]}"#);
        save_wheel_setting(&cfg, "lines", "7").unwrap();
        save_wheel_setting(&cfg, "enabled", "false").unwrap();
        save_wheel_setting(&cfg, "modifier_once", "true").unwrap();
        let m = config::read(&cfg);
        assert_eq!(m.get("lines"), Some(&json!(7)));
        assert_eq!(m.get("enabled"), Some(&json!(false)));
        assert_eq!(m.get("modifier_once"), Some(&json!(true)));
        assert_eq!(m.get("rules"), Some(&json!(["mpv=leave"])), "per-program rules stay");
        for (k, v) in [("lines", "0"), ("lines", "21"), ("lines", "x"), ("enabled", "maybe"), ("factor", "3")] {
            assert!(save_wheel_setting(&cfg, k, v).is_err(), "{k}={v} refused");
        }
        assert_eq!(config::read(&cfg).get("lines"), Some(&json!(7)));
        let w = detect_wheel_helper(&t.env(":0", true), || None);
        assert_eq!((w.lines, w.enabled, w.modifier_once), (7, false, true));
    }
}
