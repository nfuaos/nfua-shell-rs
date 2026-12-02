//! Gated NetworkManager mutations, backups, change journal, checkpoint keep-or-revert,
//! airplane mode, mobile hotspot, VPN helpers, and Network reset (`actions.py` parity).

use crate::consts as K;
use crate::gate;
use crate::linkinfo;
use crate::model::{self, Device, NetworkSnapshot, ProfileSummary};
use crate::nm::{self, NmClient, NmError, RawProfile};
use crate::proxy;
use crate::wifi;
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use zbus::zvariant::{OwnedValue, Value};

pub const KEEP_SECONDS: u32 = 30;
pub const RESET_SECONDS: u32 = 60;
pub const MARGIN: u32 = 15;
pub const RESET_WORD: &str = "RESET";

#[derive(Debug, Clone)]
pub struct PendingChange {
    pub profile_path: Option<String>,
    pub profile_id: String,
    pub before_raw: Option<RawProfile>,
    pub device_path: Option<String>,
    pub checkpoint: Option<String>,
    pub active: bool,
    pub is_disable: bool,
    pub is_reset: bool,
    pub is_hotspot: bool,
    pub previous_profile: Option<String>,
    pub reset_backup_dir: Option<PathBuf>,
    pub reset_created: Vec<String>,
    pub reset_before_profiles: Vec<RawProfile>,
    pub note: String,
    pub done: Option<String>, // "kept" | "reverted"
}

#[derive(Debug, Clone, Default)]
pub struct WifiPasswordInfo {
    pub ssid: String,
    pub security: String,
    pub password: String,
    pub hidden: bool,
    pub qr_payload: String,
}

