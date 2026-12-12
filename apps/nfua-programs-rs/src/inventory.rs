//! Blazing-fast installed software inventory & protection engine.
//!
//! Reads `/var/lib/dpkg/status` directly in pure Rust (`< 10 ms` on a full desktop),
//! with automatic `$NFUA_PROGRAMS_BIN/dpkg-query` fallback for sandbox fixtures.
//! Supports all 7 NFUA Programs kinds:
//! `deb`, `snap`, `flatpak`, `appimage`, `folder`, `shell`, `steam` — plus apt
//! update history (`Installed Updates`) and 4-source `Protection` marking.

use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const OS_NAME: &str = "NFUA OS";
pub const KINDS: &[&str] = &["deb", "snap", "flatpak", "appimage", "folder", "shell", "steam"];

const CORE_SHELL_PACKAGES: &[&str] = &[
    "nfua-accounts",
    "nfua-actioncenter",
    "nfua-alttab",
    "nfua-backgrounds",
    "nfua-boot-splash",
    "nfua-cad",
    "nfua-clipboard",
    "nfua-cursors",
    "nfua-desktop",
    "nfua-edge-grab",
    "nfua-explorer",
    "nfua-filedialog",
    "nfua-frames",
    "nfua-greeter",
    "nfua-hwsetup",
    "nfua-install",
    "nfua-keys",
    "nfua-lockscreen",
    "nfua-network",
    "nfua-os-desktop",
    "nfua-osd",
    "nfua-polkit-agent",
    "nfua-power",
    "nfua-programs",
    "nfua-release",
    "nfua-run",
    "nfua-scroll",
    "nfua-search",
    "nfua-security",
    "nfua-session",
    "nfua-settings",
    "nfua-shell",
    "nfua-startmenu",
    "nfua-taskbar",
    "nfua-taskmgr",
    "nfua-theme",
    "nfua-tray",
    "nfua-window-memory",
    "python3-nfua-common",
];

const LIB_SECTIONS: &[&str] = &[
    "libs",
    "libdevel",
    "oldlibs",
    "localization",
    "fonts",
    "kernel",
    "metapackages",
    "introspection",
    "doc",
    "debug",
    "python",
    "perl",
    "translations",
    "javascript",
    "golang",
    "rust",
    "ruby",
    "haskell",
    "ocaml",
    "lisp",
];

const INTERPRETERS: &[&str] = &[
    "python3",
    "python",
    "bash",
    "sh",
    "dash",
    "env",
    "perl",
    "wine",
    "exec",
    "nohup",
    "setsid",
    "systemd-run",
    "gtk-launch",
    "xdg-open",
];

/// Built-in explicit protection groups (1:1 with `nfua-programs/protected.toml`).
const BUILTIN_PROTECTED: &[(&str, &[&str])] = &[
    (
        "the kernel and its modules",
        &[
            "linux-image-*",
            "linux-modules-*",
            "linux-generic*",
            "linux-headers-*",
            "linux-firmware",
            "linux-base",
            "initramfs-tools*",
            "kmod",
            "dracut*",
            "amd64-microcode",
            "intel-microcode",
        ],
    ),
    (
        "systemd, the device manager and the system bus",
        &[
            "systemd",
            "systemd-*",
            "libsystemd*",
            "udev",
            "libudev1",
            "dbus",
            "dbus-*",
            "libpam-systemd",
            "init",
            "util-linux",
            "login",
            "passwd",
            "libc6",
            "libc-bin",
            "bash",
            "coreutils*",
        ],
    ),
    (
        "the X server (this desktop stays on X11)",
        &[
            "xserver-xorg*",
            "xorg",
            "xinit",
            "x11-xserver-utils",
            "x11-xkb-utils",
            "xkb-data",
            "xauth",
            "libx11-6",
            "libxcb1",
            "xserver-common",
        ],
    ),
    (
        "the login screen (LightDM and its greeter)",
        &["lightdm", "lightdm-gtk-greeter", "liblightdm-gobject-1-0"],
    ),
    ("the lock screen (xsecurelock)", &["xsecurelock"]),
    (
        "user accounts and sign-in settings (AccountsService)",
        &["accountsservice", "libaccountsservice*"],
    ),
    (
        "polkit authorization and password prompts",
        &[
            "polkitd",
            "polkitd-*",
            "pkexec",
            "policykit-1",
            "policykit-1-*",
            "polkit-1-auth-agent",
            "mate-polkit",
            "mate-polkit-*",
            "libpolkit-*",
        ],
    ),
    (
        "the Xfce core of this desktop",
        &[
            "xfwm4",
            "xfce4-session",
            "xfconf",
            "libxfconf-0-*",
            "xfce4-settings",
            "libxfce4util*",
            "libxfce4ui*",
            "xfdesktop4",
            "xfdesktop4-data",
            "xfce4-panel",
            "libxfce4panel*",
            "xfce4-docklike-plugin",
            "libgarcon-*",
            "exo-utils",
            "libexo-*",
            "xfce4-helpers",
            "xfce4-power-manager*",
            "libwnck-3-*",
        ],
    ),
    (
        "the GPU driver",
        &[
            "nvidia-*",
            "libnvidia-*",
            "xserver-xorg-video-nvidia-*",
            "linux-modules-nvidia-*",
            "linux-objects-nvidia-*",
            "linux-signatures-nvidia-*",
        ],
    ),
    (
        "the network (NetworkManager)",
        &[
            "network-manager",
            "network-manager-*",
            "libnm0",
            "wpasupplicant",
            "netplan.io",
            "ifupdown",
            "isc-dhcp-client",
            "ca-certificates",
            "openssh-client",
            "openssh-server",
        ],
    ),
    (
        "sound (PipeWire and WirePlumber)",
        &[
            "pipewire",
            "pipewire-*",
            "libpipewire-0.3-*",
            "wireplumber",
            "libwireplumber-*",
            "libspa-0.2-*",
        ],
    ),
    (
        "the boot loader (GRUB and shim)",
        &["grub-*", "grub2-*", "shim-signed", "shim", "efibootmgr", "mokutil", "os-prober"],
    ),
    (
        "disk encryption, LVM/RAID volumes and boot filesystems",
        &[
            "cryptsetup",
            "cryptsetup-initramfs",
            "dmsetup",
            "lvm2",
            "mdadm",
            "btrfs-progs",
            "zfs-initramfs",
        ],
    ),
    (
        "Python 3 and the toolkit bindings the shell apps run on",
        &[
            "python3",
            "python3-minimal",
            "python3.*",
            "libpython3*",
            "python3-pyqt6",
            "python3-pyqt6.*",
            "python3-gi",
            "python3-gi-cairo",
            "python3-cairo",
            "python3-xlib",
            "python3-dbus",
            "python3-psutil",
            "gir1.2-gtk-3.0",
            "gir1.2-glib-2.0",
            "gir1.2-wnck-3.0",
            "libgtk-3-0*",
            "libqt6core6*",
            "libqt6gui6*",
            "libqt6widgets6*",
            "qt6-qpa-plugins",
            "libglib2.0-0*",
        ],
    ),
    (
        "sudo and the package tools themselves",
        &[
            "sudo",
            "apt",
            "apt-utils",
            "libapt-pkg*",
            "dpkg",
            "libdpkg-perl",
            "debconf",
            "gpgv",
            "ubuntu-keyring",
        ],
    ),
    (
        "the keyring that holds the saved passwords and app secrets",
        &[
            "gnome-keyring",
            "gnome-keyring-pkcs11",
            "libpam-gnome-keyring",
            "libsecret-1-0",
            "libsecret-tools",
            "gcr",
            "gcr4",
        ],
    ),
    ("core desktop shell components of this OS", CORE_SHELL_PACKAGES),
];

// ---------------------------------------------------------------------------
// Sandbox & tool environment helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct EnvCtx {
    pub root: String,
    pub bin: String,
    pub home: String,
    pub shell_dir: String,
    pub xdg_config_home: String,
    pub xdg_data_home: String,
}

fn is_forbidden_sandbox_root(p: &Path) -> bool {
    const FORBIDDEN_ROOTS: &[&str] = &[
        "/", "/usr", "/var", "/etc", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/boot",
        "/opt", "/proc", "/sys", "/dev", "/run", "/snap", "/root",
    ];
    FORBIDDEN_ROOTS.iter().any(|&sys| p == Path::new(sys))
}

fn is_forbidden_sandbox_bin(p: &Path) -> bool {
    const SYSTEM_BINS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/snap"];
    SYSTEM_BINS.iter().any(|&sys| p.starts_with(Path::new(sys)))
}

fn canonical_existing_dir(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let canon = fs::canonicalize(raw).ok()?;
    canon.is_dir().then_some(canon)
}

impl EnvCtx {
    pub fn from_env() -> Self {
        let raw_root = env::var("NFUA_PROGRAMS_ROOT").unwrap_or_default();
        let raw_bin = env::var("NFUA_PROGRAMS_BIN").unwrap_or_default();
        let valid_root = canonical_existing_dir(&raw_root)
            .filter(|c| !is_forbidden_sandbox_root(c))
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_default();
        let valid_bin = if raw_bin.is_empty() {
            String::new()
        } else {
            canonical_existing_dir(&raw_bin)
                .filter(|c| !is_forbidden_sandbox_bin(c))
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let home = env::var("HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/tmp".to_string());
        let xdg_config_home = env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{home}/.config"));
        let xdg_data_home = env::var("XDG_DATA_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{home}/.local/share"));
        let shell_dir = env::var("NFUA_PROGRAMS_SHELL_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| fs::canonicalize(&s).unwrap_or_else(|_| PathBuf::from(s)))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{home}/.local/share/nfua/shell"));
        Self {
            root: valid_root,
            bin: valid_bin,
            home,
            shell_dir,
            xdg_config_home,
            xdg_data_home,
        }
    }

    pub fn is_sandbox(&self) -> bool {
        let Some(canon_root) = canonical_existing_dir(&self.root) else {
            return false;
        };
        if is_forbidden_sandbox_root(&canon_root) {
            return false;
        }
        if !self.bin.is_empty() {
            let Some(canon_bin) = canonical_existing_dir(&self.bin) else {
                return false;
            };
            if is_forbidden_sandbox_bin(&canon_bin) {
                return false;
            }
        }
        true
    }

    pub fn sys_path(&self, path: &str) -> String {
        if !self.is_sandbox() {
            path.to_string()
        } else {
            format!("{}{}", self.root.trim_end_matches('/'), path)
        }
    }

    pub fn unroot(&self, path: &str) -> String {
        if !self.root.is_empty() {
            let pref = format!("{}/", self.root);
            if let Some(rest) = path.strip_prefix(&pref) {
                return format!("/{rest}");
            }
        }
        path.to_string()
    }

    pub fn shell_label(&self, sub: &str) -> String {
        let p = if sub.is_empty() {
            self.shell_dir.clone()
        } else {
            format!("{}/{sub}", self.shell_dir)
        };
        let home_pref = format!("{}/", self.home);
        if let Some(rest) = p.strip_prefix(&home_pref) {
            format!("~/{rest}")
        } else {
            p
        }
    }

    pub fn tool(&self, name: &str) -> Option<String> {
        if self.is_sandbox() {
            if self.bin.is_empty() {
                return None;
            }
            let p = PathBuf::from(&self.bin).join(name);
            if is_exec(&p) {
                return Some(p.to_string_lossy().into_owned());
            }
            return None;
        }
        let real = match name {
            "apt-get" => "/usr/bin/apt-get".to_string(),
            "apt-cache" => "/usr/bin/apt-cache".to_string(),
            "dpkg-query" => "/usr/bin/dpkg-query".to_string(),
            "snap" => "/usr/bin/snap".to_string(),
            "flatpak" => "/usr/bin/flatpak".to_string(),
            "pkexec" => "/usr/bin/pkexec".to_string(),
            "gio" => "/usr/bin/gio".to_string(),
            "steam" => "/usr/games/steam".to_string(),
            "git" => "/usr/bin/git".to_string(),
            "xdg-open" => "/usr/bin/xdg-open".to_string(),
            _ => return None,
        };
        if is_exec(Path::new(&real)) {
            Some(real)
        } else {
            None
        }
    }

    pub fn run_readonly(&self, name: &str, args: &[&str]) -> (i32, String, String) {
        let Some(exe) = self.tool(name) else {
            return (127, String::new(), format!("{name} is not installed"));
        };
        let mut cmd = Command::new(&exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("LC_ALL", "C.UTF-8")
            .env("LANG", "C.UTF-8")
            .env("HOME", &self.home)
            .env("NO_COLOR", "1")
            .env("DEBIAN_FRONTEND", "noninteractive");
        for k in [
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "NFUA_PROGRAMS_ROOT",
            "NFUA_PROGRAMS_BIN",
            "USER",
            "LOGNAME",
        ] {
            if let Ok(v) = env::var(k) {
                if !v.is_empty() {
                    cmd.env(k, v);
                }
            }
        }
        if self.is_sandbox() {
            for k in ["FAKE_STEP_DELAY", "FAKE_HOLD", "REAL_HOME"] {
                if let Ok(v) = env::var(k) {
                    if !v.is_empty() {
                        cmd.env(k, v);
                    }
                }
            }
        }
        match cmd.output() {
            Ok(o) => (
                o.status.code().unwrap_or(1),
                String::from_utf8_lossy(&o.stdout).into_owned(),
                String::from_utf8_lossy(&o.stderr).into_owned(),
            ),
            Err(e) => (126, String::new(), format!("{name}: {e}")),
        }
    }
}

