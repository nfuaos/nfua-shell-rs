//! Enable / Disable safety assessment & D-Bus helper client matching `nfua-devmgr/devctl.py`
//! and `service/devservice.py`.
//!
//! Strictly read-only inside automation sessions (agent-session env, see `agent_gate`) and test harnesses.
//! Never touches sysfs bind/unbind or udev rules directly: all changes go strictly through the
//! polkit-gated system D-Bus helper `io.github.nfuaos.DevMgr1`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use nfua_common_rs::paths;

use crate::hw::Source;

pub const BUS_NAME: &str = "io.github.nfuaos.DevMgr1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/DevMgr1";
pub const IFACE: &str = "io.github.nfuaos.DevMgr1";

pub const REVERT_SECONDS: u32 = 15;
pub const TYPED_WORD: &str = "disable";

pub const DISABLE_WARNING: &str =
    "The device stops working while it is disabled. Disable it now?";
pub const PERSIST_NOTE: &str =
    "It stays disabled after a restart, until you enable it here again. (Booting with the kernel parameter nfua_devmgr.safe skips every disabled device once.)";
pub const READ_ONLY_TIP: &str =
    "Not available: Device Manager does not remove devices or add legacy hardware.";
pub const AGENT_GATE: &str =
    "Started from an automation session: Device Manager only shows the hardware here. To enable or disable a device, open Device Manager from the Start menu or the Run box.";
pub const NOT_INSTALLED: &str =
    "Enable / Disable needs the Device Manager helper (io.github.nfuaos.DevMgr1).";
pub const NO_DRIVER: &str =
    "This device has no driver loaded, so there is nothing to disable.";

const SYSTEM_MOUNTS: &[&str] = &["/", "/boot", "/boot/efi", "/home", "/usr", "/var"];
const GENERIC_BUSES: &[&str] = &["hid", "platform", "pnp", "i2c", "hdaudio"];
const CORE_BUSES: &[&str] = &[
    "cpu",
    "memory",
    "node",
    "acpi",
    "machinecheck",
    "event_source",
    "clockevents",
    "clocksource",
    "container",
    "workqueue",
    "nvmem",
    "soc",
    "virtual",
    "msr",
    "cpuid",
];

#[derive(Debug, Clone)]
pub struct Risk {
    #[cfg_attr(not(test), allow(dead_code))]
    pub kind: String,
    pub text: String,
    pub red: bool,
}

#[derive(Debug, Clone)]
pub struct Assessment {
    pub method: Option<String>,
    pub disabled: bool,
    pub can: bool,
    pub blocked: String,
    pub risks: Vec<Risk>,
    pub revert: bool,
    pub typed: bool,
    pub net_mounts: Vec<(String, String)>,
}

impl Assessment {
    fn blocked(msg: impl Into<String>) -> Self {
        Self {
            method: None,
            disabled: false,
            can: false,
            blocked: msg.into(),
            risks: Vec::new(),
            revert: false,
            typed: false,
            net_mounts: Vec::new(),
        }
    }
}

