//! Live system readers and sandbox-gated writers for NFUA Settings.
//!
//! Every mutating command (`xinput`, `xfconf-query -s`, `pactl set-*`, `timedatectl set-*`,
//! `xdg-mime default`, `nfua-install --updates`, `nfua-sysprop --set-mitigations`,
//! `nfua-accounts --autologin`, `brightness-toggle`, `nfua-osd brightness`, `powerprofilesctl`,
//! `nfua-scroll --set/--enable/--disable`, `dbus-update-activation-environment`, `gdbus`)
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
    pub compositor_on: bool,
    /// The shell's own window manager runs: the two switches do not exist there.
    pub own_wm: bool,
}

impl Default for VisualEffectsState {
    fn default() -> Self {
        Self {
            show_drag: true,
            show_resize: true,
            compositor_on: false,
            own_wm: false,
        }
    }
}

pub fn load_visual_effects() -> VisualEffectsState {
    load_visual_effects_for(&wm_info())
}

fn load_visual_effects_for(wm: &WmInfo) -> VisualEffectsState {
    if wm.is_own() {
        return VisualEffectsState { compositor_on: wm.composited, own_wm: true, ..Default::default() };
    }
    VisualEffectsState {
        show_drag: !xfconf_get_bool("xfwm4", "/general/box_move", false),
        show_resize: !xfconf_get_bool("xfwm4", "/general/box_resize", false),
        compositor_on: if xfconf_in_use() {
            xfconf_get_bool("xfwm4", "/general/use_compositing", false)
        } else {
            wm.composited
        },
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

    // nfua-scroll live status
    if let Some((rc, out, err)) = run_capture("nfua-scroll", &["--status"]) {
        if rc == 0 {
            if let Ok(val) = serde_json::from_str::<Value>(&out) {
                if let Some(s) = val.get("settings") {
                    st.scroll_enabled = s.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    st.scroll_lines = s.get("lines").and_then(Value::as_i64).unwrap_or(3).clamp(1, 20);
                    st.scroll_modifier_once = s
                        .get("modifier_once")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                }
                let driver = val
                    .get("system")
                    .and_then(|x| x.get("driver_file"))
                    .and_then(Value::as_str)
                    .or_else(|| val.get("driver").and_then(Value::as_str))
                    .unwrap_or("");
                let running = val.get("running").and_then(Value::as_bool).unwrap_or(false);
                st.scroll_available = driver == "patched";
                st.scroll_status = if !st.scroll_available {
                    "X input driver has no wheel-factor property".into()
                } else if !st.scroll_enabled {
                    "Wheel scaling is off (1 step per notch)".into()
                } else if running {
                    format!("Helper running · {} lines/notch · driver patched", st.scroll_lines)
                } else {
                    "Helper stopped (values saved for next start)".into()
                };
            }
        } else {
            st.scroll_status = last_line(&err, &out, rc);
        }
    } else {
        st.scroll_status = "nfua-scroll is not installed".into();
    }

    st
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
    published.or_else(own_file).unwrap_or(true)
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

pub fn set_scroll_enabled(on: bool) -> Result<String, String> {
    let arg = if on { "--enable" } else { "--disable" };
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run nfua-scroll {arg}"));
    }
    let Some((rc, out, err)) = run_capture("nfua-scroll", &[arg]) else {
        return Err("nfua-scroll is not installed".into());
    };
    if rc != 0 {
        return Err(format!("nfua-scroll failed: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Wheel scaling {}.", if on { "enabled" } else { "disabled" }))
}

pub fn set_scroll_key(key: &str, val: &str) -> Result<String, String> {
    let pair = format!("{key}={val}");
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would run nfua-scroll --set {pair}"));
    }
    let Some((rc, out, err)) = run_capture("nfua-scroll", &["--set", &pair]) else {
        return Err("nfua-scroll is not installed".into());
    };
    if rc != 0 {
        return Err(format!("nfua-scroll failed: {}", last_line(&err, &out, rc)));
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
    if !sys_root("/proc/driver/nvidia/version").is_file() {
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

/// Propagate `WINIT_X11_SCALE_FACTOR` (and `QT_SCALE_FACTOR` / `GDK_SCALE`) to D-Bus / systemd
/// activation environment when `display.scale` is saved. Strictly no-op when sandboxed!
pub fn propagate_scale_env(scale: f64) -> Result<String, String> {
    let scale_s = if (scale - scale.round()).abs() < 1e-6 {
        format!("{}", scale.round() as i64)
    } else {
        format!("{scale}")
    };
    let gdk_scale = (scale.round() as i64).max(1);
    let pair_winit = format!("WINIT_X11_SCALE_FACTOR={scale_s}");
    let pair_qt = format!("QT_SCALE_FACTOR={scale_s}");
    let pair_gdk = format!("GDK_SCALE={gdk_scale}");
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run dbus-update-activation-environment --systemd {pair_winit}"
        ));
    }
    backends::run_detached_owned(
        "dbus-update-activation-environment".into(),
        vec!["--systemd".into(), pair_winit, pair_qt, pair_gdk],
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

    let mut charge_limit_current = None;
    let mut charge_limit_choices = Vec::new();
    for d in &bats {
        if let Some(lim) = read_sys_i64(d, "charge_control_end_threshold") {
            charge_limit_current = Some(lim);
            charge_limit_choices = vec![60, 70, 80, 90, 100];
            break;
        }
    }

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

    // XKB layouts via setxkbmap -query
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

    st
}

pub fn set_region_format(key: &str, value: &str) -> Result<String, String> {
    let reg_path = paths::shell_file("region.json");
    let mut changes = Map::new();
    changes.insert(key.to_string(), json!(value));
    config::merge_write(&reg_path, &changes, &[], true).map_err(|e| e.to_string())?;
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
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: saved display_language={locale} and would run localectl set-locale LANG={locale}"
        ));
    }
    let pair = format!("LANG={locale}");
    if let Some((rc, out, err)) = run_capture("localectl", &["set-locale", &pair]) {
        if rc != 0 {
            return Ok(format!(
                "Saved shell display language ({locale}); localectl note: {}",
                last_line(&err, &out, rc)
            ));
        }
    }
    Ok(format!("Display language set to {locale} (takes full effect at next sign-in)."))
}

