//! Storage: the hotkey list of the own session ([`session_keys`]) or xfconf I/O: native `zbus` client to `org.xfce.Xfconf` with `xfconf-query` fallback,
//! `~/.config/nfua/keybinder/` files (`remaps.json`, `xkb/symbols/nfua-keybinder`, `backups/`),
//! and per-user autostart entry. 1:1 port of `nfua_keybinder/store.py`.

use crate::model::APP;
use crate::{names, session_keys};
use nfua_common_rs::paths;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zbus::zvariant::OwnedValue;

pub const CHANNEL: &str = "xfce4-keyboard-shortcuts";
pub const GROUP_ROOTS: [&str; 2] = ["/commands/custom", "/xfwm4/custom"];
pub const AUTOSTART_NAME: &str = "nfua-keybinder-remaps.desktop";

pub fn folder() -> PathBuf {
    paths::config_dir("keybinder")
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua/keybinder"))
}

pub fn subfolder(name: &str) -> PathBuf {
    folder().join(name)
}

fn local_tm() -> (i32, u32, u32, u32, u32, u32, u32) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as libc::time_t;
    let ms = now.subsec_millis();
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    (
        tm.tm_year + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
        ms,
    )
}

pub fn now_stamp() -> String {
    let (y, mo, d, h, mi, s, ms) = local_tm();
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{ms:03}")
}

pub fn now_iso() -> String {
    let (y, mo, d, h, mi, s, _) = local_tm();
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}")
}

pub fn prop_type(path: &str) -> &'static str {
    if path.ends_with("/override") || path.ends_with("/startup-notify") {
        "bool"
    } else {
        "string"
    }
}

fn owned_value_to_string(v: &OwnedValue) -> Option<String> {
    if let Ok(s) = <&str>::try_from(v) {
        return Some(s.to_string());
    }
    if let Ok(b) = bool::try_from(v) {
        return Some(if b { "true" } else { "false" }.to_string());
    }
    if let Ok(i) = i32::try_from(v) {
        return Some(i.to_string());
    }
    if let Ok(u) = u32::try_from(v) {
        return Some(u.to_string());
    }
    if let Ok(i) = i64::try_from(v) {
        return Some(i.to_string());
    }
    if let Ok(f) = f64::try_from(v) {
        return Some(f.to_string());
    }
    None
}

/// A session bus connection whose method calls give up after 5 s (a hung settings service must
/// not freeze the window).
fn session_bus() -> Option<zbus::blocking::Connection> {
    zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()
}

/// Native D-Bus `org.xfce.Xfconf.GetAllProperties` via `zbus::blocking`.
pub fn zbus_xf_all(channel: &str) -> Option<BTreeMap<String, String>> {
    if env::var("DBUS_SESSION_BUS_ADDRESS")
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        return None;
    }
    let conn = session_bus()?;
    let reply = conn
        .call_method(
            Some("org.xfce.Xfconf"),
            "/org/xfce/Xfconf",
            Some("org.xfce.Xfconf"),
            "GetAllProperties",
            &(channel, ""),
        )
        .ok()?;
    let map: BTreeMap<String, OwnedValue> = reply.body().deserialize().ok()?;
    let mut out = BTreeMap::new();
    for (k, v) in map {
        if let Some(s) = owned_value_to_string(&v) {
            out.insert(k, s);
        }
    }
    Some(out)
}

fn zbus_xf_get(path: &str) -> Option<Option<String>> {
    let conn = session_bus()?;
    match conn.call_method(
        Some("org.xfce.Xfconf"),
        "/org/xfce/Xfconf",
        Some("org.xfce.Xfconf"),
        "GetProperty",
        &(CHANNEL, path),
    ) {
        Ok(reply) => {
            let v: OwnedValue = reply.body().deserialize().ok()?;
            Some(owned_value_to_string(&v))
        }
        Err(zbus::Error::MethodError(name, _, _))
            if name.as_str().contains("PropertyNotFound") || name.as_str().contains("ChannelNotFound") =>
        {
            Some(None)
        }
        Err(_) => None,
    }
}

