//! Pure hardware planning (1:1 with `nfua_hwsetup/plan.py`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::detect::{self, CardEntry, DgpuInfo, HybridReport, NicReport};

pub const XCONF: &str = "/etc/X11/xorg.conf.d/31-nfua-hybrid-gpu-sleep.conf";
pub const BRIDGE_RULE: &str = "/etc/udev/rules.d/80-nfua-hybrid-gpu-bridge-pm.rules";
pub const DGPU_PM_RULE: &str = "/etc/udev/rules.d/80-nfua-hybrid-dgpu-pm.rules";
pub const NVIDIA_SLEEP_MODPROBE: &str = "/etc/modprobe.d/60-nfua-nvidia-sleep.conf";
pub const NVIDIA_SLEEP_MARK: &str = "# nfua-hwsetup, NVIDIA sleep memory preservation";
pub const NVIDIA_SUSPEND_UNITS: &[&str] = &[
    "nvidia-suspend.service",
    "nvidia-hibernate.service",
    "nvidia-resume.service",
];
pub const NVIDIA_SLEEP_DIRS: &[&str] = &[
    "/etc/modprobe.d",
    "/usr/lib/modprobe.d",
    "/lib/modprobe.d",
];
pub const SYSCTL: &str = "/etc/sysctl.d/90-nfua-route-heal.conf";
pub const DISPATCHER: &str = "/etc/NetworkManager/dispatcher.d/90-nfua-route-heal";
pub const ROUTE_SYSCTL: &[(&str, &str)] = &[
    ("net.ipv4.conf.all.arp_ignore", "1"),
    ("net.ipv4.conf.all.arp_announce", "2"),
];
pub const UNDO: &str = "nfua-hwsetup --system --undo";
/// The undo hint the earlier script version wrote into the same files. A file that differs from the
/// planned text only by this hint is current: rewriting it would back up and replace a root file
/// (and re-run update-grub for the boot menu name) for a comment-only change.
pub const LEGACY_UNDO: &str = "python3 install.py --system --undo";

/// The planned text as the earlier version wrote it (its undo hint), or None when the text has no hint.
pub fn legacy_text(want: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(want).ok()?;
    if !text.contains(UNDO) {
        return None;
    }
    Some(text.replace(UNDO, LEGACY_UNDO).into_bytes())
}

/// True when CUR is the planned text WANT, or WANT with the earlier version's undo hint.
pub fn same_as_planned(cur: &[u8], want: &[u8]) -> bool {
    cur == want || legacy_text(want).is_some_and(|old| old == cur)
}
pub const HELPER: &str = "/usr/local/libexec/nfua-hwsetup/nfua-hwsetup-helper";
pub const HELPER_CONF: &str = "/etc/dbus-1/system.d/io.github.nfuaos.HwSetup1.conf";
pub const HELPER_SERVICE: &str = "/usr/share/dbus-1/system-services/io.github.nfuaos.HwSetup1.service";
pub const HELPER_POLICY: &str = "/usr/share/polkit-1/actions/io.github.nfuaos.hwsetup.policy";
pub const HELPER_BUS: &str = "io.github.nfuaos.HwSetup1";
pub const PACKAGED_HELPER: &str = "/usr/libexec/nfua/nfua-hwsetup-helper";
pub const PACKAGED_FIRSTBOOT: &str = "/usr/libexec/nfua/nfua-gpu-firstboot";
pub const DBUS_RELOAD: &[&str] = &[
    "busctl",
    "call",
    "org.freedesktop.DBus",
    "/org/freedesktop/DBus",
    "org.freedesktop.DBus",
    "ReloadConfig",
];
pub const PART_IDS: &[&str] = &["xconf", "bridge", "route", "regdomain", "distributor"];

pub const DISTRIBUTOR: &str = "NFUA OS";
pub const GRUB_DEFAULT: &str = "/etc/default/grub";
pub const GRUB_D: &str = "/etc/default/grub.d";
pub const DISTRIBUTOR_FILE: &str = "/etc/default/grub.d/60-nfua-distributor.cfg";
pub const COLORS_SCRIPT: &str = "/etc/grub.d/06_nfua_menu_colors";
pub const UPDATE_GRUB: &[&str] = &["update-grub"];
pub const GRUB_PROGRAMS: &[&str] = &["/usr/sbin/update-grub", "/usr/sbin/grub-mkconfig"];

pub const VAAPI_DRIVERS: &[&str] = &["i915", "xe", "amdgpu", "radeon"];
pub const VAAPI_FEATURES: &[&str] = &[
    "AcceleratedVideoDecodeLinuxGL",
    "AcceleratedVideoDecodeLinuxZeroCopyGL",
    "AcceleratedVideoEncoder",
];

// Embedded system assets (1:1 with `nfua-hwsetup/system/*`).
pub const DBUS_CONF_BYTES: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<!-- Hardware setup: the root helper that sets the Wi-Fi country (Network Settings > Wi-Fi). Anyone may
     call it; polkit decides (io.github.nfuaos.hwsetup.regdomain). Installed by the hardware setup's
     install.py in its system mode on a computer with a Wi-Fi adapter, removed by its undo. -->