pub fn set_xkb_layouts(layouts: &str) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would run setxkbmap -layout {layouts} and persist to xfconf keyboard-layout"
        ));
    }
    let Some((rc, out, err)) = run_capture("setxkbmap", &["-layout", layouts]) else {
        return Err("setxkbmap is not installed".into());
    };
    if rc != 0 {
        return Err(format!("setxkbmap failed: {}", last_line(&err, &out, rc)));
    }
    let _ = xfconf_query(
        &["-c", "keyboard-layout", "-p", "/Default/XkbLayout", "-n", "-t", "string", "-s", layouts],
    );
    Ok(format!("Keyboard layouts set to {layouts}."))
}

pub fn set_xkb_switch_option(opt: &str) -> Result<String, String> {
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would configure XKB layout switching option ({opt})"
        ));
    }
    if opt == "ctrl_shift_release" {
        // Clear any grp:* toggle so ctrl-shift-layout daemon handles Ctrl+Shift on release cleanly
        let _ = run_capture("setxkbmap", &["-option"]);
        let _ = run_capture("setxkbmap", &["-option", "compose:menu"]);
        return Ok("Layout switching set to Ctrl+Shift on release (ctrl-shift-layout).".into());
    }
    let _ = run_capture("setxkbmap", &["-option"]);
    let combined = format!("compose:menu,{opt}");
    let Some((rc, out, err)) = run_capture("setxkbmap", &["-option", &combined]) else {
        return Err("setxkbmap is not installed".into());
    };
    if rc != 0 {
        return Err(format!("setxkbmap failed: {}", last_line(&err, &out, rc)));
    }
    Ok(format!("Keyboard layout switch set to {opt}."))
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
    let Some(tp) = devs.iter().find(|d| d.props.contains_key(TP_TAP)) else {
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
        .filter(|d| d.props.contains_key(TP_TAP))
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
    if prop == TP_ENABLED {
        keep_in_session("touchpad_enabled", on_off(on))?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn own_window_manager_reports_visual_effects_without_xfconf() {
        let wm = WmInfo { name: "nfua-wm".into(), composited: true };
        let v = load_visual_effects_for(&wm);
        assert!(v.own_wm && v.compositor_on && v.show_drag && v.show_resize);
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
            assert!(load_visual_effects_for(&foreign_wm).compositor_on);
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
        assert!(session_middle_paste(&conf, &ini), "the toolkit's default");
        fs::write(&ini, "[Settings]\ngtk-enable-primary-paste = 0\n").unwrap();
        assert!(!session_middle_paste(&conf, &ini));
        fs::write(&conf, r#"{"animations": false, "xsettings_extra": {"Gtk/MenuImages": 1}}"#).unwrap();
        set_session_middle_paste(&conf, true).unwrap();
        assert!(session_middle_paste(&conf, &ini), "XSETTINGS win over the file");
        let now = config::read(&conf);
        assert_eq!((&now["animations"], &now["xsettings_extra"]["Gtk/MenuImages"]), (&json!(false), &json!(1)));
        set_session_middle_paste(&conf, false).unwrap();
        assert!(!session_middle_paste(&conf, &ini));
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
}
