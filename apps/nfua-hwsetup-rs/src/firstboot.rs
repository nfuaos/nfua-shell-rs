//! First-boot GPU fingerprint, xconf reconciliation, stock `gpu-manager.service`
//! condition evaluation, and boot quirks runner (1:1 with `system/nfua-gpu-firstboot`).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::automation::{self, realpath, EnvMap};
use crate::{boot_mode, distro_mode};

const XCONF_REL: &str = "etc/X11/xorg.conf.d/31-nfua-hybrid-gpu-sleep.conf";
const XCONF_BK_DIR_REL: &str = "var/backups/nfua-hwsetup";
const XCONF_BK_REL: &str = "var/backups/nfua-hwsetup/xconf-before-nvidia.conf";
const FP_REL: &str = "var/lib/nfua-hwsetup/gpu-fingerprint";
const GM_REL: &str = "usr/bin/gpu-manager";
const XCONF_MARKER: &str = "nfua-hwsetup, hybrid GPU sleep";

fn join_root(root: &str, rel: &str) -> PathBuf {
    if root.is_empty() || root == "/" {
        PathBuf::from(format!("/{}", rel.trim_start_matches('/')))
    } else {
        Path::new(root).join(rel.trim_start_matches('/'))
    }
}

fn read_trim(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

struct GpuScan {
    fingerprint: String,
    gpu_count: usize,
    nv_dgpu: bool,
    mesa_dgpu: bool,
    mesa_dgpu_output: bool,
}

fn scan_pci_gpus(root: &str) -> GpuScan {
    let pci_dir = join_root(root, "sys/bus/pci/devices");
    let mut entries: Vec<String> = fs::read_dir(&pci_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();

    let mut fp_parts = Vec::new();
    let mut gpu_count = 0usize;
    let mut nv_dgpu = false;
    let mut mesa_dgpu = false;
    let mut mesa_dgpu_output = false;

    for slot in entries {
        let d = pci_dir.join(&slot);
        let cls = read_trim(&d.join("class"));
        if !cls.starts_with("0x03") {
            continue;
        }
        let drv = fs::read_link(d.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".to_string());
        let vendor = read_trim(&d.join("vendor"));
        let device = read_trim(&d.join("device"));
        fp_parts.push(format!("{slot}={vendor}:{device}:{drv}"));
        gpu_count += 1;

        let bv = read_trim(&d.join("boot_vga"));
        if bv != "1" {
            match drv.as_str() {
                "nvidia" => nv_dgpu = true,
                "nouveau" | "amdgpu" | "radeon" => {
                    mesa_dgpu = true;
                    let rt = read_trim(&d.join("power/runtime_status"));
                    if !matches!(rt.as_str(), "suspended" | "suspending" | "error") {
                        let mut cnames: Vec<String> = fs::read_dir(d.join("drm"))
                            .ok()
                            .into_iter()
                            .flatten()
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .filter(|n| n.starts_with("card") && !n.contains('-'))
                            .collect();
                        if cnames.is_empty() {
                            if let Ok(rd) = fs::read_dir(join_root(root, "sys/class/drm")) {
                                for e in rd.flatten() {
                                    let cn = e.file_name().to_string_lossy().into_owned();
                                    if !cn.starts_with("card") || cn.contains('-') {
                                        continue;
                                    }
                                    let target = realpath(&e.path().join("device"));
                                    if target.file_name().and_then(|s| s.to_str())
                                        == Some(slot.as_str())
                                    {
                                        cnames.push(cn);
                                    }
                                }
                            }
                        }
                        let drm_base = join_root(root, "sys/class/drm");
                        for cname in cnames {
                            let prefix = format!("{cname}-");
                            if let Ok(rd) = fs::read_dir(&drm_base) {
                                for e in rd.flatten() {
                                    let name = e.file_name().to_string_lossy().into_owned();
                                    if !name.starts_with(&prefix) || !e.path().is_dir() {
                                        continue;
                                    }
                                    let cst = read_trim(&e.path().join("status"));
                                    let cen = read_trim(&e.path().join("enabled"));
                                    if cst == "connected" || cen == "enabled" {
                                        mesa_dgpu_output = true;
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let fingerprint = if fp_parts.is_empty() {
        "none".to_string()
    } else {
        fp_parts.join(";")
    };

    GpuScan {
        fingerprint,
        gpu_count,
        nv_dgpu,
        mesa_dgpu,
        mesa_dgpu_output,
    }
}

fn is_regular_non_symlink(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.is_file() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

fn reconcile_xconf(root: &str, scan: &GpuScan, out: &mut dyn FnMut(&str)) {
    let xconf = join_root(root, XCONF_REL);
    let bk_dir = join_root(root, XCONF_BK_DIR_REL);
    let bk = join_root(root, XCONF_BK_REL);

    if scan.gpu_count >= 2 && (scan.nv_dgpu || (scan.mesa_dgpu && scan.mesa_dgpu_output)) {
        if is_regular_non_symlink(&xconf)
            && fs::read_to_string(&xconf)
                .map(|s| s.contains(XCONF_MARKER))
                .unwrap_or(false)
        {
            let _ = fs::create_dir_all(&bk_dir);
            let _ = fs::set_permissions(&bk_dir, fs::Permissions::from_mode(0o700));
            let reason = if scan.nv_dgpu {
                "hybrid dGPU bound to nvidia"
            } else {
                "hybrid Mesa dGPU has active output"
            };
            if fs::rename(&xconf, &bk).is_ok() {
                out(&format!(
                    "nfua-gpu-firstboot: moved {} to {} ({reason})",
                    xconf.display(),
                    bk.display()
                ));
            } else {
                out(&format!(
                    "nfua-gpu-firstboot: could not move {} to {}",
                    xconf.display(),
                    bk.display()
                ));
            }
        }
    } else if scan.gpu_count >= 2
        && !scan.nv_dgpu
        && scan.mesa_dgpu
        && !scan.mesa_dgpu_output
        && fs::symlink_metadata(&xconf).is_err()
        && is_regular_non_symlink(&bk)
    {
        if let Some(parent) = xconf.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::rename(&bk, &xconf).is_ok() {
            out(&format!(
                "nfua-gpu-firstboot: restored {} from {} (hybrid dGPU on Mesa with no active outputs)",
                xconf.display(),
                bk.display()
            ));
        } else {
            out(&format!(
                "nfua-gpu-firstboot: could not restore {} from {}",
                xconf.display(),
                bk.display()
            ));
        }
    }
}

/// Evaluate stock `gpu-manager.service` state & systemd conditions (`ConditionPathExists=`,
/// `ConditionKernelCommandLine=`, empty resets, `|` triggering, `!` negation).
fn stock_gpu_manager_state(root: &str) -> String {
    let stock = distro_mode::UNIT_DIRS
        .iter()
        .map(|d| join_root(root, &format!("{d}/gpu-manager.service")))
        .find(|p| fs::symlink_metadata(p).is_ok());
    let Some(stock_path) = stock else {
        return "missing".to_string();
    };
    if let Ok(target) = fs::read_link(join_root(root, "etc/systemd/system/gpu-manager.service")) {
        if target == Path::new("/dev/null") {
            return "masked".to_string();
        }
    }
    let mut enabled = false;
    for base in ["etc/systemd/system", "usr/lib/systemd/system"] {
        if let Ok(rd) = fs::read_dir(join_root(root, base)) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.ends_with(".wants")
                    && fs::symlink_metadata(e.path().join("gpu-manager.service")).is_ok()
                {
                    enabled = true;
                    break;
                }
            }
        }
        if enabled {
            break;
        }
    }
    if !enabled {
        return "disabled".to_string();
    }

    // Collect conditions from unit + drop-ins in sorted order.
    let mut files = vec![stock_path];
    let drop_dir = join_root(root, "etc/systemd/system/gpu-manager.service.d");
    let mut drop_names: Vec<String> = fs::read_dir(&drop_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".conf"))
        .collect();
    drop_names.sort();
    for n in drop_names {
        files.push(drop_dir.join(n));
    }

    let cmdline = format!(" {} ", read_trim(&join_root(root, "proc/cmdline")));
    let mut off: Option<String> = None;
    let mut false_c: Option<String> = None;
    let mut has_trig = false;
    let mut trig_hit = false;

    for f in files {
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        for line in text.lines() {
            let s = line.trim();
            if s.starts_with('#') || s.starts_with(';') {
                continue;
            }
            let Some((raw_k, raw_v)) = s.split_once('=') else {
                continue;
            };
            let key = raw_k.trim();
            if !key.starts_with("Condition")
                || !key.bytes().all(|b| b.is_ascii_alphabetic())
            {
                continue;
            }
            let val_tok = raw_v.split_whitespace().next().unwrap_or("");
            if val_tok.is_empty() {
                off = None;
                false_c = None;
                has_trig = false;
                trig_hit = false;
                continue;
            }
            let mut val = val_tok;
            let trig = if let Some(rest) = val.strip_prefix('|') {
                val = rest;
                true
            } else {
                false
            };
            let neg = if let Some(rest) = val.strip_prefix('!') {
                val = rest;
                true
            } else {
                false
            };

            let hit = match key {
                "ConditionKernelCommandLine" => {
                    cmdline.contains(&format!(" {val} ")) || cmdline.contains(&format!(" {val}="))
                }
                "ConditionPathExists" => join_root(root, val).exists(),
                _ => continue,
            };
            let holds = if neg { !hit } else { hit };
            if trig {
                has_trig = true;
                if holds {
                    trig_hit = true;
                }
            } else if !holds {
                if key == "ConditionKernelCommandLine" && neg {
                    if off.is_none() {
                        off = Some(val.to_string());
                    }
                } else if false_c.is_none() {
                    false_c = Some(format!("{key}={val_tok}"));
                }
            }
        }
    }

    if let Some(word) = off {
        format!("off-by-cmdline:{word}")
    } else if let Some(fc) = false_c {
        format!("condition-false:{fc}")
    } else if has_trig && !trig_hit {
        "condition-false:none of its triggering (|) conditions holds".to_string()
    } else {
        "enabled".to_string()
    }
}

fn run_with_timeout(gm: &Path, log_path: &Path, limit_secs: u64) -> i32 {
    let mut child = match Command::new(gm)
        .args(["--log", &log_path.to_string_lossy()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return 127,
    };
    let start = Instant::now();
    let limit = Duration::from_secs(limit_secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code().unwrap_or(1),
            Ok(None) => {
                if start.elapsed() >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    return 124;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return 1,
        }
    }
}

/// Run first-boot GPU detection & boot quirks pass. Always returns 0 so display-manager never fails.
pub fn main_firstboot(
    root: Option<&str>,
    env: &EnvMap,
    out: &mut dyn FnMut(&str),
) -> i32 {
    let r = root.unwrap_or("");
    let limit: u64 = if !r.is_empty() {
        env.get("NFUA_GPU_FIRSTBOOT_LIMIT")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(60)
    } else {
        60
    };

    let scan = scan_pci_gpus(r);
    let fp_path = join_root(r, FP_REL);
    let old = read_trim(&fp_path);

    let run_quirks = |out: &mut dyn FnMut(&str)| {
        let mut boot_out = Vec::new();
        let target = if r.is_empty() { None } else { Some(r) };
        let rc = boot_mode::main_boot(
            target,
            false,
            false,
            false,
            env,
            if r.is_empty() {
                None
            } else {
                Some(automation::current_env().len() as u32)
            },
            &mut |s| boot_out.push(s.to_string()),
        );
        if rc != 0 {
            let joined = boot_out.join("\n");
            if joined.is_empty() {
                out(&format!("nfua-gpu-firstboot: hwsetup --boot exited {rc}"));
            } else {
                out(&format!("nfua-gpu-firstboot: hwsetup --boot exited {rc}: {joined}"));
            }
        }
    };

    if !old.is_empty() && old == scan.fingerprint {
        if scan.gpu_count >= 2
            && (scan.nv_dgpu || scan.mesa_dgpu)
            && (is_regular_non_symlink(&join_root(r, XCONF_REL))
                || is_regular_non_symlink(&join_root(r, XCONF_BK_REL)))
        {
            reconcile_xconf(r, &scan, out);
        }
        run_quirks(out);
        out(&format!(
            "nfua-gpu-firstboot: graphics cards unchanged ({}): nothing to do",
            scan.fingerprint
        ));
        return 0;
    }

    reconcile_xconf(r, &scan, out);
    let why = if old.is_empty() {
        "first start".to_string()
    } else {
        format!("graphics cards changed ({old} -> {})", scan.fingerprint)
    };

    let mut keep = true;
    let state = stock_gpu_manager_state(r);
    if state == "enabled" {
        out(&format!(
            "nfua-gpu-firstboot: {why}; the distribution's gpu-manager.service is enabled and runs at every start (it notices card changes itself): not run a second time, fingerprint kept"
        ));
    } else if let Some(word) = state.strip_prefix("off-by-cmdline:") {
        out(&format!(
            "nfua-gpu-firstboot: {why}; gpu-manager is switched off on the kernel command line ({word}): not run"
        ));
    } else {
        let whose = if state == "missing" {
            "no gpu-manager.service".to_string()
        } else if let Some(reason) = state.strip_prefix("condition-false:") {
            format!("gpu-manager.service will not run at this start ({reason})")
        } else {
            format!("gpu-manager.service is {state}")
        };
        let gm = join_root(r, GM_REL);
        let gm_exec = fs::metadata(&gm)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false);
        if gm_exec {
            out(&format!(
                "nfua-gpu-firstboot: {why}; {whose}: running gpu-manager (at most {limit} s)"
            ));
            let rc = run_with_timeout(&gm, &join_root(r, "var/log/gpu-manager.log"), limit);
            if rc == 0 {
                out("nfua-gpu-firstboot: gpu-manager done");
            } else {
                keep = false;
                out(&format!(
                    "nfua-gpu-firstboot: gpu-manager ended with code {rc} (124 = took too long); the start goes on, the fingerprint is not kept: it runs again at the next start"
                ));
            }
        } else {
            out(&format!(
                "nfua-gpu-firstboot: {why}; gpu-manager is not installed: nothing to run"
            ));
        }
    }

    if !keep {
        run_quirks(out);
        return 0;
    }

    if let Some(parent) = fp_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = PathBuf::from(format!("{}.tmp", fp_path.display()));
    if fs::write(&tmp, scan.fingerprint.as_bytes()).is_ok() && fs::rename(&tmp, &fp_path).is_ok() {
        // saved
    } else {
        out(&format!(
            "nfua-gpu-firstboot: could not keep the fingerprint in {}",
            fp_path.display()
        ));
    }
    run_quirks(out);
    0
}
