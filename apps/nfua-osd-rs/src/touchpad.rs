//! Touchpad detection and toggle (`nfua-osd touchpad toggle|on|off|status [--json]`)
//! mirroring `nfua-osd/touchpad.py` and `nfua_common.input`.

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const ENABLED_PROP: &str = "Device Enabled";
const TAP_PROP: &str = "libinput Tapping Enabled";
const DEV_NODE_PROP: &str = "Device Node";

#[derive(Debug, Clone)]
pub struct TouchpadInfo {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub floating: bool,
}

impl TouchpadInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "enabled": self.enabled,
            "floating": self.floating,
        })
    }
}

fn xinput_bin() -> String {
    env::var("NFUA_OSD_XINPUT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "xinput".into())
}

fn udev_data_dir() -> PathBuf {
    env::var("NFUA_OSD_UDEV_DATA")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/udev/data"))
}

fn sysfs_input_dir() -> PathBuf {
    let sys = env::var("NFUA_OSD_SYSFS")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys"));
    sys.join("class").join("input")
}

/// Returns `Some(true)` if `/run/udev/data/c<major>:<minor>` marks `ID_INPUT_TOUCHPAD=1`,
/// `Some(false)` if udev data exists without `ID_INPUT_TOUCHPAD=1`, and `None` when no udev
/// record is available for the device node.
pub fn udev_is_touchpad_node(node_raw: &str) -> Option<bool> {
    let node = node_raw.trim().trim_matches('"');
    if node.is_empty() {
        return None;
    }
    let meta = fs::metadata(node).ok()?;
    let rdev = meta.rdev();
    let maj = libc::major(rdev);
    let min = libc::minor(rdev);
    let data = fs::read_to_string(udev_data_dir().join(format!("c{maj}:{min}"))).ok()?;
    Some(data.lines().any(|l| l.trim() == "E:ID_INPUT_TOUCHPAD=1"))
}

fn udev_is_touchpad_by_name(name: &str) -> Option<bool> {
    let rd = fs::read_dir(sysfs_input_dir()).ok()?;
    for ent in rd.flatten() {
        let nm = ent.file_name().to_string_lossy().into_owned();
        if !nm.starts_with("event") {
            continue;
        }
        let dev_name = fs::read_to_string(ent.path().join("device/name"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if dev_name != name {
            continue;
        }
        let uev = fs::read_to_string(ent.path().join("uevent")).unwrap_or_default();
        let mut maj = None;
        let mut min = None;
        for ln in uev.lines() {
            if let Some(v) = ln.strip_prefix("MAJOR=") {
                maj = v.trim().parse::<u64>().ok();
            } else if let Some(v) = ln.strip_prefix("MINOR=") {
                min = v.trim().parse::<u64>().ok();
            }
        }
        if let (Some(ma), Some(mi)) = (maj, min) {
            if let Ok(data) = fs::read_to_string(udev_data_dir().join(format!("c{ma}:{mi}"))) {
                return Some(data.lines().any(|l| l.trim() == "E:ID_INPUT_TOUCHPAD=1"));
            }
        }
    }
    None
}

#[allow(dead_code)]
pub fn has_touchpad_udev() -> bool {
    let Ok(rd) = fs::read_dir(udev_data_dir()) else {
        return false;
    };
    for ent in rd.flatten() {
        let Some(name) = ent.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.starts_with("c13:") {
            continue;
        }
        if let Ok(txt) = fs::read_to_string(ent.path()) {
            if txt.lines().any(|l| l.trim() == "E:ID_INPUT_TOUCHPAD=1") {
                return true;
            }
        }
    }
    false
}

fn session_config_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join(paths::ROOT)
        .join("session")
        .join("config.json")
}

fn run_cmd(exe: &str, args: &[&str]) -> (i32, String, String) {
    match Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) => (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        ),
        Err(e) => (-1, String::new(), e.to_string()),
    }
}