fn is_exec(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Pkg {
    pub name: String,
    pub version: String,
    pub size: u64,
    pub priority: String,
    pub essential: bool,
    pub section: String,
    pub maintainer: String,
    pub homepage: String,
    pub summary: String,
    pub arch: String,
    pub hold: bool,
}

#[derive(Debug, Clone)]
pub struct Launcher {
    pub id: String,
    pub path: String,
    pub name: String,
    pub icon: String,
    pub exec: String,
    pub comment: String,
    pub version: String,
    pub visible: bool,
    pub app: bool,
    pub user: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Program {
    pub key: String,
    pub kind: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub installed: Option<i64>,
    pub size: Option<u64>,
    pub icon: String,
    pub system: bool,
    pub tool: bool,
    pub packages: Vec<String>,
    pub homepage: String,
    pub summary: String,
    pub launchers: Vec<String>,
    pub path: String,
    #[serde(skip)]
    pub files: Vec<(String, String)>,
    #[serde(skip)]
    pub kept: Vec<(String, String)>,
    pub protected: Vec<String>,
    #[serde(skip)]
    pub also: Option<Vec<(String, String, u64)>>,
    #[serde(skip)]
    pub sim_refused: Vec<String>,
    #[serde(skip)]
    pub cpu_gap: Option<String>,
    #[serde(skip)]
    pub extra: HashMap<String, String>,
}

impl Program {
    pub fn new(key: impl Into<String>, kind: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            kind: kind.into(),
            name: name.into(),
            publisher: String::new(),
            version: String::new(),
            installed: None,
            size: None,
            icon: String::new(),
            system: false,
            tool: false,
            packages: Vec::new(),
            homepage: String::new(),
            summary: String::new(),
            launchers: Vec::new(),
            path: String::new(),
            files: Vec::new(),
            kept: Vec::new(),
            protected: Vec::new(),
            also: None,
            sim_refused: Vec::new(),
            cpu_gap: None,
            extra: HashMap::new(),
        }
    }

    pub fn shown_size(&self) -> Option<u64> {
        let base = self.size?;
        let extra: u64 = self
            .also
            .as_ref()
            .map(|a| a.iter().map(|(_, _, s)| *s).sum())
            .unwrap_or(0);
        Some(base.saturating_add(extra))
    }

    pub fn reasons(&self) -> Vec<String> {
        if !self.protected.is_empty() {
            self.protected.clone()
        } else {
            self.sim_refused.clone()
        }
    }

    pub fn kind_label(&self) -> String {
        if self.tool {
            return "Tool you installed".to_string();
        }
        if self.system && self.kind == "deb" {
            return "System component".to_string();
        }
        match self.kind.as_str() {
            "deb" => "Package".to_string(),
            "snap" => "Snap".to_string(),
            "flatpak" => "Flatpak".to_string(),
            "appimage" => "AppImage".to_string(),
            "folder" => "Program folder".to_string(),
            "shell" => format!("Part of {OS_NAME}"),
            "steam" => "Steam game".to_string(),
            other => other.to_string(),
        }
    }

    pub fn source_short(&self) -> &'static str {
        match self.kind.as_str() {
            "deb" => "APT",
            "flatpak" => "Flatpak",
            "snap" => "Snap",
            "appimage" => "AppImage",
            "folder" => "Folder",
            "steam" => "Steam",
            "shell" => "NFUA OS",
            _ => "Other",
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateRow {
    pub name: String,
    pub version: String,
    pub previous: String,
    pub when: Option<i64>,
    pub installed_by: String,
}

#[derive(Debug, Clone)]
pub struct AptEntry {
    pub start: Option<i64>,
    pub command: String,
    pub user: String,
    pub install: Vec<(String, Vec<String>)>,
    pub upgrade: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Clone)]
pub struct Inventory {
    pub programs: Vec<Program>,
    pub by_key: HashMap<String, usize>,
    pub pkgs: HashMap<String, Pkg>,
    pub manual: HashSet<String>,
    pub held: HashSet<String>,
    pub history: Vec<AptEntry>,
    pub updates: Vec<UpdateRow>,
    pub publishers_for_system: bool,
}

impl Inventory {
    pub fn new() -> Self {
        Self {
            programs: Vec::new(),
            by_key: HashMap::new(),
            pkgs: HashMap::new(),
            manual: HashSet::new(),
            held: HashSet::new(),
            history: Vec::new(),
            updates: Vec::new(),
            publishers_for_system: false,
        }
    }

    pub fn add(&mut self, p: Program) {
        if self.by_key.contains_key(&p.key) {
            return;
        }
        let idx = self.programs.len();
        self.by_key.insert(p.key.clone(), idx);
        self.programs.push(p);
    }

    pub fn get(&self, key: &str) -> Option<&Program> {
        self.by_key.get(key).and_then(|&i| self.programs.get(i))
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Program> {
        self.by_key.get(key).copied().and_then(|i| self.programs.get_mut(i))
    }

    pub fn counts(&self) -> Map<String, Value> {
        let mut by_kind: Map<String, Value> = Map::new();
        let mut kind_counts: HashMap<&str, u64> = KINDS.iter().map(|&k| (k, 0)).collect();
        let mut system = 0u64;
        let mut tools = 0u64;
        let mut protected = 0u64;
        for p in &self.programs {
            if p.system {
                system += 1;
            } else if p.tool {
                tools += 1;
            } else {
                *kind_counts.entry(p.kind.as_str()).or_insert(0) += 1;
                if !p.protected.is_empty() {
                    protected += 1;
                }
            }
        }
        let total: u64 = kind_counts.values().sum();
        for &k in KINDS {
            by_kind.insert(k.to_string(), json!(kind_counts.get(k).copied().unwrap_or(0)));
        }
        let mut out = Map::new();
        out.insert("programs".into(), json!(total));
        out.insert("by_kind".into(), Value::Object(by_kind));
        out.insert("tools".into(), json!(tools));
        out.insert("system_components".into(), json!(system));
        out.insert("protected".into(), json!(protected));
        out
    }

    pub fn find(&self, text: &str) -> Option<&Program> {
        let t = text.trim().to_lowercase();
        if t.is_empty() {
            return None;
        }
        let mut ordered: Vec<&Program> = self.programs.iter().collect();
        ordered.sort_by_key(|p| (p.system, p.tool));

        for p in &ordered {
            if p.key.to_lowercase() == t {
                return Some(*p);
            }
        }
        for p in &ordered {
            if p.name.to_lowercase() == t {
                return Some(*p);
            }
        }
        for p in &ordered {
            if p.packages.iter().any(|x| x.to_lowercase() == t) {
                return Some(*p);
            }
        }
        for p in &ordered {
            if !p.path.is_empty() {
                if let Some(bn) = Path::new(&p.path).file_name().and_then(|s| s.to_str()) {
                    if bn.to_lowercase() == t {
                        return Some(*p);
                    }
                }
            }
        }
        for p in &ordered {
            if p.name.to_lowercase().contains(&t) {
                return Some(*p);
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Direct `/var/lib/dpkg/status` parser (< 5 ms!) + sandbox dpkg-query fallback
// ---------------------------------------------------------------------------

pub fn parse_dpkg_status_text(text: &str) -> HashMap<String, Pkg> {
    let mut pkgs = HashMap::with_capacity(2048);
    let mut cur_name = String::new();
    let mut cur_status = String::new();
    let mut cur_version = String::new();
    let mut cur_size_kb = 0u64;
    let mut cur_priority = String::new();
    let mut cur_essential = false;
    let mut cur_section = String::new();
    let mut cur_maintainer = String::new();
    let mut cur_homepage = String::new();
    let mut cur_summary = String::new();
    let mut cur_arch = String::new();
    let mut cur_multi_arch = String::new();

    let flush = |pkgs: &mut HashMap<String, Pkg>,
                 name: &mut String,
                 status: &mut String,
                 version: &mut String,
                 size_kb: &mut u64,
                 priority: &mut String,
                 essential: &mut bool,
                 section: &mut String,
                 maintainer: &mut String,
                 homepage: &mut String,
                 summary: &mut String,
                 arch: &mut String,
                 multi_arch: &mut String| {
        if !name.is_empty() {
            // Status: "<selection> <flag> <state>" e.g. "install ok installed" or "hold ok installed"
            let mut parts = status.split_whitespace();
            let sel = parts.next().unwrap_or("");
            let _flag = parts.next().unwrap_or("");
            let state = parts.next().unwrap_or("");
            let is_installed = !state.is_empty()
                && state != "not-installed"
                && state != "config-files";
            if is_installed {
                let sec = section.rsplit('/').next().unwrap_or("").to_string();
                let key = if multi_arch == "same" && !arch.is_empty() && arch != "all" && arch != "amd64" {
                    format!("{name}:{arch}")
                } else {
                    name.clone()
                };
                pkgs.insert(
                    key.clone(),
                    Pkg {
                        name: key,
                        version: std::mem::take(version),
                        size: (*size_kb).saturating_mul(1024),
                        priority: std::mem::take(priority),
                        essential: *essential,
                        section: sec,
                        maintainer: std::mem::take(maintainer),
                        homepage: std::mem::take(homepage),
                        summary: std::mem::take(summary),
                        arch: std::mem::take(arch),
                        hold: sel == "hold",
                    },
                );
            }
        }
        name.clear();
        status.clear();
        version.clear();
        *size_kb = 0;
        priority.clear();
        *essential = false;
        section.clear();
        maintainer.clear();
        homepage.clear();
        summary.clear();
        arch.clear();
        multi_arch.clear();
    };

    for line in text.lines() {
        if line.is_empty() {
            flush(
                &mut pkgs,
                &mut cur_name,
                &mut cur_status,
                &mut cur_version,
                &mut cur_size_kb,
                &mut cur_priority,
                &mut cur_essential,
                &mut cur_section,
                &mut cur_maintainer,
                &mut cur_homepage,
                &mut cur_summary,
                &mut cur_arch,
                &mut cur_multi_arch,
            );
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k {
                "Package" => cur_name = v.to_string(),
                "Status" => cur_status = v.to_string(),
                "Version" => cur_version = v.to_string(),
                "Installed-Size" => cur_size_kb = v.parse::<u64>().unwrap_or(0),
                "Priority" => cur_priority = v.to_string(),
                "Essential" => cur_essential = v.eq_ignore_ascii_case("yes"),
                "Section" => cur_section = v.to_string(),
                "Maintainer" => cur_maintainer = v.to_string(),
                "Homepage" => cur_homepage = v.to_string(),
                "Description" => cur_summary = v.to_string(),
                "Architecture" => cur_arch = v.to_string(),
                "Multi-Arch" => cur_multi_arch = v.to_string(),
                _ => {}
            }
        }
    }
    flush(
        &mut pkgs,
        &mut cur_name,
        &mut cur_status,
        &mut cur_version,
        &mut cur_size_kb,
        &mut cur_priority,
        &mut cur_essential,
        &mut cur_section,
        &mut cur_maintainer,
        &mut cur_homepage,
        &mut cur_summary,
        &mut cur_arch,
        &mut cur_multi_arch,
    );
    pkgs
}

fn dpkg_packages(ctx: &EnvCtx) -> HashMap<String, Pkg> {
    let status_path = ctx.sys_path("/var/lib/dpkg/status");
    if let Ok(text) = fs::read_to_string(&status_path) {
        return parse_dpkg_status_text(&text);
    }
    // Fallback for sandbox fixtures (e.g. nfua-programs/tests/fixture.py using fakebin dpkg-query)
    const FMT: &str = "${binary:Package}\t${Version}\t${Installed-Size}\t${Priority}\t${Essential}\t${Section}\t${db:Status-Abbrev}\t${Maintainer}\t${Homepage}\t${binary:Summary}\t${source:Package}\t${Architecture}\n";
    let (rc, out, _err) = ctx.run_readonly("dpkg-query", &["-W", &format!("-f={FMT}")]);
    let mut pkgs = HashMap::new();
    if rc != 0 && out.is_empty() {
        return pkgs;
    }
    for line in out.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 10 {
            continue;
        }
        let abbrev = f[6];
        let second = abbrev.as_bytes().get(1).copied().unwrap_or(0);
        if second == b'n' || second == b'c' || second == 0 {
            continue;
        }
        let sec = f[5].rsplit('/').next().unwrap_or("").to_string();
        pkgs.insert(
            f[0].to_string(),
            Pkg {
                name: f[0].to_string(),
                version: f[1].to_string(),
                size: f[2].parse::<u64>().unwrap_or(0).saturating_mul(1024),
                priority: f[3].to_string(),
                essential: f[4] == "yes",
                section: sec,
                maintainer: f[7].to_string(),
                homepage: f[8].to_string(),
                summary: f[9].to_string(),
                arch: f.get(11).copied().unwrap_or("").to_string(),
                hold: abbrev.starts_with('h'),
            },
        );
    }
    pkgs
}

fn auto_installed(ctx: &EnvCtx) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(text) = fs::read_to_string(ctx.sys_path("/var/lib/apt/extended_states")) else {
        return out;
    };
    let mut name = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Package:") {
            name = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("Auto-Installed:") {
            if !name.is_empty() && rest.trim() == "1" {
                out.insert(name.clone());
            }
        }
    }
    out
}

fn is_non_app_list_pkg(pkg: &str) -> bool {
    let bare = pkg.split(':').next().unwrap_or(pkg);
    const SKIP_PREFIXES: &[&str] = &[
        "linux-headers-",
        "linux-modules-",
        "fonts-",
        "gir1.2-",
        "language-pack-",
        "node-",
        "perl-",
        "qml-",
        "qml6-",
        "printer-driver-",
    ];
    const SKIP_SUFFIXES: &[&str] = &["-dev", "-doc", "-dbg", "-icon-theme", "-l10n"];
    SKIP_PREFIXES.iter().any(|p| bare.starts_with(p))
        || SKIP_SUFFIXES.iter().any(|s| bare.ends_with(s))
}

/// Single-pass index of `/var/lib/dpkg/info/*.list` avoiding O(N^2) `read_dir` calls.
pub struct DpkgInfoIndex {
    pub all_lists: Vec<(String, PathBuf)>,
}

impl DpkgInfoIndex {
    pub fn build(ctx: &EnvCtx) -> Self {
        let mut all_lists = Vec::with_capacity(3000);
        let info_dir = ctx.sys_path("/var/lib/dpkg/info");
        if let Ok(rd) = fs::read_dir(&info_dir) {
            for ent in rd.flatten() {
                let fname = ent.file_name();
                let Some(s) = fname.to_str() else { continue };
                let Some(pkg) = s.strip_suffix(".list") else {
                    continue;
                };
                all_lists.push((pkg.to_string(), ent.path()));
            }
        }
        Self {
            all_lists,
        }
    }

    /// Parallel single-pass pure-Rust lookup mapping exact file paths AND directory prefixes
    /// (e.g. `/opt/example` matches `/opt/example/browser/browser`) to owning dpkg packages.
    pub fn owners_of(
        &self,
        exact_paths: &[String],
        dir_prefixes: &[String],
        skip_non_app: bool,
    ) -> HashMap<String, Vec<String>> {
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        if (exact_paths.is_empty() && dir_prefixes.is_empty()) || self.all_lists.is_empty() {
            return out;
        }
        let want_exact: HashSet<&[u8]> = exact_paths.iter().map(|s| s.as_bytes()).collect();
        let dir_needles: Vec<(&str, Vec<u8>)> = dir_prefixes
            .iter()
            .map(|d| (d.as_str(), format!("{d}/").into_bytes()))
            .collect();

        let has_other_exact = exact_paths.iter().any(|p| {
            !p.ends_with(".desktop")
                && !p.starts_with("/usr/bin/")
                && !p.starts_with("/opt/")
                && !p.starts_with("/usr/sbin/")
                && !p.starts_with("/usr/games/")
                && !p.starts_with("/usr/local/")
                && !p.starts_with("/bin/")
        });
        let has_dirs = !dir_needles.is_empty();

        let scan_chunk = |chunk: &[(String, PathBuf)]| -> Vec<(String, String)> {
            let mut hits = Vec::new();
            for (pkg, path) in chunk {
                if skip_non_app && is_non_app_list_pkg(pkg) {
                    continue;
                }
                let Ok(raw) = fs::read(path) else { continue };
                for line in raw.split(|&b| b == b'\n') {
                    if line.len() < 5 || line[0] != b'/' {
                        continue;
                    }
                    let interesting_exact = has_other_exact
                        || line.ends_with(b".desktop")
                        || line.starts_with(b"/usr/bin/")
                        || line.starts_with(b"/opt/")
                        || line.starts_with(b"/usr/sbin/")
                        || line.starts_with(b"/usr/games/")
                        || line.starts_with(b"/usr/local/")
                        || line.starts_with(b"/bin/");
                    if interesting_exact && want_exact.contains(line) {
                        if let Ok(s) = std::str::from_utf8(line) {
                            hits.push((s.to_string(), pkg.clone()));
                        }
                    }
                    if has_dirs && line.starts_with(b"/opt/") {
                        for (orig, pref) in &dir_needles {
                            if line == orig.as_bytes() || line.starts_with(pref) {
                                hits.push(((*orig).to_string(), pkg.clone()));
                            }
                        }
                    }
                }
            }
            hits
        };

        let n_threads = if self.all_lists.len() < 128 {
            1
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 8))
                .unwrap_or(4)
        };

        let all_hits: Vec<(String, String)> = if n_threads <= 1 {
            scan_chunk(&self.all_lists)
        } else {
            let chunk_sz = self.all_lists.len().div_ceil(n_threads);
            std::thread::scope(|s| {
                let handles: Vec<_> = self
                    .all_lists
                    .chunks(chunk_sz)
                    .map(|ch| s.spawn(|| scan_chunk(ch)))
                    .collect();
                let mut merged = Vec::new();
                for h in handles {
                    if let Ok(v) = h.join() {
                        merged.extend(v);
                    }
                }
                merged
            })
        };

        for (path, pkg) in all_hits {
            let entry = out.entry(path).or_default();
            if !entry.iter().any(|x| x == &pkg) {
                entry.push(pkg);
            }
        }
        out
    }
}

/// Compute total bytes of files listed in a package's `.list` (used when Installed-Size is 0).
pub fn deb_files_size(ctx: &EnvCtx, name: &str) -> u64 {
    let base = ctx.sys_path("/var/lib/dpkg/info");
    let bare = name.split(':').next().unwrap_or(name);
    for cand in [name, bare] {
        let lp = format!("{base}/{cand}.list");
        if let Ok(txt) = fs::read_to_string(&lp) {
            let mut total = 0u64;
            for line in txt.lines() {
                if line.is_empty() {
                    continue;
                }
                let fp = ctx.sys_path(line);
                if let Ok(md) = fs::symlink_metadata(&fp) {
                    if !md.is_dir() || md.file_type().is_symlink() {
                        total = total.saturating_add(md.len());
                    }
                }
            }
            return total;
        }
    }
    0
}

pub fn maintainer_name(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut in_angle = false;
    for ch in text.chars() {
        match ch {
            '<' => in_angle = true,
            '>' => in_angle = false,
            _ if !in_angle => cleaned.push(ch),
            _ => {}
        }
    }
    let name = cleaned.trim();
    let low = name.to_lowercase();
    if low.contains("ubuntu") || low.contains("kubuntu") || low.contains("xubuntu") {
        "Ubuntu".to_string()
    } else {
        name.to_string()
    }
}

pub fn origin_text(o: &str) -> String {
    if let Some(rest) = o.strip_prefix("LP-PPA-") {
        format!("PPA {rest}")
    } else {
        o.to_string()
    }
}

/// Read APT repository origins for packages via `apt-cache policy` (called in background enrich worker).
pub fn fetch_publishers(ctx: &EnvCtx, names: &[String]) -> HashMap<String, String> {
    let mut found = HashMap::new();
    if names.is_empty() {
        return found;
    }
    let (rc, out, _) = ctx.run_readonly("apt-cache", &["policy"]);
    if rc != 0 && out.is_empty() {
        return found;
    }
    let mut origins: HashMap<(String, String), String> = HashMap::new();
    let mut site: Option<(String, String)> = None;
    for line in out.lines() {
        let trim = line.trim();
        let parts: Vec<&str> = trim.split_whitespace().collect();
        if parts.len() >= 5 && parts[0].parse::<i32>().is_ok() && parts[4] == "Packages" {
            site = Some((parts[1].to_string(), parts[2].to_string()));
            continue;
        }
        if let Some(rest) = trim.strip_prefix("release ") {
            if let Some(st) = site.take() {
                for kv in rest.split(',') {
                    if let Some((k, v)) = kv.split_once('=') {
                        if k == "o" && !v.is_empty() {
                            origins.insert(st, v.to_string());
                            break;
                        }
                    }
                }
            }
        }
    }
    let mut uniq: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    uniq.sort_unstable();
    uniq.dedup();
    for chunk in uniq.chunks(400) {
        let mut args = Vec::with_capacity(chunk.len() + 1);
        args.push("policy");
        args.extend_from_slice(chunk);
        let (_, pout, _) = ctx.run_readonly("apt-cache", &args);
        let mut cur: Option<String> = None;
        let mut in_installed = false;
        for line in pout.lines() {
            if !line.is_empty() && !line.starts_with(' ') {
                cur = Some(line.trim_end_matches(':').to_string());
                in_installed = false;
            } else if line.starts_with(" ***") {
                in_installed = true;
            } else if line.starts_with("     ") && !line.starts_with("      ") {
                in_installed = false;
            } else if in_installed {
                if let Some(ref c) = cur {
                    if !found.contains_key(c) {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 5
                            && parts[0].parse::<i32>().is_ok()
                            && parts[4] == "Packages"
                        {
                            if let Some(o) = origins.get(&(parts[1].to_string(), parts[2].to_string())) {
                                found.insert(c.clone(), o.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------
// APT history log parser (pure Rust)
// ---------------------------------------------------------------------------

fn parse_apt_items(text: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b' ' && bytes[i] != b',' && bytes[i] != b'(' {
            i += 1;
        }
        let name = text[start..i].trim();
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'(' {
            let pstart = i + 1;
            let mut depth = 1;
            i += 1;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'(' {
                    depth += 1;
                } else if bytes[i] == b')' {
                    depth -= 1;
                }
                i += 1;
            }
            // A truncated line ("foo (" or "foo (1.0, 2.0") has no closing ')': take the rest
            // (slicing to `i - 1` there would start past the end and panic).
            let end = if depth == 0 { i - 1 } else { i };
            let inner = &text[pstart..end];
            if !name.is_empty() {
                let fields: Vec<String> = inner.split(',').map(|s| s.trim().to_string()).collect();
                out.push((name.to_string(), fields));
            }
        } else {
            i += 1;
        }
    }
    out
}

fn parse_apt_stamp(s: &str) -> Option<i64> {
    // "YYYY-MM-DD  HH:MM:SS"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let d: Vec<i32> = parts[0].split('-').filter_map(|x| x.parse().ok()).collect();
    let t: Vec<i32> = parts[1].split(':').filter_map(|x| x.parse().ok()).collect();
    if d.len() != 3 || t.len() != 3 {
        return None;
    }
    days_from_civil(d[0], d[1] as u32, d[2] as u32)
        .map(|days| days * 86_400 + i64::from(t[0]) * 3600 + i64::from(t[1]) * 60 + i64::from(t[2]))
}

fn days_from_civil(y: i32, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = i64::from(y) - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { i64::from(m) - 3 } else { i64::from(m) + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn parse_apt_history(ctx: &EnvCtx) -> Vec<AptEntry> {
    let dir = ctx.sys_path("/var/log/apt");
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<(i32, PathBuf)> = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(s) = name.to_str() else { continue };
        if !s.starts_with("history.log") {
            continue;
        }
        // Only plain text logs on fast path (no gzip fork)
        if s.ends_with(".gz") {
            continue;
        }
        let ord = if s == "history.log" {
            1
        } else {
            s.strip_prefix("history.log.")
                .and_then(|n| n.parse::<i32>().ok())
                .map(|n| -n)
                .unwrap_or(0)
        };
        files.push((ord, ent.path()));
    }
    files.sort_by_key(|(o, _)| *o);

    let mut entries = Vec::new();
    for (_, p) in files {
        let Ok(text) = fs::read_to_string(&p) else {
            continue;
        };
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Start-Date:") {
                entries.push(AptEntry {
                    start: parse_apt_stamp(rest.trim()),
                    command: String::new(),
                    user: String::new(),
                    install: Vec::new(),
                    upgrade: Vec::new(),
                });
            } else if let Some(cur) = entries.last_mut() {
                if let Some(rest) = line.strip_prefix("Commandline:") {
                    cur.command = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("Requested-By:") {
                    cur.user = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("Install:") {
                    cur.install.extend(parse_apt_items(rest));
                } else if let Some(rest) = line.strip_prefix("Upgrade:") {
                    cur.upgrade.extend(parse_apt_items(rest));
                }
            }
        }
    }
    entries
}

fn on_purpose_packages(entries: &[AptEntry]) -> Option<HashSet<String>> {
    if entries.is_empty() {
        return None;
    }
    let mut names = HashSet::new();
    for e in entries {
        let chosen: Vec<&str> = e
            .install
            .iter()
            .filter(|(_, f)| !f.iter().any(|x| x == "automatic"))
            .map(|(n, _)| n.as_str())
            .collect();
        if chosen.is_empty() || chosen.len() > 60 {
            continue;
        }
        if e.command.contains("unattended-upgrade") || e.command.contains("--only-upgrade") {
            continue;
        }
        if e.user.is_empty() && !e.command.contains("packagekit") {
            continue;
        }
        for n in chosen {
            names.insert(n.split(':').next().unwrap_or(n).to_string());
        }
    }
    Some(names)
}

fn build_updates(entries: &[AptEntry]) -> Vec<UpdateRow> {
    let mut rows = Vec::new();
    for e in entries {
        let who = if e.command.contains("unattended-upgrade") {
            "Automatic updates".to_string()
        } else {
            e.command.clone()
        };
        for (name, f) in &e.upgrade {
            if f.len() >= 2 {
                rows.push(UpdateRow {
                    name: name.split(':').next().unwrap_or(name).to_string(),
                    previous: f[0].clone(),
                    version: f[1].clone(),
                    when: e.start,
                    installed_by: who.clone(),
                });
            }
        }
    }
    rows.sort_by(|a, b| b.when.cmp(&a.when).then_with(|| a.name.cmp(&b.name)));
    rows
}

/// Old kernels the system removed (App Installer's helper keeps one JSON row per removal in
/// `/var/lib/nfua-install/kernels/pruned.jsonl`): shown as "Removed old kernels (…)" in
/// `locale`. Read-only.
pub fn pruned_kernel_rows(text: &str, locale: &str) -> Vec<UpdateRow> {
    let title = crate::strings::tr_locale(locale, "Removed old kernels");
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| {
            let images: Vec<String> = v["removed"]
                .as_array()?
                .iter()
                .filter_map(|p| p.as_str()?.strip_prefix("linux-image-").map(str::to_string))
                .collect();
            if images.is_empty() {
                return None;
            }
            let mb = v["bytes"].as_u64().unwrap_or(0) / 1_000_000;
            Some(UpdateRow {
                name: format!("{title} ({})", images.join(", ")),
                version: format!("{mb} MB"),
                previous: String::new(),
                when: v["time"].as_f64().map(|t| t as i64),
                installed_by: "NFUA OS".into(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Desktop launchers & hand-installed program resolution
// ---------------------------------------------------------------------------

fn read_launcher(path: &Path, user: bool) -> Option<Launcher> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut entry_type = "Application".to_string();
    let mut name = String::new();
    let mut icon = String::new();
    let mut exec = String::new();
    let mut comment = String::new();
    let mut version = String::new();
    let mut no_display = false;
    let mut hidden = false;
    let mut only_show: Vec<String> = Vec::new();
    let mut not_show: Vec<String> = Vec::new();
    let mut categories: Vec<String> = Vec::new();

    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') && l.ends_with(']') {
            in_entry = l == "[Desktop Entry]";
            continue;
        }
        if !in_entry || l.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            match k {
                "Type" => entry_type = v.to_string(),
                "Name" => name = v.to_string(),
                "Icon" => icon = v.to_string(),
                "Exec" => exec = v.to_string(),
                "Comment" => comment = v.to_string(),
                "X-AppImage-Version" => version = v.to_string(),
                "NoDisplay" => no_display = v.eq_ignore_ascii_case("true"),
                "Hidden" => hidden = v.eq_ignore_ascii_case("true"),
                "OnlyShowIn" => {
                    only_show = v.split(';').filter(|s| !s.is_empty()).map(String::from).collect()
                }
                "NotShowIn" => {
                    not_show = v.split(';').filter(|s| !s.is_empty()).map(String::from).collect()
                }
                "Categories" => {
                    categories = v.split(';').filter(|s| !s.is_empty()).map(String::from).collect()
                }
                _ => {}
            }
        }
    }

    let visible = entry_type == "Application"
        && !name.is_empty()
        && !exec.is_empty()
        && !no_display
        && !hidden
        && (only_show.is_empty() || only_show.iter().any(|w| w == "XFCE"))
        && !not_show.iter().any(|w| w == "XFCE");
    let app = visible
        && only_show.is_empty()
        && !categories.iter().any(|c| c == "X-XFCE-SettingsDialog");

    Some(Launcher {
        id: path.file_name()?.to_string_lossy().into_owned(),
        path: path.to_string_lossy().into_owned(),
        name,
        icon,
        exec,
        comment,
        version,
        visible,
        app,
        user,
    })
}

fn scan_launchers(ctx: &EnvCtx) -> (Vec<Launcher>, HashMap<String, Vec<Launcher>>) {
    let dirs = [
        (format!("{}/applications", ctx.xdg_data_home), true),
        (format!("{}/flatpak/exports/share/applications", ctx.xdg_data_home), true),
        (ctx.sys_path("/usr/local/share/applications"), false),
        (ctx.sys_path("/usr/share/applications"), false),
        (ctx.sys_path("/var/lib/snapd/desktop/applications"), false),
        (ctx.sys_path("/var/lib/flatpak/exports/share/applications"), false),
    ];
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let mut every: HashMap<String, Vec<Launcher>> = HashMap::new();
    for (dir, user) in dirs {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("desktop"))
            .collect();
        names.sort();
        for p in names {
            let Some(l) = read_launcher(&p, user) else {
                continue;
            };
            let id = l.id.clone();
            every.entry(id.clone()).or_default().push(l.clone());
            if seen.insert(id) {
                out.push(l);
            }
        }
    }
    (out, every)
}

pub fn exec_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in line.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        match ch {
            '\\' if quote != Some('\'') => escape = true,
            '"' | '\'' if quote.is_none() => quote = Some(ch),
            c if Some(c) == quote => quote = None,
            c if c.is_whitespace() && quote.is_none() => {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words.retain(|w| !(w.len() == 2 && w.starts_with('%') && w.as_bytes()[1].is_ascii_alphabetic()));
    while let Some(first) = words.first() {
        let base = first.rsplit('/').next().unwrap_or(first);
        let is_env_assign = first
            .split_once('=')
            .map(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(false);
        if base == "env" || is_env_assign {
            words.remove(0);
        } else {
            break;
        }
    }
    words
}

fn expand_home(ctx: &EnvCtx, path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        format!("{}/{rest}", ctx.home)
    } else {
        path.to_string()
    }
}

fn which_exe(ctx: &EnvCtx, name: &str) -> Option<String> {
    if name.contains('/') {
        let p = expand_home(ctx, name);
        return Path::new(&p).exists().then_some(p);
    }
    let dirs = [
        format!("{}/.local/bin", ctx.home),
        ctx.sys_path("/usr/local/bin"),
        ctx.sys_path("/usr/bin"),
        ctx.sys_path("/usr/games"),
        ctx.sys_path("/usr/sbin"),
        ctx.sys_path("/bin"),
    ];
    for d in dirs {
        let p = PathBuf::from(d).join(name);
        if is_exec(&p) {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    None
}

fn is_appimage(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    if path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase().ends_with(".appimage"))
        .unwrap_or(false)
    {
        return true;
    }
    if let Ok(mut f) = fs::File::open(path) {
        use std::io::Read;
        let mut head = [0u8; 11];
        if f.read(&mut head).unwrap_or(0) >= 10 {
            return &head[0..4] == b"\x7fELF" && &head[8..10] == b"AI";
        }
    }
    false
}

fn script_targets(ctx: &EnvCtx, path: &Path) -> (Vec<String>, Vec<String>) {
    let Ok(md) = fs::metadata(path) else {
        return (Vec::new(), Vec::new());
    };
    if !md.is_file() || md.len() > 65_536 {
        return (Vec::new(), Vec::new());
    }
    let Ok(raw) = fs::read(path) else {
        return (Vec::new(), Vec::new());
    };
    if raw.iter().take(4096).any(|&b| b == 0) {
        return (Vec::new(), Vec::new());
    }
    let text = String::from_utf8_lossy(&raw)
        .replace("$HOME", &ctx.home)
        .replace("${HOME}", &ctx.home)
        .replace("~/", &format!("{}/", ctx.home));
    let mut paths = Vec::new();
    let mut execs = Vec::new();
    for line in text.lines() {
        for tok in line.split(|c: char| c.is_whitespace() || "\"'`;|&()<>".contains(c)) {
            let t = tok.trim_end_matches(['.', ',', ':']);
            if t.starts_with('/') && t.matches('/').count() >= 2 && !paths.iter().any(|x| x == t) {
                paths.push(t.to_string());
            }
        }
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("exec ") {
            let words: Vec<String> = exec_words(&rest.replace(['"', '\''], " "))
                .into_iter()
                .filter(|w| !w.starts_with('-'))
                .collect();
            if let Some(first) = words.first() {
                if !first.contains('$') {
                    execs.push(first.clone());
                }
            }
        }
    }
    (paths, execs)
}

struct Places {
    shell_dir: String,
    home: String,
    containers: Vec<String>,
    loose: Vec<String>,
    never: Vec<String>,
}

fn canon_str(p: String) -> String {
    fs::canonicalize(&p)
        .unwrap_or_else(|_| PathBuf::from(&p))
        .to_string_lossy()
        .into_owned()
}

impl Places {
    fn new(ctx: &EnvCtx) -> Self {
        let home = canon_str(ctx.home.clone());
        let mut loose = vec![
            canon_str(format!("{}/Downloads", ctx.home)),
            canon_str(format!("{}/Desktop", ctx.home)),
            canon_str(format!("{}/Documents", ctx.home)),
            home.clone(),
        ];
        loose.sort_by_key(|a| std::cmp::Reverse(a.len()));
        Self {
            shell_dir: canon_str(ctx.shell_dir.clone()),
            home,
            containers: vec![
                canon_str(format!("{}/.local/opt", ctx.home)),
                canon_str(format!("{}/Applications", ctx.home)),
                canon_str(format!("{}/Games", ctx.home)),
                canon_str(ctx.sys_path("/opt")),
            ],
            loose,
            never: vec![
                canon_str(format!("{}/.local/bin", ctx.home)),
                canon_str(format!("{}/.local/share", ctx.home)),
                canon_str(format!("{}/.config", ctx.home)),
                canon_str(format!("{}/.cache", ctx.home)),
                canon_str(format!("{}/.steam", ctx.home)),
                canon_str(format!("{}/Projects", ctx.home)),
            ],
        }
    }

    fn shell_project(&self, path: &str) -> Option<String> {
        let rp = fs::canonicalize(path)
            .unwrap_or_else(|_| PathBuf::from(path))
            .to_string_lossy()
            .into_owned();
        let pref = format!("{}/", self.shell_dir);
        rp.strip_prefix(&pref)
            .and_then(|rest| rest.split('/').next())
            .filter(|s| !s.is_empty())
            .map(String::from)
    }

    fn program_folder(&self, path: &str) -> Option<String> {
        let rp = fs::canonicalize(path)
            .unwrap_or_else(|_| PathBuf::from(path))
            .to_string_lossy()
            .into_owned();
        for n in &self.never {
            if rp == *n || rp.starts_with(&format!("{n}/")) {
                return None;
            }
        }
        for (is_loose, list) in [(false, &self.containers), (true, &self.loose)] {
            for c in list {
                let pref = format!("{c}/");
                if let Some(rest) = rp.strip_prefix(&pref) {
                    let first = rest.split('/').next().unwrap_or("");
                    if first.is_empty() {
                        return None;
                    }
                    let top = format!("{c}/{first}");
                    if is_loose
                        && (self.containers.contains(&top)
                            || self.loose.contains(&top)
                            || self.never.contains(&top)
                            || top == self.shell_dir
                            || first.starts_with('.'))
                    {
                        return None;
                    }
                    let tp = Path::new(&top);
                    // Restrict direct $HOME top-level scan strictly to AppImage files,
                    // never top-level directories under $HOME.
                    if *c == self.home {
                        return (!tp.is_dir() && is_appimage(tp)).then_some(top);
                    }
                    if tp.is_dir() || is_appimage(tp) {
                        return Some(top);
                    }
                    return None;
                }
            }
        }
        None
    }
}

enum Resolved {
    Shell(String),
    Path(String),
    Exec(Vec<String>),
}

fn resolve_launcher(ctx: &EnvCtx, l: &Launcher, places: &Places) -> Option<Resolved> {
    let mut w = exec_words(&l.exec);
    while let Some(first) = w.first() {
        let base = first.rsplit('/').next().unwrap_or(first);
        if INTERPRETERS.contains(&base) {
            w = w.into_iter().skip(1).filter(|x| !x.starts_with('-')).collect();
        } else {
            break;
        }
    }
    if w.is_empty() {
        return None;
    }
    let mut cands = Vec::new();
    if let Some(first) = which_exe(ctx, &w[0]) {
        cands.push(first);
    }
    for x in w.iter().skip(1) {
        if x.starts_with('/') || x.starts_with("~/") {
            let ex = expand_home(ctx, x);
            if Path::new(&ex).exists() {
                cands.push(ex);
            }
        }
    }
    let mut asked = Vec::new();
    let usr_p = ctx.sys_path("/usr/");
    let opt_p = ctx.sys_path("/opt/");
    let bin_p = ctx.sys_path("/bin/");
    for depth in 0..=1 {
        let mut nxt = Vec::new();
        for c in &cands {
            if let Some(proj) = places.shell_project(c) {
                return Some(Resolved::Shell(proj));
            }
            let rc = fs::canonicalize(c)
                .unwrap_or_else(|_| PathBuf::from(c))
                .to_string_lossy()
                .into_owned();
            if is_appimage(Path::new(&rc)) {
                return Some(Resolved::Path(rc));
            }
            if let Some(folder) = places.program_folder(&rc) {
                return Some(Resolved::Path(folder));
            }
            if rc.starts_with(&usr_p) || rc.starts_with(&opt_p) || rc.starts_with(&bin_p) {
                let uc = ctx.unroot(c);
                let ur = ctx.unroot(&rc);
                asked.push(uc.clone());
                if ur != uc {
                    asked.push(ur);
                }
            }
            if depth == 0 {
                let (paths, execs) = script_targets(ctx, Path::new(&rc));
                for p in paths {
                    if Path::new(&p).exists() {
                        nxt.push(p);
                    }
                }
                for e in execs {
                    if let Some(p) = which_exe(ctx, &e) {
                        let base = p.rsplit('/').next().unwrap_or("");
                        if !INTERPRETERS.contains(&base) {
                            asked.push(ctx.unroot(&p));
                        }
                    }
                }
            }
        }
        cands = nxt;
    }
    if asked.is_empty() {
        None
    } else {
        Some(Resolved::Exec(asked))
    }
}

fn is_lib_name(bare: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "lib",
        "gir1.2-",
        "python3-",
        "fonts-",
        "language-pack-",
        "hyphen-",
        "qml-module-",
        "qml6-module-",
        "printer-driver-",
        "linux-",
        "grub-",
    ];
    const SUFFIXES: &[&str] = &["-dev", "-doc", "-dbg", "-data", "-common", "-l10n"];
    PREFIXES.iter().any(|p| bare.starts_with(p)) || SUFFIXES.iter().any(|s| bare.ends_with(s))
}

fn launcher_stem(l: &Launcher) -> String {
    let s = l.id.strip_suffix(".desktop").unwrap_or(&l.id);
    if s.matches('.').count() >= 2 {
        s.rsplit('.').next().unwrap_or(s).to_lowercase()
    } else {
        s.to_lowercase()
    }
}

fn pick_launcher<'a>(ls: &'a [Launcher], bare: &str) -> Option<&'a Launcher> {
    if ls.is_empty() {
        return None;
    }
    let b = bare.to_lowercase();
    if let Some(hit) = ls.iter().find(|l| launcher_stem(l) == b) {
        return Some(hit);
    }
    if let Some(hit) = ls.iter().find(|l| {
        exec_words(&l.exec)
            .first()
            .and_then(|w| w.rsplit('/').next())
            .map(|w| w.eq_ignore_ascii_case(&b))
            .unwrap_or(false)
    }) {
        return Some(hit);
    }
    if let Some(hit) = ls.iter().find(|l| {
        let st = launcher_stem(l);
        b.starts_with(&st) || st.starts_with(&b)
    }) {
        return Some(hit);
    }
    ls.first()
}

fn shell_projects(ctx: &EnvCtx) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let toml_path = PathBuf::from(&ctx.shell_dir).join("nfua-shell/apps.toml");
    let Ok(text) = fs::read_to_string(&toml_path) else {
        return out;
    };
    let mut cur_dir = String::new();
    let mut cur_name = String::new();
    let flush = |out: &mut HashMap<String, String>, dir: &mut String, name: &mut String| {
        if !dir.is_empty() {
            let d = dir.trim().to_string();
            let d = d
                .strip_prefix(&format!("{}/", ctx.shell_dir))
                .unwrap_or(&d)
                .to_string();
            if !d.is_empty() && !d.contains('/') && PathBuf::from(&ctx.shell_dir).join(&d).is_dir() {
                let n = if name.is_empty() { d.clone() } else { name.clone() };
                if out.get(&d).map(|old| n.len() < old.len()).unwrap_or(true) {
                    out.insert(d, n);
                }
            }
        }
        dir.clear();
        name.clear();
    };
    for line in text.lines() {
        let l = line.trim();
        if l == "[[app]]" {
            flush(&mut out, &mut cur_dir, &mut cur_name);
        } else if let Some((k, v)) = l.split_once('=') {
            let v = v.trim().trim_matches('"').trim_matches('\'');
            match k.trim() {
                "dir" => cur_dir = v.to_string(),
                "name" => cur_name = v.to_string(),
                _ => {}
            }
        }
    }
    flush(&mut out, &mut cur_dir, &mut cur_name);
    out
}

fn owned_by_user(path: &Path) -> bool {
    let Ok(md) = fs::symlink_metadata(path) else {
        return false;
    };
    let uid = unsafe { libc::getuid() };
    if md.uid() != uid {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(cpath) = std::ffi::CString::new(parent.to_string_lossy().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

fn extract_appimage_version(base: &str) -> String {
    let bytes = base.as_bytes();
    for i in 0..bytes.len() {
        if (bytes[i] == b'-' || bytes[i] == b'_') && i + 1 < bytes.len() {
            let mut j = i + 1;
            if bytes[j] == b'v' || bytes[j] == b'V' {
                j += 1;
            }
            let start = j;
            let mut dots = 0;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
                if bytes[j] == b'.' {
                    dots += 1;
                }
                j += 1;
            }
            let cand = base[start..j].trim_end_matches('.');
            if dots >= 1 && !cand.is_empty() && cand.as_bytes()[0].is_ascii_digit() {
                return cand.to_string();
            }
        }
    }
    String::new()
}

fn hand_installed(
    ctx: &EnvCtx,
    top: &str,
    ls: &[Launcher],
    shown: &[Launcher],
    places: &Places,
) -> Program {
    let top_path = Path::new(top);
    let appimage = top_path.is_file();
    let kind = if appimage { "appimage" } else { "folder" };
    let vis: Vec<&Launcher> = {
        let v: Vec<&Launcher> = ls.iter().filter(|l| l.visible).collect();
        let base_v = if v.is_empty() { ls.iter().collect() } else { v };
        let non_un: Vec<&Launcher> = base_v
            .iter()
            .copied()
            .filter(|l| !l.name.to_lowercase().starts_with("uninstall"))
            .collect();
        if non_un.is_empty() { base_v } else { non_un }
    };
    let base = top_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(top);
    let name = if let Some(first) = vis.first() {
        first.name.clone()
    } else if appimage {
        let low = base.to_lowercase();
        if low.ends_with(".appimage") {
            base[..base.len() - 9].to_string()
        } else {
            base.to_string()
        }
    } else {
        base.to_string()
    };

    let mut p = Program::new(format!("{kind}:{top}"), kind, name);
    p.path = top.to_string();
    p.launchers = ls.iter().map(|l| l.path.clone()).collect();
    if let Some(first) = vis.first() {
        p.icon = first.icon.clone();
        p.summary = first.comment.clone();
    }
    if let Ok(md) = fs::metadata(top_path) {
        p.installed = Some(md.mtime());
        if appimage {
            p.size = Some(md.len());
        }
    }
    for l in ls {
        if !l.version.is_empty() {
            p.version = l.version.clone();
        }
    }
    if appimage && p.version.is_empty() {
        p.version = extract_appimage_version(base);
    }

    let mut todo: Vec<(String, String)> = vec![(
        top.to_string(),
        if appimage {
            "the program".to_string()
        } else {
            "the program folder".to_string()
        },
    )];
    let local_bin = format!("{}/.local/bin", ctx.home);
    for l in ls {
        if !l.user {
            continue;
        }
        todo.push((l.path.clone(), "launcher".to_string()));
        let w = exec_words(&l.exec);
        if let Some(first) = w.first().and_then(|x| which_exe(ctx, x)) {
            let fp = Path::new(&first);
            let is_link = fs::symlink_metadata(fp)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if fp.parent().and_then(|x| x.to_str()) == Some(&local_bin) && !is_link {
                let (paths, _) = script_targets(ctx, fp);
                let inside: Vec<&String> = paths
                    .iter()
                    .filter(|x| x.as_str() == top || x.starts_with(&format!("{top}/")))
                    .collect();
                let others = paths.iter().any(|x| {
                    x.starts_with(&format!("{}/", ctx.home))
                        && !inside.contains(&x)
                        && Path::new(x).exists()
                        && places.program_folder(x).is_some()
                });
                if !inside.is_empty() && !others {
                    todo.push((first, "start script".to_string()));
                }
            } else if is_link {
                if let Ok(canon) = fs::canonicalize(fp) {
                    if canon.to_string_lossy().starts_with(top) {
                        todo.push((first, "link".to_string()));
                    }
                }
            }
        }
    }
    let mut seen = HashSet::new();
    for (path, what) in todo {
        if !seen.insert(path.clone()) {
            continue;
        }
        if owned_by_user(Path::new(&path)) {
            p.files.push((path, what));
        } else {
            p.kept.push((
                path,
                "not yours to move (owned by another user or in a system folder)".to_string(),
            ));
        }
    }
    for l in shown {
        if !l.user && !seen.contains(&l.path) && format!("{}/", l.exec).contains(&format!("{top}/")) {
            p.kept.push((
                l.path.clone(),
                "a launcher in a system folder (owned by root)".to_string(),
            ));
            if l.name.to_lowercase().starts_with("uninstall") {
                p.extra.insert("uninstaller".into(), exec_words(&l.exec).join("\t"));
            }
        }
    }
    if !appimage && !p.extra.contains_key("uninstaller") {
        for n in ["uninstall", "uninstall.sh", "Uninstall", "uninstaller"] {
            let u = top_path.join(n);
            if is_exec(&u) {
                p.extra
                    .insert("uninstaller".into(), u.to_string_lossy().into_owned());
                break;
            }
        }
    }
    let top_removable = p.files.first().map(|(x, _)| x.as_str()) == Some(top);
    if !top_removable && !p.extra.contains_key("uninstaller") {
        p.protected.push(format!(
            "{top} is not yours to move (owned by another user or in a system folder) and has no uninstaller of its own"
        ));
    }
    p
}

fn vdf_pairs(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    let read_quoted = |it: &mut std::iter::Peekable<std::str::Chars<'_>>| -> Option<String> {
        while let Some(&c) = it.peek() {
            if c == '"' {
                it.next();
                let mut s = String::new();
                for ch in it.by_ref() {
                    if ch == '"' {
                        return Some(s);
                    }
                    s.push(ch);
                }
                return Some(s);
            }
            it.next();
        }
        None
    };
    while let Some(k) = read_quoted(&mut chars) {
        // Skip whitespace; if next non-ws is '"', read value pair
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                chars.next();
            } else {
                break;
            }
        }
        if chars.peek() == Some(&'"') {
            if let Some(v) = read_quoted(&mut chars) {
                out.push((k, v));
            }
        }
    }
    out
}

fn scan_steam(ctx: &EnvCtx, inv: &mut Inventory, shown: &[Launcher]) {
    let mut roots = Vec::new();
    for base in [
        format!("{}/.steam/steam", ctx.home),
        format!("{}/.local/share/Steam", ctx.home),
    ] {
        let vdf = format!("{base}/steamapps/libraryfolders.vdf");
        if let Ok(txt) = fs::read_to_string(&vdf) {
            for (k, v) in vdf_pairs(&txt) {
                if k == "path" {
                    roots.push(v);
                }
            }
            roots.push(base);
        }
    }
    let mut seen = HashSet::new();
    for r in roots {
        let canon = fs::canonicalize(&r)
            .unwrap_or_else(|_| PathBuf::from(&r))
            .to_string_lossy()
            .into_owned();
        if !seen.insert(canon.clone()) {
            continue;
        }
        let Ok(rd) = fs::read_dir(format!("{canon}/steamapps")) else {
            continue;
        };
        let mut acfs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.starts_with("appmanifest_") && s.ends_with(".acf"))
                    .unwrap_or(false)
            })
            .collect();
        acfs.sort();
        for acf in acfs {
            let Ok(txt) = fs::read_to_string(&acf) else {
                continue;
            };
            let pairs: HashMap<String, String> = vdf_pairs(&txt).into_iter().collect();
            let appid = pairs.get("appid").cloned().unwrap_or_default();
            let name = pairs.get("name").cloned().unwrap_or_default();
            if appid.is_empty() || !appid.chars().all(|c| c.is_ascii_digit()) || name.is_empty() {
                continue;
            }
            let installdir = pairs.get("installdir").cloned().unwrap_or_default();
            let mut p = Program::new(format!("steam:{appid}"), "steam", name.clone());
            p.path = format!("{canon}/steamapps/common/{installdir}");
            p.size = pairs.get("SizeOnDisk").and_then(|s| s.parse::<u64>().ok());
            p.installed = pairs
                .get("LastUpdated")
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|&v| v > 0);
            if let Some(b) = pairs.get("buildid").filter(|s| !s.is_empty()) {
                p.version = format!("Build {b}");
            }
            p.system = name.starts_with("Proton ")
                || name == "Proton"
                || name.starts_with("Steam Linux Runtime")
                || name.starts_with("Steamworks Common")
                || name.starts_with("Steam Controller Configs");
            p.summary = format!("Installed through Steam (library {canon})");
            p.extra.insert("appid".into(), appid.clone());
            p.icon = format!("steam_icon_{appid}");
            let needle = format!("steam://rungameid/{appid}");
            for l in shown {
                if l.exec.contains(&needle) {
                    if !l.icon.is_empty() {
                        p.icon = l.icon.clone();
                    }
                    p.launchers.push(l.path.clone());
                }
            }
            inv.add(p);
        }
    }
}

fn scan_snaps(ctx: &EnvCtx, inv: &mut Inventory, shown: &[Launcher]) {
    if ctx.tool("snap").is_none() {
        return;
    }
    let (rc, out, _) = ctx.run_readonly("snap", &["list", "--color=never", "--unicode=never"]);
    if rc != 0 {
        return;
    }
    for line in out.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 5 {
            continue;
        }
        let (name, version, rev, _tracking, publisher) = (f[0], f[1], f[2], f[3], f[4]);
        let notes = f.get(5).copied().unwrap_or("-");
        let mut p = Program::new(format!("snap:{name}"), "snap", name);
        p.version = version.to_string();
        p.publisher = publisher.trim_end_matches(['*', '✓', '^', ' ']).trim_matches('*').to_string();
        p.extra.insert("rev".into(), rev.to_string());
        p.extra.insert("notes".into(), notes.to_string());
        let note_set: HashSet<&str> = notes.split(',').collect();
        p.system = ["base", "snapd", "core", "os", "kernel", "gadget"]
            .iter()
            .any(|k| note_set.contains(k))
            || name == "snapd"
            || name == "bare"
            || ["core", "gnome-", "kde-frameworks", "gtk-common", "mesa-"]
                .iter()
                .any(|pref| name.starts_with(pref));
        if let Ok(md) = fs::metadata(ctx.sys_path(&format!("/var/lib/snapd/snaps/{name}_{rev}.snap"))) {
            p.size = Some(md.len());
            p.installed = Some(md.mtime());
        }
        let pref = format!("{name}_");
        for l in shown {
            if l.id.starts_with(&pref) {
                p.launchers.push(l.path.clone());
                if l.visible && (p.icon.is_empty() || launcher_stem(l).ends_with(name)) {
                    p.name = l.name.clone();
                    p.icon = l.icon.clone();
                }
            }
        }
        inv.add(p);
    }
}

fn parse_size_text(text: &str) -> Option<u64> {
    let clean = text.replace('\u{a0}', " ");
    let mut parts = clean.split_whitespace();
    let num: f64 = parts.next()?.replace(',', ".").parse().ok()?;
    let unit = parts.next()?.to_lowercase();
    let mult: f64 = match unit.as_str() {
        "bytes" | "b" => 1.0,
        "kb" => 1_000.0,
        "mb" => 1_000_000.0,
        "gb" => 1_000_000_000.0,
        "tb" => 1_000_000_000_000.0,
        _ => return None,
    };
    Some((num * mult).round() as u64)
}

fn scan_flatpaks(ctx: &EnvCtx, inv: &mut Inventory, shown: &[Launcher]) {
    if ctx.tool("flatpak").is_none() {
        return;
    }
    let cols = "--columns=application,name,version,size,origin,installation,ref";
    for (flag, system) in [("--app", false), ("--runtime", true)] {
        let (rc, out, _) = ctx.run_readonly("flatpak", &["list", flag, cols]);
        if rc != 0 {
            continue;
        }
        for line in out.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 7 || f[0] == "Application ID" {
                continue;
            }
            let appid = f[0].trim();
            let name = f[1].trim();
            let version = f[2].trim();
            let size = f[3].trim();
            let origin = f[4].trim();
            let inst = f[5].trim();
            let rref = f[6].trim();
            let mut p = Program::new(
                format!("flatpak:{inst}/{rref}"),
                "flatpak",
                if name.is_empty() { appid } else { name },
            );
            p.version = version.to_string();
            p.publisher = origin.to_string();
            p.size = parse_size_text(size);
            p.system = system;
            p.icon = appid.to_string();
            p.extra.insert("ref".into(), rref.to_string());
            p.extra.insert("installation".into(), inst.to_string());
            p.extra.insert("appid".into(), appid.to_string());
            let base = if inst == "system" {
                ctx.sys_path("/var/lib/flatpak")
            } else {
                format!("{}/flatpak", ctx.xdg_data_home)
            };
            let sub = if system { "runtime" } else { "app" };
            if let Ok(md) = fs::metadata(format!("{base}/{sub}/{appid}")) {
                p.installed = Some(md.mtime());
            }
            let did = format!("{appid}.desktop");
            for l in shown {
                if l.id == did {
                    p.launchers.push(l.path.clone());
                }
            }
            inv.add(p);
        }
    }
}