<busconfig>
  <policy user="root">
    <allow own="io.github.nfuaos.HwSetup1"/>
    <allow send_destination="io.github.nfuaos.HwSetup1"/>
  </policy>
  <policy context="default">
    <allow send_destination="io.github.nfuaos.HwSetup1" send_interface="io.github.nfuaos.HwSetup1"/>
    <allow send_destination="io.github.nfuaos.HwSetup1" send_interface="org.freedesktop.DBus.Introspectable"/>
    <allow send_destination="io.github.nfuaos.HwSetup1" send_interface="org.freedesktop.DBus.Peer"/>
  </policy>
</busconfig>
"#;

pub const DBUS_SERVICE_BYTES: &[u8] = br#"[D-BUS Service]
Name=io.github.nfuaos.HwSetup1
Exec=/usr/local/libexec/nfua-hwsetup/nfua-hwsetup-helper
User=root
"#;

pub const POLKIT_POLICY_BYTES: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE policyconfig PUBLIC "-//freedesktop//DTD PolicyKit Policy Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/PolicyKit/1/policyconfig.dtd">
<!-- Network Settings > Wi-Fi > Country or region: the Wi-Fi country (regulatory domain). The password
     every time (auth_admin, nothing kept). Installed by the hardware setup's install.py in its system mode (only on
     a computer with a Wi-Fi adapter), removed by its undo. -->
<policyconfig>
  <vendor>NFUA OS</vendor>
  <action id="io.github.nfuaos.hwsetup.regdomain">
    <description>Change the Wi-Fi country</description>
    <message>Network Settings: authentication is required to change the Wi-Fi country</message>
    <defaults>
      <allow_any>auth_admin</allow_any>
      <allow_inactive>auth_admin</allow_inactive>
      <allow_active>auth_admin</allow_active>
    </defaults>
  </action>
</policyconfig>
"#;

pub const PRIME_RUN_BYTES: &[u8] = br#"#!/bin/sh
# NFUA OS: run a program on the discrete GPU via PRIME render offload (NVIDIA or Mesa).
if [ -e /proc/driver/nvidia/version ] || [ -d /sys/module/nvidia ] || [ -d /sys/module/nvidia_drm ]; then
    exec env __NV_PRIME_RENDER_OFFLOAD=1 __NV_PRIME_RENDER_OFFLOAD_PROVIDER=NVIDIA-G0 __GLX_VENDOR_LIBRARY_NAME=nvidia __VK_LAYER_NV_optimus=NVIDIA_only -- "$@"
fi
exec env DRI_PRIME=1 -- "$@"
"#;

pub const DISPATCHER_WRAPPER_BYTES: &[u8] = br#"#!/bin/sh
# NetworkManager dispatcher wrapper (nfua-hwsetup, dual network route protection, nfua-route-heal).
exec /usr/bin/nfua-hwsetup --route-heal "$@"
"#;

pub const FIRSTBOOT_WRAPPER_BYTES: &[u8] = br#"#!/bin/sh
# NFUA OS hardware setup: gpu-manager first-boot and boot quirks wrapper.
exec /usr/bin/nfua-hwsetup --firstboot "$@"
"#;

pub const HELPER_WRAPPER_BYTES: &[u8] = br#"#!/bin/sh
# NFUA OS hardware setup: Wi-Fi country root helper (io.github.nfuaos.HwSetup1).
exec /usr/bin/nfua-hwsetup --helper "$@"
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub dest: String,
    pub data: Vec<u8>,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartPlan {
    pub id: String,
    pub title: String,
    pub install: bool,
    pub why: String,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
    pub files: Vec<PlannedFile>,
    pub after: Vec<Vec<String>>,
    pub after_if_written: bool,
    pub attrs: BTreeMap<String, String>,
    pub sysctl: BTreeMap<String, String>,
}

impl PartPlan {
    pub fn empty(id: &str, title: String) -> Self {
        Self {
            id: id.to_string(),
            title,
            install: false,
            why: String::new(),
            notes: Vec::new(),
            warnings: Vec::new(),
            files: Vec::new(),
            after: Vec::new(),
            after_if_written: false,
            attrs: BTreeMap::new(),
            sysctl: BTreeMap::new(),
        }
    }

