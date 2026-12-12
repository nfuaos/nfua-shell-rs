//! Full NFUA OS App Installer catalog, WinBoat (R7), DaVinci Resolve (R8),
//! ArtCraft Early Alpha (R21), NFUA Extras, and Smart Search / Alternatives engine.
//!
//! Reads live JSON files from `$NFUA_INSTALL_CATALOG_DIR`, `$NFUA_APPS_DIR/nfua-install/catalog`,
//! `~/.local/share/nfua/{nfua-install,install}/catalog`, or the same folders below
//! `/usr/lib/nfua` and `/usr/share/nfua`, with built-in
//! embedded fallbacks so cold open is instantaneous (`< 20 ms`) and never fails if external
//! files are absent.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::paths;
use serde_json::{json, Value};

use crate::dpkg::{self, GeProtonStatus, InstalledPkg};

pub const OBS_GAMECAPTURE_NOTE: &str =
    "For Vulkan/OpenGL game capture, add Game Capture from NFUA Extras.";

pub const RESOLVE_DOWNLOAD_URL: &str = "https://www.blackmagicdesign.com/products/davinciresolve";
pub const RESOLVE_CARD_TITLE: &str = "DaVinci Resolve (Free & Studio)";
pub const RESOLVE_CARD_SUMMARY: &str =
    "Professional nonlinear video editing, colour grading, Fusion VFX, and Fairlight audio.";
pub const RESOLVE_CARD_NOTE: &str = "Free Edition on Linux uses DNxHR/ProRes/AV1 \
(Studio adds native H.264/H.265/AAC hardware decode & encode).";

pub const BROWSE_CATS: &[(&str, &str)] = &[
    ("all", "All"),
    ("gaming", "Gaming"),
    ("internet", "Internet"),
    ("video", "Video"),
    ("graphics", "Graphics"),
    ("office", "Office"),
    ("system", "System"),
];

/// Digest / release metadata for an official maker `.deb` route (`programs.json`).
#[derive(Debug, Clone, Default)]
pub struct DebDigestSpec {
    pub kind: String,
    pub api: String,
    pub url_key: Option<String>,
    pub sha_key: Option<String>,
    pub asset_pattern: Option<String>,
    pub allow_prerelease: bool,
}

/// Official maker `.deb` download & verification route (`via == "deb"`).
#[derive(Debug, Clone, Default)]
pub struct DebRouteSpec {
    pub url: String,
    pub hosts: Vec<String>,
    pub package: String,
    pub package_aliases: Vec<String>,
    pub digest: Option<DebDigestSpec>,
    pub source_note: String,
}

/// Unified tile item shown in the Apps tab (Cards and Compact Table views).
#[derive(Debug, Clone)]
pub struct AppItem {
    pub key: String,
    pub title: String,
    pub pkg_id: String,
    pub summary: String,
    pub source: String,
    #[allow(dead_code)]
    pub action_text: String,
    pub note: Option<String>,
    pub tag_badge: String,
    pub installed: bool,
    pub installed_version: Option<String>,
    pub pro_tool: bool,
    pub is_curated: bool,
    pub via: String,
    pub publisher: String,
    pub where_text: String,
    pub source_note: String,
    pub checked_date: String,
    pub flatpak_id: Option<String>,
    pub icon_hint: String,
    pub primary_cat: String,
    pub cats: HashSet<String>,
    pub prog_id: Option<String>,
    pub aliases: HashSet<String>,
    pub priority: u32,
    pub orig_idx: usize,
    pub search_names: Vec<String>,
    pub url: Option<String>,
    pub deb_route: Option<DebRouteSpec>,
    pub how: String,
}

/// The first Essentials cards, in this order.
pub const ESSENTIALS_TOP: [&str; 5] =
    ["steam-installer", "ge-proton", "prog:epic-games", "prog:discord", "prog:chrome"];

/// Curated section (`Essentials`, `Pro Tools`, `All apps`, etc.).
#[derive(Debug, Clone)]
pub struct CardSection {
    pub header: Option<String>,
    pub keys: Vec<String>,
}

/// User-space module/script step for an NFUA Extra component.
#[derive(Debug, Clone)]
pub struct ExtraStep {
    pub kind: String, // "module" | "script" | "apt" | "flatpak"
    pub module: Option<String>,
    pub script: Option<String>,
    pub package: Option<String>,
    pub flatpak: Option<String>,
    pub packages: Vec<String>,
}

/// NFUA Extras bundle or component item.
#[derive(Debug, Clone)]
pub struct ExtraItem {
    pub id: String,
    pub is_bundle: bool,
    pub name: String,
    pub about: String,
    pub state: String,
    pub parts: Vec<String>,
    pub steps: Vec<ExtraStep>,
    pub guide: Vec<String>,
    pub checked: bool,
    pub plan_lines: Vec<String>,
    pub can_install: bool,
    pub can_remove: bool,
}

/// R7: WinBoat host prerequisite inspection result.
#[derive(Debug, Clone)]
pub struct WinBoatPrereqs {
    pub kvm_ready: bool,
    pub cpu_virt: Option<bool>,
    pub kvm_status: String,
    pub freerdp3_ok: bool,
    pub container_ok: bool,
    pub container_engine: Option<String>,
    pub docker_desktop_detected: bool,
    pub needs_relogin: bool,
    pub disk_ok: bool,
    pub free_gb: Option<f64>,
    pub missing_apt: Vec<String>,
    pub ready: bool,
    pub summary_lines: Vec<String>,
    pub guidance: String,
}

impl WinBoatPrereqs {
    pub fn to_json(&self) -> Value {
        json!({
            "kvm_ready": self.kvm_ready,
            "cpu_virt": self.cpu_virt,
            "kvm_status": self.kvm_status,
            "freerdp3_ok": self.freerdp3_ok,
            "container_ok": self.container_ok,
            "container_engine": self.container_engine,
            "docker_desktop_detected": self.docker_desktop_detected,
            "needs_relogin": self.needs_relogin,
            "disk_ok": self.disk_ok,
            "free_gb": self.free_gb,
            "missing_apt": self.missing_apt,
            "ready": self.ready,
            "summary_lines": self.summary_lines,
            "guidance": self.guidance,
        })
    }
}

/// R8: DaVinci Resolve Pro Tools status.
#[derive(Debug, Clone)]
pub struct ResolveStatus {
    pub installed: bool,
    pub edition: Option<String>,
    pub binary: Option<String>,
    pub gpu_vendor: Option<String>,
    pub opencl_icd: String,
    pub all_packages: Vec<String>,
    pub missing_packages: Vec<String>,
    pub conflicting_libs: Vec<String>,
    pub libs_fixed: bool,
    pub desktop_wm_class: Option<String>,
    pub desktop_hidpi: bool,
}

impl ResolveStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "status": {
                "installed": self.installed,
                "edition": self.edition,
                "binary": self.binary,
                "conflicting_libs": self.conflicting_libs,
                "libs_fixed": self.libs_fixed,
                "desktop": {
                    "startup_wm_class": self.desktop_wm_class,
                    "has_hidpi": self.desktop_hidpi,
                },
                "download_url": RESOLVE_DOWNLOAD_URL,
                "note": RESOLVE_CARD_NOTE,
            },
            "packages": {
                "gpu_vendor": self.gpu_vendor,
                "opencl_icd": self.opencl_icd,
                "all": self.all_packages,
                "missing": self.missing_packages,
            },
            "steps": [
                format!("Install runtime & OpenCL packages: {}", if self.missing_packages.is_empty() { "all installed".to_string() } else { self.missing_packages.join(", ") }),
                "Extract official .run installer safely (zip-slip protected) and verify SHA-256",
                "Run Blackmagic installer (SKIP_PACKAGE_CHECK=1 <installer> -i -y) via root helper",
                "Move conflicting Ubuntu 26.04 GLib/GIO libraries to /opt/resolve/libs/_disabled/",
                "Verify StartupWMClass=resolve and HiDPI scaling in Resolve desktop entry",
            ],
        })
    }
}

/// Smart search alternative suggestion (from `alternatives.json`).
#[derive(Debug, Clone)]
pub struct AlternativeCard {
    pub heading: String,
    pub items: Vec<AlternativeEntry>,
}

#[derive(Debug, Clone)]
pub struct AlternativeEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub about: String,
    pub badge: String,
    pub package: Option<String>,
    pub flatpak: Option<String>,
    pub url: Option<String>,
}

/// Roots that may hold NFUA module folders: `$NFUA_APPS_DIR` (when set), the user's
/// `~/.local/share/nfua`, then `/usr/lib/nfua` and `/usr/share/nfua`.
pub fn module_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(d) = env::var_os("NFUA_APPS_DIR").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(d));
    }
    roots.push(paths::xdg_base(paths::XdgKind::Data).join(paths::ROOT));
    roots.push(dpkg::root_path("/usr/lib/nfua"));
    roots.push(dpkg::root_path("/usr/share/nfua"));
    roots
}

/// Ordered App Installer data folders (`<root>/nfua-install`, `<root>/install`).
pub fn install_data_roots() -> Vec<PathBuf> {
    module_roots()
        .iter()
        .flat_map(|r| [r.join("nfua-install"), r.join("install")])
        .collect()
}

/// Ordered candidate catalog directories checked by `find_catalog_dir()`.
pub fn catalog_dir_candidates() -> Vec<PathBuf> {
    install_data_roots()
        .into_iter()
        .map(|r| r.join("catalog"))
        .collect()
}

/// Search an explicit list of candidate catalog directories for `featured.json`.
pub fn find_catalog_dir_in(candidates: &[PathBuf]) -> Option<PathBuf> {
    for c in candidates {
        if c.join("featured.json").is_file() {
            return Some(c.clone());
        }
    }
    None
}

/// Locate the catalog directory containing `featured.json`, `programs.json`, `extras.json`, etc.
pub fn find_catalog_dir() -> Option<PathBuf> {
    if let Ok(d) = env::var("NFUA_INSTALL_CATALOG_DIR") {
        let p = PathBuf::from(d);
        if p.join("featured.json").is_file() {
            return Some(p);
        }
    }
    find_catalog_dir_in(&catalog_dir_candidates())
}

fn read_json_file(dir: &Option<PathBuf>, name: &str) -> Option<Value> {
    let p = dir.as_ref()?.join(name);
    let raw = fs::read_to_string(p).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn norm_cat(cat_id: &str) -> &'static str {
    match cat_id.to_ascii_lowercase().as_str() {
        "featured" | "all" => "all",
        "games" | "gaming" | "launchers" | "recording" | "performance" | "devices" | "mods" | "voice" => "gaming",
        "office" | "fonts" => "office",
        "video" => "video",
        "graphics" => "graphics",
        "internet" => "internet",
        _ => "system",
    }
}

