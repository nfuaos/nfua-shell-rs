//! `io.github.nfuaos.DevMgr1`: switch devices off and on.
//!
//! The display GPU, the system drives and what they hang on are never switched off
//! (`safety::hard_block`). A keyboard or mouse comes back by itself unless the change is kept.
//! A device that stays off is recorded in `disabled.json` and in one udev rules file; booting
//! with `nfua_devmgr.safe` (or `nfua-devmgr.safe`) skips that file once.
//!
//! When the graphics driver is switched to the other family, the two files that only work with the
//! vendor's driver step aside, and come back when it does.

use super::{alias, args, brief, method, not_supported, Access, Info, Method, Options, Prepared, Reply, Service};
use crate::error::{HelperError, Kind, Result};
use crate::polkit::{AuditLog, Caller};
use crate::runner::{Runner, Tool};
use crate::safety::{self, attr, link_name};
use crate::store::{self, Change};
use crate::{read_optional, Config};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use zbus::message::Body;
use zbus::zvariant::OwnedValue;

const READ: &str = "io.github.nfuaos.devmgr.read";
const CHANGE: &str = "io.github.nfuaos.devmgr.change";

pub static INFO: Info = Info {
    key: "devmgr",
    iface: "io.github.nfuaos.DevMgr1",
    path: "/io/github/nfuaos/DevMgr1",
    state_dir: "nfua-devmgr",
    methods: METHODS,
    signals: super::CHANGED,
    properties: &[],
};

type Sig = &'static [(&'static str, &'static str)];
const SWITCH: Sig = &[("devpath", "s"), ("enabled", "b"), ("options", "a{sv}")];
const TOKEN: Sig = &[("token", "s")];

const METHODS: &[Method] = &[
    method("GetState", &[], &[("state", "s")]),
    method("SetDeviceEnabled", SWITCH, TOKEN),
    method("KeepChange", TOKEN, &[]),
    method("RevertNow", TOKEN, &[]),
    method("ApplyDriverSwitch", &[("to_family", "s"), ("options", "a{sv}")], &[("result", "s")]),
    // Additions of this helper.
    alias("SetEnabled", "SetDeviceEnabled", SWITCH, TOKEN),
    alias("RevertPending", "RevertNow", TOKEN, &[]),
];

const RULES: &str = "/etc/udev/rules.d/90-nfua-devmgr-disabled.rules";
const WRITER: &str = "nfua-helperd";
/// Buses whose devices are switched off by releasing them from their driver.
const GENERIC_BUSES: &[&str] = &["hid", "platform", "pnp", "i2c", "hdaudio"];
const NETWORK_FS: &[&str] = &["cifs", "smb3", "nfs", "nfs4", "sshfs", "fuse.sshfs"];
/// A driver name that no driver has: the kernel binds nothing to the device.
const NO_DRIVER: &str = "nfua_disabled";
/// Driver families of `ApplyDriverSwitch`: the vendor's own driver, and the kernel's.
const VENDOR: &str = "nvidia";
const KERNEL: &str = "nouveau";
const ASIDE: &str = "/var/backups/nfua-devmgr";
/// Lets the second card of a two-card computer sleep; only ever moved when hardware setup wrote it.
const SLEEP_CONF: (&str, &str) = ("/etc/X11/xorg.conf.d", "31-nfua-hybrid-gpu-sleep.conf");
const SLEEP_MARK: &str = "# nfua-hwsetup, hybrid GPU sleep";
const UNITS: &str = "/etc/systemd/system";
const LIMIT_UNIT: &str = "gpu-power-limit.service";
const LIMIT_RECORD: &str = "gpu-power-limit.json";
/// Drivers of graphics units that are part of the processor.
const BUILT_IN_GPU: &[&str] = &["i915", "xe", "amdgpu"];

/// Countdown for keyboards and mice when the client asked for none.
const INPUT_REVERT: u32 = 15;

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Off {
    method: String,
    bus: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    time: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    vendor: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    product: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    writer: String,
    #[serde(default)]
    disabled: BTreeMap<String, Off>,
}

#[derive(Debug, Clone)]
struct Pending {
    dev: String,
    off: Off,
    caller: Caller,
}

pub struct DevMgr {
    cfg: Config,
    runner: Arc<dyn Runner>,
    /// Changes waiting for "keep". Held during every change, so the countdown cannot interleave.
    pending: Mutex<HashMap<String, Pending>>,
    /// Length of one "second" of the countdown (shorter in the tests).
    second: Duration,
}

/// True when this boot skips the disabled devices.
pub fn safe_boot(cmdline: &str) -> bool {
    cmdline
        .split_whitespace()
        .map(|w| w.split('=').next().unwrap_or(w).replace('-', "_"))
        .any(|w| w == "nfua_devmgr.safe")
}

fn token() -> Result<String> {
    let mut b = [0u8; 16];
    // SAFETY: the buffer is valid for its whole length.
    let n = unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
    if n != b.len() as isize {
        return Err(HelperError::failed("no random numbers from the kernel"));
    }
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn strict_hex_id(raw: &str, expect_0x: bool) -> String {
    let t = raw.trim().to_ascii_lowercase();
    if expect_0x {
        let Some(rest) = t.strip_prefix("0x") else {
            return String::new();
        };
        if rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_hexdigit()) {
            format!("0x{rest}")
        } else {
            String::new()
        }
    } else if t.len() == 4 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        t
    } else {
        String::new()
    }
}

fn is_bidi_override(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}')
}

fn sanitize_device_name(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' || (n == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if !c.is_control() && !is_bidi_override(c) {
            out.push(c);
        }
    }
    out.chars().take(200).collect::<String>().trim().to_string()
}