pub fn folder_size(path: &Path) -> u64 {
    let Ok(root_md) = fs::symlink_metadata(path) else {
        return 0;
    };
    let dev = root_md.dev();
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        for ent in rd.flatten() {
            let Ok(md) = fs::symlink_metadata(ent.path()) else {
                continue;
            };
            if md.is_dir() {
                if md.dev() == dev {
                    stack.push(ent.path());
                }
            } else {
                total = total.saturating_add(md.blocks().saturating_mul(512));
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------
// Full fast inventory scan
// ---------------------------------------------------------------------------

fn try_load_owners_cache(ctx: &EnvCtx) -> Option<(String, HashMap<String, Vec<String>>)> {
    if ctx.is_sandbox() {
        return None;
    }
    let sig = fs::metadata(ctx.sys_path("/var/lib/dpkg/status"))
        .ok()
        .map(|m| format!("{}:{}:{}", m.mtime(), m.mtime_nsec(), m.len()))?;
    let cache_dir = env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.cache", ctx.home));
    let cache_path = PathBuf::from(cache_dir).join("nfua/programs/owners-cache.json");
    let raw = fs::read_to_string(&cache_path).ok()?;
    let val = serde_json::from_str::<Value>(&raw).ok()?;
    if val.get("sig").and_then(Value::as_str) != Some(sig.as_str()) {
        return None;
    }
    let obj = val.get("owners").and_then(Value::as_object)?;
    let mut map = HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        if let Some(arr) = v.as_array() {
            let pkgs: Vec<String> = arr
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect();
            map.insert(k.clone(), pkgs);
        }
    }
    Some((sig, map))
}

fn save_owners_cache(ctx: &EnvCtx, owners: &HashMap<String, Vec<String>>) {
    if ctx.is_sandbox() {
        return;
    }
    let Some(sig) = fs::metadata(ctx.sys_path("/var/lib/dpkg/status"))
        .ok()
        .map(|m| format!("{}:{}:{}", m.mtime(), m.mtime_nsec(), m.len()))
    else {
        return;
    };
    let cache_dir = env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.cache", ctx.home));
    let cache_path = PathBuf::from(cache_dir).join("nfua/programs/owners-cache.json");
    if let Some(parent) = cache_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(txt) = serde_json::to_string(&json!({ "sig": sig, "owners": owners })) {
        let _ = fs::write(&cache_path, txt);
    }
}

fn fast_list_mtime(ctx: &EnvCtx, name: &str, arch: &str) -> Option<i64> {
    let base = ctx.sys_path("/var/lib/dpkg/info");
    let bare = name.split(':').next().unwrap_or(name);
    for cand in [
        format!("{base}/{name}.list"),
        format!("{base}/{bare}.list"),
        format!("{base}/{bare}:{arch}.list"),
    ] {
        if let Ok(md) = fs::metadata(&cand) {
            return Some(md.mtime());
        }
    }
    None
}

pub fn scan_with_index(ctx: &EnvCtx, need_index: bool) -> (Inventory, Option<DpkgInfoIndex>) {
    let mut inv = Inventory::new();
    let places = Places::new(ctx);

    inv.pkgs = dpkg_packages(ctx);
    let auto = auto_installed(ctx);
    inv.manual = inv
        .pkgs
        .keys()
        .map(|n| n.split(':').next().unwrap_or(n).to_string())
        .filter(|bare| !auto.contains(bare))
        .collect();
    inv.held = inv
        .pkgs
        .iter()
        .filter(|(_, k)| k.hold)
        .map(|(n, _)| n.clone())
        .collect();
    inv.history = parse_apt_history(ctx);
    inv.updates = build_updates(&inv.history);
    let pruned = std::fs::read_to_string(ctx.sys_path("/var/lib/nfua-install/kernels/pruned.jsonl")).unwrap_or_default();
    inv.updates.extend(pruned_kernel_rows(&pruned, nfua_common_rs::i18n::current_locale()));
    inv.updates.sort_by(|a, b| b.when.cmp(&a.when).then_with(|| a.name.cmp(&b.name)));
    let purpose = on_purpose_packages(&inv.history);

    let (shown, every) = scan_launchers(ctx);

    let mut container_tops: Vec<String> = Vec::new();
    for c in &places.containers {
        let Ok(rd) = fs::read_dir(c) else { continue };
        let mut ents: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        ents.sort();
        for n in ents {
            if n.starts_with('.') {
                continue;
            }
            let top = format!("{c}/{n}");
            let tp = Path::new(&top);
            if tp.is_dir() || is_appimage(tp) {
                container_tops.push(top);
            }
        }
    }

    let mut info_idx: Option<DpkgInfoIndex> = None;
    let mut resolved: HashMap<String, Option<Resolved>> = HashMap::new();
    let owner: HashMap<String, Vec<String>> = if let Some((_, cached)) = try_load_owners_cache(ctx) {
        for l in &shown {
            let owned = every
                .get(&l.id)
                .map(|ls| ls.iter().any(|x| cached.contains_key(&ctx.unroot(&x.path))))
                .unwrap_or(false);
            if !owned {
                resolved.insert(l.id.clone(), resolve_launcher(ctx, l, &places));
            }
        }
        cached
    } else {
        let idx = DpkgInfoIndex::build(ctx);
        let mut exact_query: Vec<String> = every
            .values()
            .flatten()
            .filter(|l| !l.user)
            .map(|l| ctx.unroot(&l.path))
            .collect();
        for l in &shown {
            if l.user {
                let r = resolve_launcher(ctx, l, &places);
                if let Some(Resolved::Exec(ref paths)) = r {
                    exact_query.extend(paths.iter().cloned());
                }
                resolved.insert(l.id.clone(), r);
            }
        }
        let dir_query: Vec<String> = container_tops
            .iter()
            .map(|t| ctx.unroot(t))
            .chain(resolved.values().filter_map(|r| match r {
                Some(Resolved::Path(p)) => Some(ctx.unroot(p)),
                _ => None,
            }))
            .collect();
        let mut ow = idx.owners_of(&exact_query, &dir_query, true);
        // Resolve any unowned system launchers (e.g. /opt vendor apps)
        let mut extra_ask = Vec::new();
        for l in &shown {
            if resolved.contains_key(&l.id) {
                continue;
            }
            let owned = every
                .get(&l.id)
                .map(|ls| ls.iter().any(|x| ow.contains_key(&ctx.unroot(&x.path))))
                .unwrap_or(false);
            if !owned {
                let r = resolve_launcher(ctx, l, &places);
                if let Some(Resolved::Exec(ref paths)) = r {
                    extra_ask.extend(paths.iter().cloned());
                }
                resolved.insert(l.id.clone(), r);
            }
        }
        if !extra_ask.is_empty() {
            for (k, v) in idx.owners_of(&extra_ask, &[], true) {
                ow.insert(k, v);
            }
        }
        save_owners_cache(ctx, &ow);
        if need_index {
            info_idx = Some(idx);
        }
        ow
    };
    if need_index && info_idx.is_none() {
        info_idx = Some(DpkgInfoIndex::build(ctx));
    }

    let mut pkg_by_bare: HashMap<String, String> = HashMap::new();
    for k in inv.pkgs.keys() {
        let bare = k.split(':').next().unwrap_or(k).to_string();
        pkg_by_bare.entry(bare).or_insert_with(|| k.clone());
    }

    let mut by_pkg: HashMap<String, Vec<Launcher>> = HashMap::new();
    let mut by_proj: HashMap<String, Vec<Launcher>> = HashMap::new();
    let mut by_path: HashMap<String, Vec<Launcher>> = HashMap::new();

    for l in &shown {
        if l.exec.contains("steam://") {
            continue;
        }
        let mut debs: Vec<String> = Vec::new();
        if let Some(ls) = every.get(&l.id) {
            for x in ls {
                if let Some(ow) = owner.get(&ctx.unroot(&x.path)) {
                    debs.extend(ow.iter().cloned());
                }
            }
        }
        let r = resolved.get(&l.id).and_then(|o| o.as_ref());
        if debs.is_empty() {
            if let Some(Resolved::Exec(paths)) = r {
                for p in paths {
                    if let Some(ow) = owner.get(p) {
                        debs.extend(ow.iter().cloned());
                    }
                }
            }
        }
        let matched: Vec<String> = debs
            .into_iter()
            .filter_map(|d| {
                if inv.pkgs.contains_key(&d) {
                    Some(d)
                } else {
                    pkg_by_bare.get(d.split(':').next().unwrap_or(&d)).cloned()
                }
            })
            .collect();
        if let Some(first_deb) = matched.first() {
            by_pkg.entry(first_deb.clone()).or_default().push(l.clone());
        } else if let Some(Resolved::Shell(proj)) = r {
            by_proj.entry(proj.clone()).or_default().push(l.clone());
        } else if let Some(Resolved::Path(path)) = r {
            by_path.entry(path.clone()).or_default().push(l.clone());
        }
    }

    // --- deb rows
    let pkg_keys: Vec<String> = inv.pkgs.keys().cloned().collect();
    for name in pkg_keys {
        let k = inv.pkgs.get(&name).unwrap().clone();
        let ls = by_pkg.get(&name).cloned().unwrap_or_default();
        let vis: Vec<Launcher> = ls.iter().filter(|l| l.app).cloned().collect();
        let bare = name.split(':').next().unwrap_or(&name);
        let chosen = purpose
            .as_ref()
            .map(|set| set.contains(bare))
            .unwrap_or(false)
            && inv.manual.contains(bare)
            && !LIB_SECTIONS.contains(&k.section.as_str())
            && !is_lib_name(bare);

        let mut p = Program::new(format!("deb:{name}"), "deb", bare);
        p.packages = vec![name.clone()];
        p.version = k.version.clone();
        p.size = if k.size > 0 { Some(k.size) } else { None };
        p.homepage = k.homepage.clone();
        p.summary = k.summary.clone();
        p.launchers = ls.iter().map(|l| l.path.clone()).collect();
        p.publisher = maintainer_name(&k.maintainer);
        let core_shell = CORE_SHELL_PACKAGES.contains(&bare);
        p.system = core_shell
            || (vis.is_empty() && !chosen)
            || k.essential
            || k.priority == "required"
            || k.priority == "important";
        p.tool = !p.system && vis.is_empty();
        // Only stat .list mtime immediately for non-system rows (O(1) direct stat, zero read_dir!)
        if !p.system {
            p.installed = fast_list_mtime(ctx, &name, &k.arch);
        }
        let pool = if vis.is_empty() { &ls } else { &vis };
        if let Some(best) = pick_launcher(pool, bare) {
            p.icon = best.icon.clone();
            if best.app && (vis.len() == 1 || launcher_stem(best) == bare) {
                p.name = best.name.clone();
            }
        }
        inv.add(p);
    }

    // --- shell apps (deduplicated against installed .deb)
    let shell_projs = shell_projects(ctx);
    for (proj, name) in shell_projs {
        let ls = by_proj.remove(&proj).unwrap_or_default();
        let alias = match proj.as_str() {
            "nfua-common" => "python3-nfua-common",
            "nfua-frames" => "nfua-theme",
            _ => proj.as_str(),
        };
        if let Some(deb_pkg) = pkg_by_bare.get(proj.as_str()).or_else(|| pkg_by_bare.get(alias)) {
            if let Some(prog) = inv.get_mut(&format!("deb:{deb_pkg}")) {
                for l in ls {
                    if !prog.launchers.contains(&l.path) {
                        prog.launchers.push(l.path);
                    }
                }
            }
            continue;
        }
        let path = format!("{}/{proj}", places.shell_dir);
        let vis: Vec<Launcher> = ls.iter().filter(|l| l.visible).cloned().collect();
        let best = pick_launcher(if vis.is_empty() { &ls } else { &vis }, &proj);
        let disp = if !name.is_empty() {
            name
        } else {
            best.map(|b| b.name.clone()).unwrap_or_else(|| proj.clone())
        };
        let mut p = Program::new(format!("shell:{proj}"), "shell", disp);
        p.path = path;
        p.publisher = "the user".to_string();
        p.launchers = ls.iter().map(|l| l.path.clone()).collect();
        p.icon = best.map(|b| b.icon.clone()).unwrap_or_default();
        p.summary = format!("Part of {OS_NAME} ({})", ctx.shell_label(&proj));
        inv.add(p);
    }
    for (proj, ls) in by_proj {
        if pkg_by_bare.contains_key(&proj) {
            continue;
        }
        let vis: Vec<Launcher> = ls.iter().filter(|l| l.visible).cloned().collect();
        let Some(best) = pick_launcher(if vis.is_empty() { &ls } else { &vis }, &proj) else {
            continue;
        };
        let mut p = Program::new(format!("shell:{proj}"), "shell", best.name.clone());
        p.path = format!("{}/{proj}", places.shell_dir);
        p.publisher = "the user".to_string();
        p.icon = best.icon.clone();
        p.launchers = ls.iter().map(|l| l.path.clone()).collect();
        p.summary = format!("The user's own project ({})", ctx.shell_label(&proj));
        p.system = !ls.iter().any(|l| l.visible);
        inv.add(p);
    }

    // --- hand-installed folders & AppImages (reusing single-pass `owner` map!)
    let mut found = by_path;
    for top in container_tops {
        found.entry(top).or_default();
    }
    let mut found_sorted: Vec<(String, Vec<Launcher>)> = found.into_iter().collect();
    found_sorted.sort_by(|a, b| a.0.cmp(&b.0));
    for (top, ls) in found_sorted {
        if owner.contains_key(&ctx.unroot(&top)) {
            continue;
        }
        inv.add(hand_installed(ctx, &top, &ls, &shown, &places));
    }

    scan_steam(ctx, &mut inv, &shown);
    scan_snaps(ctx, &mut inv, &shown);
    scan_flatpaks(ctx, &mut inv, &shown);

    (inv, info_idx)
}

// ---------------------------------------------------------------------------
// Protection engine (1:1 with `protect.py`)
// ---------------------------------------------------------------------------

/// Zero-allocation glob matcher (`*` and `?`) over UTF-8 bytes.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

type ProtectedEntries = (Vec<(String, String)>, Vec<(String, String)>);

fn parse_user_protected_toml(ctx: &EnvCtx) -> ProtectedEntries {
    let path = format!("{}/nfua/programs/protected.toml", ctx.xdg_config_home);
    let Ok(text) = fs::read_to_string(&path) else {
        return (Vec::new(), Vec::new());
    };
    let mut names = Vec::new();
    let mut paths = Vec::new();
    let mut section = "";
    let mut cur_why = "protected".to_string();
    let mut cur_list: Vec<String> = Vec::new();
    let mut in_array = false;
    let mut array_kind = "";

    let flush = |section: &str,
                 why: &mut String,
                 list: &mut Vec<String>,
                 names: &mut Vec<(String, String)>,
                 paths: &mut Vec<(String, String)>| {
        if section == "packages" {
            for n in list.drain(..) {
                names.push((n, why.clone()));
            }
        } else if section == "paths" {
            for p in list.drain(..) {
                paths.push((expand_home(ctx, &p), why.clone()));
            }
        }
        *why = "protected".to_string();
    };

    let extract_strings = |s: &str, out: &mut Vec<String>| {
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '"' {
                let mut item = String::new();
                for ch in chars.by_ref() {
                    if ch == '"' {
                        break;
                    }
                    item.push(ch);
                }
                if !item.is_empty() {
                    out.push(item);
                }
            }
        }
    };

    for raw in text.lines() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if l == "[[packages]]" {
            flush(section, &mut cur_why, &mut cur_list, &mut names, &mut paths);
            section = "packages";
            in_array = false;
            continue;
        }
        if l == "[[paths]]" {
            flush(section, &mut cur_why, &mut cur_list, &mut names, &mut paths);
            section = "paths";
            in_array = false;
            continue;
        }
        if in_array {
            extract_strings(l, &mut cur_list);
            if l.contains(']') {
                in_array = false;
                let _ = array_kind;
            }
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if k == "why" {
                cur_why = v.trim_matches('"').to_string();
            } else if k == "names" || k == "paths" {
                array_kind = k;
                extract_strings(v, &mut cur_list);
                if !v.contains(']') {
                    in_array = true;
                }
            }
        }
    }
    flush(section, &mut cur_why, &mut cur_list, &mut names, &mut paths);
    (names, paths)
}