/// Convert a pointer device name to Xfce's `pointers` channel property prefix.
#[allow(dead_code)]
pub fn xf_pointer_name(name: &str) -> String {
    name.chars()
        .filter(|&c| (c.is_ascii() && c.is_ascii_alphanumeric()) || c == ' ')
        .map(|c| if c == ' ' { '_' } else { c })
        .collect()
}

fn list_props(dev_id: &str) -> HashMap<String, String> {
    let (rc, out, _) = run_cmd(&xinput_bin(), &["list-props", dev_id]);
    let mut map = HashMap::new();
    if rc != 0 {
        return map;
    }
    for line in out.lines() {
        let trimmed = line.trim_start();
        if let Some((left, val)) = trimmed.split_once("):") {
            if let Some((prop_name, _)) = left.rsplit_once(" (") {
                map.insert(prop_name.trim().to_string(), val.trim().to_string());
            }
        }
    }
    map
}

fn parse_xinput_line(line: &str) -> Option<(String, String, bool)> {
    // Matches "↳ <name>\tid=N\t[slave  pointer (2)]" OR "∼ <name>\tid=N\t[floating slave]"
    let marker_pos = line.find('↳').or_else(|| line.find('∼'))?;
    let after = &line[marker_pos..];
    let ch_len = after.chars().next()?.len_utf8();
    let rest = after[ch_len..].trim_start();
    let (name_part, id_tail) = rest.split_once("id=")?;
    let name = name_part.trim().to_string();
    if name.contains("XTEST") {
        return None;
    }
    let mut id_parts = id_tail.split_whitespace();
    let id = id_parts.next()?.to_string();
    if !id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let bracket_start = id_tail.find('[')?;
    let kind_str = &id_tail[bracket_start + 1..];
    let floating = if kind_str.starts_with("floating") && kind_str.contains("slave") {
        true
    } else if kind_str.starts_with("slave") && kind_str.contains("pointer") {
        false
    } else {
        return None;
    };
    Some((name, id, floating))
}

fn parse_flag(text: &str) -> Option<bool> {
    let first = text.replace(',', " ");
    let tok = first.split_whitespace().next()?;
    let val: f64 = tok.parse().ok()?;
    Some((val.round() as i64) == 1)
}

/// Enumerate every touchpad (attached or floating slave).
pub fn touchpads() -> Result<Vec<TouchpadInfo>, String> {
    let (rc, out, err) = run_cmd(&xinput_bin(), &["list"]);
    if rc != 0 {
        let detail = err
            .lines()
            .chain(out.lines())
            .last()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("exit {rc}"));
        return Err(format!("xinput list failed: {detail}"));
    }
    let mut pads = Vec::new();
    for line in out.lines() {
        let Some((name, id, floating)) = parse_xinput_line(line) else {
            continue;
        };
        let props = list_props(&id);
        let is_tp = props
            .get(DEV_NODE_PROP)
            .and_then(|n| udev_is_touchpad_node(n))
            .or_else(|| udev_is_touchpad_by_name(&name))
            .unwrap_or_else(|| props.contains_key(TAP_PROP));
        if !is_tp {
            continue;
        }
        let default_on = !floating;
        let enabled = props
            .get(ENABLED_PROP)
            .and_then(|v| parse_flag(v))
            .unwrap_or(default_on);
        pads.push(TouchpadInfo {
            id,
            name,
            enabled,
            floating,
        });
    }
    Ok(pads)
}

fn save_to_session(on: bool) -> Result<(), String> {
    let path = session_config_path();
    let val = json!(if on { "on" } else { "off" });
    if config::read(&path).get("touchpad_enabled") == Some(&val) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    config::merge_write(&path, &Map::from_iter([("touchpad_enabled".into(), val)]), &[], false)
        .map(|_| ())
        .map_err(|e| format!("nfua-session config save failed: {e}"))
}