fn raw_bus_env() -> Option<String> {
    env::var("NFUA_DEVMGR_BUS_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn is_real_system_bus_address(addr: &str) -> bool {
    let trimmed = addr.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("system")
        || trimmed.starts_with("system:")
    {
        return true;
    }
    for entry in trimmed.split(';') {
        let entry = entry.trim();
        let first = entry.split(',').next().unwrap_or("").trim();
        if matches!(
            first,
            "unix:path=/run/dbus/system_bus_socket"
                | "unix:path=/var/run/dbus/system_bus_socket"
                | "/run/dbus/system_bus_socket"
                | "/var/run/dbus/system_bus_socket"
        ) {
            return true;
        }
        if let Some((_, rest)) = entry.split_once(':') {
            for kv in rest.split(',') {
                if let Some(p) = kv.trim().strip_prefix("path=") {
                    let p = p.trim();
                    if p == "/run/dbus/system_bus_socket" || p == "/var/run/dbus/system_bus_socket"
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

pub fn stand_in_bus() -> Option<String> {
    if env::var("NFUA_DEVMGR_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return None;
    }
    if !in_harness() {
        return None;
    }
    let addr = raw_bus_env()?;
    if addr.chars().any(char::is_control) || is_real_system_bus_address(&addr) {
        return None;
    }
    Some(addr)
}

pub fn in_harness() -> bool {
    [
        "NFUA_COMMON_RESTART_TEST",
        "NFUA_NO_BUS",
        "NFUA_HIDDEN_DISPLAY",
        "NFUA_HARNESS",
    ]
    .iter()
    .any(|k| env::var(k).map(|v| !v.is_empty()).unwrap_or(false))
}

pub fn is_automation_session() -> bool {
    if paths::in_automation() {
        return true;
    }
    nfua_common_rs::agent_gate::current_env_is_agent()
        || env::vars_os().any(|(k, v)| {
            !v.is_empty()
                && nfua_common_rs::agent_gate::is_family_env_key(k.as_encoded_bytes())
        })
}

/// Returns `None` when the window may request a change, or `Some(reason)` when gated read-only.
pub fn gate() -> Option<&'static str> {
    if env::var("NFUA_DEVMGR_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some("read-only mode ($NFUA_DEVMGR_READONLY): nothing is changed");
    }
    if let Some(addr) = raw_bus_env() {
        if !in_harness() {
            if is_automation_session() {
                return Some(AGENT_GATE);
            }
            return Some(
                "stand-in bus ($NFUA_DEVMGR_BUS_ADDRESS) is only allowed inside a test harness",
            );
        }
        if addr.chars().any(char::is_control) || is_real_system_bus_address(&addr) {
            return Some("stand-in bus ($NFUA_DEVMGR_BUS_ADDRESS) cannot point to the system bus");
        }
        return None;
    }
    if in_harness() {
        return Some("inside a test harness only the stand-in helper may be changed");
    }
    if is_automation_session() {
        return Some(AGENT_GATE);
    }
    None
}

// ---------------------------------------------------------------------------
// Machine safety assessment (pure unprivileged read-only)
// ---------------------------------------------------------------------------

pub struct Machine {
    src: Source,
}

impl Machine {
    pub fn from_source(src: &Source) -> Self {
        Self { src: src.clone() }
    }

    #[cfg(test)]
    pub fn from_root(root: PathBuf) -> Self {
        Self {
            src: Source::new(root),
        }
    }

    fn norm(&self, devpath: &str) -> Result<String, String> {
        let d = devpath.strip_prefix("/sys").unwrap_or(devpath);
        if !d.starts_with("/devices/")
            || d.len() > 1024
            || d.contains("/../")
            || d.contains("/./")
            || !d
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/:._+@-".contains(&b))
        {
            return Err(format!("not a device path under /sys/devices: {devpath}"));
        }
        let Some(r) = self.src.realpath_sys(&format!("/sys{d}")) else {
            return Err(format!("no such device: {d}"));
        };
        if !r.starts_with("/devices/") || !self.src.path(&format!("/sys{r}")).is_dir() {
            return Err(format!("no such device: {d}"));
        }
        Ok(r)
    }

    fn bus(&self, devpath: &str) -> String {
        self.src.link_name(&format!("/sys{devpath}/subsystem"))
    }

    fn driver(&self, devpath: &str) -> String {
        self.src.link_name(&format!("/sys{devpath}/driver"))
    }

    fn class_devices(&self, cls: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for name in self.src.listdir(&format!("/sys/class/{cls}")) {
            if let Some(r) = self.src.realpath_sys(&format!("/sys/class/{cls}/{name}")) {
                out.push((name, r));
            }
        }
        out
    }

    fn parent_device(&self, devpath: &str) -> String {
        if let Some(r) = self.src.realpath_sys(&format!("/sys{devpath}/device")) {
            if r != devpath {
                return r;
            }
        }
        let up = parent_dir(devpath);
        let base = up.rsplit('/').next().unwrap_or("");
        if matches!(base, "drm" | "sound" | "net" | "input" | "block") {
            parent_dir(&up)
        } else {
            up
        }
    }

    fn mounts_full(&self) -> Vec<(String, String, String, String)> {
        let mut out = Vec::new();
        let text = self.src.read_large("/proc/self/mountinfo").unwrap_or_default();
        for line in text.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 {
                continue;
            }
            let Some(dash) = f.iter().position(|&t| t == "-") else {
                continue;
            };
            let mp = f[4].replace("\\040", " ");
            let mm = f[2].to_string();
            let fstype = f.get(dash + 1).copied().unwrap_or("").to_string();
            let src = f.get(dash + 2).copied().unwrap_or("").to_string();
            out.push((mp, mm, src, fstype));
        }
        out
    }

    fn block_device(&self, majmin: &str) -> Option<String> {
        let r = self
            .src
            .realpath_sys(&format!("/sys/dev/block/{majmin}"))?;
        if r.starts_with("/devices/") && !r.contains("/virtual/") {
            Some(r)
        } else {
            None
        }
    }

    fn swaps(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mounts = self.mounts_full();
        let text = self.src.read("/proc/swaps").unwrap_or_default();
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            let Some(&name) = f.first() else { continue };
            if f.get(1) == Some(&"partition") {
                for (cls_name, d) in self.class_devices("block") {
                    if format!("/dev/{cls_name}") == name && !d.contains("/virtual/") {
                        out.push((d, name.to_string()));
                    }
                }
                continue;
            }
            let mut best: Option<(&str, &str)> = None;
            for (mp, mm, _, _) in &mounts {
                let pre = format!("{}/", mp.trim_end_matches('/'));
                if (name == mp || name.starts_with(&pre))
                    && best.map(|(b, _)| mp.len() > b.len()).unwrap_or(true)
                {
                    best = Some((mp.as_str(), mm.as_str()));
                }
            }
            if let Some((_, mm)) = best {
                if let Some(d) = self.block_device(mm) {
                    out.push((d, name.to_string()));
                }
            }
        }
        out
    }

    fn critical(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (mp, mm, src, _) in self.mounts_full() {
            if SYSTEM_MOUNTS.contains(&mp.as_str()) {
                if let Some(d) = self.block_device(&mm) {
                    let lbl = if mp == "/" {
                        "the system drive /"
                    } else {
                        mp.as_str()
                    };
                    out.push((d, format!("it holds {lbl} ({src})")));
                }
            }
        }
        for (d, name) in self.swaps() {
            out.push((d, format!("it holds the active swap {name}")));
        }
        let mut seen = HashSet::new();
        for (name, d) in self.class_devices("drm") {
            if name.contains('-') && self.src.attr(&d, "status").as_deref() == Some("connected") {
                let card = parent_dir(&d);
                let gpu = self.parent_device(&card);
                if seen.insert(gpu.clone()) {
                    out.push((gpu, "it drives the screen (the X display runs on it)".into()));
                }
            }
        }
        for name in self.src.listdir("/sys/bus/pci/devices") {
            if let Some(d) = self.src.realpath_sys(&format!("/sys/bus/pci/devices/{name}")) {
                if !seen.contains(&d)
                    && self.src.attr(&d, "boot_vga").as_deref() == Some("1")
                    && !self.driver(&d).is_empty()
                {
                    seen.insert(d.clone());
                    out.push((d, "it drives the screen (the X display runs on it)".into()));
                }
            }
        }
        out
    }

    fn udev_props(&self, key: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        if let Some(txt) = self.src.read(&format!("/run/udev/data/{key}")) {
            for line in txt.lines() {
                if let Some(rest) = line.strip_prefix("E:") {
                    if let Some((k, v)) = rest.split_once('=') {
                        out.insert(k.to_string(), v.to_string());
                    }
                }
            }
        }
        out
    }

    fn inputs_detailed(&self) -> Vec<(String, &'static str, String, bool, String)> {
        let mut out = Vec::new();
        for (name, d) in self.class_devices("input") {
            if !name.starts_with("input") {
                continue;
            }
            let pr = self.udev_props(&format!("+input:{name}"));
            let nm = self
                .src
                .attr(&d, "name")
                .map(|s| crate::hw::sanitize_hw_str(s.trim_matches('"')))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| name.clone());
            let is_bt = pr.get("ID_BUS").map(String::as_str) == Some("bluetooth")
                || self
                    .src
                    .attr(&d, "id/bustype")
                    .as_deref()
                    .map(|v| v.trim().eq_ignore_ascii_case("0005"))
                    .unwrap_or(false);
            let phys = pr
                .get("PHYS")
                .map(|s| s.trim_matches('"').to_string())
                .or_else(|| self.src.attr(&d, "phys"))
                .unwrap_or_default();
            if pr.get("ID_INPUT_KEYBOARD").map(String::as_str) == Some("1") {
                out.push((d.clone(), "keyboard", nm.clone(), is_bt, phys.clone()));
            }
            if pr.get("ID_INPUT_MOUSE").map(String::as_str) == Some("1")
                || pr.get("ID_INPUT_TOUCHPAD").map(String::as_str) == Some("1")
            {
                out.push((d, "mouse", nm, is_bt, phys));
            }
        }
        out
    }

    fn bluetooth_adapters_under(&self, devpath: &str, pre: &str) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        for (name, p) in self.class_devices("bluetooth") {
            if p == devpath || p.starts_with(pre) {
                let addr = self
                    .src
                    .attr(&p, "address")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                out.push((name, p, addr));
            }
        }
        out
    }

    fn has_bluetooth_child(&self, devpath: &str) -> bool {
        let bus = self.bus(devpath);
        if bus == "bluetooth" {
            return true;
        }
        if bus == "usb" {
            if self.src.attr(devpath, "bDeviceClass").as_deref() == Some("e0") {
                return true;
            }
            for child in self.src.listdir(&format!("/sys{devpath}")) {
                let cp = format!("{devpath}/{child}");
                if self.src.attr(&cp, "bInterfaceClass").as_deref() == Some("e0")
                    && self.src.attr(&cp, "bInterfaceSubClass").as_deref() == Some("01")
                    && self.src.attr(&cp, "bInterfaceProtocol").as_deref() == Some("01")
                {
                    return true;
                }
            }
        }
        false
    }

    fn bt_input_matches_device(
        &self,
        devpath: &str,
        pre: &str,
        bt_hcis: &[(String, String, String)],
        all_hcis: &[(String, String, String)],
        phys: &str,
    ) -> bool {
        if bt_hcis.is_empty() {
            return self.has_bluetooth_child(devpath);
        }
        let phys_low = phys.to_ascii_lowercase();
        if phys_low.is_empty() {
            return true;
        }
        // Match against adapters hosted under `devpath` (MAC address or hciN prefix).
        for (hci_name, _, addr) in bt_hcis {
            let hci_low = hci_name.to_ascii_lowercase();
            if (!addr.is_empty() && phys_low.contains(addr))
                || phys_low.starts_with(&format!("{hci_low}:"))
                || phys_low == hci_low
            {
                return true;
            }
        }
        // If `phys` explicitly names a *different* host Bluetooth adapter, don't false-positive.
        let targets_other_adapter = all_hcis.iter().any(|(hci_name, hci_p, addr)| {
            if hci_p == devpath || hci_p.starts_with(pre) {
                return false;
            }
            let hci_low = hci_name.to_ascii_lowercase();
            (!addr.is_empty() && phys_low.contains(addr))
                || phys_low.starts_with(&format!("{hci_low}:"))
                || phys_low == hci_low
        });
        !targets_other_adapter
    }

    fn default_ifaces(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        if let Some(txt) = self.src.read("/proc/net/route") {
            for line in txt.lines().skip(1) {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() > 2 && f[1] == "00000000" {
                    out.insert(f[0].to_string());
                }
            }
        }
        out
    }

    fn net_mounts(&self) -> Vec<(String, String)> {
        self.mounts_full()
            .into_iter()
            .filter(|(_, _, _, fs)| {
                matches!(
                    fs.as_str(),
                    "cifs" | "smb3" | "nfs" | "nfs4" | "sshfs" | "fuse.sshfs"
                )
            })
            .map(|(mp, _, src, _)| (mp, src))
            .collect()
    }

    fn risks(&self) -> Vec<(String, &'static str, String, bool, bool, String)> {
        let mut out = Vec::new();
        for (d, kind, name, is_bt, phys) in self.inputs_detailed() {
            out.push((
                d,
                "input",
                format!("the {kind} \"{name}\" stops working"),
                true,
                is_bt,
                phys,
            ));
        }
        let default = self.default_ifaces();
        let nm = self.net_mounts();
        for (name, d) in self.class_devices("net") {
            if d.contains("/virtual/") {
                continue;
            }
            if default.contains(&name) {
                let shares = if nm.is_empty() {
                    String::new()
                } else {
                    let list = nm
                        .iter()
                        .map(|(mp, _)| mp.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(" The network shares {list} hang until it is back.")
                };
                out.push((
                    d,
                    "net",
                    format!(
                        "the network connection {name} goes down: the internet, network shares and other computers on the network go offline.{shares}"
                    ),
                    true,
                    false,
                    String::new(),
                ));
            } else {
                out.push((
                    d,
                    "net",
                    format!("the network adapter {name} goes away"),
                    false,
                    false,
                    String::new(),
                ));
            }
        }
        for (name, d) in self.class_devices("sound") {
            if name.starts_with("card") {
                let cid = self.src.attr(&d, "id").unwrap_or(name);
                out.push((
                    d,
                    "sound",
                    format!("the sound card {cid} goes silent; programs playing on it lose it"),
                    true,
                    false,
                    String::new(),
                ));
            }
        }
        for (mp, mm, src, _) in self.mounts_full() {
            if SYSTEM_MOUNTS.contains(&mp.as_str()) {
                continue;
            }
            if let Some(d) = self.block_device(&mm) {
                out.push((
                    d,
                    "storage",
                    format!(
                        "the drive mounted at {mp} ({src}) is unmounted first; if a program is using it, nothing is disabled and the program is named"
                    ),
                    true,
                    false,
                    String::new(),
                ));
            }
        }
        out
    }

    pub fn disabled_map(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let p = self.src.path("/var/lib/nfua-devmgr/disabled.json");
        if let Ok(txt) = fs::read_to_string(p) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                if let Some(obj) = v.get("disabled").and_then(|d| d.as_object()) {
                    for (k, entry) in obj {
                        let method = entry
                            .get("method")
                            .and_then(|m| m.as_str())
                            .unwrap_or("")
                            .to_string();
                        out.insert(k.clone(), method);
                    }
                }
            }
        }
        out
    }

    fn method(&self, devpath: &str) -> Option<String> {
        let bus = self.bus(devpath);
        if bus == "usb" && self.src.attr(devpath, "authorized").is_some() {
            return Some("usb".into());
        }
        if bus == "pci" {
            return Some("pci".into());
        }
        if bus == "serio" {
            return Some("serio".into());
        }
        if GENERIC_BUSES.contains(&bus.as_str()) {
            return Some("unbind".into());
        }
        None
    }

    pub fn assess(&self, raw_devpath: &str) -> Assessment {
        let devpath = match self.norm(raw_devpath) {
            Ok(p) => p,
            Err(e) => return Assessment::blocked(e),
        };
        let bus = self.bus(&devpath);
        let driver = self.driver(&devpath);
        let dis_map = self.disabled_map();
        let entry_method = dis_map.get(&devpath).cloned();
        let usb_off = bus == "usb" && self.src.attr(&devpath, "authorized").as_deref() == Some("0");
        let disabled = entry_method.is_some() || usb_off;

        let mut out = Assessment {
            method: None,
            disabled,
            can: false,
            blocked: String::new(),
            risks: Vec::new(),
            revert: false,
            typed: false,
            net_mounts: Vec::new(),
        };

        if disabled {
            let m = entry_method
                .filter(|s| !s.is_empty())
                .or_else(|| self.method(&devpath));
            out.can = m.is_some();
            out.method = m;
            if !out.can {
                out.blocked = format!(
                    "Device Manager cannot enable devices on the {} bus.",
                    if bus.is_empty() { "unknown" } else { &bus }
                );
            }
            return out;
        }
        if devpath.contains("/virtual/") {
            out.blocked =
                "This is a virtual device made by the kernel; there is no hardware to disable."
                    .into();
            return out;
        }
        if bus.is_empty() || CORE_BUSES.contains(&bus.as_str()) {
            out.blocked = format!(
                "This is a core system device ({}): Linux cannot switch it off on its own.",
                if bus.is_empty() { "no bus" } else { &bus }
            );
            return out;
        }
        if bus == "pci" {
            let cls = self
                .src
                .attr(&devpath, "class")
                .unwrap_or_else(|| "0x000000".into())
                .to_ascii_lowercase();
            if cls.starts_with("0x06") || cls.starts_with("0x0806") {
                out.blocked = "This is part of the computer's core (a PCI bridge or controller): the devices behind it depend on it.".into();
                return out;
            }
        }
        let pre = format!("{devpath}/");
        for (c, why) in self.critical() {
            if c == devpath {
                out.blocked = format!("This device cannot be disabled: {why}.");
                return out;
            }
            if c.starts_with(&pre) {
                out.blocked = format!(
                    "This device cannot be disabled: a device connected through it is needed to keep this session running ({why})."
                );
                return out;
            }
        }
        let Some(m) = self.method(&devpath) else {
            out.blocked = format!("Device Manager cannot disable devices on the {bus} bus.");
            return out;
        };
        if m != "usb" && driver.is_empty() {
            out.blocked = NO_DRIVER.into();
            return out;
        }
        out.method = Some(m);
        let bt_hcis = self.bluetooth_adapters_under(&devpath, &pre);
        let all_hcis = if bt_hcis.is_empty() {
            Vec::new()
        } else {
            self.class_devices("bluetooth")
                .into_iter()
                .map(|(name, p)| {
                    let addr = self
                        .src
                        .attr(&p, "address")
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    (name, p, addr)
                })
                .collect()
        };
        let mut seen = HashSet::new();
        for (d, kind, text, red, is_bt, phys) in self.risks() {
            let direct = d == devpath || d.starts_with(&pre);
            let bt_match = is_bt
                && self.bt_input_matches_device(&devpath, &pre, &bt_hcis, &all_hcis, &phys);
            if (direct || bt_match) && seen.insert(text.clone()) {
                if kind == "input" {
                    out.revert = true;
                }
                if kind == "storage" {
                    out.typed = true;
                }
                if kind == "net" && red {
                    out.net_mounts = self.net_mounts();
                }
                out.risks.push(Risk {
                    kind: kind.to_string(),
                    text,
                    red,
                });
            }
        }
        out.can = true;
        out
    }
}