#[derive(Debug, Clone)]
pub struct Protection {
    pub patterns: Vec<(String, String)>,
    pub paths: Vec<(String, String)>,
    pub static_pkgs: HashMap<String, String>,
    pub session_pkgs: HashMap<String, String>,
    pub src_list: usize,
    pub src_essential: usize,
    pub src_session: usize,
    pub src_shell: usize,
}

impl Protection {
    pub fn build(ctx: &EnvCtx, inv: &Inventory) -> Self {
        let mut patterns: Vec<(String, String)> = Vec::new();
        for &(why, pats) in BUILTIN_PROTECTED {
            for &pat in pats {
                patterns.push((pat.to_string(), why.to_string()));
            }
        }
        let (u_names, mut paths) = parse_user_protected_toml(ctx);
        patterns.extend(u_names);
        let shell_why = format!(
            "the user's own projects (the {OS_NAME} apps live here, {})",
            ctx.shell_label("")
        );
        paths.push((ctx.shell_dir.clone(), shell_why.clone()));
        paths.push((format!("{}/*", ctx.shell_dir), shell_why));

        let mut exact_pats: HashMap<&str, &str> = HashMap::new();
        let mut wild_pats: Vec<(&str, &str)> = Vec::new();
        for (pat, why) in &patterns {
            if pat.contains('*') || pat.contains('?') {
                wild_pats.push((pat.as_str(), why.as_str()));
            } else {
                exact_pats.entry(pat.as_str()).or_insert(why.as_str());
            }
        }

        let mut static_pkgs = HashMap::new();
        let mut src_list = 0;
        let mut src_essential = 0;
        for (name, k) in &inv.pkgs {
            let bare = name.split(':').next().unwrap_or(name);
            if let Some(&why) = exact_pats.get(bare) {
                static_pkgs.insert(name.clone(), why.to_string());
                src_list += 1;
            } else if let Some((_, why)) = wild_pats.iter().find(|(pat, _)| glob_match(pat, bare)) {
                static_pkgs.insert(name.clone(), (*why).to_string());
                src_list += 1;
            } else if k.essential {
                static_pkgs.insert(
                    name.clone(),
                    "an essential package of the system (Essential: yes)".to_string(),
                );
                src_essential += 1;
            } else if k.priority == "required" || k.priority == "important" {
                static_pkgs.insert(
                    name.clone(),
                    format!("a base package of the system (Priority: {})", k.priority),
                );
                src_essential += 1;
            }
        }

        Self {
            patterns,
            paths,
            static_pkgs,
            session_pkgs: HashMap::new(),
            src_list,
            src_essential,
            src_session: 0,
            src_shell: 0,
        }
    }

