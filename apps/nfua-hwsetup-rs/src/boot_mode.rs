//! Boot-time hardware and laptop quirks (`--boot [--root DIR] [--dry-run [--json] | --undo [--dry-run]]`).
//! 1:1 with `nfua_hwsetup/boot.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::automation::{self, realpath, EnvMap, MAX_DEPTH};
use crate::detect::{self, HybridReport, NicReport};
use crate::plan::{self, PartPlan, PlannedFile};
use crate::{distro_mode, sha256, system_mode, user_mode};

pub const BOOT_RECORD: &str = "/var/lib/nfua-hwsetup/boot-record.json";
pub const SKEL_CONFIG: &str = "/etc/skel/.config";
pub const UNDO: &str = "install.py --boot --undo";

fn mark_for(dest: &str) -> Option<&'static [u8]> {
    if dest == plan::XCONF || dest == plan::BRIDGE_RULE || dest == plan::DGPU_PM_RULE {
        return Some(b"nfua-hwsetup, hybrid GPU sleep");
    }
    if dest == plan::NVIDIA_SLEEP_MODPROBE {
        return Some(plan::NVIDIA_SLEEP_MARK.as_bytes());
    }
    if dest == plan::SYSCTL {
        return Some(b"# nfua-hwsetup, dual network route protection");
    }
    if dest == plan::DISPATCHER {
        return Some(b"nfua-route-heal");
    }
    if dest == format!("{SKEL_CONFIG}/environment.d/{}", user_mode::ENV_NAME) {
        return Some(b"# nfua-hwsetup:");
    }
    None
}

pub fn target_problem(root: &str) -> Option<String> {
    if root.is_empty() {
        return Some("--root DIR cannot be empty".to_string());
    }
    if !Path::new(root).is_absolute() {
        return Some(format!("--root {root}: an absolute path is needed"));
    }
    let real = realpath(Path::new(root));
    if !real.is_dir() {
        return Some(format!("--root {root} is not an existing folder"));
    }
    None
}

pub fn write_problem(real_root: &str, env: &EnvMap, euid: Option<u32>) -> Option<String> {
    if real_root != "/" {
        return None;
    }
    if automation::in_environ(env) {
        return Some(format!(
            "install.py --boot: started from an {}: only --dry-run or --root DIR is allowed",
            automation::label()
        ));
    }
    let eff = euid.unwrap_or_else(nfua_common_rs::paths::effective_uid);
    if let Some(why) = automation::session_problem(env, Some(eff), Path::new("/proc"), None) {
        return Some(format!("install.py --boot: {why}"));
    }
    if automation::has_harness_key(env) {
        return Some(
            "install.py --boot: inside a test harness the real system is never changed (use --root DIR)"
                .to_string(),
        );
    }
    if eff != 0 {
        return Some(
            "install.py --boot: must run as root (or pass --root DIR / --dry-run)".to_string(),
        );
    }
    if let Some(why) = automation::agent_ancestor_problem(Path::new("/proc"), None, MAX_DEPTH) {
        return Some(format!(
            "install.py --boot: started from an {} ({why}): only --dry-run or --root DIR is allowed",
            automation::label()
        ));
    }
    None
}

fn own_nvreg_sleep(root: &str) -> Option<(String, String)> {
    let mut files = Vec::new();
    for d in plan::NVIDIA_SLEEP_DIRS {
        files.extend(distro_mode::conf_files(root, None, d));
    }
    for rel in files {
        if rel == plan::NVIDIA_SLEEP_MODPROBE {
            continue;
        }
        let Some(text) = distro_mode::read_text(&distro_mode::at(root, &rel)) else {
            continue;
        };
        if text.contains(plan::NVIDIA_SLEEP_MARK) {
            continue;
        }
        for line in text.lines() {
            let trimmed = line.trim_start();
            let code = trimmed.split('#').next().unwrap_or("");
            let tokens: Vec<&str> = code.split_whitespace().collect();
            if tokens.len() >= 3
                && tokens[0] == "options"
                && tokens[1] == "nvidia"
                && tokens[2..]
                    .iter()
                    .any(|t| t.starts_with("NVreg_PreserveVideoMemoryAllocations"))
            {
                return Some((rel, line.trim().to_string()));
            }
        }
    }
    None
}