/// UI summary tuple: `(enabled, label_word, tooltip, assessment)`.
pub fn action_info(
    src: &Source,
    devpath: Option<&str>,
    helper_installed: Option<bool>,
    working: Option<&str>,
) -> (bool, &'static str, String, Option<Assessment>) {
    let Some(dp) = devpath else {
        return (
            false,
            "Disable",
            "This entry is not a device Linux can switch off.".into(),
            None,
        );
    };
    if !dp.starts_with("/devices/") {
        return (
            false,
            "Disable",
            "This entry is not a device Linux can switch off.".into(),
            None,
        );
    }
    let a = Machine::from_source(src).assess(dp);
    let word = if a.disabled { "Enable" } else { "Disable" };
    if !a.can {
        let tip = a.blocked.clone();
        return (false, word, tip, Some(a));
    }
    if let Some(g) = gate() {
        return (false, word, g.to_string(), Some(a));
    }
    if helper_installed == Some(false) {
        return (false, word, NOT_INSTALLED.to_string(), Some(a));
    }
    if let Some(w) = working {
        return (false, word, format!("Waiting for: {w}"), Some(a));
    }
    let mut tip = if a.disabled {
        "Enable the device.".to_string()
    } else {
        "Disable the device.".to_string()
    };
    if !a.risks.is_empty() && !a.disabled {
        let joined = a
            .risks
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        tip.push_str(&format!(" Warning: {joined}."));
    }
    (true, word, tip, Some(a))
}

