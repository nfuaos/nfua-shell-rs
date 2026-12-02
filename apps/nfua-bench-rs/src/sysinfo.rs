//! Read-only hardware inventory for NFUA Performance Index (sanitized via `privacy.rs`).

use crate::privacy;
use nfua_common_rs::paths;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::linux::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const VM_SIGNATURES: &[(&str, &str)] = &[
    ("qemu", "qemu"),
    ("kvm", "kvm"),
    ("bochs", "bochs"),
    ("vmware", "vmware"),
    ("virtualbox", "oracle"),
    ("vbox", "oracle"),
    ("innotek", "oracle"),
    ("xen", "xen"),
    ("hyper-v", "hyperv"),
    ("virtual machine", "vm"),
    ("bhyve", "bhyve"),
    ("parallels", "parallels"),
    ("virtio", "kvm"),
];

const LAPTOP_CHASSIS: &[u32] = &[8, 9, 10, 11, 14, 30, 31, 32];
const SERVER_CHASSIS: &[u32] = &[17, 23, 25, 28, 29];
const DESKTOP_CHASSIS: &[u32] = &[3, 4, 5, 6, 7, 13, 15, 16, 24, 35, 36];

pub fn sysroot_path(abs: &str) -> PathBuf {
    if let Ok(sr) = env::var("NFUA_SYSROOT") {
        if !sr.is_empty() {
            return PathBuf::from(sr).join(abs.trim_start_matches('/'));
        }
    }
    PathBuf::from(abs)
}

fn read_sys(abs: &str) -> String {
    fs::read_to_string(sysroot_path(abs)).unwrap_or_default()
}

fn clean_cpu_model_name(raw_model: &str) -> String {
    let mut s = raw_model
        .replace("(R)", "")
        .replace("(r)", "")
        .replace("(TM)", "")
        .replace("(tm)", "");
    // Strip " CPU @ ..." or " Processor @ ..."
    let low = s.to_ascii_lowercase();
    for pat in [" cpu @", " processor @"] {
        if let Some(idx) = low.find(pat) {
            s.truncate(idx);
            break;
        }
    }
    // Strip "<N>-Core" token
    let words: Vec<&str> = s
        .split_whitespace()
        .filter(|w| {
            let wl = w.to_ascii_lowercase();
            !(wl.ends_with("-core")
                && wl[..wl.len() - 5]
                    .chars()
                    .all(|c| c.is_ascii_digit())
                && wl.len() > 5)
        })
        .collect();
    words.join(" ").trim().to_string()
}

fn count_cores_and_threads(cpuinfo: &str) -> (usize, usize) {
    let mut threads = 0usize;
    let mut phys_cores: HashSet<(String, String)> = HashSet::new();
    let mut cur_phys = String::new();
    let mut cur_core = String::new();
    for line in cpuinfo.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !cur_core.is_empty() {
                phys_cores.insert((cur_phys.clone(), cur_core.clone()));
            }
            cur_phys.clear();
            cur_core.clear();
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k == "processor" {
                threads += 1;
            } else if k == "physical id" {
                cur_phys = v.to_string();
            } else if k == "core id" {
                cur_core = v.to_string();
            }
        }
    }
    if !cur_core.is_empty() {
        phys_cores.insert((cur_phys, cur_core));
    }
    let fallback = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let t = if threads > 0 { threads } else { fallback };
    let c = if !phys_cores.is_empty() {
        phys_cores.len()
    } else {
        t
    };
    (c, t)
}

pub fn cpu_model() -> String {
    let raw = read_sys("/proc/cpuinfo");
    let mut model = String::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if matches!(key, "model name" | "Hardware" | "Processor") {
                model = v.trim().to_string();
                break;
            }
        }
    }
    if model.is_empty() {
        model = "x86_64 Processor".to_string();
    }
    model = clean_cpu_model_name(&model);
    let (cores, threads) = count_cores_and_threads(&raw);
    if cores == threads {
        format!("{model} ({cores}C)")
    } else {
        format!("{model} ({cores}C/{threads}T)")
    }
}

#[derive(Debug, Clone)]
pub struct DrmCard {
    pub driver: String,
    pub name: String,
    pub boot_vga: bool,
    pub vendor: String,
}