    pub fn read_session(&mut self, ctx: &EnvCtx, inv: &Inventory, info_idx: &DpkgInfoIndex) {
        let proc_base = ctx.sys_path("/proc");
        let Ok(rd) = fs::read_dir(&proc_base) else {
            return;
        };
        let my_uid = unsafe { libc::getuid() };
        let mut procs: HashMap<i32, (i32, u32, String, String, Vec<String>)> = HashMap::new();
        for ent in rd.flatten() {
            let Some(name) = ent.file_name().to_str().map(String::from) else {
                continue;
            };
            let Ok(pid) = name.parse::<i32>() else {
                continue;
            };
            let dir = ent.path();
            let Ok(status) = fs::read_to_string(dir.join("status")) else {
                continue;
            };
            let (mut comm, mut ppid, mut uid) = (String::new(), 0i32, u32::MAX);
            for line in status.lines() {
                if let Some(r) = line.strip_prefix("Name:") {
                    comm = r.trim().to_string();
                } else if let Some(r) = line.strip_prefix("PPid:") {
                    ppid = r.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                } else if let Some(r) = line.strip_prefix("Uid:") {
                    uid = r.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(u32::MAX);
                }
            }
            let exe = fs::read_link(dir.join("exe"))
                .ok()
                .map(|p| ctx.unroot(&p.to_string_lossy()).replace(" (deleted)", ""))
                .unwrap_or_default();
            let cmdline = fs::read(dir.join("cmdline"))
                .ok()
                .map(|raw| {
                    raw.split(|&b| b == 0)
                        .filter(|s| !s.is_empty())
                        .map(|s| String::from_utf8_lossy(s).into_owned())
                        .collect()
                })
                .unwrap_or_default();
            procs.insert(pid, (ppid, uid, comm, exe, cmdline));
        }

        let self_pid = fs::read_link(format!("{proc_base}/self"))
            .ok()
            .and_then(|p| p.file_name().and_then(|s| s.to_str()).and_then(|s| s.parse().ok()))
            .unwrap_or_else(|| std::process::id() as i32);

        let mut want: HashMap<String, String> = HashMap::new();
        let mut cur_pid = self_pid;
        for _ in 0..40 {
            let Some((ppid, _, _, _, _)) = procs.get(&cur_pid) else {
                break;
            };
            cur_pid = *ppid;
            if let Some((_, _, comm, exe, _)) = procs.get(&cur_pid) {
                if exe.starts_with('/') {
                    want.entry(exe.clone())
                        .or_insert_with(|| format!("this desktop session runs through it ({comm})"));
                }
            } else {
                break;
            }
        }

        let roots: HashSet<i32> = procs
            .iter()
            .filter(|(_, (_, uid, comm, _, cmd))| {
                *uid == my_uid
                    && (comm == "xfce4-session"
                        || (comm == "systemd" && cmd.iter().any(|a| a == "--user")))
            })
            .map(|(&pid, _)| pid)
            .collect();

        for (&pid, (ppid, _, comm, exe, _)) in &procs {
            if exe.starts_with('/') {
                if comm == "Xorg" || comm == "X" || comm == "Xorg.bin" {
                    want.entry(exe.clone())
                        .or_insert_with(|| format!("the X server of this session ({comm})"));
                } else if roots.contains(&pid) || roots.contains(ppid) {
                    want.entry(exe.clone())
                        .or_insert_with(|| format!("part of the running desktop session ({comm})"));
                }
            }
        }

        let shell_prefix = format!("{}/", ctx.shell_dir);
        let mut shell_files: HashMap<String, String> = HashMap::new();
        for (&pid, (_, uid, _, exe, cmd)) in &procs {
            if *uid != my_uid {
                continue;
            }
            let proj = cmd.iter().take(3).find_map(|a| {
                if a.starts_with('/') {
                    let canon = fs::canonicalize(a)
                        .unwrap_or_else(|_| PathBuf::from(a))
                        .to_string_lossy()
                        .into_owned();
                    canon
                        .strip_prefix(&shell_prefix)
                        .and_then(|r| r.split('/').next())
                        .map(String::from)
                } else {
                    None
                }
            });
            let Some(proj) = proj else { continue };
            if exe.starts_with('/') {
                shell_files.entry(exe.clone()).or_insert_with(|| proj.clone());
            }
            if let Ok(maps) = fs::read_to_string(format!("{proc_base}/{pid}/maps")) {
                for line in maps.lines() {
                    if let Some(idx) = line.find('/') {
                        let p = line[idx..].trim().replace(" (deleted)", "");
                        if (p.starts_with("/usr/") || p.starts_with("/lib/") || p.starts_with("/bin/"))
                            && (p.contains(".so") || p.contains("/bin/"))
                        {
                            shell_files.entry(p).or_insert_with(|| proj.clone());
                        }
                    }
                }
            }
        }

        let all_paths: Vec<String> = want
            .keys()
            .chain(shell_files.keys())
            .cloned()
            .collect();
        let owners = info_idx.owners_of(&all_paths, &[], false);
        let apps: HashSet<&str> = inv
            .programs
            .iter()
            .filter(|p| p.kind == "deb" && !p.system && !p.launchers.is_empty())
            .filter_map(|p| p.packages.first().map(|s| s.as_str()))
            .collect();

        for (path, why) in want {
            if let Some(pkgs) = owners.get(&path) {
                for pkg in pkgs {
                    if inv.pkgs.contains_key(pkg)
                        && !apps.contains(pkg.as_str())
                        && !self.static_pkgs.contains_key(pkg)
                        && !self.session_pkgs.contains_key(pkg)
                    {
                        self.session_pkgs.insert(pkg.clone(), why.clone());
                        self.src_session += 1;
                    }
                }
            }
        }
        for (path, proj) in shell_files {
            if let Some(pkgs) = owners.get(&path) {
                for pkg in pkgs {
                    if inv.pkgs.contains_key(pkg)
                        && !apps.contains(pkg.as_str())
                        && !self.static_pkgs.contains_key(pkg)
                        && !self.session_pkgs.contains_key(pkg)
                    {
                        self.session_pkgs.insert(
                            pkg.clone(),
                            format!("the running {OS_NAME} shell uses it ({proj} has it loaded)"),
                        );
                        self.src_shell += 1;
                    }
                }
            }
        }
    }

