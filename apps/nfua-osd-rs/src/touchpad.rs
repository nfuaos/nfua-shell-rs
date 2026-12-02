//! Touchpad detection and toggle (`nfua-osd touchpad toggle|on|off|status [--json]`)
//! mirroring `nfua-osd/touchpad.py` and `nfua_common.input`.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::process::{Command, Stdio};

const ENABLED_PROP: &str = "Device Enabled";
const TAP_PROP: &str = "libinput Tapping Enabled";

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

fn xfconf_bin() -> String {
    env::var("NFUA_OSD_XFCONF")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "xfconf-query".into())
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
        if !props.contains_key(TAP_PROP) {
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

fn save_copy(device_name: &str, on: bool) -> bool {
    let prop = format!("/{}/Properties/Device_Enabled", xf_pointer_name(device_name));
    let val = if on { "1" } else { "0" };
    let bin = xfconf_bin();
    let (rc, _, _) = run_cmd(&bin, &["-c", "pointers", "-p", &prop]);
    if rc == 0 {
        run_cmd(&bin, &["-c", "pointers", "-p", &prop, "-s", val]).0 == 0
    } else {
        run_cmd(
            &bin,
            &["-c", "pointers", "-p", &prop, "-n", "-t", "int", "-s", val],
        )
        .0 == 0
    }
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
            continue;
        }
        if !save_copy(&d.name, on) {
            problems.push(format!(
                "{}: the saved copy (xfconf pointers) was not written",
                d.name
            ));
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
}