pub fn set_enabled(on: bool) -> Result<(bool, String, Vec<TouchpadInfo>), String> {
    let pads = touchpads()?;
    if pads.is_empty() {
        return Ok((false, "no touchpad".into(), Vec::new()));
    }
    let mut problems = Vec::new();
    let flag = if on { "1" } else { "0" };
    for d in &pads {
        let (rc, out, err) = run_cmd(&xinput_bin(), &["set-prop", &d.id, ENABLED_PROP, flag]);
        if rc != 0 {
            let detail = err
                .lines()
                .chain(out.lines())
                .last()
                .unwrap_or("failed")
                .trim();
            problems.push(format!("{}: {detail}", d.name));
        }
    }
    if problems.is_empty() {
        if let Err(e) = save_to_session(on) {
            problems.push(e);
        }
    }
    let after = touchpads()?;
    let wrong: Vec<&str> = after
        .iter()
        .filter(|d| d.enabled != on)
        .map(|d| d.name.as_str())
        .collect();
    if !wrong.is_empty() {
        problems.push(format!(
            "still {}: {}",
            if on { "off" } else { "on" },
            wrong.join(", ")
        ));
    }
    Ok((problems.is_empty(), problems.join("; "), after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_xinput_line_parser_attached_and_floating() {
        let attached = "⎜   ↳ SynPS/2 Synaptics TouchPad              \tid=12\t[slave  pointer  (2)]";
        assert_eq!(
            parse_xinput_line(attached),
            Some(("SynPS/2 Synaptics TouchPad".into(), "12".into(), false))
        );
        let floating = "∼ SynPS/2 Synaptics TouchPad                  \tid=12\t[floating slave]";
        assert_eq!(
            parse_xinput_line(floating),
            Some(("SynPS/2 Synaptics TouchPad".into(), "12".into(), true))
        );
        assert_eq!(xf_pointer_name("SynPS/2 Synaptics TouchPad"), "SynPS2_Synaptics_TouchPad");
    }

    #[test]
    fn test_udev_touchpad_name_and_session_persistence() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_udev = env::var_os("NFUA_OSD_UDEV_DATA");
        let prev_sys = env::var_os("NFUA_OSD_SYSFS");
        let prev_cfg = env::var_os("XDG_CONFIG_HOME");

        let dir = env::temp_dir().join(format!("nfua-osd-tp-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let udev = dir.join("udev");
        let ev7 = dir.join("sys/class/input/event7");
        let cfg = dir.join("cfg");
        fs::create_dir_all(&udev).unwrap();
        fs::create_dir_all(ev7.join("device")).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::write(ev7.join("device/name"), "ELAN0678:00 04F3:3195 Touchpad\n").unwrap();
        fs::write(ev7.join("uevent"), "MAJOR=13\nMINOR=71\n").unwrap();
        fs::write(udev.join("c13:71"), "E:ID_INPUT=1\nE:ID_INPUT_TOUCHPAD=1\n").unwrap();

        env::set_var("NFUA_OSD_UDEV_DATA", &udev);
        env::set_var("NFUA_OSD_SYSFS", dir.join("sys"));
        env::set_var("XDG_CONFIG_HOME", &cfg);

        assert!(has_touchpad_udev());
        assert_eq!(
            udev_is_touchpad_by_name("ELAN0678:00 04F3:3195 Touchpad"),
            Some(true)
        );
        save_to_session(false).unwrap();
        let saved = config::read(&cfg.join("nfua/session/config.json"));
        assert_eq!(saved.get("touchpad_enabled"), Some(&json!("off")));

        match prev_udev {
            Some(v) => env::set_var("NFUA_OSD_UDEV_DATA", v),
            None => env::remove_var("NFUA_OSD_UDEV_DATA"),
        }
        match prev_sys {
            Some(v) => env::set_var("NFUA_OSD_SYSFS", v),
            None => env::remove_var("NFUA_OSD_SYSFS"),
        }
        match prev_cfg {
            Some(v) => env::set_var("XDG_CONFIG_HOME", v),
            None => env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