fn tile_priority(key: &str) -> u32 {
    match key {
        "steam-installer" | "prog:steam" => 1,
        "prog:epic-games" => 2,
        "ge-proton" => 3,
        "obs-studio" | "prog:obs" => 4,
        "lutris" | "prog:lutris" => 5,
        "prog:heroic" => 6,
        "prog:prism" => 7,
        "prog:bottles" => 8,
        "mangohud" | "prog:mangohud" => 9,
        "gamemode" | "prog:gamemode" => 10,
        "gamescope" | "prog:gamescope" => 10,
        "goverlay" | "prog:goverlay" => 11,
        "vkbasalt" | "prog:vkbasalt" => 12,
        "prog:gpu-screen-recorder" => 13,
        "ttf-mscorefonts-installer" | "entry:classic-web-fonts" => 14,
        "prog:chrome" => 20,
        "prog:firefox" => 21,
        "prog:brave" => 22,
        "prog:chromium" => 23,
        "prog:ungoogled-chromium" => 24,
        "prog:discord" => 25,
        "prog:telegram" => 26,
        "prog:spotify" => 27,
        "prog:vscode" => 28,
        "gimp" => 30,
        "inkscape" => 31,
        "krita" => 32,
        "blender" => 33,
        "vlc" => 34,
        "mpv" => 35,
        "kdenlive" => 36,
        "libreoffice" => 37,
        "pro:davinci-resolve" => 38,
        "prog:winboat" => 39,
        "prog:photocraft" => 42,
        "prog:vectorcraft" => 43,
        "prog:wordcraft" => 44,
        "prog:gridcraft" => 45,
        "prog:artcraft-launcher" => 46,
        "prog:protonup-qt" => 70,
        "prog:protontricks" => 71,
        "prog:openrgb" => 72,
        "prog:piper" => 73,
        "prog:lact" => 74,
        "prog:corectrl" => 75,
        "prog:curseforge" => 76,
        "prog:mumble" => 80,
        "prog:moonlight" => 81,
        "prog:sunshine" => 82,
        "prog:teamspeak" => 90,
        "prog:parsec" => 91,
        _ => 50,
    }
}

fn prog_cat(pid: &str) -> &'static str {
    match pid {
        "chrome" | "firefox" | "brave" | "chromium" | "ungoogled-chromium" | "discord"
        | "telegram" | "signal" | "slack" | "zoom" | "thunderbird" | "qbittorrent" => "internet",
        "spotify" | "obs" | "vlc" => "video",
        "libreoffice" | "wordcraft" | "gridcraft" => "office",
        "photocraft" | "vectorcraft" | "artcraft-launcher" => "graphics",
        "vscode" | "winboat" => "system",
        _ => "gaming",
    }
}

/// R7: WinBoat host prerequisite check (zero subprocesses, zero network).
pub fn check_winboat_prereqs(inst: &HashMap<String, InstalledPkg>) -> WinBoatPrereqs {
    let kvm_path = dpkg::root_path("/dev/kvm");
    let kvm_ready = kvm_path.exists();
    let cpu_virt = fs::read_to_string("/proc/cpuinfo").ok().map(|raw| {
        raw.lines().any(|ln| {
            let low = ln.to_ascii_lowercase();
            if low.starts_with("flags") {
                low.split(':')
                    .nth(1)
                    .unwrap_or("")
                    .split_whitespace()
                    .any(|t| t == "vmx" || t == "svm")
            } else {
                false
            }
        })
    });
    let kvm_status = if kvm_ready {
        "ok"
    } else if cpu_virt == Some(false) {
        "no_cpu_virt"
    } else {
        "bios_disabled"
    }
    .to_string();

    let which = |bin: &str| -> bool {
        env::var_os("PATH")
            .map(|p| env::split_paths(&p).any(|d| d.join(bin).is_file()))
            .unwrap_or(false)
    };

    let freerdp3_ok = inst.contains_key("freerdp3-x11")
        || inst.contains_key("freerdp3-wayland")
        || which("xfreerdp3")
        || which("wlfreerdp3");

    let home = paths::home_dir();
    let docker_desktop = inst.contains_key("docker-desktop")
        || which("docker-desktop")
        || home.join(".docker/desktop").is_dir();

    let has_podman = inst.contains_key("podman") || which("podman");
    let has_docker = inst.contains_key("docker.io") || inst.contains_key("docker-ce") || which("docker");
    let has_compose = inst.contains_key("docker-compose-v2")
        || inst.contains_key("docker-compose-plugin")
        || dpkg::root_path("/usr/libexec/docker/cli-plugins/docker-compose").is_file()
        || dpkg::root_path("/usr/lib/docker/cli-plugins/docker-compose").is_file();

    let mut missing_apt = Vec::new();
    if !freerdp3_ok {
        missing_apt.push("freerdp3-x11".to_string());
    }
    let (container_engine, container_ok) = if has_docker && has_compose && !docker_desktop {
        (Some("docker".to_string()), true)
    } else if has_podman {
        (Some("podman".to_string()), true)
    } else if has_docker && !docker_desktop {
        missing_apt.push("docker-compose-v2".to_string());
        (Some("docker".to_string()), false)
    } else {
        if !inst.contains_key("docker.io") && !inst.contains_key("docker-ce") {
            missing_apt.push("docker.io".to_string());
        }
        if !has_compose {
            missing_apt.push("docker-compose-v2".to_string());
        }
        (None, false)
    };

    // Check current user's docker group membership via /etc/group + getgroups
    let in_docker_group = user_in_group("docker");
    let needs_relogin = (container_engine.as_deref() == Some("docker")
        || missing_apt.iter().any(|p| p == "docker.io"))
        && !in_docker_group;

    // Free disk space on HOME via statvfs
    let free_gb = free_space_gb(&home);
    let disk_ok = free_gb.map(|g| g >= 32.0).unwrap_or(true);

    let mut summary = Vec::new();
    match kvm_status.as_str() {
        "ok" => summary.push("KVM virtualization: ready (/dev/kvm)".to_string()),
        "no_cpu_virt" => summary.push(
            "KVM virtualization: CPU virtualization extensions (VT-x / SVM) not detected".to_string(),
        ),
        _ => summary.push(
            "KVM virtualization: off in BIOS/UEFI (/dev/kvm missing — enable Intel VT-x or AMD SVM)"
                .to_string(),
        ),
    }
    summary.push(if freerdp3_ok {
        "FreeRDP 3: installed".to_string()
    } else {
        "FreeRDP 3: missing (will install freerdp3-x11)".to_string()
    });
    if container_ok {
        summary.push(format!(
            "Container engine: native {} ready",
            container_engine.as_deref().unwrap_or("docker")
        ));
    } else if docker_desktop {
        summary.push(
            "Container engine: Docker Desktop detected (unsupported; needs native docker.io + docker-compose-v2 or podman)"
                .to_string(),
        );
    } else if has_docker && !has_compose {
        summary.push("Container engine: Docker found, missing docker-compose-v2 (will install)".to_string());
    } else {
        summary.push("Container engine: missing (will install docker.io + docker-compose-v2)".to_string());
    }
    if let Some(gb) = free_gb {
        summary.push(format!(
            "Free disk space: {:.1} GB ({})",
            gb,
            if disk_ok { "OK" } else { "32+ GB recommended" }
        ));
    }

    let mut guidance_parts = Vec::new();
    if kvm_status != "ok" {
        guidance_parts.push(
            "Enable hardware virtualization (Intel VT-x / AMD SVM) in your BIOS/UEFI settings so KVM (/dev/kvm) is available.".to_string(),
        );
    }
    if docker_desktop {
        guidance_parts.push(
            "Docker Desktop is not supported by WinBoat. Use native docker.io + docker-compose-v2 or podman instead.".to_string(),
        );
    }
    if needs_relogin {
        guidance_parts.push(
            "After installing, sign out and back in so your account's container (docker) group permissions apply.".to_string(),
        );
    }
    if !disk_ok {
        if let Some(gb) = free_gb {
            guidance_parts.push(format!(
                "At least 32 GB of free disk space is recommended for the local VM (currently {gb:.1} GB free)."
            ));
        }
    }

    WinBoatPrereqs {
        kvm_ready,
        cpu_virt,
        kvm_status,
        freerdp3_ok,
        container_ok,
        container_engine,
        docker_desktop_detected: docker_desktop,
        needs_relogin,
        disk_ok,
        free_gb,
        missing_apt,
        ready: kvm_ready && freerdp3_ok && container_ok,
        summary_lines: summary,
        guidance: guidance_parts.join(" "),
    }
}

/// Live OBS Studio hardware encoder & Virtual Camera diagnostics for the Details pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObsDiagnostics {
    pub hw_encoder: String,
    pub v4l2_ready: bool,
    pub summary_lines: Vec<String>,
}

pub fn check_obs_diagnostics_with(
    inst: &HashMap<String, InstalledPkg>,
    has_nvidia: bool,
    has_dri: bool,
    v4l2_module_loaded: bool,
) -> ObsDiagnostics {
    let hw_encoder = if has_nvidia {
        "NVIDIA NVENC ready".to_string()
    } else if has_dri {
        "VA-API ready".to_string()
    } else {
        "software (x264) only".to_string()
    };
    let v4l2_ready = v4l2_module_loaded || inst.contains_key("v4l2loopback-dkms");
    let v4l2_line = if v4l2_ready {
        "Virtual Camera (v4l2loopback): ready".to_string()
    } else {
        "Virtual Camera (v4l2loopback): install v4l2loopback-dkms to enable".to_string()
    };
    let summary_lines = vec![format!("Hardware encoder: {hw_encoder}"), v4l2_line];
    ObsDiagnostics {
        hw_encoder,
        v4l2_ready,
        summary_lines,
    }
}

pub fn check_obs_diagnostics(inst: &HashMap<String, InstalledPkg>) -> ObsDiagnostics {
    let has_nvidia = Path::new("/proc/driver/nvidia/version").exists();
    let has_dri = Path::new("/dev/dri/renderD128").exists();
    let v4l2_module_loaded = Path::new("/sys/module/v4l2loopback").exists();
    check_obs_diagnostics_with(inst, has_nvidia, has_dri, v4l2_module_loaded)
}