fn devices_overlap(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

/// The udev rules that keep the recorded devices off after a restart. Paths, bus names and hex IDs
/// come from validated kernel attributes and contain no quotes or wildcards.
fn rules_text(disabled: &BTreeMap<String, Off>) -> String {
    let mut s = String::from(
        "# Written by the NFUA OS device helper: devices switched off in Device Manager.\n\
         # Boot once with the kernel parameter nfua_devmgr.safe to skip them all.\n\
         ACTION!=\"add|bind\", GOTO=\"nfua_devmgr_end\"\n\
         IMPORT{cmdline}=\"nfua_devmgr.safe\"\n\
         IMPORT{cmdline}=\"nfua-devmgr.safe\"\n\
         ENV{nfua_devmgr.safe}==\"?*\", GOTO=\"nfua_devmgr_end\"\n\
         ENV{nfua-devmgr.safe}==\"?*\", GOTO=\"nfua_devmgr_end\"\n",
    );
    for (dev, off) in disabled {
        let bus = &off.bus;
        let mut guards = String::new();
        if bus == "pci" {
            guards.push_str(", ATTR{boot_vga}!=\"1\"");
            let v = strict_hex_id(&off.vendor, true);
            if !v.is_empty() {
                let _ = write!(guards, ", ATTR{{vendor}}==\"{v}\"");
            }
            let p = strict_hex_id(&off.product, true);
            if !p.is_empty() {
                let _ = write!(guards, ", ATTR{{device}}==\"{p}\"");
            }
        } else if bus == "usb" {
            let v = strict_hex_id(&off.vendor, false);
            if !v.is_empty() {
                let _ = write!(guards, ", ATTR{{idVendor}}==\"{v}\"");
            }
            let p = strict_hex_id(&off.product, false);
            if !p.is_empty() {
                let _ = write!(guards, ", ATTR{{idProduct}}==\"{p}\"");
            }
        }
        let head = format!("SUBSYSTEM==\"{bus}\"{guards}, DEVPATH==\"{dev}\"");
        let unbind = format!("{head}, DRIVER==\"?*\", ATTR{{driver/unbind}}=\"$kernel\"\n");
        let _ = match off.method.as_str() {
            "usb" => writeln!(s, "ACTION==\"add\", {head}, ATTR{{authorized}}=\"0\""),
            "serio" => writeln!(s, "ACTION==\"add\", {head}, ATTR{{drvctl}}=\"none\""),
            "pci" => write!(s, "ACTION==\"add\", {head}, ATTR{{driver_override}}=\"{NO_DRIVER}\"\n{unbind}"),
            _ => write!(s, "{unbind}"),
        };
    }
    s.push_str("LABEL=\"nfua_devmgr_end\"\n");
    s
}

impl DevMgr {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner, pending: Mutex::default(), second: Duration::from_secs(1) }
    }

    #[cfg(test)]
    fn with_second(mut self, d: Duration) -> Self {
        self.second = d;
        self
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn state_dir(&self) -> PathBuf {
        self.cfg.state_dir(INFO.state_dir)
    }

    fn sys(&self, dev: &str, file: &str) -> PathBuf {
        self.cfg.path(&format!("/sys{dev}/{file}"))
    }

    fn load(&self) -> Result<State> {
        let f = self.state_dir().join("disabled.json");
        let text = read_optional(&f).map_err(|e| HelperError::failed(format!("{}: {e}", f.display())))?;
        let Some(text) = text else { return Ok(State::default()) };
        // Never overwrite a record that cannot be read: it lists devices that are off.
        let other = || HelperError::failed("the record of disabled devices was written by another helper version: enable those devices with it first");
        let raw: serde_json::Value = serde_json::from_str(&text).map_err(|_| other())?;
        let empty = raw["disabled"].as_object().is_none_or(|o| o.is_empty());
        if raw["writer"] != WRITER {
            return if empty { Ok(State::default()) } else { Err(other()) };
        }
        serde_json::from_value(raw).map_err(|_| other())
    }

    /// Write the record and the udev rules, both or neither.
    fn save(&self, state: &mut State) -> Result<()> {
        state.writer = WRITER.into();
        store::ensure_dir(&self.state_dir(), 0o755).map_err(|e| HelperError::failed(e.to_string()))?;
        let json = serde_json::to_vec_pretty(state).map_err(|e| HelperError::failed(e.to_string()))?;
        let rules = (!state.disabled.is_empty()).then(|| rules_text(&state.disabled).into_bytes());
        store::apply(&[
            Change { path: self.cfg.path(RULES), content: rules },
            Change::write(self.state_dir().join("disabled.json"), json),
        ])?;
        // udevd also notices the file by itself.
        let _ = self.runner.run(Tool::UdevReload, &["control", "--reload"]);
        Ok(())
    }

    /// How a device is switched off; an error when it cannot be.
    fn method(&self, dev: &str) -> Result<Off> {
        let bus = link_name(&self.cfg, dev, "subsystem").unwrap_or_default();
        let method = match bus.as_str() {
            "usb" if attr(&self.cfg, dev, "authorized").is_some() => "usb",
            "pci" => "pci",
            "serio" => "serio",
            b if GENERIC_BUSES.contains(&b) => "unbind",
            _ => return Err(HelperError::blocked(format!("devices on the {bus} bus cannot be switched off"))),
        };
        if method != "usb" && link_name(&self.cfg, dev, "driver").is_none() {
            return Err(HelperError::invalid("this device has no driver loaded, so there is nothing to disable"));
        }
        let (vendor, product) = match bus.as_str() {
            "pci" => (
                attr(&self.cfg, dev, "vendor").map(|s| strict_hex_id(&s, true)).unwrap_or_default(),
                attr(&self.cfg, dev, "device").map(|s| strict_hex_id(&s, true)).unwrap_or_default(),
            ),
            "usb" => (
                attr(&self.cfg, dev, "idVendor").map(|s| strict_hex_id(&s, false)).unwrap_or_default(),
                attr(&self.cfg, dev, "idProduct").map(|s| strict_hex_id(&s, false)).unwrap_or_default(),
            ),
            _ => (String::new(), String::new()),
        };
        Ok(Off { method: method.into(), bus, name: String::new(), time: store::unix_now(), vendor, product })
    }

    fn switch_off(&self, dev: &str, off: &Off) -> std::io::Result<()> {
        let id = dev.rsplit('/').next().unwrap_or("");
        let unbind = self.sys(dev, "driver/unbind");
        match off.method.as_str() {
            "usb" => store::write_attr(&self.sys(dev, "authorized"), "0"),
            "serio" => store::write_attr(&self.sys(dev, "drvctl"), "none"),
            "pci" => {
                let over = self.sys(dev, "driver_override");
                store::write_attr(&over, NO_DRIVER)?;
                store::write_attr(&unbind, id).inspect_err(|_| {
                    let _ = store::write_attr(&over, "\n");
                })
            }
            _ => store::write_attr(&unbind, id),
        }
    }

    fn switch_on(&self, dev: &str, off: &Off) -> std::io::Result<()> {
        let id = dev.rsplit('/').next().unwrap_or("");
        let probe = self.cfg.path(&format!("/sys/bus/{}/drivers_probe", off.bus));
        match off.method.as_str() {
            "usb" => store::write_attr(&self.sys(dev, "authorized"), "1"),
            "serio" => store::write_attr(&self.sys(dev, "drvctl"), "rescan"),
            "pci" => {
                store::write_attr(&self.sys(dev, "driver_override"), "\n")?;
                store::write_attr(&probe, id)
            }
            _ => store::write_attr(&probe, id),
        }
    }

    /// Does a keyboard, mouse or touchpad hang on this device? Unknown input devices and BLE input via BT controllers count.
    fn has_input(&self, dev: &str) -> bool {
        let is_bt = dev.contains("/bluetooth/")
            || safety::list(&self.cfg.path("/sys/class/bluetooth"))
                .iter()
                .any(|p| safety::sys_real(&self.cfg, p).is_some_and(|d| d == dev || d.starts_with(&format!("{dev}/"))));
        safety::list(&self.cfg.path("/sys/class/input")).iter().any(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.starts_with("input") {
                return false;
            }
            let udev = std::fs::read_to_string(self.cfg.path(&format!("/run/udev/data/+input:{name}")));
            let has_hid_kind = |t: &str| {
                t.lines().any(|l| {
                    matches!(l, "E:ID_INPUT_KEYBOARD=1" | "E:ID_INPUT_MOUSE=1" | "E:ID_INPUT_TOUCHPAD=1")
                })
            };
            let under = safety::sys_real(&self.cfg, p)
                .is_some_and(|d| d == dev || d.starts_with(&format!("{dev}/")));
            if under {
                return match &udev {
                    Err(_) => true,
                    Ok(t) => has_hid_kind(t),
                };
            }
            if is_bt {
                match &udev {
                    Ok(t) if t.lines().any(|l| l == "E:ID_BUS=bluetooth") && has_hid_kind(t) => return true,
                    Err(_)
                        if std::fs::read_to_string(p.join("id/bustype"))
                            .is_ok_and(|b| b.trim().eq_ignore_ascii_case("0005")) =>
                    {
                        return true
                    }
                    _ => {}
                }
            }
            false
        })
    }

    /// Unmount what lives on the device. A drive in use stops the change before anything is off.
    fn unmount(&self, dev: &str, network: bool) -> Result<()> {
        let below = format!("{dev}/");
        let mut points: Vec<String> = safety::mounts(&self.cfg)?
            .iter()
            .filter(|m| {
                (network && NETWORK_FS.contains(&m.fstype.as_str()))
                    || safety::mount_devices(&self.cfg, m).iter().any(|d| d == dev || d.starts_with(&below))
            })
            .map(|m| m.point.clone())
            .collect();
        points.sort_by_key(|p| std::cmp::Reverse(p.len()));
        for (n, p) in points.iter().enumerate() {
            let why = match self.runner.run(Tool::Umount, &["--", p]) {
                Ok(o) if o.ok => continue,
                Ok(o) => o.why(),
                Err(e) => e,
            };
            let before = if n == 0 { String::new() } else { format!(" Already unmounted: {}.", points[..n].join(", ")) };
            return Err(HelperError::new(
                Kind::Busy,
                format!("{p} is in use, so the device was not disabled ({why}).{before}"),
            ));
        }
        Ok(())
    }

    fn pending_file(&self) -> PathBuf {
        self.state_dir().join("pending.json")
    }

    /// Record the countdowns, so a helper that was killed can still bring the devices back.
    fn save_pending(&self, p: &HashMap<String, Pending>) -> Result<()> {
        let map: BTreeMap<&str, &Off> = p.values().map(|x| (x.dev.as_str(), &x.off)).collect();
        let fail = |e: std::io::Error| HelperError::failed(format!("the countdown could not be recorded: {e}"));
        store::ensure_dir(&self.state_dir(), 0o755).map_err(fail)?;
        let content = (!map.is_empty()).then(|| json!(map).to_string().into_bytes());
        store::apply(&[Change { path: self.pending_file(), content }]).map(drop)
    }

    fn disable(self: &Arc<Self>, dev: &str, name: String, revert: u32, network: bool, caller: &Caller) -> Result<String> {
        let mut pending = self.lock();
        // Checked again here: drives may have been mounted while the password was typed.
        safety::hard_block(&self.cfg, dev)?;
        if let Some(p) = pending.values().find(|p| devices_overlap(&p.dev, dev)) {
            if p.dev == dev {
                return Err(HelperError::invalid("this device is already disabled"));
            }
            return Err(HelperError::new(
                Kind::Busy,
                format!("an overlapping device ({}) already has a pending change", p.dev),
            ));
        }
        let mut state = self.load()?;
        if state.disabled.contains_key(dev)
            && !safe_boot(&std::fs::read_to_string(self.cfg.path("/proc/cmdline")).unwrap_or_default())
        {
            return Err(HelperError::invalid("this device is already disabled"));
        }
        let mut off = self.method(dev)?;
        off.name = name;
        let revert = if revert == 0 && self.has_input(dev) { INPUT_REVERT } else { revert };
        self.unmount(dev, network)?;
        let fail = |e: std::io::Error| HelperError::failed(format!("the kernel did not release the device: {e}"));

        if revert == 0 {
            self.switch_off(dev, &off).map_err(fail)?;
            state.disabled.insert(dev.into(), off.clone());
            if let Err(e) = self.save(&mut state) {
                return Err(match self.switch_on(dev, &off) {
                    Ok(()) => e,
                    Err(on) => HelperError::failed(format!("{} The device is off until the next restart: {on}", e.message)),
                });
            }
            return Ok(String::new());
        }
        let t = token()?;
        pending.insert(t.clone(), Pending { dev: dev.into(), off: off.clone(), caller: caller.clone() });
        let off_now = self.save_pending(&pending).and_then(|()| self.switch_off(dev, &off).map_err(fail));
        if let Err(e) = off_now {
            pending.remove(&t);
            let _ = self.save_pending(&pending);
            return Err(e);
        }
        let (me, key, wait): (Weak<Self>, _, _) = (Arc::downgrade(self), t.clone(), self.second * revert);
        std::thread::spawn(move || {
            std::thread::sleep(wait);
            if let Some(me) = me.upgrade() {
                me.expire(&key);
            }
        });
        Ok(t)
    }

    /// The countdown ran out: the device comes back.
    fn expire(&self, token: &str) {
        let mut pending = self.lock();
        let Some(p) = pending.get(token).cloned() else { return };
        let result = self.revert(&mut pending, token);
        let (event, detail) = match &result {
            Ok(()) => ("reverted", String::new()),
            Err(e) => ("failed", e.to_string()),
        };
        let _ = AuditLog::new(&self.state_dir())
            .write(event, &p.caller, "RevertNow", "", &json!({"device": p.dev}), &detail);
    }

    fn revert(&self, pending: &mut HashMap<String, Pending>, token: &str) -> Result<()> {
        let Some(p) = pending.get(token).cloned() else {
            return Err(HelperError::invalid("there is nothing to take back any more"));
        };
        match self.switch_on(&p.dev, &p.off) {
            Ok(()) => {
                pending.remove(token);
                let _ = self.save_pending(pending);
                Ok(())
            }
            Err(e) => {
                // Retain the pending recovery record until re-enable succeeds.
                let _ = self.save_pending(pending);
                Err(HelperError::failed(format!("the device did not come back: {e}")))
            }
        }
    }

    /// A token works only for the user whose change it belongs to.
    fn own(pending: &HashMap<String, Pending>, token: &str, caller: &Caller) -> Result<()> {
        match pending.get(token) {
            Some(p) if p.caller.uid == caller.uid => Ok(()),
            _ => Err(HelperError::invalid("this change is not waiting for an answer")),
        }
    }

    fn keep(&self, token: &str, caller: &Caller) -> Result<()> {
        let mut pending = self.lock();
        Self::own(&pending, token, caller)?;
        let mut state = self.load()?;
        let p = pending[token].clone();
        state.disabled.insert(p.dev, p.off);
        // When this fails the countdown goes on and brings the device back.
        self.save(&mut state)?;
        pending.remove(token);
        let _ = self.save_pending(&pending);
        Ok(())
    }

    fn enable(&self, dev: &str) -> Result<()> {
        let mut pending = self.lock();
        if let Some(t) = pending.iter().find(|(_, p)| p.dev == dev).map(|(t, _)| t.clone()) {
            return self.revert(&mut pending, &t);
        }
        let mut state = self.load()?;
        let Some(off) = state.disabled.remove(dev) else {
            // Switched off by something else: only USB says so clearly.
            if attr(&self.cfg, dev, "authorized").as_deref() == Some("0") {
                return store::write_attr(&self.sys(dev, "authorized"), "1")
                    .map_err(|e| HelperError::failed(format!("the device did not come back: {e}")));
            }
            return Err(HelperError::invalid("this device is not disabled"));
        };
        // Record first: if the device does not come back now, it does at the next restart.
        self.save(&mut state)?;
        if !self.cfg.path(&format!("/sys{dev}")).is_dir() {
            return Ok(());
        }
        self.switch_on(dev, &off).map_err(|e| {
            HelperError::failed(format!("the device is enabled, but comes back only after a restart: {e}"))
        })
    }
}