fn friendly_pci_name(vendor: &str, device: &str, driver: &str) -> String {
    let v = vendor.trim().to_ascii_lowercase();
    let d = device.trim().to_ascii_lowercase();
    // Try lspci -mm -d V:D for accurate card name
    if v.starts_with("0x") && d.starts_with("0x") {
        let spec = format!("{}:{}", &v[2..], &d[2..]);
        if let Ok(out) = Command::new("lspci")
            .args(["-mm", "-d", &spec])
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(line) = text.lines().next() {
                    // Format: slot "Class" "Vendor" "Device" ...
                    let quoted: Vec<&str> = line
                        .split('"')
                        .enumerate()
                        .filter_map(|(i, s)| if i % 2 == 1 { Some(s) } else { None })
                        .collect();
                    if quoted.len() >= 3 {
                        let vend = quoted[1].replace("Corporation", "").trim().to_string();
                        let dev = quoted[2];
                        // Prefer bracketed marketing name like [GeForce RTX 4070 Ti]
                        let nice_dev = if let (Some(lb), Some(rb)) = (dev.find('['), dev.rfind(']'))
                        {
                            if rb > lb + 1 {
                                dev[lb + 1..rb].trim().to_string()
                            } else {
                                dev.trim().to_string()
                            }
                        } else {
                            dev.trim().to_string()
                        };
                        if !nice_dev.is_empty() {
                            if vend.to_ascii_lowercase().contains("nvidia")
                                && !nice_dev.to_ascii_lowercase().contains("nvidia")
                            {
                                return format!("NVIDIA {nice_dev}");
                            }
                            if vend.to_ascii_lowercase().contains("advanced micro")
                                && !nice_dev.to_ascii_lowercase().contains("amd")
                            {
                                return format!("AMD {nice_dev}");
                            }
                            if vend.to_ascii_lowercase().contains("intel")
                                && !nice_dev.to_ascii_lowercase().contains("intel")
                            {
                                return format!("Intel {nice_dev}");
                            }
                            return nice_dev;
                        }
                    }
                }
            }
        }
    }
    match v.as_str() {
        "0x10de" => "NVIDIA Graphics".to_string(),
        "0x1002" => "AMD Radeon Graphics".to_string(),
        "0x8086" => "Intel Graphics".to_string(),
        _ if !driver.is_empty() => format!("{driver} Graphics"),
        _ => "Graphics Adapter".to_string(),
    }
}