fn user_in_group(group_name: &str) -> bool {
    let cname = std::ffi::CString::new(group_name).ok();
    let Some(cn) = cname else { return false };
    let gr = unsafe { libc::getgrnam(cn.as_ptr()) };
    if gr.is_null() {
        return false;
    }
    let target_gid = unsafe { (*gr).gr_gid };
    if unsafe { libc::getgid() } == target_gid {
        return true;
    }
    let mut gids = vec![0 as libc::gid_t; 64];
    let n = unsafe { libc::getgroups(gids.len() as libc::c_int, gids.as_mut_ptr()) };
    if n > 0 {
        gids[..n as usize].contains(&target_gid)
    } else {
        false
    }
}

fn free_space_gb(path: &Path) -> Option<f64> {
    let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } == 0 {
        let bytes = (st.f_bavail as f64) * (st.f_frsize as f64);
        Some((bytes / (1024.0 * 1024.0 * 1024.0) * 10.0).round() / 10.0)
    } else {
        None
    }
}

/// R8: Detect primary GPU vendor from `/sys/class/drm/card*/device/vendor` (zero subprocesses).
pub fn detect_gpu_vendor() -> Option<String> {
    let mut vendors = HashSet::new();
    if let Ok(rd) = fs::read_dir("/sys/class/drm") {
        for e in rd.flatten() {
            let name = e.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("card") && !s.contains('-') {
                let vf = e.path().join("device/vendor");
                if let Ok(raw) = fs::read_to_string(vf) {
                    vendors.insert(raw.trim().to_ascii_lowercase());
                }
            }
        }
    }
    if vendors.contains("0x10de") {
        Some("nvidia".to_string())
    } else if vendors.contains("0x1002") {
        Some("amd".to_string())
    } else if vendors.contains("0x8086") {
        Some("intel".to_string())
    } else {
        None
    }
}

/// R8: Local read-only DaVinci Resolve status & Ubuntu 26.04 package/lib check.
pub fn resolve_status(inst: &HashMap<String, InstalledPkg>) -> ResolveStatus {
    let resolve_bin = dpkg::root_path("/opt/resolve/bin/resolve");
    let libs_dir = dpkg::root_path("/opt/resolve/libs");
    let installed = resolve_bin.is_file();
    let gpu_vendor = detect_gpu_vendor();
    let opencl_icd = match gpu_vendor.as_deref() {
        Some("nvidia") => "nvidia-opencl-icd",
        Some("intel") => "intel-opencl-icd",
        _ => "mesa-opencl-icd",
    }
    .to_string();
    let mut all_packages: Vec<String> = vec![
        "libapr1t64",
        "libaprutil1t64",
        "libxcb-cursor0",
        "libxcb-xinerama0",
        "libfuse2t64",
        "ocl-icd-libopencl1",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    all_packages.push(opencl_icd.clone());
    let missing_packages: Vec<String> = all_packages
        .iter()
        .filter(|p| !inst.contains_key(*p))
        .cloned()
        .collect();

    let mut conflicting_libs = Vec::new();
    if installed {
        if let Ok(rd) = fs::read_dir(&libs_dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with("libglib-2.0.so")
                    || n.starts_with("libgio-2.0.so")
                    || n.starts_with("libgmodule-2.0.so")
                    || n.starts_with("libgobject-2.0.so")
                {
                    conflicting_libs.push(n);
                }
            }
            conflicting_libs.sort();
        }
    }

    let edition = if installed {
        let readme = dpkg::root_path("/opt/resolve/docs/ReadMe.html");
        if fs::read_to_string(readme)
            .map(|t| t.contains("DaVinci Resolve Studio"))
            .unwrap_or(false)
        {
            Some("Studio".to_string())
        } else {
            Some("Free".to_string())
        }
    } else {
        None
    };

    ResolveStatus {
        installed,
        edition,
        binary: if installed {
            Some(resolve_bin.to_string_lossy().into_owned())
        } else {
            None
        },
        gpu_vendor,
        opencl_icd,
        all_packages,
        missing_packages,
        libs_fixed: installed && conflicting_libs.is_empty(),
        conflicting_libs,
        desktop_wm_class: if installed { Some("resolve".to_string()) } else { None },
        desktop_hidpi: installed,
    }
}

/// Complete loaded catalog snapshot (instantaneous, zero subprocesses!).
pub struct CatalogStore {
    pub items: Vec<AppItem>,
    pub by_key: HashMap<String, usize>,
    pub curated_keys: Vec<String>,
    pub extras: Vec<ExtraItem>,
    pub alternatives_json: Option<Value>,
    pub resolve_state: ResolveStatus,
    pub ge_state: GeProtonStatus,
    pub flatpak_on: bool,
    pub flathub_on: bool,
    pub flatpak_apps: Vec<dpkg::FlatpakApp>,
}