    pub fn why(&self, pkg: &str) -> Option<&str> {
        let bare = pkg.split(':').next().unwrap_or(pkg);
        for cand in [pkg, bare] {
            if let Some(w) = self.static_pkgs.get(cand) {
                return Some(w.as_str());
            }
            if let Some(w) = self.session_pkgs.get(cand) {
                return Some(w.as_str());
            }
        }
        for (k, w) in &self.static_pkgs {
            if k.split(':').next().unwrap_or(k) == bare {
                return Some(w.as_str());
            }
        }
        None
    }

    pub fn why_path(&self, path: &str) -> Option<&str> {
        let rp = fs::canonicalize(path)
            .unwrap_or_else(|_| PathBuf::from(path))
            .to_string_lossy()
            .into_owned();
        for (pat, why) in &self.paths {
            if glob_match(pat, &rp) || glob_match(pat, path) {
                return Some(why.as_str());
            }
        }
        None
    }

    pub fn mark(&self, ctx: &EnvCtx, inv: &mut Inventory) {
        let held = inv.held.clone();
        for p in &mut inv.programs {
            let mut own = Vec::new();
            match p.kind.as_str() {
                "shell" => own.push(format!(
                    "it is part of the {OS_NAME} shell of this desktop ({})",
                    ctx.shell_label("")
                )),
                "deb" => {
                    for name in &p.packages {
                        if let Some(w) = self.why(name) {
                            if p.packages.len() == 1 {
                                own.push(w.to_string());
                            } else {
                                own.push(format!("{name}: {w}"));
                            }
                        }
                    }
                    for name in &p.packages {
                        let bare = name.split(':').next().unwrap_or(name);
                        if held.contains(name) || held.contains(bare) {
                            own.push(format!(
                                "{name} is on hold (apt-mark hold): held packages are never touched"
                            ));
                        }
                    }
                }
                "folder" | "appimage" => {
                    if let Some(w) = self.why_path(&p.path) {
                        own.push(w.to_string());
                    }
                }
                "snap" if p.system => {
                    own.push("a base of the snap system; other snaps need it".to_string());
                }
                _ => {}
            }
            for r in own {
                if !p.protected.contains(&r) {
                    p.protected.push(r);
                }
            }
            if p.tool && !p.protected.is_empty() {
                p.tool = false;
                p.system = true;
            }
        }
    }