/// Was the unit on, and through which folders.
#[derive(Debug, Default, Serialize, Deserialize)]
struct LimitRecord {
    #[serde(default)]
    enabled: bool,
    /// Full paths of its links below `UNITS`.
    #[serde(default)]
    wants: Vec<String>,
}

/// `/etc/systemd/system/NAME.wants/gpu-power-limit.service`
fn is_wants(p: &str) -> bool {
    let dir = p.strip_prefix(UNITS).and_then(|r| r.strip_prefix('/')?.strip_suffix(LIMIT_UNIT)?.strip_suffix(".wants/"));
    dir.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.@-".contains(&b)))
}

/// What a driver switch does to files; the links of the unit are handled apart.
#[derive(Default)]
struct Switch {
    files: Vec<Change>,
    actions: Vec<String>,
}

impl DevMgr {
    /// The content of a regular file; links and everything else do not count as there.
    fn regular(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let p = self.cfg.path(path);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_file() => std::fs::read(&p).map(Some).map_err(|e| HelperError::failed(format!("{path}: {e}"))),
            _ => Ok(None),
        }
    }

    fn there(&self, path: &str) -> bool {
        std::fs::symlink_metadata(self.cfg.path(path)).is_ok()
    }

    /// Does a graphics unit of the processor drive the screen, next to the card?
    fn two_cards(&self, card: Option<&str>) -> bool {
        let all = safety::list(&self.cfg.path("/sys/class/drm"));
        let name = |p: &PathBuf| p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        all.iter().any(|p| {
            let n = name(p);
            if !n.strip_prefix("card").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())) {
                return false;
            }
            let Some(dev) = safety::sys_real(&self.cfg, &p.join("device")) else { return false };
            let same = card.is_some_and(|c| c == dev || c.starts_with(&format!("{dev}/")));
            let driver = link_name(&self.cfg, &dev, "driver").unwrap_or_default();
            if same || !BUILT_IN_GPU.contains(&driver.as_str()) {
                return false;
            }
            attr(&self.cfg, &dev, "boot_vga").as_deref() == Some("1")
                || all.iter().filter(|c| name(c).starts_with(&format!("{n}-"))).any(|c| {
                    let is = |f: &str, v: &str| std::fs::read_to_string(c.join(f)).is_ok_and(|t| t.trim() == v);
                    is("status", "connected") || is("enabled", "enabled")
                })
        })
    }

    fn systemctl(&self, words: &[&str]) -> Result<()> {
        match self.runner.run(Tool::Systemctl, words).map_err(HelperError::failed)? {
            o if o.ok => Ok(()),
            o => Err(HelperError::failed(format!("systemctl {}: {}", words[0], o.why()))),
        }
    }

    /// Links of the unit, as full paths.
    fn limit_links(&self) -> Vec<String> {
        safety::list(&self.cfg.path(UNITS))
            .iter()
            .filter_map(|d| d.file_name()?.to_str().filter(|n| n.ends_with(".wants")).map(|n| format!("{UNITS}/{n}/{LIMIT_UNIT}")))
            .filter(|p| is_wants(p) && std::fs::symlink_metadata(self.cfg.path(p)).is_ok_and(|m| m.is_symlink()))
            .collect()
    }

    fn link(&self, paths: &[String]) -> std::io::Result<()> {
        for p in paths.iter().filter(|p| is_wants(p) && !self.there(p)) {
            let f = self.cfg.path(p);
            store::ensure_dir(f.parent().unwrap_or(&self.cfg.root), 0o755)?;
            std::os::unix::fs::symlink(format!("{UNITS}/{LIMIT_UNIT}"), f)?;
        }
        Ok(())
    }

    fn unlink(&self, paths: &[String]) {
        for p in paths.iter().filter(|p| is_wants(p)) {
            let f = self.cfg.path(p);
            if std::fs::symlink_metadata(&f).is_ok_and(|m| m.is_symlink()) {
                let _ = std::fs::remove_file(f);
            }
        }
    }

    fn driver_switch(&self, family: &str, two_cards: Option<bool>, card: Option<&str>) -> Result<String> {
        let _one = self.lock();
        let fail = |e: std::io::Error| HelperError::failed(format!("the files could not be moved: {e}"));
        let aside = self.cfg.path(ASIDE);
        if !aside.exists() {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&aside).map_err(fail)?;
        }
        store::ensure_dir(&aside, 0o700).map_err(fail)?;
        let (conf, conf_aside) = (format!("{}/{}", SLEEP_CONF.0, SLEEP_CONF.1), format!("{ASIDE}/{}", SLEEP_CONF.1));
        let (unit, unit_aside, record) =
            (format!("{UNITS}/{LIMIT_UNIT}"), format!("{ASIDE}/{LIMIT_UNIT}"), format!("{ASIDE}/{LIMIT_RECORD}"));
        let mut sw = Switch::default();
        let mut plan = |from: &str, to: &str, data: Vec<u8>, text: String| {
            sw.files.push(Change::write(self.cfg.path(to), data));
            sw.files.push(Change { path: self.cfg.path(from), content: None });
            sw.actions.push(text);
        };
        if family == VENDOR {
            let data = self.regular(&conf)?.filter(|d| String::from_utf8_lossy(d).contains(SLEEP_MARK));
            if let Some(d) = data.filter(|_| two_cards.unwrap_or_else(|| self.two_cards(card))) {
                plan(&conf, &conf_aside, d, format!("backed up {}", SLEEP_CONF.1));
            }
            let Some(d) = self.regular(&unit_aside)?.filter(|_| !self.there(&unit)) else { return self.move_files(sw) };
            let old = match self.regular(&record)? {
                None => LimitRecord::default(),
                Some(t) => serde_json::from_slice::<LimitRecord>(&t).map_err(|e| {
                    let kept = format!("{record}.broken-{}", store::unix_now());
                    let _ = std::fs::rename(self.cfg.path(&record), self.cfg.path(&kept));
                    HelperError::failed(format!("the record of the power limit is damaged (kept as {kept}): {e}"))
                })?,
            };
            plan(&unit_aside, &unit, d, format!("restored {LIMIT_UNIT}"));
            sw.files.push(Change { path: self.cfg.path(&record), content: None });
            let done = store::apply(&sw.files)?;
            let before = self.limit_links();
            let on = self.systemctl(&["daemon-reload"]).and_then(|()| {
                if old.enabled {
                    self.systemctl(&["enable", LIMIT_UNIT])?;
                    self.link(&old.wants).map_err(fail)?;
                    self.systemctl(&["daemon-reload"])?;
                }
                Ok(())
            });
            return match on {
                Ok(()) => Ok(sw.actions.join("; ")),
                Err(e) => {
                    let new: Vec<String> = self.limit_links().into_iter().filter(|l| !before.contains(l)).collect();
                    self.unlink(&new);
                    let e = store::undo(&done, e.message);
                    let _ = self.systemctl(&["daemon-reload"]);
                    Err(e)
                }
            };
        }
        if let Some(d) = self.regular(&conf_aside)?.filter(|_| !self.there(&conf)) {
            store::ensure_dir(&self.cfg.path(SLEEP_CONF.0), 0o755).map_err(fail)?;
            plan(&conf_aside, &conf, d, format!("restored {}", SLEEP_CONF.1));
        }
        let Some(d) = self.regular(&unit)? else { return self.move_files(sw) };
        let wants = self.limit_links();
        let enabled = !wants.is_empty() || self.systemctl(&["is-enabled", "--quiet", LIMIT_UNIT]).is_ok();
        plan(&unit, &unit_aside, d, format!("disabled and backed up {LIMIT_UNIT}"));
        let text = serde_json::to_vec(&LimitRecord { enabled, wants: wants.clone() }).map_err(|e| HelperError::failed(e.to_string()))?;
        sw.files.push(Change::write(self.cfg.path(&record), text));
        // While the unit is still there: the service manager reads from it what to undo.
        let off = if enabled { self.systemctl(&["disable", LIMIT_UNIT]) } else { Ok(()) };
        off.or_else(|e| if wants.is_empty() { Err(e) } else { Ok(()) })?;
        let moved = store::apply(&sw.files).and_then(|done| {
            self.unlink(&wants);
            self.systemctl(&["daemon-reload"]).map_err(|e| store::undo(&done, e.message))
        });
        match moved {
            Ok(()) => Ok(sw.actions.join("; ")),
            Err(e) => {
                let _ = self.link(&wants);
                let _ = self.systemctl(&["daemon-reload"]);
                Err(e)
            }
        }
    }

    fn move_files(&self, sw: Switch) -> Result<String> {
        store::apply(&sw.files)?;
        Ok(sw.actions.join("; "))
    }
}