impl CatalogStore {
    pub fn load(inst: &HashMap<String, InstalledPkg>) -> Self {
        let dir = find_catalog_dir();
        let featured = read_json_file(&dir, "featured.json").unwrap_or_else(fallback_featured_json);
        let programs = read_json_file(&dir, "programs.json").unwrap_or_else(fallback_programs_json);
        let gaming = read_json_file(&dir, "gaming.json").unwrap_or_else(fallback_gaming_json);
        let extras_val = read_json_file(&dir, "extras.json").unwrap_or_else(fallback_extras_json);
        let alternatives_json = read_json_file(&dir, "alternatives.json");

        let (flatpak_on, flathub_on, flatpak_apps) = dpkg::scan_flatpak_state();
        let fp_ids: HashSet<String> = flatpak_apps.iter().map(|a| a.id.clone()).collect();
        let ge_state = dpkg::geproton_status();
        let resolve_state = resolve_status(inst);

        // Index programs.json
        let mut prog_by_id: HashMap<String, &Value> = HashMap::new();
        if let Some(arr) = programs.get("programs").and_then(Value::as_array) {
            for p in arr {
                if let Some(id) = p.get("id").and_then(Value::as_str) {
                    prog_by_id.insert(id.to_string(), p);
                }
            }
        }
        let meta = featured.get("meta").and_then(Value::as_object);

        let mut items: Vec<AppItem> = Vec::new();
        let mut by_key: HashMap<String, usize> = HashMap::new();
        let mut pkg_to_key: HashMap<String, String> = HashMap::new();
        let mut prog_to_key: HashMap<String, String> = HashMap::new();
        let mut curated_keys: Vec<String> = Vec::new();

        // 1. Curated entries (e.g. Classic web fonts)
        if let Some(cur_arr) = featured.get("curated").and_then(Value::as_array) {
            for c in cur_arr {
                let id = c.get("id").and_then(Value::as_str).unwrap_or("");
                let pkg = c.get("package").and_then(Value::as_str).unwrap_or("");
                if id.is_empty() || pkg.is_empty() {
                    continue;
                }
                let key = format!("entry:{id}");
                let inst_ver = inst.get(pkg).map(|p| p.version.clone());
                let is_inst = inst_ver.is_some();
                let mut cats = HashSet::new();
                cats.insert("office".to_string());
                let mut aliases = HashSet::new();
                aliases.insert(id.to_string());
                aliases.insert(pkg.to_string());
                let idx = items.len();
                items.push(AppItem {
                    key: key.clone(),
                    title: c.get("title").and_then(Value::as_str).unwrap_or(id).to_string(),
                    pkg_id: pkg.to_string(),
                    summary: c.get("subtitle").and_then(Value::as_str).unwrap_or("").to_string(),
                    source: "Recommended".to_string(),
                    action_text: if is_inst { "Installed \u{2713}" } else { "Install" }.to_string(),
                    note: None,
                    tag_badge: String::new(),
                    installed: is_inst,
                    installed_version: inst_ver,
                    pro_tool: false,
                    is_curated: true,
                    via: "archive".to_string(),
                    publisher: "Distribution Archive".to_string(),
                    where_text: format!("From the distribution's archive (package {pkg})"),
                    source_note: c.get("note").and_then(Value::as_str).unwrap_or("").to_string(),
                    checked_date: String::new(),
                    flatpak_id: None,
                    icon_hint: id.to_string(),
                    primary_cat: "office".to_string(),
                    cats,
                    prog_id: None,
                    aliases,
                    priority: tile_priority(&key),
                    orig_idx: idx,
                    search_names: vec![id.to_string(), pkg.to_string(), "fonts".to_string(), "arial".to_string()],
                    url: None,
                    deb_route: None,
                    how: c.get("note").and_then(Value::as_str).unwrap_or("").to_string(),
                });
                by_key.insert(key.clone(), idx);
                pkg_to_key.insert(pkg.to_string(), key.clone());
                curated_keys.push(key);
            }
        }

        // Helper to insert or merge a program entry from programs.json
        let add_program = |items: &mut Vec<AppItem>,
                           by_key: &mut HashMap<String, usize>,
                           pkg_to_key: &mut HashMap<String, String>,
                           prog_to_key: &mut HashMap<String, String>,
                           pr: &Value,
                           cat_str: &str,
                           extra_gaming: bool| {
            let pid = pr.get("id").and_then(Value::as_str).unwrap_or("");
            if pid.is_empty() {
                return;
            }
            let route = pr.get("route");
            let via = route.and_then(|r| r.get("via")).and_then(Value::as_str).unwrap_or("deb");
            let pkg = route.and_then(|r| r.get("package")).and_then(Value::as_str);
            let fpid = route.and_then(|r| r.get("id")).and_then(Value::as_str);
            let aliases_json: Vec<&str> = route
                .and_then(|r| r.get("package_aliases"))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();

            if let Some(ex_key) = prog_to_key
                .get(pid)
                .cloned()
                .or_else(|| pkg.and_then(|p| pkg_to_key.get(p).cloned()))
            {
                if let Some(&idx) = by_key.get(&ex_key) {
                    items[idx].cats.insert(norm_cat(cat_str).to_string());
                    if extra_gaming {
                        items[idx].cats.insert("gaming".to_string());
                    }
                    items[idx].aliases.insert(pid.to_string());
                    if items[idx].prog_id.is_none() {
                        items[idx].prog_id = Some(pid.to_string());
                    }
                    if items[idx].tag_badge.is_empty() {
                        if let Some(b) = pr.get("badge").and_then(Value::as_str) {
                            items[idx].tag_badge = b.to_string();
                        }
                    }
                    return;
                }
            }

            let mut inst_ver: Option<String> = None;
            if via == "flathub" {
                if let Some(fid) = fpid {
                    if fp_ids.contains(fid) {
                        inst_ver = Some("Flathub".to_string());
                    }
                }
                if inst_ver.is_none() {
                    if let Some(pk) = pkg {
                        if let Some(ip) = inst.get(pk) {
                            inst_ver = Some(ip.version.clone());
                        }
                    }
                }
            } else {
                if let Some(pk) = pkg {
                    if let Some(ip) = inst.get(pk) {
                        inst_ver = Some(ip.version.clone());
                    }
                }
                if inst_ver.is_none() {
                    for al in &aliases_json {
                        if let Some(ip) = inst.get(*al) {
                            inst_ver = Some(ip.version.clone());
                            break;
                        }
                    }
                }
            }

            let is_inst = inst_ver.is_some();
            let fp_ready = flatpak_on && flathub_on;
            let src_badge = if via == "flathub" && is_inst && inst_ver.as_deref() != Some("Flathub") && pkg.is_some() {
                "Official"
            } else {
                match via {
                    "archive" => "Archive",
                    "flathub" => "Flathub",
                    _ => "Official",
                }
            };
            let action = if is_inst {
                "Installed \u{2713}"
            } else if via == "flathub" && !fp_ready {
                "Set up..."
            } else {
                "Install"
            };
            let key = format!("prog:{pid}");
            let nc = norm_cat(cat_str);
            let mut cats = HashSet::new();
            cats.insert(nc.to_string());
            if extra_gaming || pid == "obs" {
                cats.insert("gaming".to_string());
            }
            let mut aliases = HashSet::new();
            aliases.insert(pid.to_string());
            if let Some(pk) = pkg {
                aliases.insert(pk.to_string());
            }
            for al in &aliases_json {
                aliases.insert((*al).to_string());
            }
            let title = pr.get("title").and_then(Value::as_str).unwrap_or(pid).to_string();
            let about = pr.get("about").and_then(Value::as_str).unwrap_or("").to_string();
            let publisher = pr.get("publisher").and_then(Value::as_str).unwrap_or("").to_string();
            let note = pr
                .get("note")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| if pid == "obs" { Some(OBS_GAMECAPTURE_NOTE.to_string()) } else { None });
            let tag_badge = pr.get("badge").and_then(Value::as_str).unwrap_or("").to_string();
            let checked = pr.get("checked").and_then(Value::as_str).unwrap_or("").to_string();
            let url = route.and_then(|r| r.get("url")).and_then(Value::as_str).map(String::from);
            let source_note = route
                .and_then(|r| r.get("source"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let deb_route = if via == "deb" {
                let hosts: Vec<String> = route
                    .and_then(|r| r.get("hosts"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let digest = route
                    .and_then(|r| r.get("digest"))
                    .and_then(Value::as_object)
                    .map(|d| DebDigestSpec {
                        kind: d.get("kind").and_then(Value::as_str).unwrap_or("").to_string(),
                        api: d.get("api").and_then(Value::as_str).unwrap_or("").to_string(),
                        url_key: d.get("url_key").and_then(Value::as_str).map(String::from),
                        sha_key: d.get("sha_key").and_then(Value::as_str).map(String::from),
                        asset_pattern: d.get("asset_pattern").and_then(Value::as_str).map(String::from),
                        allow_prerelease: d
                            .get("allow_prerelease")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    });
                Some(DebRouteSpec {
                    url: url.clone().unwrap_or_default(),
                    hosts,
                    package: pkg.unwrap_or("").to_string(),
                    package_aliases: aliases_json.iter().map(|s| (*s).to_string()).collect(),
                    digest,
                    source_note: source_note.clone(),
                })
            } else {
                None
            };
            let where_text = match via {
                "archive" => format!("From the distribution's archive (package {})", pkg.unwrap_or(pid)),
                "flathub" => {
                    if is_inst && inst_ver.as_deref() != Some("Flathub") && pkg.is_some() {
                        format!("Preinstalled system package ({})", pkg.unwrap_or(pid))
                    } else {
                        format!("From Flathub ({}), installed for you only", fpid.unwrap_or(pid))
                    }
                }
                _ => {
                    let host = url
                        .as_deref()
                        .and_then(|u| u.strip_prefix("https://"))
                        .and_then(|u| u.split('/').next())
                        .unwrap_or("the maker");
                    format!("The maker's own package from {host}")
                }
            };
            let how = match via {
                "flathub" if !fp_ready => "Turn on Flatpak first (Set up Flatpak... -> Sources & History).".to_string(),
                "flathub" => "Installed for you only; its sandbox permissions are shown first.".to_string(),
                "deb" => "Install downloads from the maker's official HTTPS release, verifies package identity, then runs the usual plan and password.".to_string(),
                _ => String::new(),
            };
            let mut search_names: Vec<String> = pr
                .get("names")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            search_names.push(title.clone());
            search_names.push(pid.to_string());
            if let Some(pk) = pkg {
                search_names.push(pk.to_string());
            }
            let idx = items.len();
            items.push(AppItem {
                key: key.clone(),
                title,
                pkg_id: pkg.or(fpid).unwrap_or("").to_string(),
                summary: about,
                source: src_badge.to_string(),
                action_text: action.to_string(),
                note,
                tag_badge,
                installed: is_inst,
                installed_version: inst_ver,
                pro_tool: false,
                is_curated: false,
                via: via.to_string(),
                publisher,
                where_text,
                source_note,
                checked_date: checked,
                flatpak_id: fpid.map(String::from),
                icon_hint: pid.to_string(),
                primary_cat: nc.to_string(),
                cats,
                prog_id: Some(pid.to_string()),
                aliases,
                priority: tile_priority(&key),
                orig_idx: idx,
                search_names,
                url,
                deb_route,
                how,
            });
            by_key.insert(key.clone(), idx);
            prog_to_key.insert(pid.to_string(), key.clone());
            if let Some(pk) = pkg {
                pkg_to_key.insert(pk.to_string(), key);
            }
        };

        // 2. Categories from featured.json
        if let Some(cats_arr) = featured.get("categories").and_then(Value::as_array) {
            for c in cats_arr {
                let cid = c.get("id").and_then(Value::as_str).unwrap_or("system");
                let nc = norm_cat(cid);
                let Some(pkgs) = c.get("packages").and_then(Value::as_array) else { continue };
                for pval in pkgs {
                    let Some(pstr) = pval.as_str() else { continue };
                    if let Some(pid) = pstr.strip_prefix("program:") {
                        if let Some(pr) = prog_by_id.get(pid) {
                            add_program(&mut items, &mut by_key, &mut pkg_to_key, &mut prog_to_key, pr, nc, false);
                        }
                        continue;
                    }
                    // Skip if already represented by curated entry (like ttf-mscorefonts-installer)
                    if let Some(ex_key) = pkg_to_key.get(pstr).cloned() {
                        if let Some(&idx) = by_key.get(&ex_key) {
                            items[idx].cats.insert(nc.to_string());
                        }
                        continue;
                    }
                    let m = meta.and_then(|mm| mm.get(pstr)).and_then(Value::as_object);
                    let title = m
                        .and_then(|o| o.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or(pstr)
                        .to_string();
                    let mut summary = m
                        .and_then(|o| o.get("summary"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let fpid = m.and_then(|o| o.get("flathub")).and_then(Value::as_str).map(String::from);
                    let note = if pstr == "obs-studio" {
                        if summary.to_ascii_lowercase().contains(&OBS_GAMECAPTURE_NOTE.to_ascii_lowercase()) {
                            summary = summary.replace(OBS_GAMECAPTURE_NOTE, "").trim().to_string();
                        }
                        Some(OBS_GAMECAPTURE_NOTE.to_string())
                    } else {
                        None
                    };
                    let inst_ver = inst.get(pstr).map(|x| x.version.clone());
                    let is_inst = inst_ver.is_some();
                    let alias_pid = match pstr {
                        "steam-installer" => Some("steam"),
                        "obs-studio" => Some("obs"),
                        "lutris" => Some("lutris"),
                        _ => None,
                    };
                    let mut cats = HashSet::new();
                    cats.insert(nc.to_string());
                    if pstr == "obs-studio" {
                        cats.insert("gaming".to_string());
                    }
                    let mut aliases = HashSet::new();
                    aliases.insert(pstr.to_string());
                    if let Some(ap) = alias_pid {
                        aliases.insert(ap.to_string());
                    }
                    let idx = items.len();
                    let key = pstr.to_string();
                    items.push(AppItem {
                        key: key.clone(),
                        title: title.clone(),
                        pkg_id: pstr.to_string(),
                        summary,
                        source: "Archive".to_string(),
                        action_text: if is_inst { "Installed \u{2713}" } else { "Install" }.to_string(),
                        note,
                        tag_badge: String::new(),
                        installed: is_inst,
                        installed_version: inst_ver,
                        pro_tool: false,
                        is_curated: false,
                        via: "archive".to_string(),
                        publisher: "Distribution Archive".to_string(),
                        where_text: format!("From the distribution's archive (package {pstr})"),
                        source_note: String::new(),
                        checked_date: String::new(),
                        flatpak_id: fpid,
                        icon_hint: alias_pid.unwrap_or(pstr).to_string(),
                        primary_cat: nc.to_string(),
                        cats,
                        prog_id: alias_pid.map(String::from),
                        aliases,
                        priority: tile_priority(&key),
                        orig_idx: idx,
                        search_names: vec![title, pstr.to_string()],
                        url: None,
                        deb_route: None,
                        how: String::new(),
                    });
                    by_key.insert(key.clone(), idx);
                    pkg_to_key.insert(pstr.to_string(), key.clone());
                    if let Some(ap) = alias_pid {
                        prog_to_key.insert(ap.to_string(), key);
                    }
                }
            }
        }

        // 3. DaVinci Resolve Pro Tools (R8)
        {
            let r_inst = resolve_state.installed;
            let r_act = match (r_inst, resolve_state.edition.as_deref()) {
                (true, Some(ed)) => format!("Installed ({ed}) \u{2713}"),
                (true, None) => "Installed \u{2713}".to_string(),
                _ => "Pick Zip...".to_string(),
            };
            let mut cats = HashSet::new();
            cats.insert("video".to_string());
            let mut aliases = HashSet::new();
            aliases.insert("davinci".to_string());
            aliases.insert("resolve".to_string());
            aliases.insert("davinci-resolve".to_string());
            let idx = items.len();
            let key = "pro:davinci-resolve".to_string();
            items.push(AppItem {
                key: key.clone(),
                title: RESOLVE_CARD_TITLE.to_string(),
                pkg_id: "Blackmagic Design".to_string(),
                summary: RESOLVE_CARD_SUMMARY.to_string(),
                source: "Pro Tools".to_string(),
                action_text: r_act,
                note: Some(RESOLVE_CARD_NOTE.to_string()),
                tag_badge: String::new(),
                installed: r_inst,
                installed_version: resolve_state.edition.clone(),
                pro_tool: true,
                is_curated: false,
                via: "resolve".to_string(),
                publisher: "Blackmagic Design (Pro Tools)".to_string(),
                where_text: "Official Linux installer archive (.zip) from Blackmagic Design".to_string(),
                source_note: RESOLVE_CARD_NOTE.to_string(),
                checked_date: String::new(),
                flatpak_id: None,
                icon_hint: "davinci-resolve".to_string(),
                primary_cat: "video".to_string(),
                cats,
                prog_id: Some("davinci-resolve".to_string()),
                aliases,
                priority: tile_priority(&key),
                orig_idx: idx,
                search_names: vec![
                    "davinci".to_string(),
                    "davinci resolve".to_string(),
                    "resolve".to_string(),
                    "pro tools".to_string(),
                ],
                url: Some(RESOLVE_DOWNLOAD_URL.to_string()),
                deb_route: None,
                how: String::new(),
            });
            by_key.insert(key, idx);
        }

        // 4. GE-Proton tile
        {
            let cur_tag = ge_state.installed.first().map(|b| b.tag.clone());
            let (act, summ, is_inst) = if let Some(ref tag) = cur_tag {
                let extra = if ge_state.installed.len() > 1 {
                    format!(
                        " ({} older build{} kept)",
                        ge_state.installed.len() - 1,
                        if ge_state.installed.len() == 2 { "" } else { "s" }
                    )
                } else {
                    String::new()
                };
                ("Installed \u{2713}".to_string(), format!("Installed: {tag}{extra}."), true)
            } else {
                (
                    "Install".to_string(),
                    "Custom Proton compatibility layer for Steam and NFUA Games.".to_string(),
                    false,
                )
            };
            let mut cats = HashSet::new();
            cats.insert("gaming".to_string());
            let mut aliases = HashSet::new();
            aliases.insert("geproton".to_string());
            aliases.insert("ge-proton".to_string());
            let idx = items.len();
            let key = "ge-proton".to_string();
            items.push(AppItem {
                key: key.clone(),
                title: "GE-Proton".to_string(),
                pkg_id: "compatibilitytools.d".to_string(),
                summary: summ,
                source: "Official".to_string(),
                action_text: act,
                note: None,
                tag_badge: String::new(),
                installed: is_inst,
                installed_version: cur_tag,
                pro_tool: false,
                is_curated: false,
                via: "geproton".to_string(),
                publisher: "GloriousEggroll (proton-ge-custom)".to_string(),
                where_text: format!("Target folder: {}", ge_state.compat_dir),
                source_note: "Verifies SHA-512 checksum (.sha512sum) before extraction and keeps older builds intact.".to_string(),
                checked_date: String::new(),
                flatpak_id: None,
                icon_hint: "ge-proton".to_string(),
                primary_cat: "gaming".to_string(),
                cats,
                prog_id: Some("ge-proton".to_string()),
                aliases,
                priority: tile_priority(&key),
                orig_idx: idx,
                search_names: vec!["ge-proton".to_string(), "geproton".to_string(), "proton".to_string()],
                url: None,
                deb_route: None,
                how: String::new(),
            });
            by_key.insert(key, idx);
        }

        // 5. Gaming sections from gaming.json + remaining programs from programs.json
        let mut gaming_pids: HashSet<String> = HashSet::new();
        if let Some(secs) = gaming.get("sections").and_then(Value::as_array) {
            for sec in secs {
                if let Some(pids) = sec.get("programs").and_then(Value::as_array) {
                    for pid_v in pids {
                        if let Some(pid) = pid_v.as_str() {
                            gaming_pids.insert(pid.to_string());
                            if let Some(pr) = prog_by_id.get(pid) {
                                add_program(&mut items, &mut by_key, &mut pkg_to_key, &mut prog_to_key, pr, prog_cat(pid), true);
                            }
                        }
                    }
                }
            }
        }
        if let Some(arr) = programs.get("programs").and_then(Value::as_array) {
            for pr in arr {
                let pid = pr.get("id").and_then(Value::as_str).unwrap_or("");
                let is_g = gaming_pids.contains(pid);
                add_program(&mut items, &mut by_key, &mut pkg_to_key, &mut prog_to_key, pr, prog_cat(pid), is_g);
            }
        }

        // Sort by exact TILE_PRIORITY then orig_idx
        items.sort_by_key(|it| (it.priority, it.orig_idx));
        by_key.clear();
        for (i, it) in items.iter().enumerate() {
            by_key.insert(it.key.clone(), i);
        }

        // 6. NFUA Extras (bundles & components)
        let extras = load_extras(&extras_val, inst, &flatpak_apps);

        Self {
            items,
            by_key,
            curated_keys,
            extras,
            alternatives_json,
            resolve_state,
            ge_state,
            flatpak_on,
            flathub_on,
            flatpak_apps,
        }
    }

    /// Build exact sections (`Essentials`, `Pro Tools`, `All apps`) for the active category pill!
    pub fn sections_for_category(&self, active_cat: &str) -> (Vec<CardSection>, usize) {
        let mut sections = Vec::new();
        let mut essential_keys: HashSet<String> = HashSet::new();
        let mut shown = 0usize;

        if active_cat == "all" {
            let mut ess = Vec::new();
            let curated = self.curated_keys.iter().map(String::as_str);
            for ek in ESSENTIALS_TOP.into_iter().chain(curated).chain(["obs-studio"]) {
                if self.by_key.contains_key(ek) && essential_keys.insert(ek.to_string()) {
                    ess.push(ek.to_string());
                }
            }
            if !ess.is_empty() {
                shown += ess.len();
                sections.push(CardSection {
                    header: Some("Essentials".to_string()),
                    keys: ess,
                });
            }
        }

        let mut pro_keys: HashSet<String> = HashSet::new();
        let mut pro_list = Vec::new();
        for it in &self.items {
            if it.pro_tool
                && !essential_keys.contains(&it.key)
                && (active_cat == "all" || it.cats.contains(active_cat))
            {
                pro_keys.insert(it.key.clone());
                pro_list.push(it.key.clone());
            }
        }
        if !pro_list.is_empty() {
            shown += pro_list.len();
            sections.push(CardSection {
                header: Some("Pro Tools".to_string()),
                keys: pro_list,
            });
        }

        let mut rest = Vec::new();
        for it in &self.items {
            if essential_keys.contains(&it.key) || pro_keys.contains(&it.key) {
                continue;
            }
            if active_cat == "all" || it.cats.contains(active_cat) {
                rest.push(it.key.clone());
            }
        }
        if !rest.is_empty() {
            shown += rest.len();
            let hdr = if active_cat == "all" && (!essential_keys.is_empty() || !pro_keys.is_empty()) {
                Some("All apps".to_string())
            } else if active_cat == "video" && !pro_keys.is_empty() {
                Some("Video & audio".to_string())
            } else {
                None
            };
            sections.push(CardSection {
                header: hdr,
                keys: rest,
            });
        }

        (sections, shown)
    }

    pub fn get(&self, key: &str) -> Option<&AppItem> {
        self.by_key.get(key).map(|&i| &self.items[i])
    }

    /// Resolve `--entry ID` against curated entries, unified keys, `prog:<id>`, package names, or aliases.
    pub fn resolve_entry(&self, eid: &str) -> Option<String> {
        let norm = eid.trim();
        if norm.is_empty() {
            return None;
        }
        let low = norm.to_ascii_lowercase();
        let alias = match low.as_str() {
            "steam" => Some("steam-installer"),
            "epic" | "epicgames" | "epic-games-store" | "egs" | "fortnite" => Some("epic-games"),
            "obs" => Some("obs-studio"),
            "heroics" => Some("heroic"),
            "geproton" => Some("ge-proton"),
            "davinci" | "resolve" => Some("pro:davinci-resolve"),
            _ => None,
        };
        for cand in [Some(norm), alias].into_iter().flatten() {
            for k in [format!("entry:{cand}"), cand.to_string(), format!("prog:{cand}")] {
                if self.by_key.contains_key(&k) {
                    return Some(k);
                }
            }
        }
        for it in &self.items {
            if it.pkg_id.eq_ignore_ascii_case(norm)
                || it.prog_id.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(norm))
                || it.aliases.iter().any(|a| a.eq_ignore_ascii_case(norm))
            {
                return Some(it.key.clone());
            }
        }
        None
    }

    /// Search curated programs + alternatives + APT packages.
    pub fn search_items(&self, query: &str) -> Vec<String> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.items.iter().map(|i| i.key.clone()).collect();
        }
        let words: Vec<&str> = q.split_whitespace().collect();
        let mut hits: Vec<(u8, usize, String)> = Vec::new();
        for (idx, it) in self.items.iter().enumerate() {
            let tlow = it.title.to_ascii_lowercase();
            let plow = it.pkg_id.to_ascii_lowercase();
            let slow = it.summary.to_ascii_lowercase();
            let exact_name = it.search_names.iter().any(|n| n.eq_ignore_ascii_case(&q))
                || tlow == q
                || plow == q;
            let starts = tlow.starts_with(&q) || plow.starts_with(&q);
            let name_match = it
                .search_names
                .iter()
                .any(|n| n.to_ascii_lowercase().contains(&q))
                || words.iter().all(|w| tlow.contains(w) || plow.contains(w));
            let desc_match = words.iter().all(|w| tlow.contains(w) || plow.contains(w) || slow.contains(w));
            if exact_name {
                hits.push((0, idx, it.key.clone()));
            } else if starts {
                hits.push((1, idx, it.key.clone()));
            } else if name_match {
                hits.push((2, idx, it.key.clone()));
            } else if desc_match {
                hits.push((3, idx, it.key.clone()));
            }
        }
        hits.sort_by_key(|h| (h.0, h.1));
        hits.into_iter().map(|h| h.2).collect()
    }

    /// Resolve a catalog-aware display name and concise description for an alternative item.
    fn resolve_alternative_entry(
        &self,
        aid: &str,
        obj: &serde_json::Map<String, Value>,
    ) -> AlternativeEntry {
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("package");
        let badge = match kind {
            "web" => "Web app",
            "maker" => "Maker's site",
            "entry" => "Recommended",
            _ => "Archive",
        };
        let entry_ref = obj.get("entry").and_then(Value::as_str);
        let package = obj.get("package").and_then(Value::as_str).map(String::from);
        let flatpak = obj.get("flatpak").and_then(Value::as_str).map(String::from);
        let url = obj.get("url").and_then(Value::as_str).map(String::from);

        let cat_item = entry_ref
            .and_then(|e| self.resolve_entry(e))
            .or_else(|| self.resolve_entry(aid))
            .or_else(|| package.as_deref().and_then(|p| self.resolve_entry(p)))
            .and_then(|k| self.get(&k));
        let builtin = builtin_alternative_meta(aid)
            .or_else(|| package.as_deref().and_then(builtin_alternative_meta))
            .or_else(|| entry_ref.and_then(builtin_alternative_meta));

        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| cat_item.map(|it| it.title.trim()).filter(|s| !s.is_empty()))
            .or_else(|| builtin.map(|(t, _)| t))
            .or(package.as_deref())
            .unwrap_or(aid)
            .to_string();

        let about = obj
            .get("about")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| cat_item.map(|it| it.summary.trim()).filter(|s| !s.is_empty()))
            .or_else(|| builtin.map(|(_, d)| d))
            .unwrap_or("")
            .to_string();

        AlternativeEntry {
            id: entry_ref.unwrap_or(aid).to_string(),
            kind: kind.to_string(),
            title,
            about,
            badge: badge.to_string(),
            package,
            flatpak,
            url,
        }
    }

    fn make_builtin_alt_entry(
        &self,
        id: &str,
        package: &str,
        flatpak: Option<&str>,
        kind: &str,
    ) -> AlternativeEntry {
        let cat_item = self
            .resolve_entry(id)
            .or_else(|| self.resolve_entry(package))
            .and_then(|k| self.get(&k));
        let builtin = builtin_alternative_meta(id).or_else(|| builtin_alternative_meta(package));
        let title = builtin
            .map(|(t, _)| t)
            .or_else(|| cat_item.map(|it| it.title.trim()).filter(|s| !s.is_empty()))
            .unwrap_or(package)
            .to_string();
        let about = builtin
            .map(|(_, d)| d)
            .or_else(|| cat_item.map(|it| it.summary.trim()).filter(|s| !s.is_empty()))
            .unwrap_or("")
            .to_string();
        let badge = match kind {
            "entry" => "Recommended",
            "web" => "Web app",
            "maker" => "Maker's site",
            _ => "Archive",
        };
        AlternativeEntry {
            id: id.to_string(),
            kind: kind.to_string(),
            title,
            about,
            badge: badge.to_string(),
            package: Some(package.to_string()),
            flatpak: flatpak.map(String::from),
            url: None,
        }
    }

    /// Built-in fallback alternatives for common office/creative queries not covered by `alternatives.json`
    /// (or when `alternatives.json` is absent in standalone environments).
    fn match_builtin_alternatives(&self, q: &str) -> Option<AlternativeCard> {
        let matches_any = |names: &[&str]| {
            names.iter().any(|n| {
                *n == q || (q.len() >= 4 && (n.contains(q) || q.contains(n)))
            })
        };
        if matches_any(&["word", "word processor", "docx"]) {
            return Some(AlternativeCard {
                heading: "Word is not made for Linux. Similar programs:".to_string(),
                items: vec![
                    self.make_builtin_alt_entry(
                        "libreoffice-writer",
                        "libreoffice",
                        Some("org.libreoffice.LibreOffice"),
                        "package",
                    ),
                    self.make_builtin_alt_entry("wordcraft", "wordcraft", None, "entry"),
                ],
            });
        }
        if matches_any(&["excel", "spreadsheet", "xlsx"]) {
            return Some(AlternativeCard {
                heading: "Excel is not made for Linux. Similar programs:".to_string(),
                items: vec![
                    self.make_builtin_alt_entry(
                        "libreoffice-calc",
                        "libreoffice",
                        Some("org.libreoffice.LibreOffice"),
                        "package",
                    ),
                    self.make_builtin_alt_entry("gridcraft", "gridcraft", None, "entry"),
                ],
            });
        }
        if matches_any(&["powerpoint", "power point", "pptx"]) {
            return Some(AlternativeCard {
                heading: "PowerPoint is not made for Linux. Similar programs:".to_string(),
                items: vec![self.make_builtin_alt_entry(
                    "libreoffice-impress",
                    "libreoffice",
                    Some("org.libreoffice.LibreOffice"),
                    "package",
                )],
            });
        }
        if matches_any(&["photoshop", "photo shop"]) {
            return Some(AlternativeCard {
                heading: "Photoshop is not made for Linux. Similar programs:".to_string(),
                items: vec![
                    self.make_builtin_alt_entry("gimp", "gimp", Some("org.gimp.GIMP"), "package"),
                    self.make_builtin_alt_entry("krita", "krita", Some("org.kde.krita"), "package"),
                    self.make_builtin_alt_entry("photocraft", "photocraft", None, "entry"),
                ],
            });
        }
        None
    }

    /// Match non-Linux app names against `alternatives.json` (e.g. `"photoshop"` -> GIMP, Krita, Photopea).
    pub fn match_alternatives(&self, query: &str) -> Option<AlternativeCard> {
        let q = query.trim().to_ascii_lowercase();
        if q.len() < 3 {
            return None;
        }
        if let Some(alt) = self.alternatives_json.as_ref() {
            if let (Some(items_map), Some(names_arr)) = (
                alt.get("items").and_then(Value::as_object),
                alt.get("names").and_then(Value::as_array),
            ) {
                for entry in names_arr {
                    let matched = entry
                        .get("names")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter().filter_map(Value::as_str).any(|n| {
                                let nl = n.to_ascii_lowercase();
                                nl == q || (q.len() >= 4 && (nl.contains(&q) || q.contains(&nl)))
                            })
                        })
                        .unwrap_or(false);
                    if !matched {
                        continue;
                    }
                    let title = entry.get("title").and_then(Value::as_str).unwrap_or(query);
                    let heading = entry
                        .get("text")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| format!("{title} is not made for Linux. Similar programs:"));
                    let mut out_items = Vec::new();
                    if let Some(aids) = entry.get("alternatives").and_then(Value::as_array) {
                        for aid in aids.iter().filter_map(Value::as_str) {
                            if let Some(obj) = items_map.get(aid).and_then(Value::as_object) {
                                out_items.push(self.resolve_alternative_entry(aid, obj));
                            }
                        }
                    }
                    return Some(AlternativeCard {
                        heading,
                        items: out_items,
                    });
                }
            }
        }
        self.match_builtin_alternatives(&q)
    }

    pub fn to_catalog_json(&self) -> Value {
        let curated: Vec<Value> = self
            .items
            .iter()
            .filter(|i| i.is_curated)
            .map(|i| {
                json!({
                    "id": i.key.strip_prefix("entry:").unwrap_or(&i.key),
                    "title": i.title,
                    "subtitle": i.summary,
                    "package": i.pkg_id,
                    "installed": i.installed_version,
                })
            })
            .collect();
        let apps: Vec<Value> = self
            .items
            .iter()
            .map(|i| {
                json!({
                    "key": i.key,
                    "title": i.title,
                    "package": i.pkg_id,
                    "summary": i.summary,
                    "source": i.source,
                    "badge": i.tag_badge,
                    "installed": i.installed,
                    "installed_version": i.installed_version,
                    "category": i.primary_cat,
                    "url": i.url,
                })
            })
            .collect();
        json!({
            "curated": curated,
            "count": self.items.len(),
            "apps": apps,
        })
    }
}