fn zbus_xf_set(path: &str, value: &str, typ: &str) -> Option<Result<(), String>> {
    let conn = session_bus()?;
    let val: zbus::zvariant::Value<'_> = if typ == "bool" {
        zbus::zvariant::Value::Bool(value.eq_ignore_ascii_case("true"))
    } else {
        zbus::zvariant::Value::from(value)
    };
    match conn.call_method(
        Some("org.xfce.Xfconf"),
        "/org/xfce/Xfconf",
        Some("org.xfce.Xfconf"),
        "SetProperty",
        &(CHANNEL, path, &val),
    ) {
        Ok(_) => Some(Ok(())),
        Err(_) => None,
    }
}

fn zbus_xf_remove(path: &str) -> Option<Result<(), String>> {
    let conn = session_bus()?;
    match conn.call_method(
        Some("org.xfce.Xfconf"),
        "/org/xfce/Xfconf",
        Some("org.xfce.Xfconf"),
        "ResetProperty",
        &(CHANNEL, path, true),
    ) {
        Ok(_) => Some(Ok(())),
        Err(_) => None,
    }
}

fn xq(args: &[&str]) -> Result<std::process::Output, String> {
    let exe = names::which_bin("xfconf-query").ok_or_else(|| "xfconf-query is not installed".to_string())?;
    let mut all = vec!["-c".to_string(), CHANNEL.to_string()];
    all.extend(args.iter().map(|a| a.to_string()));
    crate::xkbapply::run_cmd(&exe.to_string_lossy(), &all, None)
}

/// Where shortcut changes go, for the user to read.
pub fn origin() -> String {
    if session_keys::active() { session_keys::origin() } else { CHANNEL.to_string() }
}

pub fn xf_get(path: &str) -> Option<String> {
    if session_keys::active() {
        return session_keys::get(path);
    }
    if let Some(res) = zbus_xf_get(path) {
        return res;
    }
    let out = xq(&["-p", path]).ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    Some(s.strip_suffix('\n').unwrap_or(&s).to_string())
}