impl Service for DevMgr {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn busy(&self) -> bool {
        !self.lock().is_empty()
    }

    /// Bring back devices whose countdown was cut off by the end of the helper.
    /// Any device that fails to re-enable is retained in `pending.json` and logged to the audit log.
    fn start(&self) {
        let _hold = self.lock();
        let Ok(Some(text)) = read_optional(&self.pending_file()) else { return };
        let left: BTreeMap<String, Off> = serde_json::from_str(&text).unwrap_or_default();
        let mut remaining: BTreeMap<String, Off> = BTreeMap::new();
        for (dev, off) in left {
            if safety::device_path(&self.cfg, &dev).is_ok_and(|d| d == dev) {
                if let Err(e) = self.switch_on(&dev, &off) {
                    let _ = AuditLog::new(&self.state_dir()).write(
                        "failed",
                        &Caller { sender: String::new(), uid: 0, pid: std::process::id() },
                        "StartRecovery",
                        "",
                        &json!({"device": dev}),
                        &format!("device could not be re-enabled on startup: {e}"),
                    );
                    remaining.insert(dev, off);
                }
            }
        }
        if remaining.is_empty() {
            let _ = std::fs::remove_file(self.pending_file());
        } else if let Ok(bytes) = serde_json::to_vec(&remaining) {
            let _ = store::ensure_dir(&self.state_dir(), 0o755)
                .and_then(|()| store::write_atomic(&self.pending_file(), &bytes, 0o600));
        }
    }