/// Fallback display names and concise descriptions for alternative entries whose `alternatives.json`
/// record omits `title` or `about` and is absent from the curated catalog.
fn builtin_alternative_meta(id_or_pkg: &str) -> Option<(&'static str, &'static str)> {
    match id_or_pkg.trim().to_ascii_lowercase().as_str() {
        "gimp" => Some((
            "GIMP",
            "Full-featured raster image editor for photo retouching, layers, and artwork.",
        )),
        "krita" => Some((
            "Krita",
            "Digital painting and illustration studio with brush engines and animation.",
        )),
        "inkscape" => Some((
            "Inkscape",
            "Scalable vector graphics (SVG) editor for illustrations, icons, and diagrams.",
        )),
        "pinta" => Some((
            "Pinta",
            "Simple, fast raster image editor with layers, brushes, and drawing tools.",
        )),
        "darktable" => Some((
            "darktable",
            "Non-destructive RAW photography workflow and colour grading studio.",
        )),
        "rawtherapee" => Some((
            "RawTherapee",
            "High-precision RAW photo processor with tone curves and lens controls.",
        )),
        "blender" => Some((
            "Blender",
            "3D modeling, sculpting, animation, rendering, and compositing suite.",
        )),
        "kdenlive" => Some((
            "Kdenlive",
            "Multi-track nonlinear video editor with transitions, effects, and proxy clips.",
        )),
        "shotcut" => Some((
            "Shotcut",
            "Timeline video editor supporting wide formats and hardware-accelerated export.",
        )),
        "audacity" => Some((
            "Audacity",
            "Multi-track audio recorder and waveform editor with plugin effects.",
        )),
        "ardour" => Some((
            "Ardour",
            "Multi-track digital audio workstation for recording, mixing, and mastering.",
        )),
        "lmms" => Some((
            "LMMS",
            "Music production studio with synthesizers, beat editor, and MIDI support.",
        )),
        "scribus" => Some((
            "Scribus",
            "Desktop publishing and page layout studio for print and PDF documents.",
        )),
        "natron" => Some((
            "Natron",
            "Node-based visual effects and motion graphics compositor.",
        )),
        "librecad" => Some((
            "LibreCAD",
            "Open-source 2D CAD application for technical drawings and floor plans.",
        )),
        "freecad" => Some((
            "FreeCAD",
            "Parametric 3D CAD modeler for engineering, mechanical design, and 3D printing.",
        )),
        "obs" | "obs-studio" => Some((
            "OBS Studio",
            "Live streaming and screen or game recording.",
        )),
        "libreoffice" => Some((
            "LibreOffice",
            "Complete office suite for documents, spreadsheets, and presentations.",
        )),
        "libreoffice-writer" => Some((
            "LibreOffice Writer",
            "Full-featured word processor compatible with DOCX, ODT, and PDF documents.",
        )),
        "libreoffice-calc" => Some((
            "LibreOffice Calc",
            "Full-featured spreadsheet editor compatible with XLSX, ODS, and CSV files.",
        )),
        "libreoffice-impress" => Some((
            "LibreOffice Impress",
            "Presentation and slide deck editor compatible with PPTX and ODP files.",
        )),
        "wordcraft" => Some((
            "WordCraft",
            "Native Rust open-source word processor and document editor.",
        )),
        "gridcraft" => Some((
            "GridCraft",
            "Native Rust open-source spreadsheet and data grid editor.",
        )),
        "photocraft" => Some((
            "PhotoCraft",
            "Native Rust open-source layered raster and PSD image editor.",
        )),
        "vectorcraft" => Some((
            "VectorCraft",
            "Native Rust open-source vector illustration and SVG editor.",
        )),
        "classic-web-fonts" | "fonts" => Some((
            "Classic web fonts",
            "Installer for classic serif and sans-serif web document font families.",
        )),
        "resolve" | "davinci-resolve" => Some((
            "DaVinci Resolve",
            "Professional video editor and colour grading suite with a free Linux edition.",
        )),
        _ => None,
    }
}