// ---------------------------------------------------------------------------
// Native zbus D-Bus helper client (`io.github.nfuaos.DevMgr1` + compat check)
// ---------------------------------------------------------------------------

pub struct HelperClient;

impl HelperClient {
    fn connect() -> Result<zbus::blocking::Connection, String> {
        if let Some(g) = gate() {
            return Err(g.into());
        }
        if let Some(addr) = stand_in_bus() {
            let builder = zbus::blocking::connection::Builder::address(addr.as_str())
                .map_err(|e| format!("Invalid bus address: {e}"))?;
            return builder
                .build()
                .map_err(|e| format!("Could not connect to stand-in bus: {e}"));
        }
        zbus::blocking::Connection::system()
            .map_err(|e| format!("Could not connect to system D-Bus: {e}"))
    }

    fn resolve_target(
        conn: &zbus::blocking::Connection,
    ) -> Result<(&'static str, &'static str, &'static str), String> {
        let dbus = zbus::blocking::fdo::DBusProxy::new(conn)
            .map_err(|e| format!("DBusProxy: {e}"))?;
        let primary_name: zbus::names::BusName = BUS_NAME.try_into().unwrap();
        if dbus.name_has_owner(primary_name).unwrap_or(false) {
            return Ok((BUS_NAME, OBJ_PATH, IFACE));
        }
        let activatable = dbus.list_activatable_names().unwrap_or_default();
        if activatable.iter().any(|n| n.as_str() == BUS_NAME) {
            return Ok((BUS_NAME, OBJ_PATH, IFACE));
        }
        Err(NOT_INSTALLED.into())
    }