    pub fn summary(&self) -> Value {
        json!({
            "patterns": self.patterns.len(),
            "paths": self.paths.len(),
            "packages": self.static_pkgs.len() + self.session_pkgs.len(),
            "from": {
                "list": self.src_list,
                "essential": self.src_essential,
                "session": self.src_session,
                "shell": self.src_shell,
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Formatting helpers (delegating to `crate::region`, matching `nfua_common.fmt`)
// ---------------------------------------------------------------------------

pub fn fmt_size(bytes: u64) -> String {
    crate::region::fmt_size(bytes)
}

pub fn fmt_date(ts: i64) -> String {
    crate::region::fmt_date(ts)
}

pub fn fmt_num(n: usize) -> String {
    crate::region::fmt_num(n)
}

#[cfg(test)]
mod chaos_tests {
    use super::*;

    #[test]
    fn apt_items_survive_truncated_and_odd_lines() {
        // Used to panic: '(' as the very last byte sliced text[len..len-1].
        assert_eq!(parse_apt_items("foo ("), vec![("foo".to_string(), vec![String::new()])]);
        let r = parse_apt_items("foo (1.0, 2.0");
        assert_eq!(r, vec![("foo".to_string(), vec!["1.0".to_string(), "2.0".to_string()])]);
        for odd in ["", "(", ")", "((((", ",,, ,", "(a)(b", "ґанок:amd64 (1.0, 2.0)", "\u{0}"] {
            let _ = parse_apt_items(odd);
        }
        let ok = parse_apt_items("a:amd64 (1.0, 2.0), b (3 (x), 4)");
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].1, vec!["1.0".to_string(), "2.0".to_string()]);
    }

    #[test]
    fn apt_stamp_rejects_malformed_input() {
        assert!(parse_apt_stamp("2026-12-04  10:11:12").is_some());
        for bad in ["", "2026-12-04", "2026-13-04 10:11:12", "x-y-z a:b:c", "2026-12 10:11", "-- ::"] {
            assert_eq!(parse_apt_stamp(bad), None, "{bad:?}");
        }
        // Huge numbers must not overflow.
        let _ = parse_apt_stamp("2147483647-12-31 2147483647:2147483647:2147483647");
    }

    #[test]
    fn dpkg_status_parser_survives_garbage() {
        for junk in [
            "",
            "\n\n\n",
            "Package:\n",
            "Package: a\nStatus: install ok installed\nInstalled-Size: notanumber\n",
            "Status: install ok installed\n\nVersion: 1\n",
            " continuation without field\n:\n::::\n",
            "Package: ґ\u{fffd}\nStatus: install ok installed\nVersion: \n",
        ] {
            let _ = parse_dpkg_status_text(junk);
        }
    }

    #[test]
    fn size_and_appimage_version_parsers_are_total() {
        assert_eq!(parse_size_text("1,5 MB"), Some(1_500_000));
        assert_eq!(parse_size_text("12\u{a0}kB"), Some(12_000));
        for bad in ["", "MB", "12", "x MB", "1 parsecs"] {
            assert_eq!(parse_size_text(bad), None, "{bad:?}");
        }
        assert_eq!(extract_appimage_version("Tool-v1.2.3-x86_64.AppImage"), "1.2.3");
        for odd in ["", "-", "_v", "ґ-1.0", "a-ґ.1", "-v.", "x_9"] {
            let _ = extract_appimage_version(odd);
        }
    }

    #[test]
    fn test_boot_critical_protection_and_home_appimage_restriction() {
        let base = env::temp_dir().join(format!("nfua-prog-laser35-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let home = base.join("home");
        fs::create_dir_all(root.join("var/lib/dpkg")).unwrap();
        fs::create_dir_all(home.join("ProjectsRepo/sub")).unwrap();
        fs::create_dir_all(home.join("Applications/GoodApp")).unwrap();
        fs::write(home.join("MyTool.AppImage"), b"\x7fELF\x00\x00\x00\x00AI\x00").unwrap();
        fs::write(home.join("ProjectsRepo/sub/run.sh"), b"#!/bin/sh\n").unwrap();

        // Boot-critical packages present in BUILTIN_PROTECTED
        let mut status = String::new();
        for pkg in [
            "cryptsetup",
            "cryptsetup-initramfs",
            "dmsetup",
            "lvm2",
            "mdadm",
            "btrfs-progs",
            "zfs-initramfs",
        ] {
            status.push_str(&format!(
                "Package: {pkg}\nStatus: install ok installed\nPriority: optional\nArchitecture: amd64\nVersion: 1.0\nDescription: boot critical\n\n"
            ));
        }
        fs::write(root.join("var/lib/dpkg/status"), status).unwrap();

        let ctx = EnvCtx {
            root: root.to_string_lossy().into_owned(),
            bin: String::new(),
            home: home.to_string_lossy().into_owned(),
            shell_dir: home.join(".local/share/nfua/shell").to_string_lossy().into_owned(),
            xdg_config_home: home.join(".config").to_string_lossy().into_owned(),
            xdg_data_home: home.join(".local/share").to_string_lossy().into_owned(),
        };
        assert!(ctx.is_sandbox());
        // Reject "/" and system bin in sandbox validation
        let mut bad_root = ctx.clone();
        bad_root.root = "/.".into();
        assert!(!bad_root.is_sandbox());
        let mut bad_bin = ctx.clone();
        bad_bin.bin = "/usr/bin".into();
        assert!(!bad_bin.is_sandbox());

        let (inv, _prot) = scan_with_index(&ctx, false);
        let prot = Protection::build(&ctx, &inv);
        for pkg in [
            "cryptsetup",
            "cryptsetup-initramfs",
            "dmsetup",
            "lvm2",
            "mdadm",
            "btrfs-progs",
            "zfs-initramfs",
        ] {
            assert!(prot.why(pkg).is_some(), "{pkg} must be protected");
        }

        // $HOME top-level scan only permits AppImage files, never arbitrary $HOME subdirs.
        let places = Places::new(&ctx);
        assert_eq!(
            places.program_folder(home.join("ProjectsRepo/sub/run.sh").to_str().unwrap()),
            None
        );
        assert!(places
            .program_folder(home.join("MyTool.AppImage").to_str().unwrap())
            .is_some());
        assert!(places
            .program_folder(home.join("Applications/GoodApp/app").to_str().unwrap())
            .is_some());

        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod pruned_tests {
    use super::*;

    #[test]
    fn pruned_kernel_history_rows() {
        let text = r#"{"time": 1796900040.5, "removed": ["linux-image-7.0.0-42-generic", "linux-modules-7.0.0-42-generic", "linux-image-7.0.14-nfua2"], "bytes": 951230464, "auto": true}
not json
{"time": 1, "removed": ["linux-modules-7.0.0-30-generic"], "bytes": 0}
"#;
        let rows = pruned_kernel_rows(text, "en");
        assert_eq!(rows.len(), 1, "a row without kernel images is leftovers only");
        assert_eq!(rows[0].name, "Removed old kernels (7.0.0-42-generic, 7.0.14-nfua2)");
        assert_eq!(rows[0].version, "951 MB");
        assert_eq!(rows[0].when, Some(1796900040));
        assert_eq!(rows[0].installed_by, "NFUA OS");
        let uk = pruned_kernel_rows(text, "uk");
        assert_eq!(uk[0].name, "Видалено старі ядра (7.0.0-42-generic, 7.0.14-nfua2)");
    }
}