fn parse_extra_steps(c: &Value) -> Vec<ExtraStep> {
    let mut out = Vec::new();
    if let Some(sts) = c.get("steps").and_then(Value::as_array) {
        for s in sts {
            let kind = s.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
            let module = s.get("module").and_then(Value::as_str).map(String::from);
            let script = s.get("script").and_then(Value::as_str).map(String::from);
            let package = s.get("package").and_then(Value::as_str).map(String::from);
            let flatpak = s.get("flatpak").and_then(Value::as_str).map(String::from);
            let packages = s
                .get("packages")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            out.push(ExtraStep {
                kind,
                module,
                script,
                package,
                flatpak,
                packages,
            });
        }
    }
    out
}

/// Resolve the folder of an NFUA module below [`module_roots`] that contains `needed`
/// (the step's script). Folders that only hold the module's data or assets are skipped.
pub fn extra_module_folder(module: &str, needed: &str) -> Option<PathBuf> {
    if module.is_empty() || module.contains('/') || module.contains("..") {
        return None;
    }
    module_roots()
        .into_iter()
        .map(|r| r.join(module))
        .find(|d| d.join(needed).is_file())
}

/// Compute `(argv, cwd)` for a local `module` or `script` extra step (`undo = true` appends `--undo`).
pub fn extra_step_argv(step: &ExtraStep, undo: bool) -> Option<(Vec<String>, PathBuf)> {
    let mod_name = step.module.as_deref()?;
    match step.kind.as_str() {
        "module" => {
            let dir = extra_module_folder(mod_name, "install.py")?;
            let inst_py = dir.join("install.py");
            let mut argv = vec![
                "/usr/bin/python3".to_string(),
                inst_py.to_string_lossy().into_owned(),
            ];
            if undo {
                argv.push("--undo".to_string());
            }
            Some((argv, dir))
        }
        "script" => {
            let rel = step.script.as_deref()?;
            let dir = extra_module_folder(mod_name, rel)?;
            let full = fs::canonicalize(dir.join(rel)).ok()?;
            let real_dir = fs::canonicalize(&dir).ok()?;
            if !full.starts_with(&real_dir) || !full.is_file() {
                return None;
            }
            let mut argv = vec!["/bin/bash".to_string(), full.to_string_lossy().into_owned()];
            if undo {
                argv.push("--undo".to_string());
            }
            Some((argv, dir))
        }
        _ => None,
    }
}