fn unit_exists_and_enabled(root: &str, unit: &str) -> bool {
    let has_unit = distro_mode::UNIT_DIRS
        .iter()
        .any(|d| fs::symlink_metadata(distro_mode::at(root, &format!("/{d}/{unit}"))).is_ok());
    if !has_unit {
        return false;
    }
    if let Ok(target) = fs::read_link(distro_mode::at(root, &format!("/etc/systemd/system/{unit}")))
    {
        if target == Path::new("/dev/null") {
            return false;
        }
    }
    for base in distro_mode::UNIT_DIRS {
        if let Ok(rd) = fs::read_dir(distro_mode::at(root, base)) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if (name.ends_with(".wants") || name.ends_with(".requires"))
                    && fs::symlink_metadata(entry.path().join(unit)).is_ok()
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn missing_nvidia_suspend_units(root: &str) -> Vec<String> {
    plan::NVIDIA_SUSPEND_UNITS
        .iter()
        .filter(|u| !unit_exists_and_enabled(root, u))
        .map(|u| (*u).to_string())
        .collect()
}

fn dgpu_controls(root: &str, h: &HybridReport) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if h.verdict != "hybrid" {
        return out;
    }
    for d in &h.dgpus {
        let Some(ref slot) = d.slot else {
            continue;
        };
        if matches!(
            d.power.as_deref(),
            Some("suspended") | Some("suspending") | Some("error")
        ) {
            continue;
        }
        if let Some(val) = detect::read_trimmed(&distro_mode::at(
            root,
            &format!("/sys/bus/pci/devices/{slot}/power/control"),
        )) {
            out.insert(slot.clone(), val);
        }
    }
    out
}

fn boot_route_plan(root: &str, n: &NicReport) -> PartPlan {
    let mut p = plan::route_plan(n);
    if !p.install {
        return p;
    }
    let files_check = distro_mode::conf_files(root, Some("/etc/sysctl.conf"), "/etc/sysctl.d");
    let mut keys: Vec<(&str, &str)> = Vec::new();
    for &(k, v) in plan::ROUTE_SYSCTL {
        if let Some((file, line)) = distro_mode::own_setting_match(
            root,
            &files_check,
            &[plan::SYSCTL],
            |ln| distro_mode::sysctl_line_matches(ln, k),
        ) {
            p.notes
                .push(format!("{k}: the target sets it itself ({file}: {line}): left alone"));
        } else {
            keys.push((k, v));
        }
    }
    p.files.clear();
    p.after.clear();
    p.sysctl.clear();
    if !keys.is_empty() {
        p.files.push(PlannedFile {
            dest: plan::SYSCTL.to_string(),
            data: plan::sysctl_text(n, &keys, UNDO),
            mode: 0o644,
        });
        p.after.push(vec![
            "sysctl".to_string(),
            "-q".to_string(),
            "-p".to_string(),
            plan::SYSCTL.to_string(),
        ]);
        for (k, v) in keys {
            p.sysctl.insert(k.to_string(), v.to_string());
        }
    }
    if n.networkmanager {
        p.files.push(PlannedFile {
            dest: plan::DISPATCHER.to_string(),
            data: plan::DISPATCHER_WRAPPER_BYTES.to_vec(),
            mode: 0o755,
        });
    }
    if p.files.is_empty() {
        p.install = false;
        p.why = format!("nothing to set: {}", p.notes.join("; "));
    }
    p
}

fn skel_vaapi_plan(root: &str, h: &HybridReport) -> PartPlan {
    let u = plan::user_plan(h);
    let mut p = PartPlan::empty(
        "skel-vaapi",
        format!("Default browser VA-API and hybrid GPU flags ({SKEL_CONFIG})"),
    );
    if !u.install {
        p.why = u.why;
        return p;
    }
    let node = u.igpu.as_ref().map(|ig| ig.render.as_str());
    let feats_owned: Vec<String> = u
        .video
        .as_ref()
        .map(|v| v.features.clone())
        .unwrap_or_default();
    let feats: Vec<&str> = feats_owned.iter().map(String::as_str).collect();

    let chrome_path = format!("{SKEL_CONFIG}/{}", user_mode::BROWSER_FLAGS);
    let chrome_cur = distro_mode::read_text(&distro_mode::at(root, &chrome_path));
    p.files.push(PlannedFile {
        dest: chrome_path,
        data: user_mode::flags_text(chrome_cur.as_deref(), node, &feats).into_bytes(),
        mode: 0o644,
    });
    if u.igpu.is_some() {
        let el_path = format!("{SKEL_CONFIG}/{}", user_mode::ELECTRON_FLAGS);
        let el_cur = distro_mode::read_text(&distro_mode::at(root, &el_path));
        p.files.push(PlannedFile {
            dest: el_path,
            data: user_mode::flags_text(el_cur.as_deref(), node, &[]).into_bytes(),
            mode: 0o644,
        });
        if !detect::is_nvidia_hybrid(h) {
            let env_path = format!("{SKEL_CONFIG}/environment.d/{}", user_mode::ENV_NAME);
            p.files.push(PlannedFile {
                dest: env_path,
                data: user_mode::env_text(&u).into_bytes(),
                mode: 0o644,
            });
        }
    }
    p.install = true;
    p.why = u.why;
    p.notes = u.notes;
    p
}

pub fn plan_boot(root: &str, env: &EnvMap) -> (HybridReport, NicReport, Vec<PartPlan>) {
    let is_fake = realpath(Path::new(root)) != Path::new("/");
    let mut sys_env = env.clone();
    sys_env.insert("NFUA_SYSROOT".to_string(), root.to_string());
    let h = detect::hybrid(&sys_env);
    let n = detect::nics(&sys_env, !is_fake);
    let bridge_now = distro_mode::read_text(&distro_mode::at(root, plan::BRIDGE_RULE));
    let dgpu_now = distro_mode::read_text(&distro_mode::at(root, plan::DGPU_PM_RULE));
    let own_nv = own_nvreg_sleep(root);
    let own_nv_ref = own_nv.as_ref().map(|(f, l)| (f.as_str(), l.as_str()));
    let missing_nv_units = missing_nvidia_suspend_units(root);
    let ctrls = dgpu_controls(root, &h);

    let parts = vec![
        plan::boot_xconf_plan(&h),
        plan::bridge_plan(&h, bridge_now.as_deref()),
        plan::dgpu_pm_plan(&h, &ctrls, dgpu_now.as_deref(), UNDO),
        plan::nvidia_sleep_plan(&h, own_nv_ref, &missing_nv_units, UNDO),
        boot_route_plan(root, &n),
        skel_vaapi_plan(root, &h),
    ];
    (h, n, parts)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BootFileRec {
    pub sha: String,
    pub backup: Option<String>,
    pub part: String,
    pub mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BootRecord {
    #[serde(default)]
    pub files: BTreeMap<String, BootFileRec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
}

fn read_record(root: &str) -> Option<BootRecord> {
    let text = distro_mode::read_text(&distro_mode::at(root, BOOT_RECORD))?;
    serde_json::from_str(&text).ok()
}

fn run_cmd(root: &str, is_fake: bool, argv: &[String], dry: bool, out: &mut dyn FnMut(&str)) -> i32 {
    out(&format!(
        "  {}run: {}",
        if dry { "would " } else { "" },
        argv.join(" ")
    ));
    if dry {
        return 0;
    }
    if is_fake {
        let p = distro_mode::at(root, system_mode::COMMAND_LOG);
        if let Some(parent) = p.parent() {
            if fs::create_dir_all(parent).is_err() {
                return 1;
            }
        }
        return match OpenOptions::new().create(true).append(true).open(&p) {
            Ok(mut f) => {
                if writeln!(f, "{}", argv.join(" ")).is_ok() {
                    0
                } else {
                    1
                }
            }
            Err(_) => 1,
        };
    }
    if argv.is_empty() {
        return 127;
    }
    Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
        .map(|o| o.status.code().unwrap_or(1))
        .unwrap_or(127)
}

fn set_attr(root: &str, attr: &str, value: &str, dry: bool, out: &mut dyn FnMut(&str)) -> bool {
    out(&format!(
        "  {}set {attr} = {value}",
        if dry { "would " } else { "" }
    ));
    if dry {
        return true;
    }
    let p = distro_mode::at(root, attr);
    if let Some(parent) = p.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            out(&format!("  warning: could not set {attr} = {value} ({e})"));
            return false;
        }
    }
    match fs::write(&p, format!("{value}\n")) {
        Ok(()) => true,
        Err(e) => {
            out(&format!("  warning: could not set {attr} = {value} ({e})"));
            false
        }
    }
}

fn is_foreign(dest: &str, cur: Option<&[u8]>, has_entry: bool) -> bool {
    let Some(bytes) = cur else {
        return false;
    };
    if has_entry {
        return false;
    }
    let Some(mark) = mark_for(dest) else {
        return false;
    };
    !bytes.windows(mark.len()).any(|w| w == mark)
}

pub fn apply(
    root: &str,
    parts: &[PartPlan],
    dry: bool,
    out: &mut dyn FnMut(&str),
) -> std::io::Result<i32> {
    let is_fake = realpath(Path::new(root)) != Path::new("/");
    let mut rec = read_record(root).unwrap_or_default();
    let stamp = sha256::now_stamp();
    let mut desired: BTreeSet<String> = BTreeSet::new();
    let mut changed = false;
    let mut udev_dirty = false;

    for p in parts {
        if !p.install {
            continue;
        }
        out(&format!("{}:", p.id));
        let mut wrote = false;
        for f in &p.files {
            desired.insert(f.dest.clone());
            let cur = distro_mode::read_bytes(&distro_mode::at(root, &f.dest));
            let entry = rec.files.get(&f.dest).cloned();
            if is_foreign(&f.dest, cur.as_deref(), entry.is_some()) {
                out(&format!(
                    "  {} exists (not written by nfua-hwsetup): left alone",
                    f.dest
                ));
                continue;
            }
            if cur.as_deref() == Some(f.data.as_slice()) {
                out(&format!("  {} is current", f.dest));
                rec.files.insert(
                    f.dest.clone(),
                    BootFileRec {
                        sha: sha256::sha256_hex(&f.data),
                        backup: entry.and_then(|e| e.backup),
                        part: p.id.clone(),
                        mode: f.mode,
                    },
                );
                continue;
            }
            let mut backup = entry.as_ref().and_then(|e| e.backup.clone());
            let differs = match (&cur, &entry) {
                (Some(bytes), Some(e)) => sha256::sha256_hex(bytes) != e.sha,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if differs {
                let bk = format!(
                    "{}/{stamp}/{}",
                    distro_mode::BACKUP_DIR,
                    f.dest.trim_start_matches('/')
                );
                out(&format!(
                    "  {}copy {} to {bk}",
                    if dry { "would " } else { "" },
                    f.dest
                ));
                if !dry {
                    distro_mode::copy_in_root(root, &f.dest, &bk, true)?;
                }
                backup = Some(bk);
            }
            out(&format!(
                "  {}write {} ({:o})",
                if dry { "would " } else { "" },
                f.dest,
                f.mode
            ));
            if !dry {
                distro_mode::atomic_write(root, &f.dest, &f.data, f.mode)?;
                wrote = true;
                changed = true;
                if f.dest.starts_with("/etc/udev/rules.d/") {
                    udev_dirty = true;
                }
            }
            rec.files.insert(
                f.dest.clone(),
                BootFileRec {
                    sha: sha256::sha256_hex(&f.data),
                    backup,
                    part: p.id.clone(),
                    mode: f.mode,
                },
            );
        }
        for argv in &p.after {
            if argv.first().map(String::as_str) == Some("udevadm") && !dry {
                continue;
            }
            if wrote || dry {
                run_cmd(root, is_fake, argv, dry, out);
            }
        }
        for (attr, value) in &p.attrs {
            let cur_val = detect::read_trimmed(&distro_mode::at(root, attr));
            if cur_val.as_deref() == Some(value.as_str()) {
                continue;
            }
            set_attr(root, attr, value, dry, out);
        }
    }

    // Remove previously managed files whose part no longer applies on current hardware.
    let prev_keys: Vec<String> = rec.files.keys().cloned().collect();
    for dest in prev_keys {
        if desired.contains(&dest) {
            continue;
        }
        let entry = rec.files[&dest].clone();
        let cur = distro_mode::read_bytes(&distro_mode::at(root, &dest));
        let Some(bytes) = cur else {
            if !dry {
                rec.files.remove(&dest);
                changed = true;
            }
            continue;
        };
        if sha256::sha256_hex(&bytes) != entry.sha {
            continue;
        }
        if let Some(ref bk) = entry.backup {
            if distro_mode::at(root, bk).exists() {
                out(&format!(
                    "  {}put back {dest} from {bk}",
                    if dry { "would " } else { "" }
                ));
                if !dry {
                    distro_mode::copy_in_root(root, bk, &dest, false)?;
                    rec.files.remove(&dest);
                    changed = true;
                }
            } else {
                out(&format!(
                    "  {}remove {dest}",
                    if dry { "would " } else { "" }
                ));
                if !dry {
                    let _ = fs::remove_file(distro_mode::at(root, &dest));
                    rec.files.remove(&dest);
                    changed = true;
                }
            }
        } else {
            out(&format!(
                "  {}remove {dest}",
                if dry { "would " } else { "" }
            ));
            if !dry {
                let _ = fs::remove_file(distro_mode::at(root, &dest));
                rec.files.remove(&dest);
                changed = true;
            }
        }
        if dest.starts_with("/etc/udev/rules.d/") {
            udev_dirty = true;
        }
    }

    if udev_dirty && !dry {
        let cmd = vec![
            "udevadm".to_string(),
            "control".to_string(),
            "--reload".to_string(),
        ];
        run_cmd(root, is_fake, &cmd, false, out);
    }

    if !dry && (changed || !rec.files.is_empty()) {
        rec.time = Some(sha256::now_ymd_hms());
        let json = format!(
            "{}\n",
            serde_json::to_string_pretty(&rec)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
        );
        distro_mode::atomic_write(root, BOOT_RECORD, json.as_bytes(), 0o644)?;
    }
    Ok(0)
}

pub fn undo(root: &str, dry: bool, out: &mut dyn FnMut(&str)) -> std::io::Result<i32> {
    let Some(rec) = read_record(root) else {
        out(&format!(
            "install.py --boot --undo: nothing was written into {root} by --boot; nothing changed"
        ));
        return Ok(0);
    };
    if rec.files.is_empty() {
        out(&format!(
            "install.py --boot --undo: nothing was written into {root} by --boot; nothing changed"
        ));
        return Ok(0);
    }
    let is_fake = realpath(Path::new(root)) != Path::new("/");
    let mut left: BTreeMap<String, BootFileRec> = BTreeMap::new();
    let mut udev_dirty = false;
    for (dest, e) in &rec.files {
        let cur = distro_mode::read_bytes(&distro_mode::at(root, dest));
        if let Some(ref bytes) = cur {
            if sha256::sha256_hex(bytes) != e.sha {
                out(&format!("  {dest} was changed since it was written: left alone"));
                left.insert(dest.clone(), e.clone());
                continue;
            }
        }
        if let Some(ref bk) = e.backup {
            if distro_mode::at(root, bk).exists() {
                out(&format!(
                    "  {}put back {dest} from {bk}",
                    if dry { "would " } else { "" }
                ));
                if !dry {
                    distro_mode::copy_in_root(root, bk, dest, false)?;
                }
                if dest.starts_with("/etc/udev/rules.d/") {
                    udev_dirty = true;
                }
                continue;
            }
        }
        if cur.is_some() {
            out(&format!(
                "  {}remove {dest}",
                if dry { "would " } else { "" }
            ));
            if !dry {
                let _ = fs::remove_file(distro_mode::at(root, dest));
            }
        }
        if dest.starts_with("/etc/udev/rules.d/") {
            udev_dirty = true;
        }
    }
    if udev_dirty && !dry {
        let cmd = vec![
            "udevadm".to_string(),
            "control".to_string(),
            "--reload".to_string(),
        ];
        run_cmd(root, is_fake, &cmd, false, out);
    }
    if !dry {
        if !left.is_empty() {
            let new_rec = BootRecord {
                files: left,
                time: None,
            };
            let json = format!(
                "{}\n",
                serde_json::to_string_pretty(&new_rec)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
            );
            distro_mode::atomic_write(root, BOOT_RECORD, json.as_bytes(), 0o644)?;
        } else {
            let _ = fs::remove_file(distro_mode::at(root, BOOT_RECORD));
        }
    }
    out(&format!(
        "Done{}.",
        if dry { " (dry run: nothing changed)" } else { "" }
    ));
    Ok(0)
}

pub fn as_json(
    root: &str,
    h: &HybridReport,
    n: &NicReport,
    parts: &[PartPlan],
    refused: Option<&str>,
) -> Value {
    let parts_json: Vec<Value> = parts
        .iter()
        .map(|p| {
            let files: Vec<Value> = p
                .files
                .iter()
                .map(|f| {
                    serde_json::json!({
                        "path": f.dest,
                        "mode": format!("{:o}", f.mode),
                        "text": String::from_utf8_lossy(&f.data),
                    })
                })
                .collect();
            serde_json::json!({
                "id": p.id,
                "title": p.title,
                "install": p.install,
                "why": p.why,
                "notes": p.notes,
                "warnings": p.warnings,
                "files": files,
                "attrs": p.attrs,
                "after": p.after,
            })
        })
        .collect();
    serde_json::json!({
        "root": root,
        "refused": refused,
        "graphics": h,
        "network": n,
        "parts": parts_json,
    })
}

pub fn main_boot(
    root: Option<&str>,
    dry: bool,
    js: bool,
    do_undo: bool,
    env: &EnvMap,
    euid: Option<u32>,
    out: &mut dyn FnMut(&str),
) -> i32 {
    let raw_root = root.unwrap_or("/");
    if let Some(why) = target_problem(raw_root) {
        if js {
            let payload = serde_json::json!({
                "root": raw_root,
                "refused": format!("install.py --boot: {why}"),
            });
            out(&serde_json::to_string_pretty(&payload).unwrap_or_default());
        } else {
            out(&format!("install.py --boot: {why}"));
        }
        return 2;
    }
    let real = realpath(Path::new(raw_root))
        .to_string_lossy()
        .into_owned();
    if do_undo {
        if !dry {
            if let Some(why) = write_problem(&real, env, euid) {
                out(&why);
                return 2;
            }
        }
        return match undo(&real, dry, out) {
            Ok(rc) => rc,
            Err(e) => {
                out(&format!("install.py --boot --undo: could not update {real}: {e}"));
                1
            }
        };
    }
    let (h, n, parts) = plan_boot(&real, env);
    if js {
        let payload = as_json(&real, &h, &n, &parts, None);
        out(&serde_json::to_string_pretty(&payload).unwrap_or_default());
        return 0;
    }
    for line in system_mode::detected(&h, &n) {
        out(&line);
    }
    out("");
    for p in &parts {
        system_mode::show_part(p, out);
    }
    let rec = read_record(&real).unwrap_or_default();
    if !parts.iter().any(|p| p.install) && rec.files.is_empty() {
        out(&format!("\nNothing to apply under {real}."));
        return 0;
    }
    if !dry {
        if let Some(why) = write_problem(&real, env, euid) {
            out(&why);
            return 2;
        }
    }
    out(&format!(
        "\nApplying{} under {real}:",
        if dry { " (dry run: nothing changes)" } else { "" }
    ));
    match apply(&real, &parts, dry, out) {
        Ok(rc) => rc,
        Err(e) => {
            out(&format!("install.py --boot: could not write under {real}: {e}"));
            1
        }
    }
}