pub fn drm_cards() -> Vec<DrmCard> {
    let mut out = Vec::new();
    let drm_dir = sysroot_path("/sys/class/drm");
    let Ok(entries) = fs::read_dir(&drm_dir) else {
        return out;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("card") && n[4..].chars().all(|c| c.is_ascii_digit()) && n.len() > 4)
        .collect();
    names.sort();

    for card in names {
        let dev = drm_dir.join(&card).join("device");
        let driver = fs::read_link(dev.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_default();
        if matches!(
            driver.as_str(),
            "simpledrm" | "vesafb" | "efifb" | "vkms" | "vgem"
        ) {
            continue;
        }
        let vendor = fs::read_to_string(dev.join("vendor"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let device = fs::read_to_string(dev.join("device"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let boot_vga = fs::read_to_string(dev.join("boot_vga"))
            .unwrap_or_default()
            .trim()
            == "1";
        let name = friendly_pci_name(&vendor, &device, &driver);
        out.push(DrmCard {
            driver,
            name,
            boot_vga,
            vendor,
        });
    }
    out
}

pub fn gpu_model(gl_renderer: Option<&str>) -> String {
    if let Some(r_raw) = gl_renderer {
        let mut r = r_raw.trim().to_string();
        let low = r.to_ascii_lowercase();
        if [
            "llvmpipe",
            "softpipe",
            "swrast",
            "swiftshader",
            "lavapipe",
        ]
        .iter()
        .any(|s| low.contains(s))
        {
            let cards = drm_cards();
            if let Some(disp) = cards.iter().find(|c| c.boot_vga).or_else(|| cards.first()) {
                if !disp.name.is_empty() {
                    return format!("{} (SW GL)", disp.name);
                }
            }
            let short = r.split('(').next().unwrap_or(&r).trim();
            return format!("Software Rasterizer ({short})");
        }
        if !matches!(
            low.as_str(),
            "opengl" | "unknown opengl" | "offscreen (no gl)" | "offscreen" | ""
        ) {
            if let Some(stripped) = r.strip_suffix("/PCIe/SSE2") {
                r = stripped.trim().to_string();
            }
            // Strip trailing (...) containing LLVM/DRM/radeonsi/nouveau/virgl
            if let (Some(lp), Some(rp)) = (r.rfind('('), r.rfind(')')) {
                if rp == r.len() - 1 && rp > lp {
                    let inside = r[lp + 1..rp].to_ascii_lowercase();
                    if ["llvm", "drm", "radeonsi", "nouveau", "virgl"]
                        .iter()
                        .any(|t| inside.contains(t))
                    {
                        r = r[..lp].trim().to_string();
                    }
                }
            }
            if !r.is_empty() {
                return r;
            }
        }
    }
    let cards = drm_cards();
    if let Some(best) = cards.iter().find(|c| c.boot_vga).or_else(|| cards.first()) {
        if !best.name.is_empty() {
            return best.name.clone();
        }
    }
    "Graphics Adapter".to_string()
}

pub fn ram_gb_value() -> f64 {
    let raw = read_sys("/proc/meminfo");
    for line in raw.lines() {
        if line.starts_with("MemTotal:") {
            let mut parts = line.split_whitespace();
            let _ = parts.next();
            if let Some(kb_s) = parts.next() {
                if let Ok(kb) = kb_s.parse::<u64>() {
                    let gb = kb as f64 / (1024.0 * 1024.0);
                    if gb >= 8.0 {
                        return gb.round();
                    }
                    return (gb * 10.0).round() / 10.0;
                }
            }
        }
    }
    0.0
}

pub fn ram_total_str() -> String {
    let gb = ram_gb_value();
    if gb <= 0.0 {
        return "Unknown RAM".to_string();
    }
    if gb >= 8.0 {
        format!("{:.0} GB RAM", gb)
    } else {
        format!("{:.1} GB RAM", gb)
    }
}

pub fn detect_virtualization() -> (bool, String) {
    let mut dmi_fields = Vec::new();
    for key in [
        "sys_vendor",
        "product_name",
        "board_vendor",
        "bios_vendor",
        "chassis_vendor",
    ] {
        let val = read_sys(&format!("/sys/class/dmi/id/{key}"));
        let t = val.trim();
        if !t.is_empty() {
            dmi_fields.push(t.to_ascii_lowercase());
        }
    }
    let joined = dmi_fields.join(" ");
    for &(token, virt_name) in VM_SIGNATURES {
        if joined.contains(token) {
            return (true, virt_name.to_string());
        }
    }

    let has_sysroot = env::var("NFUA_SYSROOT")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !has_sysroot {
        if let Ok(out) = Command::new("systemd-detect-virt")
            .arg("--vm")
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                let ans = String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .to_ascii_lowercase();
                if !ans.is_empty() && ans != "none" {
                    return (true, ans);
                }
            }
        }
    }

    let cpuinfo = read_sys("/proc/cpuinfo").to_ascii_lowercase();
    for line in cpuinfo.lines() {
        if line.starts_with("flags")
            && line
                .split_whitespace()
                .any(|w| w == "hypervisor")
        {
            return (true, "hypervisor".to_string());
        }
    }

    (false, "none".to_string())
}

pub fn detect_form_factor(is_vm: bool) -> String {
    if is_vm {
        return "VM".to_string();
    }
    let raw_chassis = read_sys("/sys/class/dmi/id/chassis_type");
    if let Ok(ct) = raw_chassis.trim().parse::<u32>() {
        if LAPTOP_CHASSIS.contains(&ct) {
            return "Laptop".to_string();
        }
        if SERVER_CHASSIS.contains(&ct) {
            return "Server".to_string();
        }
        if DESKTOP_CHASSIS.contains(&ct) {
            return "Desktop".to_string();
        }
    }
    let ps_dir = sysroot_path("/sys/class/power_supply");
    if let Ok(rd) = fs::read_dir(&ps_dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("BAT") {
                return "Laptop".to_string();
            }
        }
    }
    "Desktop".to_string()
}

pub fn block_device_for_path(target_path: &Path) -> String {
    let Ok(meta) = fs::metadata(target_path) else {
        return "System Storage".to_string();
    };
    let dev = meta.st_dev();
    let major = libc::major(dev);
    let minor = libc::minor(dev);
    let dev_path = sysroot_path(&format!("/sys/dev/block/{major}:{minor}"));
    if !dev_path.exists() {
        return "System Storage".to_string();
    }
    let mut real = fs::canonicalize(&dev_path).unwrap_or(dev_path);
    for _ in 0..8 {
        let slaves_dir = real.join("slaves");
        let Ok(rd) = fs::read_dir(&slaves_dir) else {
            break;
        };
        let mut slaves: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        slaves.sort();
        let Some(first) = slaves.first() else { break };
        let nxt_cand = sysroot_path(&format!("/sys/class/block/{first}"));
        let Ok(nxt) = fs::canonicalize(&nxt_cand) else {
            break;
        };
        if nxt == real {
            break;
        }
        real = nxt;
    }

    let name = real
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = if real.join("partition").is_file() {
        real.parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or(name)
    } else if name.starts_with("nvme") || name.starts_with("mmcblk") {
        // Strip trailing p<digits>
        if let Some(p_idx) = name.rfind('p') {
            if p_idx + 1 < name.len() && name[p_idx + 1..].chars().all(|c| c.is_ascii_digit()) {
                name[..p_idx].to_string()
            } else {
                name
            }
        } else {
            name
        }
    } else {
        name.trim_end_matches(|c: char| c.is_ascii_digit())
            .to_string()
    };

    let model_a = read_sys(&format!("/sys/block/{base}/device/model"));
    let model_b = read_sys(&format!("/sys/block/{base}/device/name"));
    let model = if !model_a.trim().is_empty() {
        model_a.trim().to_string()
    } else {
        model_b.trim().to_string()
    };
    let rot = read_sys(&format!("/sys/block/{base}/queue/rotational"));
    let kind = if base.starts_with("nvme") {
        "NVMe SSD"
    } else if rot.trim() == "1" {
        "HDD"
    } else {
        "SSD"
    };
    if !model.is_empty() {
        let clean_m = model.split_whitespace().collect::<Vec<_>>().join(" ");
        format!("{clean_m} ({kind})")
    } else {
        kind.to_string()
    }
}

pub fn display_summary() -> String {
    if env::var("DISPLAY").map(|v| v.is_empty()).unwrap_or(true) {
        return "Offscreen / Headless".to_string();
    }
    if let Ok((conn, screen_num)) = x11rb::connect(None) {
        use x11rb::connection::Connection;
        use x11rb::protocol::randr::ConnectionExt as RandrExt;
        let root = conn.setup().roots[screen_num].root;
        if let Ok(cookie) = conn.randr_get_screen_resources_current(root) {
            if let Ok(res) = cookie.reply() {
                let primary = conn
                    .randr_get_output_primary(root)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.output)
                    .unwrap_or(0);
                let mut best: Option<(u16, u16, f64, bool)> = None;
                for &out_id in &res.outputs {
                    let Some(oi) = conn
                        .randr_get_output_info(out_id, res.config_timestamp)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    else {
                        continue;
                    };
                    if oi.crtc == 0 {
                        continue;
                    }
                    let Some(ci) = conn
                        .randr_get_crtc_info(oi.crtc, res.config_timestamp)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    else {
                        continue;
                    };
                    if ci.width == 0 || ci.height == 0 {
                        continue;
                    }
                    let hz = res
                        .modes
                        .iter()
                        .find(|m| m.id == ci.mode)
                        .map(|m| {
                            let denom = (m.htotal as f64) * (m.vtotal as f64);
                            if denom > 0.0 {
                                (m.dot_clock as f64) / denom
                            } else {
                                0.0
                            }
                        })
                        .unwrap_or(0.0);
                    let is_prim = out_id == primary;
                    if is_prim || best.is_none() {
                        best = Some((ci.width, ci.height, hz, is_prim));
                        if is_prim {
                            break;
                        }
                    }
                }
                if let Some((w, h, hz, _)) = best {
                    if hz >= 1.0 {
                        return format!("{w}x{h} @ {hz:.0} Hz");
                    }
                    return format!("{w}x{h}");
                }
            }
        }
        let scr = &conn.setup().roots[screen_num];
        if scr.width_in_pixels > 0 && scr.height_in_pixels > 0 {
            return format!("{}x{}", scr.width_in_pixels, scr.height_in_pixels);
        }
    }
    "Offscreen / Headless".to_string()
}

pub fn os_label() -> String {
    let raw = read_sys("/etc/os-release");
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
            let val = rest.trim().trim_matches('"');
            if !val.is_empty() {
                return val.to_string();
            }
        }
    }
    "NFUA OS".to_string()
}