fn load_extras(
    val: &Value,
    inst: &HashMap<String, InstalledPkg>,
    flatpak_apps: &[dpkg::FlatpakApp],
) -> Vec<ExtraItem> {
    let mut comp_states: HashMap<String, String> = HashMap::new();
    let mut comp_names: HashMap<String, String> = HashMap::new();
    let mut comp_steps: HashMap<String, Vec<ExtraStep>> = HashMap::new();
    let mut out = Vec::new();
    let fp_installed: HashSet<&str> = flatpak_apps.iter().map(|a| a.id.as_str()).collect();

    let which = |cmd: &str| -> bool {
        env::var_os("PATH")
            .map(|p| env::split_paths(&p).any(|d| d.join(cmd).is_file()))
            .unwrap_or(false)
            || paths::home_dir().join(".local/bin").join(cmd).is_file()
    };

    if let Some(comps) = val.get("components").and_then(Value::as_array) {
        for c in comps {
            let id = c.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let name = c.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
            let parsed_steps = parse_extra_steps(c);
            let mut all_done = !parsed_steps.is_empty();
            let mut any_done = false;
            let mut plan_lines = Vec::new();
            for s in &parsed_steps {
                let done = match s.kind.as_str() {
                    "module" => {
                        let m = s.module.as_deref().unwrap_or("");
                        let pkg = s.package.as_deref().unwrap_or("");
                        inst.contains_key(m)
                            || (!pkg.is_empty() && inst.contains_key(pkg))
                            || which(m)
                    }
                    "script" => {
                        let pkg = s.package.as_deref().unwrap_or("");
                        (!pkg.is_empty() && inst.contains_key(pkg))
                            || (pkg == "linux-gamecapture"
                                && dpkg::root_path("/usr/lib/x86_64-linux-gnu/obs-plugins/linux-gamecapture.so")
                                    .is_file())
                    }
                    "apt" => !s.packages.is_empty() && s.packages.iter().all(|p| inst.contains_key(p)),
                    "flatpak" => s
                        .flatpak
                        .as_deref()
                        .is_some_and(|fid| fp_installed.contains(fid)),
                    _ => false,
                };
                if done {
                    any_done = true;
                } else {
                    all_done = false;
                }
            }
            let st = if all_done {
                plan_lines.push(format!("Already here: {name}"));
                plan_lines.push("Everything is installed.".to_string());
                "installed"
            } else if any_done {
                plan_lines.push("Some parts are missing; press Install to finish setup.".to_string());
                "partly"
            } else {
                plan_lines.push("Press Install to set up this component.".to_string());
                "not installed"
            };
            comp_states.insert(id.clone(), st.to_string());
            comp_names.insert(id.clone(), name);
            comp_steps.insert(id, parsed_steps);
        }
    }

    // Bundles first (matching ExtrasPage layout!)
    if let Some(bundles) = val.get("bundles").and_then(Value::as_array) {
        for b in bundles {
            let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let name = b.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
            let about = b.get("about").and_then(Value::as_str).unwrap_or("").to_string();
            let parts: Vec<String> = b
                .get("parts")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            let guide: Vec<String> = b
                .get("guide")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            let mut missing_apt = Vec::new();
            let mut missing_flatpak = Vec::new();
            let mut already = Vec::new();
            let mut all_ok = true;
            let mut any_ok = false;
            for p in &parts {
                if let Some(pkg) = p.strip_prefix("apt:") {
                    if inst.contains_key(pkg) {
                        any_ok = true;
                    } else {
                        all_ok = false;
                        missing_apt.push(pkg.to_string());
                    }
                } else if let Some(fid) = p.strip_prefix("flatpak:") {
                    if fp_installed.contains(fid) {
                        any_ok = true;
                    } else {
                        all_ok = false;
                        missing_flatpak.push(fid.to_string());
                    }
                } else {
                    let cst = comp_states.get(p).map(String::as_str).unwrap_or("not installed");
                    if cst == "installed" {
                        any_ok = true;
                        already.push(comp_names.get(p).cloned().unwrap_or_else(|| p.clone()));
                    } else {
                        all_ok = false;
                    }
                }
            }
            let st = if all_ok {
                "installed"
            } else if any_ok {
                "partly"
            } else {
                "not installed"
            };
            let mut plan_lines = Vec::new();
            if !missing_apt.is_empty() {
                plan_lines.push(format!("Packages to install (password): {}", missing_apt.join(", ")));
            }
            if !missing_flatpak.is_empty() {
                plan_lines.push(format!("Flatpak apps to install: {}", missing_flatpak.join(", ")));
            }
            if !already.is_empty() {
                plan_lines.push(format!("Already here: {}", already.join(", ")));
            }
            if missing_apt.is_empty() && missing_flatpak.is_empty() && all_ok {
                plan_lines.push("Everything is installed.".to_string());
            }
            out.push(ExtraItem {
                id,
                is_bundle: true,
                name,
                about,
                state: st.to_string(),
                parts,
                steps: Vec::new(),
                guide,
                checked: false,
                plan_lines,
                can_install: !all_ok,
                can_remove: any_ok,
            });
        }
    }

    // Components second
    if let Some(comps) = val.get("components").and_then(Value::as_array) {
        for c in comps {
            let id = c.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let name = c.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
            let about = c.get("about").and_then(Value::as_str).unwrap_or("").to_string();
            let st = comp_states.get(&id).cloned().unwrap_or_else(|| "not installed".to_string());
            let steps = comp_steps.remove(&id).unwrap_or_default();
            let mut parts = Vec::new();
            for s in &steps {
                if s.kind == "apt" {
                    for p in &s.packages {
                        parts.push(format!("apt:{p}"));
                    }
                } else if s.kind == "flatpak" {
                    if let Some(ref fid) = s.flatpak {
                        parts.push(format!("flatpak:{fid}"));
                    }
                } else if let Some(ref pkg) = s.package {
                    parts.push(format!("apt:{pkg}"));
                }
            }
            let mut plan_lines = Vec::new();
            if st == "installed" {
                plan_lines.push(format!("Already here: {name}"));
                plan_lines.push("Everything is installed.".to_string());
            } else {
                plan_lines.push(format!("Component {name} ready to install."));
            }
            out.push(ExtraItem {
                id,
                is_bundle: false,
                name,
                about,
                state: st.clone(),
                parts,
                steps,
                guide: Vec::new(),
                checked: false,
                plan_lines,
                can_install: st != "installed",
                can_remove: st == "installed" || st == "partly",
            });
        }
    }
    out
}