    pub fn is_installed() -> bool {
        if gate().is_some() {
            return false;
        }
        let Ok(conn) = Self::connect() else {
            return false;
        };
        Self::resolve_target(&conn).is_ok()
    }

    pub fn set_device_enabled(
        devpath: &str,
        enabled: bool,
        name: &str,
        revert_after: u32,
        unmount_network: bool,
    ) -> Result<String, String> {
        if let Some(g) = gate() {
            return Err(g.into());
        }
        let conn = Self::connect()?;
        let (bus, obj, iface) = Self::resolve_target(&conn)?;
        let mut opts: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
        opts.insert("name", zbus::zvariant::Value::from(name));
        if unmount_network {
            opts.insert("unmount_network", zbus::zvariant::Value::from(true));
        }
        if revert_after > 0 {
            opts.insert("revert_after", zbus::zvariant::Value::from(revert_after));
        }
        let reply = conn
            .call_method(Some(bus), obj, Some(iface), "SetDeviceEnabled", &(devpath, enabled, opts))
            .map_err(|e| format_dbus_error(&e))?;
        let token: String = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Bad helper reply: {e}"))?;
        Ok(token)
    }

    pub fn keep_change(token: &str) -> Result<(), String> {
        if let Some(g) = gate() {
            return Err(g.into());
        }
        let conn = Self::connect()?;
        let (bus, obj, iface) = Self::resolve_target(&conn)?;
        conn.call_method(Some(bus), obj, Some(iface), "KeepChange", &(token,))
            .map_err(|e| format_dbus_error(&e))?;
        Ok(())
    }