fn drive_label(mount_name: &str, target_path: &Path, fstype: Option<&str>) -> String {
    let dev = block_device_for_path(target_path);
    let mut model = dev.as_str();
    for suffix in [" (NVMe SSD)", " (SSD)", " (HDD)"] {
        if let Some(stripped) = model.strip_suffix(suffix) {
            model = stripped.trim();
            break;
        }
    }
    let suffix = match fstype {
        Some(ft) if !ft.is_empty() => format!(" ({ft})"),
        _ => String::new(),
    };
    if !model.is_empty() && model != "System Storage" {
        format!("{mount_name} · {model}{suffix}")
    } else {
        format!("{mount_name}{suffix}")
    }
}

pub fn is_writable_dir(p: &Path) -> bool {
    if !p.is_dir() {
        return false;
    }
    let Ok(c) = std::ffi::CString::new(p.to_string_lossy().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

pub fn storage_mounts() -> Vec<(String, PathBuf)> {
    let mut targets = Vec::new();
    let cache_dir = paths::ensure_app_dir(paths::XdgKind::Cache, "bench")
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Cache).join("nfua/bench"));
    let _ = fs::create_dir_all(&cache_dir);
    targets.push((drive_label("System (/)", &cache_dir, None), cache_dir.clone()));

    if !paths::in_test() {
        let mut seen = HashSet::new();
        seen.insert(fs::canonicalize(&cache_dir).unwrap_or(cache_dir));
        if let Ok(mounts) = fs::read_to_string("/proc/self/mounts") {
            for line in mounts.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 3 {
                    continue;
                }
                let (dev, mp, fstype) = (parts[0], parts[1], parts[2]);
                if !dev.starts_with("/dev/") {
                    continue;
                }
                if matches!(fstype, "squashfs" | "iso9660" | "vfat") {
                    continue;
                }
                if matches!(mp, "/" | "/boot" | "/boot/efi") {
                    continue;
                }
                let mp_path = PathBuf::from(mp);
                if is_writable_dir(&mp_path) {
                    let rp = fs::canonicalize(&mp_path).unwrap_or_else(|_| mp_path.clone());
                    if seen.insert(rp) {
                        let name = mp_path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| mp.to_string());
                        targets.push((drive_label(&name, &mp_path, Some(fstype)), mp_path));
                    }
                }
            }
        }
    }
    targets
}