fn fallback_featured_json() -> Value {
    json!({
        "curated": [
            {"id": "classic-web-fonts", "title": "Classic web fonts", "subtitle": "Serif and sans-serif web font pack (not free: downloaded from the publisher at install)", "package": "ttf-mscorefonts-installer", "component": "multiverse", "note": "The package downloads the publisher's original font installers while it is set up and asks you to accept their licence first."}
        ],
        "meta": {
            "steam-installer": {"title": "Steam", "summary": "Valve's PC game store, library launcher, and compatibility runtime.", "flathub": "com.valvesoftware.Steam"},
            "obs-studio": {"title": "OBS Studio", "summary": "Live streaming and screen or game recording. For Vulkan/OpenGL game capture, add Game Capture from NFUA Extras.", "flathub": "com.obsproject.Studio"},
            "lutris": {"title": "Lutris", "summary": "Open game manager for multiple storefronts, emulators, and runners.", "flathub": "net.lutris.Lutris"},
            "mangohud": {"title": "MangoHud", "summary": "Vulkan and OpenGL overlay showing FPS, frametimes, and GPU/CPU temps."},
            "gamemode": {"title": "GameMode", "summary": "On-demand CPU and system performance tuning while a game is running."},
            "mpv": {"title": "mpv", "summary": "Lightweight, hardware-accelerated media player with tear-free OpenGL output.", "flathub": "io.mpv.Mpv"},
            "vlc": {"title": "VLC media player", "summary": "Versatile media player handling nearly every video, audio, and disc format.", "flathub": "org.videolan.VLC"},
            "gimp": {"title": "GIMP", "summary": "Full-featured raster image editor for photo retouching, layers, and artwork.", "flathub": "org.gimp.GIMP"},
            "libreoffice": {"title": "LibreOffice", "summary": "Complete office suite for documents, spreadsheets, and presentations.", "flathub": "org.libreoffice.LibreOffice"}
        },
        "categories": [
            {"id": "games", "name": "Games", "packages": ["steam-installer", "lutris", "mangohud", "gamemode"]},
            {"id": "video", "name": "Video, audio and streaming", "packages": ["obs-studio", "vlc", "mpv"]},
            {"id": "graphics", "name": "Graphics and photos", "packages": ["gimp", "program:photocraft", "program:vectorcraft", "program:artcraft-launcher"]},
            {"id": "office", "name": "Office", "packages": ["libreoffice", "program:wordcraft", "program:gridcraft"]},
            {"id": "internet", "name": "Internet", "packages": ["program:chrome", "program:firefox", "program:discord"]},
            {"id": "system", "name": "System tools", "packages": ["program:winboat"]}
        ]
    })
}

fn fallback_programs_json() -> Value {
    let gh_hosts = json!([
        "api.github.com",
        "github.com",
        "objects.githubusercontent.com",
        "release-assets.githubusercontent.com"
    ]);
    json!({
        "programs": [
            {"id": "epic-games", "title": "Epic Games Store (Fortnite Linux Beta)", "badge": "New", "names": ["epic", "epic games", "epic games store", "epic games launcher", "egs", "fortnite"], "publisher": "Epic Games, Inc.", "about": "Official native Linux Epic Games Store (.deb) from Epic Games", "note": "Official native Linux Epic Games Store (.deb). Installs Proton runtime on first launch; Fortnite on Linux is available when Epic enables it for your account/PC. Open System Check -> Anti-Cheat Readiness to verify UEFI Secure Boot, TPM 2.0, BPF LSM, IOMMU, and kernel lockdown. Downloaded over HTTPS from the maker's official host (launcher-public-service-prod06.ol.epicgames.com); every redirect must stay on the maker's listed hosts.", "route": {"via": "deb", "url": "https://launcher-public-service-prod06.ol.epicgames.com/launcher/api/installer/download/EpicGamesLauncher-x86_64.deb", "hosts": ["launcher-public-service-prod06.ol.epicgames.com", "content-download-egs.distro.on.epicgames.com", "launcher.epicgames.com"], "package": "epic-games-launcher", "source": "Official Epic Games Launcher self-updates; Check for updates also checks Epic's Linux .deb redirect."}},
            {"id": "discord", "title": "Discord", "names": ["discord"], "publisher": "Discord Inc.", "about": "Voice, video and text chat for communities and friends", "note": "Downloaded over HTTPS from the maker's official host (discord.com); every redirect must stay on the maker's listed hosts. Keeps Discord's built-in updater enabled so security updates apply promptly.", "route": {"via": "deb", "url": "https://discord.com/api/download?platform=linux&format=deb", "hosts": ["discord.com", "stable.dl2.discordapp.net"], "package": "discord", "source": "Check for updates asks Discord for its current version."}},
            {"id": "chrome", "title": "Google Chrome", "names": ["chrome", "google chrome"], "publisher": "Google LLC", "about": "Google's web browser", "note": "Downloaded over HTTPS from the maker's official host (dl.google.com); every redirect must stay on the maker's listed hosts.", "route": {"via": "deb", "url": "https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb", "hosts": ["dl.google.com"], "package": "google-chrome-stable", "source": "Adds Google's own signed update source."}},
            {"id": "firefox", "title": "Firefox", "names": ["firefox"], "publisher": "Mozilla", "about": "Mozilla's web browser", "route": {"via": "flathub", "id": "org.mozilla.firefox", "package": "firefox"}},
            {"id": "photocraft", "title": "PhotoCraft", "badge": "Early Alpha", "names": ["photocraft"], "publisher": "storytold (MIT / Apache-2.0)", "about": "Native Rust open-source layered raster and PSD image editor", "route": {"via": "deb", "url": "https://github.com/storytold/photocraft/releases", "hosts": gh_hosts, "package": "photocraft", "digest": {"kind": "github-release", "api": "https://api.github.com/repos/storytold/photocraft/releases?per_page=10", "asset_pattern": "\\.deb$", "allow_prerelease": true}, "source": "GitHub Releases"}},
            {"id": "vectorcraft", "title": "VectorCraft", "badge": "Early Alpha", "names": ["vectorcraft"], "publisher": "storytold (MIT / Apache-2.0)", "about": "Native Rust open-source vector illustration and SVG editor", "route": {"via": "deb", "url": "https://github.com/storytold/vectorcraft/releases", "hosts": gh_hosts, "package": "vectorcraft", "digest": {"kind": "github-release", "api": "https://api.github.com/repos/storytold/vectorcraft/releases?per_page=10", "asset_pattern": "\\.deb$", "allow_prerelease": true}, "source": "GitHub Releases"}},
            {"id": "wordcraft", "title": "WordCraft", "badge": "Early Alpha", "names": ["wordcraft"], "publisher": "storytold (MIT / Apache-2.0)", "about": "Native Rust open-source word processor and document editor", "route": {"via": "deb", "url": "https://github.com/storytold/wordcraft/releases", "hosts": gh_hosts, "package": "wordcraft", "digest": {"kind": "github-release", "api": "https://api.github.com/repos/storytold/wordcraft/releases?per_page=10", "asset_pattern": "\\.deb$", "allow_prerelease": true}, "source": "GitHub Releases"}},
            {"id": "gridcraft", "title": "GridCraft", "badge": "Early Alpha", "names": ["gridcraft"], "publisher": "storytold (MIT / Apache-2.0)", "about": "Native Rust open-source spreadsheet and data grid editor", "route": {"via": "deb", "url": "https://github.com/storytold/gridcraft/releases", "hosts": gh_hosts, "package": "gridcraft", "digest": {"kind": "github-release", "api": "https://api.github.com/repos/storytold/gridcraft/releases?per_page=10", "asset_pattern": "\\.deb$", "allow_prerelease": true}, "source": "GitHub Releases"}},
            {"id": "artcraft-launcher", "title": "ArtCraft Launcher", "badge": "Early Alpha", "names": ["artcraft"], "publisher": "storytold (MIT / Apache-2.0)", "about": "Optional 1-click launcher to install and update the Craft suite", "route": {"via": "deb", "url": "https://github.com/storytold/craft-launcher/releases", "hosts": gh_hosts, "package": "craft-launcher", "package_aliases": ["artcraft-launcher", "artcraft"], "digest": {"kind": "github-release", "api": "https://api.github.com/repos/storytold/craft-launcher/releases?per_page=10", "asset_pattern": "\\.deb$", "allow_prerelease": true}, "source": "GitHub Releases"}},
            {"id": "winboat", "title": "WinBoat", "names": ["winboat"], "publisher": "WinBoat", "about": "Run desktop PC apps in seamless OS-level windows via a local VM", "route": {"via": "deb", "url": "https://github.com/winboat-org/winboat/releases", "hosts": gh_hosts, "package": "winboat", "digest": {"kind": "github-release", "api": "https://api.github.com/repos/winboat-org/winboat/releases?per_page=10", "asset_pattern": "\\.deb$"}, "source": "GitHub Releases"}}
        ]
    })
}

fn fallback_gaming_json() -> Value {
    json!({"sections": []})
}

fn fallback_extras_json() -> Value {
    json!({
        "components": [
            {"id": "voice", "name": "Voice commands", "about": "Say what to open or do; dictation with the Scroll Lock key.", "steps": [{"kind": "module", "module": "nfua-voice"}]},
            {"id": "gamemode", "name": "Game Mode", "about": "One key pauses chosen programs and gives the game its own processor cores.", "steps": [{"kind": "module", "module": "nfua-gamemode"}]},
            {"id": "presets", "name": "Performance Presets", "about": "Switch Game Mode, the frame cap, V-Sync and power settings in one go.", "steps": [{"kind": "module", "module": "nfua-presets"}]},
            {"id": "studio", "name": "NFUA Studio", "about": "The personalization editor for icon and theme packs.", "steps": [{"kind": "module", "module": "nfua-studio"}]},
            {"id": "gamecapture", "name": "OBS Game Capture", "about": "Always-on Vulkan and X11/OpenGL game capture for OBS Studio (zero launch options needed).", "steps": [{"kind": "script", "module": "nfua-install", "package": "linux-gamecapture"}]}
        ],
        "bundles": [
            {"id": "streamer", "name": "Streamer mode", "about": "OBS Studio with zero-config Game Capture (linux-gamecapture) for screen recording and live streaming.", "parts": ["apt:obs-studio", "gamecapture"], "guide": ["Open OBS Studio and add a Game Capture source to a scene.", "Vulkan and OpenGL games are captured automatically without extra launch options.", "Check Settings > Output in OBS Studio to pick your hardware encoder (NVENC / VAAPI) and quality."]},
            {"id": "gamer", "name": "Gamer", "about": "Steam, the MangoHud performance overlay, the system Game Mode daemon, NFUA Game Mode and Performance Presets.", "parts": ["apt:steam-installer", "apt:mangohud", "apt:gamemode", "gamemode", "presets"], "guide": ["Start Steam once and sign in; it finishes its own set-up.", "Per game, launch options: mangohud gamemoderun %command%", "Press the Game Mode key before playing (NFUA Game Mode).", "Pick a performance preset from Performance Presets."]}
        ]
    })
}