    pub fn to_plan_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("id".into(), serde_json::json!(self.id));
        map.insert("title".into(), serde_json::json!(self.title));
        map.insert("install".into(), serde_json::json!(self.install));
        map.insert("why".into(), serde_json::json!(self.why));
        map.insert("notes".into(), serde_json::json!(self.notes));
        map.insert("warnings".into(), serde_json::json!(self.warnings));
        map.insert(
            "files".into(),
            serde_json::json!(self.files.iter().map(|f| &f.dest).collect::<Vec<_>>()),
        );
        map.insert("after".into(), serde_json::json!(self.after));
        map.insert("attrs".into(), serde_json::json!(self.attrs));
        map.insert("sysctl".into(), serde_json::json!(self.sysctl));
        if self.after_if_written {
            map.insert("after_if_written".into(), serde_json::json!(true));
        }
        serde_json::Value::Object(map)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GrubState {
    pub has_grub: bool,
    pub dropins: BTreeMap<String, String>,
    pub name_now: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IgpuTarget {
    pub slot: String,
    pub render: String,
    pub tag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VideoTarget {
    pub card: String,
    pub driver: String,
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserPlan {
    pub id: String,
    pub title: String,
    pub install: bool,
    pub why: String,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
    pub files: Vec<String>,
    pub after: Vec<Vec<String>>,
    pub attrs: BTreeMap<String, String>,
    pub sysctl: BTreeMap<String, String>,
    pub igpu: Option<IgpuTarget>,
    pub video: Option<VideoTarget>,
}

pub fn xconf_text(h: &HybridReport) -> Vec<u8> {
    let ig = h.igpu.as_ref().expect("hybrid report has igpu");
    let mut outs_set = BTreeSet::new();
    for d in &h.dgpus {
        for o in &d.outputs {
            outs_set.insert(o.clone());
        }
    }
    let outs = if outs_set.is_empty() {
        "none on this laptop".to_string()
    } else {
        outs_set.into_iter().collect::<Vec<_>>().join(", ")
    };
    let dg_desc = h
        .dgpus
        .iter()
        .map(|d| {
            format!(
                "{}, {}, {}",
                d.card,
                d.driver,
                d.slot.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "# nfua-hwsetup, hybrid GPU sleep. Installed because the integrated GPU ({}, {}, {}) drives the\n\
         # built-in panel and the discrete GPU ({dg_desc}) is only needed on request.\n\
         # The X server no longer opens the discrete GPU as a second GPU screen, so it can power down.\n\
         # Still works: PRIME render offload through the render node, DRI_PRIME=1 <program> (OpenGL, Vulkan).\n\
         # Does not work while this file is here: screens on outputs wired to the discrete GPU ({outs});\n\
         # xrandr --listproviders shows one provider. Takes effect at the next sign-in. Remove: {UNDO}\n\
         Section \"ServerFlags\"\n\
         \x20   Option \"AutoAddGPU\" \"off\"\n\
         EndSection\n",
        ig.card,
        ig.driver,
        ig.slot.as_deref().unwrap_or("")
    )
    .into_bytes()
}

pub fn bridge_rule_text(pairs: &[(&DgpuInfo, &detect::BridgeInfo)]) -> Vec<u8> {
    let mut lines = vec![
        "# nfua-hwsetup, hybrid GPU sleep: the PCIe port above the discrete GPU may power down while the GPU".to_string(),
        format!("# sleeps (runtime power management \"auto\"). Remove: {UNDO}"),
    ];
    for (d, b) in pairs {
        lines.push(format!(
            "# {} above {} ({})",
            b.slot,
            d.slot.as_deref().unwrap_or(""),
            d.driver
        ));
        let mut m = vec![
            r#"ACTION=="add|change""#.to_string(),
            r#"SUBSYSTEM=="pci""#.to_string(),
            format!(r#"KERNEL=="{}""#, b.slot),
        ];
        if let Some(ref v) = b.vendor_id {
            m.push(format!(r#"ATTR{{vendor}}=="{v}""#));
        }
        if let Some(ref dv) = b.device_id {
            m.push(format!(r#"ATTR{{device}}=="{dv}""#));
        }
        m.push(r#"ATTR{power/control}="auto""#.to_string());
        lines.push(m.join(", "));
    }
    format!("{}\n", lines.join("\n")).into_bytes()
}

pub fn sysctl_text(n: &NicReport, keys: &[(&str, &str)], undo: &str) -> Vec<u8> {
    let names = n
        .physical
        .iter()
        .map(|p| format!("{} ({})", p.name, p.kind))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = format!(
        "# nfua-hwsetup, dual network route protection. Installed because this computer has {} physical\n\
         # network interfaces: {names}. With two of them up on one subnet (cable + wireless on the same\n\
         # network) the kernel answers ARP for every address on every interface, so the router learns the\n\
         # wrong port and replies flip between them. arp_ignore=1: answer only on the interface that holds\n\
         # the address; arp_announce=2: always use that interface's own address as the ARP source.\n\
         # Remove: {undo}\n",
        n.count
    );
    for (k, v) in keys {
        out.push_str(&format!("{k} = {v}\n"));
    }
    out.into_bytes()
}

pub fn rule_slots(text: Option<&str>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Some(t) = text else {
        return out;
    };
    let needle = r#"KERNEL==""#;
    let mut rest = t;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if let Some(end) = after.find('"') {
            let slot = &after[..end];
            if !slot.is_empty()
                && slot
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
            {
                out.insert(slot.to_string());
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out
}

pub fn xconf_plan(h: &HybridReport) -> PartPlan {
    let mut p = PartPlan::empty(
        "xconf",
        format!("Hybrid GPU sleep: the X server leaves the discrete GPU alone ({XCONF})"),
    );
    // `xconf_text` needs the integrated GPU: a "hybrid" verdict without one is refused, not a panic.
    if h.verdict != "hybrid" || h.igpu.is_none() {
        p.why = h.reason.clone();
        return p;
    }
    let nv: Vec<&str> = h
        .dgpus
        .iter()
        .filter(|d| !detect::MESA_DGPU_DRIVERS.contains(&d.driver.as_str()))
        .map(|d| d.card.as_str())
        .collect();
    if !nv.is_empty() {
        p.why = format!(
            "the discrete GPU {} is on the nvidia driver: its PRIME render offload needs the card as an \
             X GPU screen, which this file would remove; that driver's own runtime power management \
             keeps the card asleep instead. Not installed",
            nv.join(", ")
        );
        p.notes.push(
            "Programs opt in to the discrete GPU with prime-run <program> \
             (games: prime-run %command% in their launch options)."
                .to_string(),
        );
        return p;
    }
    let busy: Vec<String> = h
        .dgpus
        .iter()
        .flat_map(|d| d.outputs_in_use.iter().map(move |o| format!("{} {o}", d.card)))
        .collect();
    if !busy.is_empty() {
        p.why = format!(
            "a screen is connected to an output of the discrete GPU now ({}): with this file it would \
             stay dark after the next sign-in. Not installed",
            busy.join(", ")
        );
        return p;
    }
    p.install = true;
    p.why = h.reason.clone();
    p.files.push(PlannedFile {
        dest: XCONF.to_string(),
        data: xconf_text(h),
        mode: 0o644,
    });
    p.notes.push(
        "Still works: DRI_PRIME=1 <program> renders on the discrete GPU through its render node \
         (OpenGL and Vulkan); games opt in with DRI_PRIME=1 in their launch options."
            .to_string(),
    );
    p.notes.push(
        "Takes effect at the next sign-in (the X server reads it when it starts).".to_string(),
    );
    let outs: BTreeSet<&str> = h
        .dgpus
        .iter()
        .flat_map(|d| d.outputs.iter().map(String::as_str))
        .collect();
    if !outs.is_empty() {
        let joined = outs.into_iter().collect::<Vec<_>>().join(", ");
        p.warnings.push(format!(
            "Outputs wired to the discrete GPU ({joined}) will not show a picture while this file is \
             installed (no reverse PRIME without the GPU screen). To use them: {UNDO}"
        ));
    }
    let err: Vec<&str> = h
        .dgpus
        .iter()
        .filter(|d| d.power.as_deref() == Some("error"))
        .map(|d| d.card.as_str())
        .collect();
    if !err.is_empty() {
        p.notes.push(format!(
            "The discrete GPU {} is in runtime power state \"error\" now (its firmware failed after \
             repeated wake-ups); it stays unavailable until the next start.",
            err.join(", ")
        ));
    }
    p
}

/// Unattended `--boot` plan for X11 `AutoAddGPU off`: never written automatically on Mesa hybrid
/// laptops, because external monitors wired to the discrete GPU would stay dark until reboot.
/// Users can still opt in explicitly with `nfua-hwsetup --system`.
pub fn boot_xconf_plan(h: &HybridReport) -> PartPlan {
    let mut p = xconf_plan(h);
    if p.install {
        p.install = false;
        p.files.clear();
        p.warnings.clear();
        p.why = "unattended --boot does not write AutoAddGPU off on Mesa hybrid laptops \
                 (external monitors wired to the discrete GPU would stay dark until reboot); \
                 use nfua-hwsetup --system to opt in explicitly"
            .to_string();
    }
    p
}

pub fn bridge_plan(h: &HybridReport, rule_now: Option<&str>) -> PartPlan {
    let mut p = PartPlan::empty(
        "bridge",
        format!(
            "Hybrid GPU sleep: the PCIe port above the discrete GPU may power down ({BRIDGE_RULE})"
        ),
    );
    if h.verdict != "hybrid" {
        p.why = h.reason.clone();
        return p;
    }
    let owned = rule_slots(rule_now);
    let mut pairs: Vec<(&DgpuInfo, detect::BridgeInfo)> = Vec::new();
    let mut skip: Vec<String> = Vec::new();
    for d in &h.dgpus {
        match &d.bridge {
            None => {
                skip.push(format!(
                    "{} ({}): no PCIe bridge above it",
                    d.card,
                    d.slot.as_deref().unwrap_or("")
                ));
            }
            Some(b) if !b.bridge => {
                skip.push(format!(
                    "{} ({}): no PCIe bridge above it",
                    d.card,
                    d.slot.as_deref().unwrap_or("")
                ));
            }
            Some(b) if b.power_control.as_deref() == Some("auto") && owned.contains(&b.slot) => {
                let mut b2 = b.clone();
                b2.power_control = Some("auto (set by this installer's rule)".to_string());
                pairs.push((d, b2));
            }
            Some(b) if b.power_control.as_deref() == Some("auto") => {
                skip.push(format!("{}: the port {} is already \"auto\"", d.card, b.slot));
            }
            Some(b) => {
                pairs.push((d, b.clone()));
            }
        }
    }
    if pairs.is_empty() {
        p.why = format!("nothing to do: {}", skip.join("; "));
        return p;
    }
    p.install = true;
    p.why = pairs
        .iter()
        .map(|(d, b)| {
            let pc = b.power_control.as_deref().unwrap_or("None");
            let desc = if pc.starts_with("auto") {
                pc.to_string()
            } else {
                format!("\"{pc}\" (never powers down)")
            };
            format!("port {} above {}: {desc}", b.slot, d.card)
        })
        .collect::<Vec<_>>()
        .join("; ");
    let refs: Vec<(&DgpuInfo, &detect::BridgeInfo)> =
        pairs.iter().map(|(d, b)| (*d, b)).collect();
    p.files.push(PlannedFile {
        dest: BRIDGE_RULE.to_string(),
        data: bridge_rule_text(&refs),
        mode: 0o644,
    });
    p.after.push(vec![
        "udevadm".to_string(),
        "control".to_string(),
        "--reload".to_string(),
    ]);
    for (_, b) in &pairs {
        p.attrs
            .insert(format!("{}/power/control", b.path), "auto".to_string());
    }
    p.notes.extend(skip);
    p.notes
        .push("The rule applies at every start; the port is set to \"auto\" now as well.".to_string());
    p
}

pub fn dgpu_pm_rule_text(cards: &[&DgpuInfo], undo: &str) -> Vec<u8> {
    let mut lines = vec![
        "# nfua-hwsetup, hybrid GPU sleep: the discrete GPU may enter runtime D3 when idle"
            .to_string(),
        format!("# (runtime power management \"auto\"). Remove: {undo}"),
    ];
    for d in cards {
        let slot = d.slot.as_deref().unwrap_or("");
        let drv = if d.driver.is_empty() {
            "no driver"
        } else {
            d.driver.as_str()
        };
        lines.push(format!("# {slot} ({drv})"));
        let mut m = vec![
            r#"ACTION=="add|bind|change""#.to_string(),
            r#"SUBSYSTEM=="pci""#.to_string(),
            format!(r#"KERNEL=="{slot}""#),
        ];
        if let Some(ref v) = d.vendor_id {
            m.push(format!(r#"ATTR{{vendor}}=="{v}""#));
        }
        if let Some(ref dv) = d.device_id {
            m.push(format!(r#"ATTR{{device}}=="{dv}""#));
        }
        m.push(r#"TEST=="power/control""#.to_string());
        m.push(r#"ATTR{power/control}="auto""#.to_string());
        lines.push(m.join(", "));
    }
    format!("{}\n", lines.join("\n")).into_bytes()
}

pub fn dgpu_pm_plan(
    h: &HybridReport,
    dgpu_controls: &BTreeMap<String, String>,
    rule_now: Option<&str>,
    undo: &str,
) -> PartPlan {
    let mut p = PartPlan::empty(
        "dgpu-pm",
        format!("Hybrid GPU sleep: discrete GPU runtime power management ({DGPU_PM_RULE})"),
    );
    if h.verdict != "hybrid" {
        p.why = h.reason.clone();
        return p;
    }
    let owned = rule_slots(rule_now);
    let mut need: Vec<&DgpuInfo> = Vec::new();
    let mut skip: Vec<String> = Vec::new();
    for d in &h.dgpus {
        let Some(ref slot) = d.slot else {
            continue;
        };
        let ctrl = dgpu_controls.get(slot).map(String::as_str);
        let asleep = matches!(
            d.power.as_deref(),
            Some("suspended") | Some("suspending") | Some("error")
        );
        if ctrl == Some("on")
            || (ctrl == Some("auto") && owned.contains(slot))
            || (asleep && owned.contains(slot))
        {
            need.push(d);
        } else if matches!(d.power.as_deref(), Some("suspended") | Some("suspending")) {
            skip.push(format!(
                "{} ({slot}): already {}",
                d.card,
                d.power.as_deref().unwrap_or("")
            ));
        } else if ctrl == Some("auto") {
            skip.push(format!("{} ({slot}): power/control is already \"auto\"", d.card));
        } else {
            skip.push(format!("{} ({slot}): power/control unavailable", d.card));
        }
    }
    if need.is_empty() {
        p.why = format!(
            "nothing to do: {}",
            if skip.is_empty() {
                "no discrete GPU needing runtime D3".to_string()
            } else {
                skip.join("; ")
            }
        );
        return p;
    }
    p.install = true;
    p.why = need
        .iter()
        .map(|d| {
            let slot = d.slot.as_deref().unwrap_or("");
            if let Some(ctrl) = dgpu_controls.get(slot) {
                format!("{} ({slot}): power/control is {ctrl}", d.card)
            } else {
                format!(
                    "{} ({slot}): runtime state {} (rule kept)",
                    d.card,
                    d.power.as_deref().unwrap_or("None")
                )
            }
        })
        .collect::<Vec<_>>()
        .join("; ");
    p.files.push(PlannedFile {
        dest: DGPU_PM_RULE.to_string(),
        data: dgpu_pm_rule_text(&need, undo),
        mode: 0o644,
    });
    p.after.push(vec![
        "udevadm".to_string(),
        "control".to_string(),
        "--reload".to_string(),
    ]);
    for d in &need {
        if !matches!(
            d.power.as_deref(),
            Some("suspended") | Some("suspending") | Some("error")
        ) {
            if let Some(ref slot) = d.slot {
                p.attrs.insert(
                    format!("/sys/bus/pci/devices/{slot}/power/control"),
                    "auto".to_string(),
                );
            }
        }
    }
    p.notes.extend(skip);
    p
}

pub fn nvidia_sleep_text(undo: &str) -> Vec<u8> {
    format!(
        "{NVIDIA_SLEEP_MARK}.\n\
         # Preserves GPU video memory allocations across suspend and hibernate.\n\
         # Remove: {undo}\n\
         options nvidia NVreg_PreserveVideoMemoryAllocations=1\n"
    )
    .into_bytes()
}

pub fn nvidia_sleep_plan(
    h: &HybridReport,
    own: Option<(&str, &str)>,
    missing_units: &[String],
    undo: &str,
) -> PartPlan {
    let mut p = PartPlan::empty(
        "nvidia-sleep",
        format!("NVIDIA sleep memory preservation ({NVIDIA_SLEEP_MODPROBE})"),
    );
    let nv: Vec<&str> = h
        .cards
        .iter()
        .filter(|c| c.real_gpu && c.driver == "nvidia")
        .map(|c| c.card.as_str())
        .collect();
    if nv.is_empty() {
        p.why = "no GPU on the nvidia driver: nothing to do".to_string();
        return p;
    }
    if let Some((file, line)) = own {
        p.why = format!(
            "NVreg_PreserveVideoMemoryAllocations is already configured ({file}: {line}): left alone"
        );
        return p;
    }
    if !missing_units.is_empty() {
        p.why = format!(
            "NVIDIA suspend unit(s) missing or not enabled ({}): skipping \
             NVreg_PreserveVideoMemoryAllocations so suspend/resume cannot hang",
            missing_units.join(", ")
        );
        return p;
    }
    p.install = true;
    p.why = format!(
        "GPU on the nvidia driver ({}) with NVIDIA suspend units enabled and no \
         NVreg_PreserveVideoMemoryAllocations configured",
        nv.join(", ")
    );
    p.files.push(PlannedFile {
        dest: NVIDIA_SLEEP_MODPROBE.to_string(),
        data: nvidia_sleep_text(undo),
        mode: 0o644,
    });
    p
}

pub fn route_plan(n: &NicReport) -> PartPlan {
    let mut p = PartPlan::empty(
        "route",
        format!("Dual network route protection ({SYSCTL} + {DISPATCHER})"),
    );
    let have = if n.physical.is_empty() {
        "none".to_string()
    } else {
        n.physical
            .iter()
            .map(|x| format!("{} ({}, {})", x.name, x.kind, x.operstate))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if n.count < 2 {
        p.why = format!("{} physical network interface ({have}): nothing to do", n.count);
        return p;
    }
    p.install = true;
    p.why = format!("{} physical network interfaces: {have}", n.count);
    p.files.push(PlannedFile {
        dest: SYSCTL.to_string(),
        data: sysctl_text(n, ROUTE_SYSCTL, UNDO),
        mode: 0o644,
    });
    p.after.push(vec![
        "sysctl".to_string(),
        "-q".to_string(),
        "-p".to_string(),
        SYSCTL.to_string(),
    ]);
    for (k, v) in ROUTE_SYSCTL {
        p.sysctl.insert((*k).to_string(), (*v).to_string());
    }
    if n.networkmanager {
        p.files.push(PlannedFile {
            dest: DISPATCHER.to_string(),
            data: DISPATCHER_WRAPPER_BYTES.to_vec(),
            mode: 0o755,
        });
        p.notes.push(
            "The dispatcher script runs when an interface comes up or changes: when two physical \
             interfaces hold addresses on one subnet and one of them lost its subnet route, it puts \
             the route back with that interface's own metric, so the lower-metric (cable) route \
             stays preferred."
                .to_string(),
        );
    } else {
        p.notes.push(
            "NetworkManager is not installed: only the ARP settings are installed.".to_string(),
        );
    }
    p.notes
        .push("Changes nothing while only one interface is connected.".to_string());
    p
}

pub fn helper_plan(n: &NicReport, packaged: bool) -> PartPlan {
    let mut p = PartPlan::empty(
        "regdomain",
        "Wi-Fi country helper for Network Settings (io.github.nfuaos.HwSetup1)".to_string(),
    );
    let wifi: Vec<&str> = n
        .physical
        .iter()
        .filter(|x| x.kind == "wireless")
        .map(|x| x.name.as_str())
        .collect();
    if wifi.is_empty() && n.wifi_phys.is_empty() {
        p.why = "no Wi-Fi adapter: nothing to do".to_string();
        return p;
    }
    if packaged {
        p.why = format!(
            "the package nfua-hwsetup ships this helper ({PACKAGED_HELPER}, bus-activated): \
             nothing to do (dpkg keeps its files)"
        );
        return p;
    }
    let adapters = if !wifi.is_empty() {
        wifi.join(", ")
    } else {
        n.wifi_phys.join(", ")
    };
    p.install = true;
    p.why = format!("Wi-Fi adapter: {adapters}");
    p.files.push(PlannedFile {
        dest: HELPER.to_string(),
        data: HELPER_WRAPPER_BYTES.to_vec(),
        mode: 0o755,
    });
    p.files.push(PlannedFile {
        dest: HELPER_CONF.to_string(),
        data: DBUS_CONF_BYTES.to_vec(),
        mode: 0o644,
    });
    p.files.push(PlannedFile {
        dest: HELPER_SERVICE.to_string(),
        data: DBUS_SERVICE_BYTES.to_vec(),
        mode: 0o644,
    });
    p.files.push(PlannedFile {
        dest: HELPER_POLICY.to_string(),
        data: POLKIT_POLICY_BYTES.to_vec(),
        mode: 0o644,
    });
    p.after
        .push(DBUS_RELOAD.iter().map(|s| (*s).to_string()).collect());
    p.notes.push(
        "Network Settings > Wi-Fi > Country or region > Change… asks it to set the country: the \
         password every time (polkit auth_admin), kept in /etc/modprobe.d/nfua-regdom.conf and \
         applied at once with iw reg set."
            .to_string(),
    );
    p
}

pub fn distributor_text(mark: &str, undo: &str) -> Vec<u8> {
    format!(
        "{mark}\n\
         # The name GRUB gives this system in its boot menu (and its menu entries' class). Only this one\n\
         # variable: the kernel command line and every other GRUB setting stay where they are\n\
         # ({GRUB_DEFAULT}). update-grub reads this folder after {GRUB_DEFAULT}, so this value wins over a\n\
         # GRUB_DISTRIBUTOR there. Remove: {undo}\n\
         GRUB_DISTRIBUTOR=\"{DISTRIBUTOR}\"\n"
    )
    .into_bytes()
}

pub fn colors_script_text(mark: &str, undo: &str) -> Vec<u8> {
    format!(
        "#!/bin/sh\n\
         {mark}\n\
         # Keeps GRUB's menu white on black, as before the name {DISTRIBUTOR}: the theme script 05_debian_theme\n\
         # keeps that look only for the base distribution's own names and switches any other name to\n\
         # cyan on blue. This runs after it (06) and only sets the two menu colours. Remove: {undo}\n\
         set -e\n\
         echo \"set menu_color_normal=white/black\"\n\
         echo \"set menu_color_highlight=black/light-gray\"\n"
    )
    .into_bytes()
}

fn find_grub_distributor_line(text: &str) -> Option<&str> {
    for line in text.lines() {
        let trimmed = line.trim_start();
        let rest = trimmed
            .strip_prefix("export")
            .and_then(|s| {
                if s.starts_with(char::is_whitespace) {
                    Some(s.trim_start())
                } else {
                    None
                }
            })
            .unwrap_or(trimmed);
        if rest.starts_with("GRUB_DISTRIBUTOR=") {
            return Some(line.trim());
        }
    }
    None
}

pub fn grub_override(dropins: &BTreeMap<String, String>) -> Option<(String, String)> {
    let own = "60-nfua-distributor.cfg";
    for (name, text) in dropins {
        if name.as_str() <= own || !name.ends_with(".cfg") {
            continue;
        }
        if let Some(line) = find_grub_distributor_line(text) {
            return Some((format!("{GRUB_D}/{name}"), line.to_string()));
        }
    }
    None
}

pub fn grub_name_now(default_text: &str, dropins: &BTreeMap<String, String>) -> Option<String> {
    let mut val = None;
    let mut scan = |text: &str| {
        for line in text.lines() {
            let trimmed = line.trim_start();
            let rest = trimmed
                .strip_prefix("export")
                .and_then(|s| {
                    if s.starts_with(char::is_whitespace) {
                        Some(s.trim_start())
                    } else {
                        None
                    }
                })
                .unwrap_or(trimmed);
            if let Some(rhs) = rest.strip_prefix("GRUB_DISTRIBUTOR=") {
                let v = rhs.trim().trim_matches(|c| c == '\'' || c == '"');
                val = Some(v.to_string());
            }
        }
    };
    scan(default_text);
    for (name, text) in dropins {
        if name.ends_with(".cfg") {
            scan(text);
        }
    }
    val
}

pub fn distributor_plan(
    grub: Option<&GrubState>,
    undo: &str,
    update: bool,
    mark: Option<&str>,
) -> PartPlan {
    let mut p = PartPlan::empty(
        "distributor",
        format!("GRUB boot menu name \"{DISTRIBUTOR}\" ({DISTRIBUTOR_FILE})"),
    );
    let mark = mark.unwrap_or("# Written by nfua-hwsetup install.py --system (NFUA OS boot menu name).");
    let Some(g) = grub else {
        p.why = "the GRUB setup was not read: nothing to do".to_string();
        return p;
    };
    if !g.has_grub {
        p.why = format!(
            "GRUB is not set up here (no {GRUB_DEFAULT}, update-grub or grub-mkconfig): nothing to do"
        );
        return p;
    }
    if let Some((file, line)) = grub_override(&g.dropins) {
        p.why = format!("{file} sets the name itself and is read after this file ({line}): left alone");
        return p;
    }
    p.install = true;
    p.why = match &g.name_now {
        Some(now) if !now.is_empty() => format!("GRUB_DISTRIBUTOR=\"{DISTRIBUTOR}\" (now: {now})"),
        _ => format!("GRUB_DISTRIBUTOR=\"{DISTRIBUTOR}\""),
    };
    p.files.push(PlannedFile {
        dest: DISTRIBUTOR_FILE.to_string(),
        data: distributor_text(mark, undo),
        mode: 0o644,
    });
    p.files.push(PlannedFile {
        dest: COLORS_SCRIPT.to_string(),
        data: colors_script_text(mark, undo),
        mode: 0o755,
    });
    if update {
        p.after
            .push(UPDATE_GRUB.iter().map(|s| (*s).to_string()).collect());
        p.after_if_written = true;
        p.notes.push(
            "update-grub then writes the boot menu again; the kernel command line (every option, \
             mitigations=off too) is not touched: the file sets only GRUB_DISTRIBUTOR."
                .to_string(),
        );
    }
    p.notes.push(format!(
        "The menu entry reads \"{DISTRIBUTOR} GNU/Linux\" (GRUB adds GNU/Linux to every name but the base \
         distribution's own); the menu stays white on black ({COLORS_SCRIPT})."
    ));
    p
}

pub fn system_plan(
    h: &HybridReport,
    n: &NicReport,
    rule_now: Option<&str>,
    skip: &[String],
    grub: Option<&GrubState>,
    packaged: bool,
) -> Vec<PartPlan> {
    let mut parts = vec![
        xconf_plan(h),
        bridge_plan(h, rule_now),
        route_plan(n),
        helper_plan(n, packaged),
        distributor_plan(grub, UNDO, true, None),
    ];
    for p in &mut parts {
        if skip.iter().any(|s| s == &p.id) {
            let was = p.why.clone();
            p.install = false;
            p.files.clear();
            p.after.clear();
            p.attrs.clear();
            p.sysctl.clear();
            p.warnings.clear();
            p.notes.clear();
            p.why = format!(
                "skipped by your choice (install.py --system --skip {}; back: --skip none). The hardware \
                 check said: {was}",
                p.id
            );
        }
    }
    parts
}

pub fn decode_card(h: &HybridReport) -> Option<(String, String)> {
    if h.verdict == "hybrid" {
        return h
            .igpu
            .as_ref()
            .map(|ig| (ig.card.clone(), ig.driver.clone()));
    }
    let real: Vec<&CardEntry> = h.cards.iter().filter(|c| c.real_gpu).collect();
    if let Some(c) = real.iter().find(|c| c.boot_vga) {
        return Some((c.card.clone(), c.driver.clone()));
    }
    real.first().map(|c| (c.card.clone(), c.driver.clone()))
}

pub fn video_plan(h: &HybridReport) -> (Option<VideoTarget>, String) {
    let Some((card, driver)) = decode_card(h) else {
        return (None, "no graphics processor found".to_string());
    };
    if !VAAPI_DRIVERS.contains(&driver.as_str()) {
        let drv_display = if driver.is_empty() {
            "no"
        } else {
            driver.as_str()
        };
        return (
            None,
            format!(
                "{card} is on the {drv_display} driver: browser video decoding is set up only on the {} drivers",
                VAAPI_DRIVERS.join(" / ")
            ),
        );
    }
    (
        Some(VideoTarget {
            card,
            driver,
            features: VAAPI_FEATURES.iter().map(|s| (*s).to_string()).collect(),
        }),
        String::new(),
    )
}

pub fn user_plan(h: &HybridReport) -> UserPlan {
    let (video, vwhy) = video_plan(h);
    let mut igpu = None;
    let mut why = Vec::new();
    let mut notes = Vec::new();

    if h.verdict != "hybrid" {
        why.push(h.reason.clone());
    } else if let Some(ref ig) = h.igpu {
        match &ig.render {
            None => why.push(format!(
                "the integrated GPU {} has no render node: no render-node override",
                ig.card
            )),
            Some(r) if !ig.render_present => why.push(format!(
                "the integrated GPU's render node {r} is not in /dev/dri: no render-node override"
            )),
            Some(r) => {
                let slot = ig.slot.clone().unwrap_or_default();
                igpu = Some(IgpuTarget {
                    tag: detect::pci_tag(&slot),
                    slot,
                    render: r.clone(),
                });
                why.push(h.reason.clone());
            }
        }
    }
    if !vwhy.is_empty() {
        why.push(vwhy);
    }
    let install = igpu.is_some() || video.is_some();

    if let Some(ref v) = video {
        notes.push(format!(
            "--enable-features={} in ~/.config/chromium-flags.conf and in the flags file of every \
             Chromium-based browser App Installer set up (one --enable-features line: the browser \
             reads only the last one, so your own features are merged into it): hardware video \
             decoding on {} ({}).",
            v.features.join(","),
            v.card,
            v.driver
        ));
    }
    if let Some(ref ig) = igpu {
        let nv_hybrid = detect::is_nvidia_hybrid(h);
        if !nv_hybrid {
            notes.push(format!(
                "DRI_PRIME={} in ~/.config/environment.d: every OpenGL / Vulkan program of the session \
                 uses the integrated GPU by its PCI address, not by the order the drivers loaded in.",
                ig.tag
            ));
        }
        notes.push(format!(
            "--render-node-override={} in ~/.config/chromium-flags.conf, electron-flags.conf and \
             the browsers' own flags files (read by the launchers that support a flags file): the \
             browser's GPU process and video decoding open the integrated GPU's render node instead \
             of the first one (which can be the discrete GPU's), so the discrete GPU stays asleep. \
             Kept current at every sign-in.",
            ig.render
        ));
        if nv_hybrid {
            notes.push(
                "The discrete GPU uses the nvidia driver: no DRI_PRIME environment entry is written; \
                 programs opt in to the discrete GPU with prime-run <program> \
                 (games: prime-run %command% in their launch options)."
                    .to_string(),
            );
        } else {
            notes.push(
                "Games opt in to the discrete GPU with DRI_PRIME=1 in their launch options \
                 (it replaces the session's value for that program)."
                    .to_string(),
            );
        }
    }

    UserPlan {
        id: "igpu-apps".to_string(),
        title: "Chromium-based apps: video decoding on the GPU, the integrated GPU on a hybrid laptop (your home folder)".to_string(),
        install,
        why: why.join("; "),
        notes,
        warnings: Vec::new(),
        files: Vec::new(),
        after: Vec::new(),
        attrs: BTreeMap::new(),
        sysctl: BTreeMap::new(),
        igpu,
        video,
    }
}