    /// Nobody will be there for the countdown: bring the devices back now.
    fn stop(&self) {
        let mut pending = self.lock();
        for t in pending.keys().cloned().collect::<Vec<_>>() {
            let _ = self.revert(&mut pending, &t);
        }
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        Ok(match method {
            "GetState" => Prepared::new(Access::Read(READ), json!({}), move |_| {
                let pending: Vec<String> = self.lock().values().map(|p| p.dev.clone()).collect();
                let cmdline = std::fs::read_to_string(self.cfg.path("/proc/cmdline")).unwrap_or_default();
                Ok(Reply::Text(
                    json!({
                        "service": env!("CARGO_PKG_VERSION"),
                        "disabled": self.load()?.disabled,
                        "pending": pending,
                        "safe_boot": safe_boot(&cmdline),
                    })
                    .to_string(),
                ))
            }),
            "SetDeviceEnabled" => {
                let (raw, enabled, opts): (String, bool, HashMap<String, OwnedValue>) = args(body)?;
                let mut o = Options::new(opts);
                let raw_name = o.text("name")?.unwrap_or_default();
                let name = sanitize_device_name(&raw_name);
                let network = o.flag("unmount_network")?.unwrap_or(false);
                let revert = match o.number("revert_after")?.unwrap_or(0) {
                    0 => 0,
                    n @ 5..=120 => n as u32,
                    _ => return Err(HelperError::invalid("revert_after must be 5 to 120 seconds")),
                };
                o.finish()?;
                // Device path, bus, and hard-block validation run AFTER Polkit authorization
                // so unauthenticated callers cannot probe protected or existing sysfs paths.
                let log = json!({"device": brief(&raw), "enabled": enabled, "name": name, "revert_after": revert});
                Prepared::new(Access::Change(CHANGE), log, move |caller| {
                    let dev = match safety::device_path(&self.cfg, &raw) {
                        Ok(d) => d,
                        // A recorded device that is gone (unplugged) can still be enabled again.
                        Err(e) => {
                            let d = raw.strip_prefix("/sys").unwrap_or(&raw).to_string();
                            if !enabled || !self.load()?.disabled.contains_key(&d) {
                                return Err(e);
                            }
                            d
                        }
                    };
                    if enabled {
                        self.enable(&dev).map(|()| Reply::Text(String::new()))
                    } else {
                        self.disable(&dev, name, revert, network, caller).map(Reply::Text)
                    }
                })
            }
            "KeepChange" | "RevertNow" => {
                let (token,): (String,) = args(body)?;
                let keep = method == "KeepChange";
                // The token itself stays out of the log.
                Prepared::new(Access::Owner, json!({}), move |caller| {
                    if keep {
                        self.keep(&token, caller)?;
                    } else {
                        let mut pending = self.lock();
                        Self::own(&pending, &token, caller)?;
                        self.revert(&mut pending, &token)?;
                    }
                    Ok(Reply::Empty)
                })
            }
            "ApplyDriverSwitch" => {
                let (family, opts): (String, HashMap<String, OwnedValue>) = args(body)?;
                if family != VENDOR && family != KERNEL {
                    return Err(HelperError::invalid(format!("the driver family must be {VENDOR} or {KERNEL}")));
                }
                let mut o = Options::new(opts);
                let (two, raw_card) = (o.flag("hybrid")?, o.text("devpath")?);
                o.finish()?;
                let log = json!({"to": family, "hybrid": two, "device": raw_card.as_deref().map(brief)});
                Prepared::new(Access::Change(CHANGE), log, move |_| {
                    let card = raw_card.map(|c| safety::device_path(&self.cfg, &c)).transpose()?;
                    self.driver_switch(&family, two, card.as_deref()).map(Reply::Text)
                })
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polkit::Verdict;
    use crate::testing::{
        fail, fake_pc, ok, snapshot, Bench, ClosedGate, MockRunner, OpenGate, TempRoot, DISK_PCI, GPU, NIC,
        SOUND, USB_KBD, USB_STICK,
    };
    use std::time::Instant;
    use zbus::zvariant::Value as ZValue;

    type Opts = HashMap<&'static str, ZValue<'static>>;

    fn bench(r: &TempRoot, run: Arc<MockRunner>, second: u64) -> (Bench, Arc<DevMgr>) {
        let d = Arc::new(DevMgr::new(r.config(), run).with_second(Duration::from_millis(second)));
        (Bench::new(&r.config(), d.clone()), d)
    }
    fn quiet() -> Arc<MockRunner> {
        MockRunner::new(|_, _| ok(""))
    }
    fn none() -> Opts {
        Opts::new()
    }

    #[test]
    fn pci_device_off_and_on_with_udev_rule() {
        let r = fake_pc("dm-pci");
        let (b, _) = bench(&r, quiet(), 1000);
        let t = b.text("SetDeviceEnabled", &(SOUND, false, Opts::from([("name", "Sound".into())])));
        assert_eq!(t, "");
        assert_eq!(r.read(&format!("/sys{SOUND}/driver_override")), NO_DRIVER);
        assert_eq!(r.read("/sys/bus/pci/drivers/snd/unbind"), "0000:00:05.0");
        let rules = r.read(RULES);
        assert!(rules.contains(&format!("DEVPATH==\"{SOUND}\", ATTR{{driver_override}}=\"nfua_disabled\"")));
        assert!(rules.contains("IMPORT{cmdline}=\"nfua-devmgr.safe\""));
        assert!(rules.contains("ENV{nfua_devmgr.safe}==\"?*\", GOTO=\"nfua_devmgr_end\""));
        assert!(rules.contains("ENV{nfua-devmgr.safe}==\"?*\", GOTO=\"nfua_devmgr_end\""));
        // What the window reads: disabled -> path -> method.
        let v: serde_json::Value = serde_json::from_str(&r.read("/var/lib/nfua-devmgr/disabled.json")).unwrap();
        assert_eq!(v["disabled"][SOUND]["method"], "pci");
        assert_eq!(b.error("SetDeviceEnabled", &(SOUND, false, none())), "Invalid");
        b.text("SetEnabled", &(SOUND, true, none()));
        assert_eq!(r.read(&format!("/sys{SOUND}/driver_override")), "\n");
        assert_eq!(r.read("/sys/bus/pci/drivers_probe"), "0000:00:05.0");
        assert!(!r.path(RULES).exists());
        assert_eq!(b.error("SetDeviceEnabled", &(SOUND, true, none())), "Invalid");
    }

    #[test]
    fn polkit_checked_before_device_validation_and_critical_devices_blocked() {
        let r = fake_pc("dm-block");
        let before = snapshot(&r.path("/"));
        // Unauthenticated caller must get NotAuthorized rather than Blocked/Invalid oracle.
        let denied = Bench::with(&r.config(), Arc::new(DevMgr::new(r.config(), quiet())), Ok(Verdict::Denied), Arc::new(OpenGate));
        for dev in [GPU, DISK_PCI, "/devices/../../etc"] {
            assert_eq!(denied.error("SetDeviceEnabled", &(dev, false, none())), "NotAuthorized", "{dev}");
        }
        assert_eq!(denied.auth.asked.lock().unwrap().len(), 3);
        assert_eq!(
            denied.error("ApplyDriverSwitch", &(KERNEL, Opts::from([("devpath", "/etc".into())]))),
            "NotAuthorized"
        );

        // Authorized caller still hits hard_block / device_path validation cleanly.
        let (b, _) = bench(&r, quiet(), 1000);
        for dev in [GPU, DISK_PCI, "/devices/pci0000:00/0000:00:01.0"] {
            assert_eq!(b.error("SetDeviceEnabled", &(dev, false, none())), "Blocked", "{dev}");
            assert_eq!(b.error("SetEnabled", &(dev, false, none())), "Blocked", "{dev}");
        }
        assert_eq!(b.error("SetDeviceEnabled", &("/devices/../../etc", false, none())), "Invalid");
        assert_eq!(b.auth.asked.lock().unwrap().len(), 7);
        let strip_log = |v: Vec<(PathBuf, Vec<u8>)>| v.into_iter().filter(|f| !f.0.ends_with("changes.log")).collect::<Vec<_>>();
        assert_eq!(strip_log(before), strip_log(snapshot(&r.path("/"))));
    }

    #[test]
    fn a_device_that_becomes_critical_during_the_prompt_is_refused() {
        let r = fake_pc("dm-toctou");
        let (_, d) = bench(&r, quiet(), 1000);
        r.write("/proc/1/mountinfo", "1 0 8:17 / / rw - ext4 /dev/sdb1 rw\n");
        let e = d.disable(USB_STICK, String::new(), 0, false, &crate::testing::caller(1)).unwrap_err();
        assert_eq!(e.kind, Kind::Blocked);
        assert_eq!(r.read(&format!("/sys{USB_STICK}/authorized")), "1\n");
    }

    #[test]
    fn keyboards_come_back_unless_kept() {
        let r = fake_pc("dm-kbd");
        let (b, d) = bench(&r, quiet(), 10);
        // No countdown was asked for; it is forced for an input device.
        let t = b.text("SetDeviceEnabled", &(USB_KBD, false, none()));
        assert_eq!(t.len(), 32);
        assert_eq!(r.read(&format!("/sys{USB_KBD}/authorized")), "0");
        assert!(d.busy() && r.path("/var/lib/nfua-devmgr/pending.json").exists());
        assert!(!r.path(RULES).exists(), "not persistent before it is kept");
        let end = Instant::now() + Duration::from_secs(20);
        while d.busy() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(r.read(&format!("/sys{USB_KBD}/authorized")), "1");
        assert!(!r.path("/var/lib/nfua-devmgr/pending.json").exists());
        assert_eq!(b.error("KeepChange", &(t,)), "Invalid");
    }

    #[test]
    fn keep_and_revert_need_the_token_and_the_same_user() {
        let r = fake_pc("dm-keep");
        let (b, d) = bench(&r, quiet(), 1000);
        let o = Opts::from([("revert_after", 15u32.into())]);
        let t = b.text("SetDeviceEnabled", &(USB_KBD, false, o.clone()));
        assert_eq!(b.error("KeepChange", &("0".repeat(32),)), "Invalid");
        assert!(b.call_as(":1.6", "KeepChange", &(t.as_str(),)).is_err());
        assert!(b.call_as(":1.6", "RevertNow", &(t.as_str(),)).is_err());
        b.call("RevertPending", &(t.as_str(),)).unwrap();
        assert_eq!(r.read(&format!("/sys{USB_KBD}/authorized")), "1");
        let t = b.text("SetDeviceEnabled", &(USB_KBD, false, o));
        b.call("KeepChange", &(t.as_str(),)).unwrap();
        assert!(!d.busy());
        assert!(r.read(RULES).contains("ATTR{authorized}=\"0\""));
        // The token is a password of sorts: it is not in the log.
        assert!(!r.read("/var/lib/nfua-devmgr/changes.log").contains(&t));
    }

    #[test]
    fn countdown_survives_the_end_of_the_helper() {
        let r = fake_pc("dm-crash");
        let (b, d) = bench(&r, quiet(), 1000);
        b.text("SetDeviceEnabled", &(USB_KBD, false, none()));
        // Killed: a new helper finds the record.
        let (_, next) = bench(&r, quiet(), 1000);
        next.start();
        assert_eq!(r.read(&format!("/sys{USB_KBD}/authorized")), "1");
        assert!(!r.path("/var/lib/nfua-devmgr/pending.json").exists());
        // Stopped in order: it brings the device back itself.
        r.write(&format!("/sys{USB_KBD}/authorized"), "0");
        d.stop();
        assert_eq!(r.read(&format!("/sys{USB_KBD}/authorized")), "1");
    }

    #[test]
    fn drives_are_unmounted_first_and_a_busy_one_stops_the_change() {
        let r = fake_pc("dm-umount");
        let run = quiet();
        let (b, _) = bench(&r, run.clone(), 1000);
        b.text("SetDeviceEnabled", &(USB_STICK, false, none()));
        assert_eq!(run.lines()[0], "Umount -- /media/My Stick");
        assert_eq!(r.read(&format!("/sys{USB_STICK}/authorized")), "0");

        let r = fake_pc("dm-busy");
        let (b, _) = bench(&r, MockRunner::new(|_, _| fail("target is busy")), 1000);
        assert_eq!(b.error("SetDeviceEnabled", &(USB_STICK, false, none())), "Busy");
        assert_eq!(r.read(&format!("/sys{USB_STICK}/authorized")), "1\n");
        assert!(!r.path(RULES).exists());
    }

    #[test]
    fn a_rule_that_cannot_be_saved_brings_the_device_back() {
        let r = fake_pc("dm-norule");
        std::fs::remove_dir(r.path("/etc/udev/rules.d")).unwrap();
        let (b, _) = bench(&r, quiet(), 1000);
        assert_eq!(b.error("SetDeviceEnabled", &(NIC, false, none())), "Failed");
        assert_eq!(r.read(&format!("/sys{NIC}/driver_override")), "\n");
        assert!(!r.path("/var/lib/nfua-devmgr/disabled.json").exists());
    }

    #[test]
    fn foreign_and_broken_records_are_not_overwritten() {
        let r = fake_pc("dm-foreign");
        let (b, _) = bench(&r, quiet(), 1000);
        for text in ["{\"disabled\":{\"/devices/x\":{\"method\":\"pci\"}}}", "{broken"] {
            r.write("/var/lib/nfua-devmgr/disabled.json", text);
            assert_eq!(b.error("SetDeviceEnabled", &(NIC, false, none())), "Failed");
            assert_eq!(r.read("/var/lib/nfua-devmgr/disabled.json"), text);
            assert_eq!(r.read(&format!("/sys{NIC}/driver_override")), "(null)\n");
        }
    }

    #[test]
    fn an_unplugged_device_can_be_enabled_again() {
        let r = fake_pc("dm-gone");
        let (b, _) = bench(&r, quiet(), 1000);
        b.text("SetDeviceEnabled", &(SOUND, false, none()));
        std::fs::remove_dir_all(r.path(&format!("/sys{SOUND}"))).unwrap();
        assert_eq!(b.error("SetDeviceEnabled", &(SOUND, false, none())), "Invalid");
        b.text("SetDeviceEnabled", &(SOUND, true, none()));
        assert!(!r.path(RULES).exists());
    }

    #[test]
    fn bad_options() {
        let r = fake_pc("dm-opts");
        let (b, _) = bench(&r, quiet(), 1000);
        for o in [
            Opts::from([("revert_after", 1u32.into())]),
            Opts::from([("revert_after", 99999u32.into())]),
            Opts::from([("revert_after", "15".into())]),
            Opts::from([("force", true.into())]),
        ] {
            assert_eq!(b.error("SetDeviceEnabled", &(NIC, false, o.clone())), "Invalid", "{o:?}");
        }
    }

    #[test]
    fn refused_callers_change_nothing() {
        type DeniedCase<'a> = (std::result::Result<Verdict, String>, Arc<dyn crate::polkit::Gate>, &'a str);
        let cases: [DeniedCase<'_>; 3] = [
            (Ok(Verdict::Denied), Arc::new(OpenGate), "NotAuthorized"),
            (Err("gone".into()), Arc::new(OpenGate), "NotAuthorized"),
            (Ok(Verdict::Authorized), Arc::new(ClosedGate), "AutomationSession"),
        ];
        for (answer, gate, kind) in cases {
            let r = fake_pc("dm-deny");
            let before = snapshot(&r.path("/sys"));
            let run = quiet();
            let d = Arc::new(DevMgr::new(r.config(), run.clone()));
            let b = Bench::with(&r.config(), d, answer, gate);
            assert_eq!(b.error("SetDeviceEnabled", &(USB_STICK, false, none())), kind);
            assert_eq!(before, snapshot(&r.path("/sys")));
            assert!(run.lines().is_empty() && !r.path(RULES).exists());
        }
    }

    #[test]
    fn safe_boot_flag() {
        assert!(safe_boot("quiet nfua_devmgr.safe splash"));
        assert!(safe_boot("nfua-devmgr.safe=1"));
        assert!(!safe_boot("quiet nfua_devmgr.safely xnfua_devmgr.safe"));
        let r = fake_pc("dm-safe");
        r.write("/proc/cmdline", "quiet nfua-devmgr.safe\n");
        let (b, _) = bench(&r, quiet(), 1000);
        assert!(b.text("GetState", &()).contains("\"safe_boot\":true"));
    }

    const UNIT: &str = "/etc/systemd/system/gpu-power-limit.service";
    const WANTS: &str = "/etc/systemd/system/multi-user.target.wants/gpu-power-limit.service";
    const CONF: &str = "/etc/X11/xorg.conf.d/31-nfua-hybrid-gpu-sleep.conf";

    fn driver_pc(tag: &str) -> TempRoot {
        let r = fake_pc(tag);
        r.write(UNIT, "[Unit]\n");
        r.link(WANTS, UNIT);
        r.write(CONF, &format!("{SLEEP_MARK}\nSection\n"));
        // A processor with graphics drives the screen; the card is beside it.
        r.link("/sys/class/drm/card1/device", r.path(&format!("/sys{NIC}")).to_str().unwrap());
        std::fs::remove_file(r.path(&format!("/sys{NIC}/driver"))).unwrap();
        r.link(&format!("/sys{NIC}/driver"), "/nowhere/i915");
        r.write("/sys/class/drm/card1-HDMI-A-1/status", "connected\n");
        r
    }

    #[test]
    fn a_driver_switch_moves_its_files_aside_and_back() {
        let r = driver_pc("dm-drv");
        let run = quiet();
        let (b, _) = bench(&r, run.clone(), 1000);
        let aside = |f: &str| r.path(&format!("{ASIDE}/{f}"));
        assert_eq!(b.text("ApplyDriverSwitch", &(VENDOR, none())), "backed up 31-nfua-hybrid-gpu-sleep.conf");
        assert!(!r.path(CONF).exists() && aside(SLEEP_CONF.1).exists());
        let said = b.text("ApplyDriverSwitch", &(KERNEL, none()));
        assert_eq!(said, "restored 31-nfua-hybrid-gpu-sleep.conf; disabled and backed up gpu-power-limit.service");
        assert!(r.read(CONF).contains(SLEEP_MARK) && !r.path(UNIT).exists());
        assert!(std::fs::symlink_metadata(r.path(WANTS)).is_err() && aside(LIMIT_UNIT).exists());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(r.path(ASIDE)).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(run.lines(), ["Systemctl disable gpu-power-limit.service", "Systemctl daemon-reload"]);
        let said = b.text("ApplyDriverSwitch", &(VENDOR, Opts::from([("hybrid", false.into())])));
        assert_eq!(said, "restored gpu-power-limit.service");
        assert_eq!(r.read(UNIT), "[Unit]\n");
        assert!(std::fs::symlink_metadata(r.path(WANTS)).unwrap().is_symlink());
        assert!(r.path(CONF).exists() && !aside(LIMIT_UNIT).exists() && !aside(LIMIT_RECORD).exists());
    }

    #[test]
    fn foreign_files_links_and_other_computers_are_left_alone() {
        let r = driver_pc("dm-drvown");
        let (b, _) = bench(&r, quiet(), 1000);
        // The card that is being switched does not count as the one beside it.
        assert_eq!(b.text("ApplyDriverSwitch", &(VENDOR, Opts::from([("devpath", NIC.into())]))), "");
        r.write(CONF, "the user's own\n");
        assert_eq!(b.text("ApplyDriverSwitch", &(VENDOR, none())), "");
        std::fs::rename(r.path(UNIT), r.path("/etc/elsewhere")).unwrap();
        r.link(UNIT, r.path("/etc/elsewhere").to_str().unwrap());
        assert_eq!(b.text("ApplyDriverSwitch", &(KERNEL, none())), "");
        assert!(r.path("/etc/elsewhere").exists());
        for (f, o) in [("other", none()), (VENDOR, Opts::from([("force", true.into())])), (VENDOR, Opts::from([("hybrid", "yes".into())])), (KERNEL, Opts::from([("devpath", "/etc".into())]))] {
            assert_eq!(b.error("ApplyDriverSwitch", &(f, o.clone())), "Invalid", "{f} {o:?}");
        }
        assert!(is_wants(WANTS));
        for no in ["/etc/systemd/system/../x.wants/gpu-power-limit.service", "/etc/x", "/etc/systemd/system/.wants/other", "/etc/systemd/system/a/b.wants/gpu-power-limit.service"] {
            assert!(!is_wants(no), "{no}");
        }
    }

    #[test]
    fn a_driver_switch_that_fails_comes_back() {
        let r = driver_pc("dm-drvfail");
        let before = snapshot(&r.path("/etc"));
        let (b, _) = bench(&r, MockRunner::new(|_, a| if a[0] == "daemon-reload" { fail("no") } else { ok("") }), 1000);
        assert_eq!(b.error("ApplyDriverSwitch", &(KERNEL, none())), "Failed");
        assert_eq!(before, snapshot(&r.path("/etc")));
        assert!(std::fs::symlink_metadata(r.path(WANTS)).unwrap().is_symlink());
        // The way back with a damaged record: nothing is guessed, the record is kept.
        let (ok_b, _) = bench(&r, quiet(), 1000);
        ok_b.text("ApplyDriverSwitch", &(KERNEL, none()));
        assert_eq!(b.error("ApplyDriverSwitch", &(VENDOR, none())), "Failed");
        assert!(!r.path(UNIT).exists() && r.path(&format!("{ASIDE}/{LIMIT_UNIT}")).exists());
        assert!(std::fs::symlink_metadata(r.path(WANTS)).is_err());
        r.write(&format!("{ASIDE}/{LIMIT_RECORD}"), "{broken");
        assert_eq!(ok_b.error("ApplyDriverSwitch", &(VENDOR, none())), "Failed");
        assert!(!r.path(UNIT).exists() && !r.path(&format!("{ASIDE}/{LIMIT_RECORD}")).exists());
        assert!(std::fs::read_dir(r.path(ASIDE)).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".broken-")));
    }

    #[test]
    fn refused_callers_switch_no_driver_files() {
        for (answer, gate, kind) in crate::testing::refusals() {
            let r = driver_pc("dm-drvdeny");
            let before = snapshot(&r.path("/etc"));
            let run = quiet();
            let b = Bench::with(&r.config(), Arc::new(DevMgr::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("ApplyDriverSwitch", &(KERNEL, none())), kind);
            assert!(run.lines().is_empty() && before == snapshot(&r.path("/etc")) && !r.path(ASIDE).exists());
        }
    }

    #[test]
    fn rules_for_every_method_are_well_formed() {
        let map = ["usb", "pci", "serio", "unbind"]
            .iter()
            .map(|m| {
                let bus = if *m == "unbind" { "hid" } else { m };
                (format!("/devices/{m}"), Off { method: m.to_string(), bus: bus.into(), ..Off::default() })
            })
            .collect();
        let t = rules_text(&map);
        assert!(t.ends_with("LABEL=\"nfua_devmgr_end\"\n"));
        for l in t.lines().filter(|l| !l.starts_with('#')) {
            assert_eq!(l.matches('"').count() % 2, 0, "{l}");
        }
        assert_eq!(t.matches("DEVPATH==").count(), 5);
    }

    #[test]
    fn laser_24_hex_ids_boot_vga_bt_input_sanitized_names_and_overlap_guard() {
        let r = fake_pc("dm-l24");
        let bt_ctrl = "/devices/pci0000:00/0000:00:04.0/usb1/1-3";
        r.write(&format!("/sys{bt_ctrl}/uevent"), "");
        r.link(&format!("/sys{bt_ctrl}/subsystem"), "/nowhere/bus/usb");
        r.write(&format!("/sys{bt_ctrl}/authorized"), "1\n");
        r.write(&format!("/sys{bt_ctrl}/idVendor"), "8087\n");
        r.write(&format!("/sys{bt_ctrl}/idProduct"), "0033\n");
        r.write(&format!("/sys{bt_ctrl}/bluetooth/hci0/uevent"), "");
        r.dev_link("/sys/class/bluetooth/hci0", &format!("{bt_ctrl}/bluetooth/hci0"));
        r.write("/sys/devices/virtual/misc/uhid/0005:046D:B35B/input/input9/uevent", "");
        r.dev_link("/sys/class/input/input9", "/devices/virtual/misc/uhid/0005:046D:B35B/input/input9");
        r.write("/run/udev/data/+input:input9", "E:ID_BUS=bluetooth\nE:ID_INPUT_KEYBOARD=1\n");

        let (b, d) = bench(&r, quiet(), 1000);
        // Crafted device name with ANSI escape, control, and bidi RLO is sanitized instead of refused.
        b.text(
            "SetDeviceEnabled",
            &(SOUND, false, Opts::from([("name", "USB\x1b[31m\u{202E}Audio\nDev".into())])),
        );
        let st: serde_json::Value = serde_json::from_str(&r.read("/var/lib/nfua-devmgr/disabled.json")).unwrap();
        assert_eq!(st["disabled"][SOUND]["name"], "USBAudioDev");
        let rules = r.read(RULES);
        assert!(rules.contains("SUBSYSTEM==\"pci\", ATTR{boot_vga}!=\"1\", ATTR{vendor}==\"0x8086\", ATTR{device}==\"0x1234\", DEVPATH=="));

        // Disabling Bluetooth adapter catches BLE keyboard (ID_BUS=bluetooth) -> forced countdown.
        let tok = b.text("SetDeviceEnabled", &(bt_ctrl, false, none()));
        assert_eq!(tok.len(), 32);

        // Disabling parent PCI controller while child USB BT adapter has active countdown refuses as Busy.
        assert_eq!(
            b.error("SetDeviceEnabled", &("/devices/pci0000:00/0000:00:04.0", false, none())),
            "Busy"
        );
        b.call("RevertPending", &(tok.as_str(),)).unwrap();

        // Child cannot start countdown while parent controller has active countdown.
        let tok_parent = b.text(
            "SetDeviceEnabled",
            &("/devices/pci0000:00/0000:00:04.0", false, Opts::from([("revert_after", 15u32.into())])),
        );
        assert_eq!(b.error("SetDeviceEnabled", &(bt_ctrl, false, none())), "Busy");
        b.call("RevertNow", &(tok_parent.as_str(),)).unwrap();
        drop(d);
    }
}