impl PendingChange {
    pub fn needs_answer(&self) -> bool {
        self.active && self.done.is_none()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HotspotState {
    pub device: Option<Device>,
    pub profile: Option<ProfileSummary>,
    pub on: bool,
    pub capable: bool,
    pub why: String,
    pub share_from: Option<Device>,
    pub clients: Vec<(String, String, String)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResetPlan {
    pub steps: Vec<String>,
    pub delete: Vec<ProfileSummary>,
    pub fresh: Vec<Device>,
    pub passwords: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KillSwitchState {
    pub available: bool,
    pub active: bool,
    pub allow_lan: bool,
    pub vpn_name: String,
}

pub fn data_folder() -> PathBuf {
    paths::xdg_base(XdgKind::Data).join("nfua").join(K::ID)
}

pub fn log_change(action: &str, target: &str, result: &str, detail: &str) {
    let dir = data_folder();
    let _ = fs::create_dir_all(&dir);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let when = model::format_unix_time(ts);
    let line = if detail.is_empty() {
        format!("{when}\t{action}\t{target}\t{result}\n")
    } else {
        format!("{when}\t{action}\t{target}\t{result}\t{detail}\n")
    };
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("changes.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

pub fn save_backup(uuid: &str, raw: &RawProfile) -> Option<PathBuf> {
    let dir = data_folder().join("backup");
    let _ = fs::create_dir_all(&dir);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let safe_uuid: String = uuid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let p = dir.join(format!("{safe_uuid}-{ts}.json"));
    let safe_json = nm::raw_profile_to_safe_json(raw);
    if fs::write(&p, serde_json::to_string_pretty(&safe_json).unwrap_or_default()).is_ok() {
        Some(p)
    } else {
        None
    }
}

pub fn airplane_on(snap: &NetworkSnapshot) -> bool {
    !snap.wireless.enabled && !snap.wwan.enabled
}

pub fn airplane_tier(snap: &NetworkSnapshot) -> (&'static str, String) {
    if let Some(prim) = snap.devices.iter().find(|d| d.primary) {
        if matches!(prim.kind.as_str(), "wifi" | "modem") {
            return (
                "red",
                format!(
                    "Airplane mode turns off {}, which carries this computer's connection \"{}\": it goes offline until airplane mode is turned off.",
                    K::kind_word(&prim.kind),
                    if prim.connection_id.is_empty() { &prim.iface } else { &prim.connection_id }
                ),
            );
        }
    }
    ("none", String::new())
}

pub fn radio_tier(snap: &NetworkSnapshot, which: &str, on: bool) -> (&'static str, String) {
    if on {
        return ("none", String::new());
    }
    let want_kind = if which == "WirelessEnabled" {
        "wifi"
    } else {
        "modem"
    };
    if let Some(prim) = snap.devices.iter().find(|d| d.primary) {
        if prim.kind == want_kind {
            return (
                "red",
                format!(
                    "{} carries this computer's connection \"{}\": it goes offline until it is turned on again.",
                    K::kind_word(&prim.kind),
                    if prim.connection_id.is_empty() { &prim.iface } else { &prim.connection_id }
                ),
            );
        }
    }
    ("none", String::new())
}

pub fn disable_tier(dev: &Device) -> (&'static str, String) {
    if dev.primary {
        return (
            "red",
            format!(
                "\"{}\" carries this computer's network connection. Disabling it cuts this computer off the network until it is enabled again. You get 30 seconds to keep this change.",
                if dev.connection_id.is_empty() { &dev.iface } else { &dev.connection_id }
            ),
        );
    }
    if dev.state == K::ACTIVATED {
        return (
            "yellow",
            format!(
                "\"{}\" is connected. Disabling it drops that connection.",
                if dev.connection_id.is_empty() { &dev.iface } else { &dev.connection_id }
            ),
        );
    }
    ("none", String::new())
}

fn create_checkpoint(
    client: &mut NmClient,
    devices: &[String],
    seconds: u32,
    flags: u32,
) -> Result<(Option<String>, String), NmError> {
    match client.checkpoint_create(devices, seconds + MARGIN, flags) {
        Ok(cp) => Ok((Some(cp), String::new())),
        Err(e) if e.kind == "Refused" => Err(e),
        Err(e) if e.kind == "Denied" => Ok((
            None,
            "no permission for an automatic rollback (password not given)".to_string(),
        )),
        Err(e) if e.kind == "Unknown" => Ok((
            None,
            "this NetworkManager has no rollback points".to_string(),
        )),
        Err(e) => Ok((None, e.message)),
    }
}

fn reactivate(client: &mut NmClient, profile_path: &str, dev_path: &str) -> Result<&'static str, NmError> {
    match client.reapply(dev_path) {
        Ok(()) => Ok("reapplied"),
        Err(e) if e.kind == "Refused" => Err(e),
        Err(_) => {
            client.activate(profile_path, dev_path, K::NO_PATH)?;
            Ok("reactivated")
        }
    }
}

pub fn apply_profile(
    client: &mut NmClient,
    snap: &NetworkSnapshot,
    profile_path: &str,
    new_raw: &RawProfile,
    keep_seconds: u32,
    what: &str,
) -> Result<PendingChange, NmError> {
    let before = client.get_settings(profile_path)?;
    let prof_id = before
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_else(|| profile_path.to_string());
    let uuid = before
        .get("connection")
        .and_then(|c| c.get("uuid"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let dev = model::device_of_profile(snap, profile_path);
    let active = dev
        .map(|d| d.connection.as_deref() == Some(profile_path) && d.active.is_some())
        .unwrap_or(false);
    let _ = save_backup(&uuid, &before);

    let (cp, why) = if active {
        if let Some(d) = dev {
            create_checkpoint(client, &[d.path.clone()], keep_seconds, 0)?
        } else {
            (None, String::new())
        }
    } else {
        (None, String::new())
    };

    if let Err(e) = client.update_profile(profile_path, new_raw) {
        if let Some(ref c) = cp {
            let _ = client.checkpoint_rollback(c);
        }
        log_change(&format!("change {what}"), &prof_id, "failed", &e.message);
        return Err(e);
    }

    let how = if active {
        if let Some(d) = dev {
            match reactivate(client, profile_path, &d.path) {
                Ok(h) => h,
                Err(e) => {
                    if let Some(ref c) = cp {
                        let _ = client.checkpoint_rollback(c);
                    }
                    log_change(&format!("change {what}"), &prof_id, "failed", &e.message);
                    return Err(e);
                }
            }
        } else {
            "saved"
        }
    } else {
        "saved"
    };

    log_change(&format!("change {what}"), &prof_id, how, if cp.is_some() { "checkpoint" } else { &why });
    Ok(PendingChange {
        profile_path: Some(profile_path.to_string()),
        profile_id: prof_id,
        before_raw: Some(before),
        device_path: dev.map(|d| d.path.clone()),
        checkpoint: cp,
        active,
        is_disable: false,
        is_reset: false,
        is_hotspot: false,
        previous_profile: None,
        reset_backup_dir: None,
        reset_created: Vec::new(),
        reset_before_profiles: Vec::new(),
        note: why,
        done: None,
    })
}

pub fn keep(client: &mut NmClient, pend: &mut PendingChange) -> Result<bool, NmError> {
    if let Some(ref cp) = pend.checkpoint {
        match client.checkpoint_destroy(cp) {
            Ok(()) => {}
            Err(e) if e.kind == "Refused" => return Err(e),
            Err(e) => {
                pend.done = Some("reverted".to_string());
                log_change("keep", &pend.profile_id, "too late", &e.message);
                return Ok(false);
            }
        }
    }
    pend.done = Some("kept".to_string());
    log_change("keep", &pend.profile_id, "kept", "");
    Ok(true)
}

pub fn revert(client: &mut NmClient, pend: &mut PendingChange) -> Result<bool, NmError> {
    if let Some(ref d) = pend.done {
        return Ok(d == "reverted");
    }
    if let Some(ref cp) = pend.checkpoint {
        match client.checkpoint_rollback(cp) {
            Ok(()) => {
                pend.done = Some("reverted".to_string());
                log_change("revert", &pend.profile_id, "rolled back", "");
                return Ok(true);
            }
            Err(e) if e.kind == "Refused" => return Err(e),
            Err(e) => {
                log_change("revert", &pend.profile_id, "checkpoint gone, own copy", &e.message);
            }
        }
    }
    if pend.is_reset {
        if let Some(ref dir) = pend.reset_backup_dir {
            let _ = restore_reset_backup(
                client,
                dir,
                &pend.reset_created,
                &pend.reset_before_profiles,
            );
        }
        pend.reset_before_profiles.clear();
        pend.done = Some("reverted".to_string());
        log_change("revert", "network reset", "settings back", "");
        return Ok(true);
    }
    if pend.is_hotspot {
        if let (Some(ref prev), Some(ref dp)) = (&pend.previous_profile, &pend.device_path) {
            let _ = client.activate(prev, dp, K::NO_PATH);
        }
        pend.done = Some("reverted".to_string());
        log_change("revert", "hotspot", "previous Wi-Fi back", "");
        return Ok(true);
    }
    if pend.is_disable {
        if let Some(ref dp) = pend.device_path {
            client.set_autoconnect(dp, true)?;
            if let Some(ref pp) = pend.profile_path {
                let _ = client.activate(pp, dp, K::NO_PATH);
            }
        }
        pend.done = Some("reverted".to_string());
        log_change("revert", &pend.profile_id, "enabled again", "");
        return Ok(true);
    }
    if let (Some(ref pp), Some(ref raw)) = (&pend.profile_path, &pend.before_raw) {
        client.update_profile(pp, raw)?;
        if pend.active {
            if let Some(ref dp) = pend.device_path {
                let _ = reactivate(client, pp, dp);
            }
        }
    }
    pend.done = Some("reverted".to_string());
    log_change("revert", &pend.profile_id, "own copy back", "");
    Ok(true)
}

pub fn disable_device(
    client: &mut NmClient,
    snap: &NetworkSnapshot,
    dev_path: &str,
    keep_seconds: u32,
) -> Result<Option<PendingChange>, NmError> {
    let Some(dev) = snap.devices.iter().find(|d| d.path == dev_path) else {
        return Err(NmError::new("Invalid", "the adapter is gone"));
    };
    let (cp, why) = if dev.primary {
        create_checkpoint(client, &[dev_path.to_string()], keep_seconds, 0)?
    } else {
        (None, String::new())
    };
    client.set_autoconnect(dev_path, false)?;
    if dev.state > K::DISCONNECTED || dev.active.is_some() {
        if let Err(e) = client.disconnect(dev_path) {
            if e.kind == "Refused" || e.kind == "Denied" {
                return Err(e);
            }
        }
    }
    log_change("disable", &dev.iface, "disabled", if cp.is_some() { "checkpoint" } else { &why });
    if dev.primary {
        Ok(Some(PendingChange {
            profile_path: dev.connection.clone(),
            profile_id: if dev.connection_id.is_empty() {
                dev.iface.clone()
            } else {
                dev.connection_id.clone()
            },
            before_raw: None,
            device_path: Some(dev_path.to_string()),
            checkpoint: cp,
            active: true,
            is_disable: true,
            is_reset: false,
            is_hotspot: false,
            previous_profile: None,
            reset_backup_dir: None,
            reset_created: Vec::new(),
            reset_before_profiles: Vec::new(),
            note: why,
            done: None,
        }))
    } else {
        Ok(None)
    }
}

pub fn enable_device(
    client: &mut NmClient,
    snap: &NetworkSnapshot,
    dev_path: &str,
) -> Result<(), NmError> {
    let Some(dev) = snap.devices.iter().find(|d| d.path == dev_path) else {
        return Err(NmError::new("Invalid", "the adapter is gone"));
    };
    client.set_autoconnect(dev_path, true)?;
    if let Err(e) = client.activate(K::NO_PATH, dev_path, K::NO_PATH) {
        if e.kind == "Refused" || e.kind == "Denied" {
            return Err(e);
        }
    }
    log_change("enable", &dev.iface, "enabled", "");
    Ok(())
}

pub fn connect(client: &mut NmClient, profile_path: &str, dev_path: &str) -> Result<String, NmError> {
    let a = client.activate(profile_path, dev_path, K::NO_PATH)?;
    log_change("connect", profile_path.rsplit('/').next().unwrap_or(""), "started", "");
    Ok(a)
}

pub fn disconnect(
    client: &mut NmClient,
    snap: &NetworkSnapshot,
    dev_path: &str,
) -> Result<(), NmError> {
    let dev = snap.devices.iter().find(|d| d.path == dev_path);
    if let Some(ac) = dev.and_then(|d| d.active.as_deref()) {
        client.deactivate(ac)?;
    } else {
        client.disconnect(dev_path)?;
    }
    log_change(
        "disconnect",
        dev.map(|d| d.iface.as_str()).unwrap_or(dev_path),
        "done",
        "",
    );
    Ok(())
}

pub fn rename(client: &mut NmClient, profile_path: &str, new_name: &str) -> Result<(), NmError> {
    let name = new_name.trim();
    if name.is_empty() {
        return Err(NmError::new("Invalid", "A connection needs a name."));
    }
    if name.len() > 255 {
        return Err(NmError::new("Invalid", "The name is too long."));
    }
    let mut raw = client.get_settings(profile_path)?;
    let old_id = raw
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let uuid = raw
        .get("connection")
        .and_then(|c| c.get("uuid"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let _ = save_backup(&uuid, &raw);
    raw.entry("connection".into()).or_default().insert(
        "id".into(),
        OwnedValue::try_from(Value::from(name)).unwrap(),
    );
    client.update_profile(profile_path, &raw)?;
    log_change("rename", &old_id, "renamed", name);
    Ok(())
}

pub fn set_metered(client: &mut NmClient, profile_path: &str, on: bool) -> Result<(), NmError> {
    let mut raw = client.get_settings(profile_path)?;
    let id = raw
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let val = if on { K::METERED_YES } else { K::METERED_NO };
    raw.entry("connection".into()).or_default().insert(
        "metered".into(),
        OwnedValue::try_from(Value::from(val)).unwrap(),
    );
    client.update_profile(profile_path, &raw)?;
    log_change("metered", &id, if on { "on" } else { "off" }, "");
    Ok(())
}

pub fn set_profile_autoconnect(
    client: &mut NmClient,
    profile_path: &str,
    on: bool,
) -> Result<(), NmError> {
    let mut raw = client.get_settings(profile_path)?;
    let id = raw
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    raw.entry("connection".into()).or_default().insert(
        "autoconnect".into(),
        OwnedValue::try_from(Value::from(on)).unwrap(),
    );
    client.update_profile(profile_path, &raw)?;
    log_change("auto-connect", &id, if on { "on" } else { "off" }, "");
    Ok(())
}

pub fn set_wifi_powersave(
    client: &mut NmClient,
    profile_path: &str,
    value: u32,
) -> Result<(), NmError> {
    if value > 3 {
        return Err(NmError::new(
            "Invalid",
            "Wi-Fi power saving is default, ignore, off or on.",
        ));
    }
    let mut raw = client.get_settings(profile_path)?;
    let id = raw
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let uuid = raw
        .get("connection")
        .and_then(|c| c.get("uuid"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let _ = save_backup(&uuid, &raw);
    raw.entry("802-11-wireless".into()).or_default().insert(
        "powersave".into(),
        OwnedValue::try_from(Value::from(value)).unwrap(),
    );
    client.update_profile(profile_path, &raw)?;
    log_change("wifi power saving", &id, &wifi::powersave_word(value), "");
    Ok(())
}

pub fn set_radio(client: &mut NmClient, which: &str, on: bool) -> Result<(), NmError> {
    client.set_root_bool(which, on)?;
    log_change("radio", which, if on { "on" } else { "off" }, "");
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RfkillEntry {
    pub idx: u32,
    pub kind: String,
    pub name: String,
    pub soft: bool,
    pub hard: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AirplaneSnapshot {
    soft_blocked_before: Vec<u32>,
    wireless_before: Option<bool>,
    wwan_before: Option<bool>,
}

fn rfkill_snapshot_path() -> PathBuf {
    data_folder().join("airplane-rfkill.json")
}

/// Read kernel rfkill devices from `<sysfs>/class/rfkill/rfkill*` (read-only).
pub fn read_rfkill_radios(sysfs_root: Option<&str>) -> Vec<RfkillEntry> {
    let base = match sysfs_root.filter(|s| !s.is_empty()) {
        Some(r) => PathBuf::from(r).join("class/rfkill"),
        None => PathBuf::from("/sys/class/rfkill"),
    };
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        let idx: u32 = fs::read_to_string(p.join("index"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(u32::MAX);
        if idx == u32::MAX {
            continue;
        }
        let kind = fs::read_to_string(p.join("type"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let name = fs::read_to_string(p.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let soft = fs::read_to_string(p.join("soft"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        let hard = fs::read_to_string(p.join("hard"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        out.push(RfkillEntry {
            idx,
            kind,
            name,
            soft,
            hard,
        });
    }
    out.sort_by_key(|r| r.idx);
    out
}

pub fn set_airplane(client: &mut NmClient, on: bool) -> Result<(), NmError> {
    if let Some(why) = gate::gate() {
        return Err(NmError::new("Refused", why));
    }
    let snap_path = rfkill_snapshot_path();
    if on {
        let radios = read_rfkill_radios(None);
        let soft_before: Vec<u32> = radios.iter().filter(|r| r.soft).map(|r| r.idx).collect();
        let root_props = client.props(K::ROOT, K::IFACE).ok();
        let wireless_before = root_props
            .as_ref()
            .and_then(|m| m.get("WirelessEnabled"))
            .and_then(nm::val_bool);
        let wwan_before = root_props
            .as_ref()
            .and_then(|m| m.get("WwanEnabled"))
            .and_then(nm::val_bool);
        let saved = AirplaneSnapshot {
            soft_blocked_before: soft_before,
            wireless_before,
            wwan_before,
        };
        if let Some(parent) = snap_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(txt) = serde_json::to_string_pretty(&saved) {
            let _ = fs::write(&snap_path, txt);
        }
        if !gate::in_harness() {
            let _ = Command::new("rfkill").args(["block", "all"]).status();
        }
        let _ = client.set_root_bool("WirelessEnabled", false);
        let _ = client.set_root_bool("WwanEnabled", false);
    } else {
        let prev: Option<AirplaneSnapshot> = fs::read_to_string(&snap_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        if !gate::in_harness() {
            if let Some(ref p) = prev {
                let radios = read_rfkill_radios(None);
                for r in radios {
                    if !p.soft_blocked_before.contains(&r.idx) && r.soft {
                        let _ = Command::new("rfkill")
                            .args(["unblock", &r.idx.to_string()])
                            .status();
                    }
                }
            } else {
                let _ = Command::new("rfkill").args(["unblock", "all"]).status();
            }
        }
        let restore_wifi = prev.as_ref().and_then(|p| p.wireless_before).unwrap_or(true);
        let restore_wwan = prev.as_ref().and_then(|p| p.wwan_before).unwrap_or(true);
        let _ = client.set_root_bool("WirelessEnabled", restore_wifi);
        let _ = client.set_root_bool("WwanEnabled", restore_wwan);
        let _ = fs::remove_file(&snap_path);
    }
    log_change("airplane", "all", if on { "on" } else { "off" }, "");
    Ok(())
}

/// Connect to a saved, unsaved, or hidden Wi-Fi network via NetworkManager (`actions.py::wifi_connect`).
#[allow(clippy::too_many_arguments)]
pub fn wifi_connect(
    client: &mut NmClient,
    snap: &NetworkSnapshot,
    dev_path: &str,
    ssid: &str,
    security: &str,
    key: &str,
    autoconnect: bool,
    hidden: bool,
    ap_path: Option<&str>,
) -> Result<(String, String), NmError> {
    if let Some(bad) = wifi::check_ssid(ssid) {
        return Err(NmError::new("Invalid", bad));
    }
    if security == "wpa-eap" {
        return Err(NmError::new(
            "Invalid",
            wifi::check_key(security, key).unwrap_or_else(|| "Enterprise Wi-Fi is not supported.".into()),
        ));
    }
    let specific = ap_path.filter(|s| !s.is_empty()).unwrap_or(K::NO_PATH);
    let saved = snap
        .profiles
        .iter()
        .find(|p| p.kind == "wifi" && !p.hotspot && p.ssid.as_deref() == Some(ssid));

    if let Some(prof) = saved {
        if key.is_empty() {
            let active = client.activate(&prof.path, dev_path, specific)?;
            log_change("wifi connect", ssid, "saved profile", "");
            return Ok((prof.path.clone(), active));
        }
        if wifi::needs_key(security) {
            if let Some(bad) = wifi::check_key(security, key) {
                return Err(NmError::new("Invalid", bad));
            }
        }
        let mut raw = client.get_settings(&prof.path)?;
        raw.entry("connection".into()).or_default().insert(
            "autoconnect".into(),
            OwnedValue::try_from(Value::from(autoconnect)).unwrap(),
        );
        if let Some(sec) = wifi::wireless_security_section(security, key) {
            raw.insert("802-11-wireless-security".into(), sec);
        }
        client.update_profile(&prof.path, &raw)?;
        let active = client.activate(&prof.path, dev_path, specific)?;
        log_change("wifi connect", ssid, "saved profile, new key", "");
        return Ok((prof.path.clone(), active));
    }

    if wifi::needs_key(security) {
        if let Some(bad) = wifi::check_key(security, key) {
            return Err(NmError::new("Invalid", bad));
        }
    }
    let raw = wifi::new_profile_raw(ssid, security, key, autoconnect, hidden);
    let (prof_path, active_path) = client.add_and_activate_connection(&raw, dev_path, specific)?;
    log_change("wifi connect", ssid, "new profile", "");
    Ok((prof_path, active_path))
}

/// Read saved Wi-Fi password and build QR payload (`actions.py::wifi_password` parity).
/// Refused in automation sessions; calls `GetSecrets` with interactive polkit authorization.
pub fn wifi_password(client: &mut NmClient, profile_path: &str) -> Result<WifiPasswordInfo, NmError> {
    if let Some(why) = gate::gate() {
        return Err(NmError::new("Refused", why));
    }
    let raw = client.get_settings(profile_path)?;
    let ptype = raw
        .get("connection")
        .and_then(|c| c.get("type"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let pid = raw
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    if ptype != "802-11-wireless" {
        return Err(NmError::new("Invalid", format!("\"{pid}\" is not a Wi-Fi connection.")));
    }
    let ssid_bytes = raw
        .get("802-11-wireless")
        .and_then(|w| w.get("ssid"))
        .map(nm::val_u8_vec)
        .unwrap_or_default();
    let ssid = String::from_utf8_lossy(&ssid_bytes).to_string();
    let hidden = raw
        .get("802-11-wireless")
        .and_then(|w| w.get("hidden"))
        .and_then(nm::val_bool)
        .unwrap_or(false);
    let km = raw
        .get("802-11-wireless-security")
        .and_then(|s| s.get("key-mgmt"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    if matches!(km.as_str(), "wpa-eap" | "ieee8021x") {
        return Err(NmError::new(
            "Invalid",
            "Enterprise Wi-Fi (802.1X) passwords cannot be shown or shared as a QR code.",
        ));
    }
    if km.is_empty() || km == "owe" {
        let qr = crate::qrcode::wifi_payload(&ssid, "nopass", "", hidden);
        log_change("wifi password", &pid, "viewed (open)", "");
        return Ok(WifiPasswordInfo {
            ssid,
            security: "nopass".to_string(),
            password: String::new(),
            hidden,
            qr_payload: qr,
        });
    }
    let key_name = if km == "none" { "wep-key0" } else { "psk" };
    let qr_sec = if km == "none" { "WEP" } else { "WPA" };
    let secrets = client.get_secrets(profile_path, "802-11-wireless-security", true)?;
    let pw = secrets
        .get("802-11-wireless-security")
        .and_then(|s| s.get(key_name))
        .and_then(nm::val_str)
        .unwrap_or_default();
    if pw.is_empty() {
        return Err(NmError::new(
            "Failed",
            "The Wi-Fi password is not saved or could not be read.",
        ));
    }
    let qr = crate::qrcode::wifi_payload(&ssid, qr_sec, &pw, hidden);
    log_change("wifi password", &pid, "viewed", "");
    Ok(WifiPasswordInfo {
        ssid,
        security: qr_sec.to_string(),
        password: pw,
        hidden,
        qr_payload: qr,
    })
}

/// Create or update the Mobile Hotspot AP profile (`actions.py::hotspot_save` parity).
pub fn hotspot_save(
    client: &mut NmClient,
    snap: &NetworkSnapshot,
    name: &str,
    password: &str,
    band: &str,
) -> Result<String, NmError> {
    let hs = hotspot_state(snap);
    let keep_pw = hs.profile.is_some() && password.is_empty();
    if let Some((_, bad)) = wifi::check_hotspot(name, password, band, keep_pw) {
        return Err(NmError::new("Invalid", bad));
    }
    let iface = hs.device.as_ref().map(|d| d.iface.as_str()).unwrap_or("");
    if let Some(prof) = hs.profile {
        let mut raw = client.get_settings(&prof.path)?;
        let _ = save_backup(&prof.uuid, &raw);
        let wl = raw.entry("802-11-wireless".into()).or_default();
        wl.insert(
            "ssid".into(),
            OwnedValue::try_from(Value::from(name.as_bytes().to_vec())).unwrap(),
        );
        wl.insert("mode".into(), OwnedValue::try_from(Value::from("ap")).unwrap());
        if band.is_empty() {
            wl.remove("band");
        } else {
            wl.insert("band".into(), OwnedValue::try_from(Value::from(band)).unwrap());
        }
        if !keep_pw {
            let sec = raw.entry("802-11-wireless-security".into()).or_default();
            sec.insert("key-mgmt".into(), OwnedValue::try_from(Value::from("wpa-psk")).unwrap());
            sec.insert("psk".into(), OwnedValue::try_from(Value::from(password)).unwrap());
            sec.insert("psk-flags".into(), OwnedValue::try_from(Value::from(0u32)).unwrap());
        }
        client.update_profile(&prof.path, &raw)?;
        log_change("hotspot", name, "changed", "");
        Ok(prof.path)
    } else {
        let raw = wifi::hotspot_profile_raw(name, password, band, iface);
        let path = client.add_connection(&raw)?;
        log_change("hotspot", name, "created", "");
        Ok(path)
    }
}

pub fn hotspot_password(client: &mut NmClient, snap: &NetworkSnapshot) -> String {
    let Some(prof) = hotspot_state(snap).profile else {
        return String::new();
    };
    client
        .get_secrets(&prof.path, "802-11-wireless-security", false)
        .ok()
        .and_then(|m| {
            m.get("802-11-wireless-security")
                .and_then(|s| s.get("psk"))
                .and_then(nm::val_str)
        })
        .unwrap_or_default()
}

pub fn hotspot_on(
    client: &mut NmClient,
    snap: &NetworkSnapshot,
    keep_seconds: u32,
) -> Result<Option<PendingChange>, NmError> {
    let st = hotspot_state(snap);
    if !st.capable || !st.why.is_empty() {
        return Err(NmError::new(
            "Invalid",
            if st.why.is_empty() {
                "No Wi-Fi adapter can be a hotspot here."
            } else {
                st.why.as_str()
            },
        ));
    }
    let Some(prof) = st.profile else {
        return Err(NmError::new("Invalid", "Set the hotspot's name and password first."));
    };
    let Some(dev) = st.device else {
        return Err(NmError::new("Invalid", "This computer has no Wi-Fi adapter."));
    };
    let (cp, why) = if dev.primary {
        create_checkpoint(client, &[dev.path.clone()], keep_seconds, 0)?
    } else {
        (None, String::new())
    };
    if let Err(e) = client.activate(&prof.path, &dev.path, K::NO_PATH) {
        if let Some(ref c) = cp {
            let _ = client.checkpoint_rollback(c);
        }
        return Err(e);
    }
    log_change("hotspot", &prof.id, "on", if cp.is_some() { "checkpoint" } else { "" });
    if dev.primary {
        Ok(Some(PendingChange {
            profile_path: Some(prof.path),
            profile_id: "Mobile hotspot".to_string(),
            before_raw: None,
            device_path: Some(dev.path),
            checkpoint: cp,
            active: true,
            is_disable: false,
            is_reset: false,
            is_hotspot: true,
            previous_profile: dev.connection,
            reset_backup_dir: None,
            reset_created: Vec::new(),
            reset_before_profiles: Vec::new(),
            note: why,
            done: None,
        }))
    } else {
        Ok(None)
    }
}

pub fn hotspot_off(client: &mut NmClient, snap: &NetworkSnapshot) -> Result<(), NmError> {
    let st = hotspot_state(snap);
    if !st.on {
        return Ok(());
    }
    if let Some(ac) = st
        .device
        .as_ref()
        .and_then(|d| d.active.as_deref())
        .or_else(|| st.profile.as_ref().and_then(|p| p.active.as_deref()))
    {
        client.deactivate(ac)?;
        let pid = st.profile.as_ref().map(|p| p.id.as_str()).unwrap_or("Hotspot");
        log_change("hotspot", pid, "off", "");
    }
    Ok(())
}

pub fn forget_profile(client: &mut NmClient, profile_path: &str) -> Result<(), NmError> {
    let raw = client.get_settings(profile_path)?;
    let id = raw
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let uuid = raw
        .get("connection")
        .and_then(|c| c.get("uuid"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let _ = save_backup(&uuid, &raw);
    client.delete_profile(profile_path)?;
    log_change("forget", &id, "deleted", "");
    Ok(())
}

pub fn hotspot_state(snap: &NetworkSnapshot) -> HotspotState {
    let dev = snap.devices.iter().find(|d| d.kind == "wifi").cloned();
    let prof = snap
        .profiles
        .iter()
        .find(|p| p.kind == "wifi" && p.hotspot)
        .cloned();
    let on = dev
        .as_ref()
        .map(|d| d.state == K::ACTIVATED && d.wifi_mode == K::WIFI_MODE_AP)
        .unwrap_or(false)
        || prof
            .as_ref()
            .and_then(|p| p.active_state)
            .map(|s| s == K::AC_ACTIVATED)
            .unwrap_or(false);
    let capable = dev.as_ref().map(|d| d.ap_capable).unwrap_or(false);
    let why = if !snap.running {
        "NetworkManager is not running.".to_string()
    } else if dev.is_none() {
        "This computer has no Wi-Fi adapter.".to_string()
    } else if !capable {
        "This Wi-Fi adapter does not support access point (hotspot) mode.".to_string()
    } else if !snap.wireless.hardware {
        "The Wi-Fi radio is turned off by a switch or key.".to_string()
    } else if !snap.wireless.enabled {
        "Turn Wi-Fi on to use the mobile hotspot.".to_string()
    } else {
        String::new()
    };
    let share_from = snap
        .devices
        .iter()
        .find(|d| d.primary && (!on || dev.as_ref().map(|w| w.path != d.path).unwrap_or(true)))
        .cloned();
    let clients = if on {
        dev.as_ref()
            .map(|d| linkinfo::hotspot_clients(&d.iface))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    HotspotState {
        device: dev,
        profile: prof,
        on,
        capable,
        why,
        share_from,
        clients,
    }
}

pub fn hotspot_tier(snap: &NetworkSnapshot) -> (&'static str, String) {
    let st = hotspot_state(snap);
    if let Some(ref d) = st.device {
        if d.primary {
            return (
                "red",
                format!(
                    "This Wi-Fi adapter carries the connection \"{}\". Starting a hotspot disconnects it. You get 30 seconds to keep the hotspot.",
                    if d.connection_id.is_empty() { &d.iface } else { &d.connection_id }
                ),
            );
        }
    }
    ("none", String::new())
}

pub fn reset_plan(snap: &NetworkSnapshot) -> ResetPlan {
    let delete: Vec<ProfileSummary> = snap
        .profiles
        .iter()
        .filter(|p| p.kind != "loopback")
        .cloned()
        .collect();
    let fresh: Vec<Device> = snap
        .devices
        .iter()
        .filter(|d| d.kind == "ethernet")
        .cloned()
        .collect();
    let passwords: Vec<String> = delete
        .iter()
        .filter(|p| p.needs_secret)
        .map(|p| p.id.clone())
        .collect();
    let steps = vec![
        format!(
            "every saved connection is deleted ({}), Wi-Fi keys included",
            delete.len()
        ),
        format!(
            "each Ethernet adapter gets a fresh automatic (DHCP) connection ({})",
            fresh.len()
        ),
        "Wi-Fi and mobile broadband are turned on (airplane mode off)".to_string(),
        "every soft kernel radio block (rfkill) is cleared; the shell's airplane snapshot is dropped".to_string(),
        "every adapter connects automatically again (Disable is undone)".to_string(),
        "the proxy is turned off".to_string(),
    ];
    ResetPlan {
        steps,
        delete,
        fresh,
        passwords,
    }
}

pub fn passwords_text(names: &[String]) -> String {
    if names.is_empty() {
        return "None of the deleted connections store a password or key.".to_string();
    }
    let shown = names.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
    let extra = if names.len() > 6 { " …" } else { "" };
    format!("Passwords will be asked again for: {shown}{extra}. Passwords and keys are never kept in the saved copy, so a later restore brings these connections back without them as well.")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResetManifestProfile {
    uuid: String,
    id: String,
    file: String,
    needs_secret: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResetManifest {
    time: u64,
    profiles: Vec<ResetManifestProfile>,
    wireless_enabled: bool,
    wwan_enabled: bool,
    autoconnect: HashMap<String, bool>,
    rfkill_soft_before: Vec<u32>,
}

pub fn network_reset(
    client: &mut NmClient,
    snap: &NetworkSnapshot,
    seconds: u32,
) -> Result<PendingChange, NmError> {
    if let Some(why) = gate::gate() {
        return Err(NmError::new("Refused", why));
    }
    let pl = reset_plan(snap);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup_dir = data_folder().join("backup").join(format!("reset-{ts}"));
    let _ = fs::create_dir_all(&backup_dir);

    let rfkill_soft_before: Vec<u32> = read_rfkill_radios(None)
        .into_iter()
        .filter(|r| r.soft)
        .map(|r| r.idx)
        .collect();
    let mut manifest = ResetManifest {
        time: ts,
        profiles: Vec::new(),
        wireless_enabled: snap.wireless.enabled,
        wwan_enabled: snap.wwan.enabled,
        autoconnect: snap
            .devices
            .iter()
            .filter(|d| d.managed)
            .map(|d| (d.path.clone(), d.autoconnect))
            .collect(),
        rfkill_soft_before,
    };

    let mut before_profiles: Vec<RawProfile> = Vec::new();
    for p in &pl.delete {
        if let Ok(raw) = client.get_settings(&p.path) {
            let safe_uuid: String = p
                .uuid
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            let fname = format!("{}.json", if safe_uuid.is_empty() { "profile" } else { &safe_uuid });
            let safe_json = nm::raw_profile_to_safe_json(&raw);
            let _ = fs::write(
                backup_dir.join(&fname),
                serde_json::to_string_pretty(&safe_json).unwrap_or_default(),
            );
            manifest.profiles.push(ResetManifestProfile {
                uuid: p.uuid.clone(),
                id: p.id.clone(),
                file: fname,
                needs_secret: p.needs_secret,
            });
            before_profiles.push(raw);
        }
    }
    let _ = fs::write(
        backup_dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    );

    let dev_paths: Vec<String> = snap
        .devices
        .iter()
        .filter(|d| d.managed && d.kind != "loopback")
        .map(|d| d.path.clone())
        .collect();
    let (cp, why) = create_checkpoint(client, &dev_paths, seconds, K::CP_DELETE_NEW_CONNECTIONS)?;

    for p in &pl.delete {
        let _ = client.delete_profile(&p.path);
    }
    let mut created = Vec::new();
    for (idx, d) in pl.fresh.iter().enumerate() {
        let mut raw: RawProfile = HashMap::new();
        let mut conn = HashMap::new();
        conn.insert(
            "id".into(),
            OwnedValue::try_from(Value::from(format!("Wired connection {}", idx + 1))).unwrap(),
        );
        conn.insert(
            "type".into(),
            OwnedValue::try_from(Value::from("802-3-ethernet")).unwrap(),
        );
        conn.insert(
            "interface-name".into(),
            OwnedValue::try_from(Value::from(d.iface.as_str())).unwrap(),
        );
        conn.insert(
            "autoconnect".into(),
            OwnedValue::try_from(Value::from(true)).unwrap(),
        );
        raw.insert("connection".into(), conn);
        let mut ip4 = HashMap::new();
        ip4.insert(
            "method".into(),
            OwnedValue::try_from(Value::from("auto")).unwrap(),
        );
        raw.insert("ipv4".into(), ip4);
        let mut ip6 = HashMap::new();
        ip6.insert(
            "method".into(),
            OwnedValue::try_from(Value::from("auto")).unwrap(),
        );
        raw.insert("ipv6".into(), ip6);
        if let Ok(path) = client.add_connection(&raw) {
            created.push(path);
        }
        let _ = client.set_autoconnect(&d.path, true);
    }
    if !gate::in_harness() {
        for r in read_rfkill_radios(None) {
            if r.soft {
                let _ = Command::new("rfkill")
                    .args(["unblock", &r.idx.to_string()])
                    .status();
            }
        }
        let _ = fs::remove_file(rfkill_snapshot_path());
    }
    let _ = client.set_root_bool("WirelessEnabled", true);
    let _ = client.set_root_bool("WwanEnabled", true);
    let _ = proxy::write(&proxy::ProxyConfig::default());
    log_change("network reset", "all", "done", "");
    Ok(PendingChange {
        profile_path: None,
        profile_id: "Network reset".to_string(),
        before_raw: None,
        device_path: None,
        checkpoint: cp,
        active: true,
        is_disable: false,
        is_reset: true,
        is_hotspot: false,
        previous_profile: None,
        reset_backup_dir: Some(backup_dir),
        reset_created: created,
        reset_before_profiles: before_profiles,
        note: why,
        done: None,
    })
}

/// Restore profiles, radio switches, autoconnect, and rfkill state from a reset backup directory.
pub fn restore_reset_backup(
    client: &mut NmClient,
    folder: &std::path::Path,
    created: &[String],
    in_memory_profiles: &[RawProfile],
) -> Result<usize, NmError> {
    if let Some(why) = gate::gate() {
        return Err(NmError::new("Refused", why));
    }
    for path in created {
        let _ = client.delete_profile(path);
    }
    let mut existing_uuids: Vec<String> = Vec::new();
    if let Ok(paths) = client.profiles() {
        for pp in paths {
            if let Ok(raw) = client.get_settings(&pp) {
                if let Some(u) = raw
                    .get("connection")
                    .and_then(|c| c.get("uuid"))
                    .and_then(nm::val_str)
                {
                    existing_uuids.push(u);
                }
            }
        }
    }
    let mut added = 0usize;
    if !in_memory_profiles.is_empty() {
        for raw in in_memory_profiles {
            let uuid = raw
                .get("connection")
                .and_then(|c| c.get("uuid"))
                .and_then(nm::val_str)
                .unwrap_or_default();
            if !uuid.is_empty() && existing_uuids.contains(&uuid) {
                continue;
            }
            if client.add_connection(raw).is_ok() {
                added += 1;
            }
        }
    }
    if let Ok(txt) = fs::read_to_string(folder.join("manifest.json")) {
        if let Ok(man) = serde_json::from_str::<ResetManifest>(&txt) {
            if in_memory_profiles.is_empty() {
                for p in &man.profiles {
                    if !p.uuid.is_empty() && existing_uuids.contains(&p.uuid) {
                        continue;
                    }
                    if let Ok(ptxt) = fs::read_to_string(folder.join(&p.file)) {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&ptxt) {
                            let raw = nm::json_to_raw_profile(&val);
                            if !raw.is_empty() && client.add_connection(&raw).is_ok() {
                                added += 1;
                            }
                        }
                    }
                }
            }
            let _ = client.set_root_bool("WirelessEnabled", man.wireless_enabled);
            let _ = client.set_root_bool("WwanEnabled", man.wwan_enabled);
            for (dev, ac) in &man.autoconnect {
                let _ = client.set_autoconnect(dev, *ac);
            }
            if !gate::in_harness() {
                for idx in &man.rfkill_soft_before {
                    let _ = Command::new("rfkill")
                        .args(["block", &idx.to_string()])
                        .status();
                }
            }
        }
    }
    log_change(
        "network reset",
        "restore",
        &format!("added {added}"),
        folder
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("backup"),
    );
    Ok(added)
}

/// Apply DNS leak protection (`dns-priority=-50` + `"~."` search domain) onto a VPN `RawProfile`.
pub fn apply_vpn_dns_leak_raw(raw: &mut RawProfile, on: bool) {
    for fam in ["ipv4", "ipv6"] {
        let method = raw
            .get(fam)
            .and_then(|s| s.get("method"))
            .and_then(nm::val_str)
            .unwrap_or_else(|| "auto".to_string());
        if fam == "ipv6" && matches!(method.as_str(), "disabled" | "ignore") {
            continue;
        }
        let sec = raw.entry(fam.to_string()).or_default();
        let mut searches = sec
            .get("dns-search")
            .map(nm::val_str_vec)
            .unwrap_or_default();
        if on {
            if !searches.iter().any(|s| s == "~.") {
                searches.push("~.".to_string());
            }
            sec.insert(
                "dns-priority".into(),
                OwnedValue::try_from(Value::from(-50i32)).unwrap(),
            );
        } else {
            searches.retain(|s| s != "~.");
            sec.insert(
                "dns-priority".into(),
                OwnedValue::try_from(Value::from(0i32)).unwrap(),
            );
        }
        sec.insert(
            "dns-search".into(),
            OwnedValue::try_from(Value::from(searches)).unwrap(),
        );
    }
}

/// Apply Allow local network flag (`user.data["nfua.allow-lan"] = "1"|"0"`) onto a VPN `RawProfile`.
pub fn apply_vpn_allow_lan_raw(raw: &mut RawProfile, on: bool) {
    let sec = raw.entry("user".to_string()).or_default();
    let mut data = sec
        .get("data")
        .map(nm::val_dict_str)
        .unwrap_or_default();
    data.insert("nfua.allow-lan".into(), if on { "1" } else { "0" }.into());
    sec.insert(
        "data".into(),
        OwnedValue::try_from(Value::from(data)).unwrap(),
    );
}

pub fn set_vpn_dns_leak(
    client: &mut NmClient,
    profile_path: &str,
    on: bool,
) -> Result<(), NmError> {
    let mut raw = client.get_settings(profile_path)?;
    let id = raw
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let uuid = raw
        .get("connection")
        .and_then(|c| c.get("uuid"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let _ = save_backup(&uuid, &raw);
    apply_vpn_dns_leak_raw(&mut raw, on);
    client.update_profile(profile_path, &raw)?;
    log_change("vpn dns-leak", &id, if on { "on" } else { "off" }, "");
    Ok(())
}

pub fn set_vpn_allow_lan(
    client: &mut NmClient,
    profile_path: &str,
    on: bool,
) -> Result<(), NmError> {
    let mut raw = client.get_settings(profile_path)?;
    let id = raw
        .get("connection")
        .and_then(|c| c.get("id"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let uuid = raw
        .get("connection")
        .and_then(|c| c.get("uuid"))
        .and_then(nm::val_str)
        .unwrap_or_default();
    let _ = save_backup(&uuid, &raw);
    apply_vpn_allow_lan_raw(&mut raw, on);
    client.update_profile(profile_path, &raw)?;
    log_change("vpn allow-lan", &id, if on { "on" } else { "off" }, "");
    Ok(())
}

/// Enable or disable the VPN Kill Switch via `io.github.nfuaos.Firewall1.SetVpnKillSwitch` (gated + polkit).
pub fn set_vpn_kill_switch(
    client: &mut NmClient,
    enabled: bool,
    profile: Option<&ProfileSummary>,
    allow_lan: bool,
) -> Result<KillSwitchState, NmError> {
    const FW_BUS: &str = "io.github.nfuaos.Firewall1";
    const FW_OBJ: &str = "/io/github/nfuaos/Firewall1";
    const FW_IFACE: &str = "io.github.nfuaos.Firewall1";
    if let Some(why) = gate::gate() {
        return Err(NmError::new("Refused", why));
    }
    let mut opts: HashMap<String, OwnedValue> = HashMap::new();
    let mut vpn_name = "VPN".to_string();
    if enabled {
        let mut ifaces = vec!["tun+".to_string(), "wg+".to_string()];
        let mut endpoints: Vec<String> = Vec::new();
        if let Some(p) = profile {
            if !p.id.is_empty() {
                vpn_name = p.id.clone();
            }
            if !p.interface.is_empty() && !ifaces.contains(&p.interface) {
                ifaces.insert(0, p.interface.clone());
            }
            if !p.device_iface.is_empty() && !ifaces.contains(&p.device_iface) {
                ifaces.insert(0, p.device_iface.clone());
            }
            for part in p.server.split([',', ' ']) {
                let s = part.trim();
                if !s.is_empty() {
                    endpoints.push(s.to_string());
                }
            }
        }
        opts.insert(
            "vpn_name".into(),
            OwnedValue::try_from(Value::from(vpn_name.as_str())).unwrap(),
        );
        opts.insert(
            "allow_lan".into(),
            OwnedValue::try_from(Value::from(allow_lan)).unwrap(),
        );
        opts.insert(
            "interfaces".into(),
            OwnedValue::try_from(Value::from(ifaces)).unwrap(),
        );
        opts.insert(
            "endpoints".into(),
            OwnedValue::try_from(Value::from(endpoints)).unwrap(),
        );
    }
    client.call_firewall_kill_switch(FW_BUS, FW_OBJ, FW_IFACE, enabled, opts)?;
    log_change("vpn kill switch", &vpn_name, if enabled { "on" } else { "off" }, "");
    Ok(kill_switch_state(client))
}

/// Detect VPN file type (`openvpn` or `wireguard`) from extension and content.
pub fn guess_vpn_type(file: &str) -> &'static str {
    let ext = file.to_ascii_lowercase();
    if ext.ends_with(".ovpn") {
        return "openvpn";
    }
    if let Ok(head) = fs::read_to_string(file) {
        if head.contains("[Interface]") && head.contains("PrivateKey") {
            return "wireguard";
        }
        if head.contains("\nremote ")
            || head.trim_start().starts_with("remote ")
            || head.contains("<ca>")
            || head.contains("\ndev tun")
        {
            return "openvpn";
        }
    }
    "wireguard"
}

pub fn vpn_import_file(file: &str) -> Result<String, String> {
    if let Some(why) = gate::gate() {
        return Err(why);
    }
    if !std::path::Path::new(file).is_file() {
        return Err(format!("The file {file} was not found."));
    }
    let vpn_type = guess_vpn_type(file);
    let out = Command::new("nmcli")
        .args(["connection", "import", "type", vpn_type, "file", file])
        .output()
        .map_err(|e| format!("Could not run nmcli: {e}"))?;
    if out.status.success() {
        log_change("vpn import", file, "imported", vpn_type);
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            "VPN import failed".to_string()
        } else {
            err
        })
    }
}

pub fn kill_switch_state(client: &mut NmClient) -> KillSwitchState {
    const FW_BUS: &str = "io.github.nfuaos.Firewall1";
    const FW_OBJ: &str = "/io/github/nfuaos/Firewall1";
    const FW_IFACE: &str = "io.github.nfuaos.Firewall1";
    if !client.has_service(FW_BUS) {
        return KillSwitchState::default();
    }
    let mut ks = KillSwitchState {
        available: true,
        allow_lan: true,
        ..Default::default()
    };
    if let Ok(raw) = client.call_service_str(FW_BUS, FW_OBJ, FW_IFACE, "GetVpnKillSwitch", None, false)
    {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            ks.active = v.get("active").and_then(|x| x.as_bool()).unwrap_or(false);
            ks.allow_lan = v.get("allow_lan").and_then(|x| x.as_bool()).unwrap_or(true);
            ks.vpn_name = v
                .get("vpn_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
        }
    }
    ks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wifi_and_hotspot_profile_builders() {
        let wp = wifi::new_profile_raw("HomeNet", "wpa-psk", "supersecret", true, true);
        assert_eq!(
            wp.get("connection").and_then(|c| c.get("type")).and_then(nm::val_str).as_deref(),
            Some("802-11-wireless")
        );
        assert_eq!(
            wp.get("802-11-wireless").and_then(|w| w.get("hidden")).and_then(nm::val_bool),
            Some(true)
        );
        assert_eq!(
            wp.get("802-11-wireless-security").and_then(|s| s.get("key-mgmt")).and_then(nm::val_str).as_deref(),
            Some("wpa-psk")
        );

        let hp = wifi::hotspot_profile_raw("MyHotspot", "pass12345", "bg", "wlan0");
        assert_eq!(
            hp.get("802-11-wireless").and_then(|w| w.get("mode")).and_then(nm::val_str).as_deref(),
            Some("ap")
        );
        assert_eq!(
            hp.get("ipv4").and_then(|w| w.get("method")).and_then(nm::val_str).as_deref(),
            Some("shared")
        );
    }

    #[test]
    fn test_vpn_dns_leak_and_allow_lan_raw_transforms() {
        let mut raw: RawProfile = HashMap::new();
        raw.insert("ipv4".into(), HashMap::new());
        apply_vpn_dns_leak_raw(&mut raw, true);
        assert_eq!(
            raw.get("ipv4").and_then(|s| s.get("dns-priority")).and_then(nm::val_i32),
            Some(-50)
        );
        assert_eq!(
            raw.get("ipv4").and_then(|s| s.get("dns-search")).map(nm::val_str_vec),
            Some(vec!["~.".to_string()])
        );
        apply_vpn_dns_leak_raw(&mut raw, false);
        assert_eq!(
            raw.get("ipv4").and_then(|s| s.get("dns-priority")).and_then(nm::val_i32),
            Some(0)
        );
        assert!(raw.get("ipv4").and_then(|s| s.get("dns-search")).map(nm::val_str_vec).unwrap().is_empty());

        apply_vpn_allow_lan_raw(&mut raw, false);
        assert_eq!(
            raw.get("user").and_then(|s| s.get("data")).map(nm::val_dict_str).and_then(|m| m.get("nfua.allow-lan").cloned()).as_deref(),
            Some("0")
        );
        apply_vpn_allow_lan_raw(&mut raw, true);
        assert_eq!(
            raw.get("user").and_then(|s| s.get("data")).map(nm::val_dict_str).and_then(|m| m.get("nfua.allow-lan").cloned()).as_deref(),
            Some("1")
        );
    }

    #[test]
    fn test_rfkill_sysfs_reader() {
        let dir = std::env::temp_dir().join(format!("nfua-rfkill-test-{}", std::process::id()));
        let r0 = dir.join("class/rfkill/rfkill0");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&r0).unwrap();
        fs::write(r0.join("index"), "0\n").unwrap();
        fs::write(r0.join("type"), "wlan\n").unwrap();
        fs::write(r0.join("name"), "phy0\n").unwrap();
        fs::write(r0.join("soft"), "1\n").unwrap();
        fs::write(r0.join("hard"), "0\n").unwrap();

        let list = read_rfkill_radios(Some(dir.to_str().unwrap()));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].idx, 0);
        assert_eq!(list[0].kind, "wlan");
        assert!(list[0].soft);
        assert!(!list[0].hard);
        let _ = fs::remove_dir_all(&dir);
    }
}