pub fn xf_set(path: &str, value: &str, typ: Option<&str>) -> Result<(), String> {
    if session_keys::active() {
        return session_keys::set(path, Some(value));
    }
    let t = typ.unwrap_or_else(|| prop_type(path));
    if let Some(res) = zbus_xf_set(path, value, t) {
        return res;
    }
    let out = xq(&["-p", path, "-n", "-t", t, "-s", value])?;
    if !out.status.success() {
        return Err(format!(
            "xfconf-query could not set {path}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub fn xf_remove(path: &str) -> Result<(), String> {
    if session_keys::active() {
        return session_keys::set(path, None);
    }
    if let Some(res) = zbus_xf_remove(path) {
        return res;
    }
    let out = xq(&["-p", path, "-r", "-R"])?;
    if !out.status.success() && xf_get(path).is_some() {
        return Err(format!(
            "xfconf-query could not remove {path}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub fn xf_all() -> Result<BTreeMap<String, String>, String> {
    if session_keys::active() {
        return session_keys::all();
    }
    crate::readers::query_channel(CHANNEL)
        .ok_or_else(|| "the shortcut settings (xfconf) do not answer".to_string())
}

// ------------------------------------------------------------------ remaps

pub fn remaps_file() -> PathBuf {
    folder().join("remaps.json")
}

pub fn symbols_dir() -> PathBuf {
    folder().join("xkb")
}

pub fn forbidden_remap_target(sym: &str) -> bool {
    let low = sym.to_ascii_lowercase();
    low.starts_with("xf86_")
        || matches!(
            low.as_str(),
            "terminate_server"
                | "xf86poweroff"
                | "xf86sleep"
                | "xf86suspend"
                | "xf86hibernate"
                | "xf86logoff"
        )
}

/// A remap entry is safe to write into an XKB symbols file: the key is an XKB key name
/// (`AC01`, `CAPS`, `LWIN` ...) and the value a plain keysym name (`Menu`, `XF86AudioMute`,
/// `U0444`, `0x1008ff13`). Anything else (braces, quotes, `;`, spaces) or dangerous
/// server/VT-switch keysyms (`XF86_*`, `Terminate_Server`, power keys) are dropped/refused.
pub fn valid_remap(key: &str, sym: &str) -> bool {
    let key_ok = !key.is_empty()
        && key.len() <= 16
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'));
    let sym_ok = !sym.is_empty()
        && sym.len() <= 64
        && sym.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !forbidden_remap_target(sym);
    key_ok && sym_ok
}

pub fn read_remaps() -> BTreeMap<String, String> {
    let Ok(raw) = fs::read_to_string(remaps_file()) else {
        return BTreeMap::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    if let Some(obj) = v.get("remaps").and_then(Value::as_object) {
        for (k, val) in obj {
            if let Some(s) = val.as_str().filter(|s| valid_remap(k, s)) {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    out
}

fn mod_map_of(sym: &str) -> Option<&'static str> {
    match sym {
        "Control_L" | "Control_R" => Some("Control"),
        "Shift_L" | "Shift_R" => Some("Shift"),
        "Alt_L" | "Alt_R" => Some("Mod1"),
        "Super_L" | "Super_R" => Some("Mod4"),
        "Num_Lock" => Some("Mod2"),
        _ => None,
    }
}

pub fn symbols_text(remaps: &BTreeMap<String, String>) -> String {
    let mut lines = vec![
        format!("// Key Binder ({APP}): key -> key remaps. Written by the program; edit them in its window."),
        "default partial alphanumeric_keys modifier_keys".to_string(),
        "xkb_symbols \"remaps\" {".to_string(),
    ];
    let remaps: BTreeMap<&String, &String> =
        remaps.iter().filter(|(k, v)| valid_remap(k, v)).collect();
    for (key, sym) in &remaps {
        lines.push(format!(
            "    key <{key}> {{ type= \"ONE_LEVEL\", symbols[Group1]= [ {sym} ] }};"
        ));
    }
    for (key, sym) in &remaps {
        if let Some(m) = mod_map_of(sym) {
            lines.push(format!("    modifier_map {m} {{ <{key}> }};"));
        }
    }
    lines.push("};".to_string());
    lines.join("\n") + "\n"
}

pub fn write_remaps(remaps: &BTreeMap<String, String>) -> Result<(), String> {
    let sym_dir = symbols_dir().join("symbols");
    fs::create_dir_all(&sym_dir).map_err(|e| e.to_string())?;
    let rf = remaps_file();
    let body = serde_json::to_string_pretty(&json!({"format": 1, "remaps": remaps}))
        .map_err(|e| e.to_string())?;
    write_if_changed(&rf, &body)?;
    write_if_changed(&sym_dir.join("nfua-keybinder"), &symbols_text(remaps))?;
    Ok(())
}

/// Durable replace (unique temp file, fsync, rename, folder fsync), skipped when the file already
/// holds exactly `text`: loading the same remaps again on every keyboard plug-in writes nothing.
fn write_if_changed(path: &Path, text: &str) -> Result<(), String> {
    if fs::read_to_string(path).is_ok_and(|cur| cur == text) {
        return Ok(());
    }
    durable_write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Replace `path` with `text` so a crash leaves either the old or the new file, never a torn
/// one: a uniquely named temp file next to it (no clash between two programs), fsync, rename,
/// folder fsync. An existing file keeps its permissions; symlinked folders are followed.
pub fn durable_write(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(
        ".{base}.tmp.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mode = fs::metadata(path).map(|m| m.permissions().mode() & 0o7777).ok();
    let res = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        if let Some(m) = mode {
            f.set_permissions(fs::Permissions::from_mode(m))?;
        }
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res?;
    sync_dir(dir);
    Ok(())
}

/// fsync a folder so a rename or removal inside it survives a power cut.
fn sync_dir(dir: &Path) {
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

// ------------------------------------------------------------------ autostart

pub fn autostart_path() -> PathBuf {
    let cfg = paths::xdg_base(paths::XdgKind::Config);
    cfg.join("autostart").join(AUTOSTART_NAME)
}

pub fn launcher() -> String {
    if let Some(p) = names::which_bin(APP) {
        return p.to_string_lossy().into_owned();
    }
    env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| APP.to_string())
}

pub fn autostart_text() -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Key Binder key remaps\n\
         Comment=Applies the key remaps made in Key Binder after sign-in (after the keyboard setup)\n\
         Exec={} --apply-remaps --after-login\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n",
        launcher()
    )
}

pub fn read_file(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

pub fn write_file(path: &Path, text: Option<&str>) -> Result<(), String> {
    match text {
        None => match fs::remove_file(path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    sync_dir(parent);
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        },
        Some(content) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            durable_write(path, content).map_err(|e| e.to_string())
        }
    }
}