pub fn collect(mount_path: Option<&Path>, gl_renderer: Option<&str>) -> Map<String, Value> {
    let default_cache = paths::cache_dir("bench")
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Cache).join("nfua/bench"));
    let candidate = mount_path.unwrap_or(&default_cache);
    let storage_target = if candidate.exists() {
        candidate
    } else {
        Path::new("/")
    };

    let mut raw = Map::new();
    raw.insert("cpu".into(), json!(cpu_model()));
    raw.insert("gpu".into(), json!(gpu_model(gl_renderer)));
    raw.insert("ram".into(), json!(ram_total_str()));
    raw.insert(
        "storage".into(),
        json!(block_device_for_path(storage_target)),
    );
    raw.insert("display".into(), json!(display_summary()));
    raw.insert("os".into(), json!(os_label()));

    let mut clean = privacy::sanitize_specs(&raw, &[]);
    let ram_gb = ram_gb_value();
    if ram_gb >= 8.0 {
        clean.insert("ram_gb".into(), json!(ram_gb as i64));
    } else {
        clean.insert("ram_gb".into(), json!(ram_gb));
    }
    let (is_vm, virt) = detect_virtualization();
    clean.insert("is_vm".into(), json!(is_vm));
    let v_clean = privacy::sanitize_text(&virt, &[]);
    clean.insert(
        "virt".into(),
        json!(if v_clean.is_empty() {
            "none".to_string()
        } else {
            v_clean
        }),
    );
    clean.insert("form_factor".into(), json!(detect_form_factor(is_vm)));
    clean
}