    pub fn revert_now(token: &str) -> Result<(), String> {
        if let Some(g) = gate() {
            return Err(g.into());
        }
        let conn = Self::connect()?;
        let (bus, obj, iface) = Self::resolve_target(&conn)?;
        conn.call_method(Some(bus), obj, Some(iface), "RevertNow", &(token,))
            .map_err(|e| format_dbus_error(&e))?;
        Ok(())
    }
}

fn format_dbus_error(err: &zbus::Error) -> String {
    let s = err.to_string();
    if s.contains("NotAuthorized") {
        "The device was not changed: permission was not given.".into()
    } else if s.contains("Dismissed") {
        "The password prompt was closed: nothing was changed.".into()
    } else if s.contains("AutomationSession") {
        "Changes are refused in a window started from an automation session.".into()
    } else if s.contains("ServiceUnknown") || s.contains("NameHasNoOwner") {
        NOT_INSTALLED.into()
    } else {
        s
    }
}

pub fn log_change(what: &str, result: &str, detail: &str) {
    let dir = paths::xdg_base(paths::XdgKind::Data).join("nfua").join("devmgr");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("changes.log");
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let ts = now_timestamp();
    let tail = if detail.is_empty() {
        String::new()
    } else {
        format!("\t{}", detail.replace('\n', " "))
    };
    let _ = writeln!(f, "{ts}\t{what}\t{result}{tail}");
}

fn now_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn parent_dir(p: &str) -> String {
    Path::new(p)
        .parent()
        .map(|pp| pp.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".into())
}
