//! Application (`.desktop`) & Settings catalog + `recently-used.xbel` + Start Menu usage
//! mirroring `nfua-search/catalog.py`.
//!
//! Scans XDG application directories (`$XDG_DATA_HOME/applications`, Flatpak exports,
//! `$XDG_DATA_DIRS/applications`), parses `.desktop` files honouring `OnlyShowIn`,
//! `NotShowIn`, `NoDisplay`, `Hidden`, `TryExec`, `X-NFUA-Search`, localized `uk`
//! fields, and `[Desktop Action ...]` jump-list actions, and merges NFUA OS settings entries.

use crate::config::env_override;
use crate::textutil::{fold, split_words, translit};
use nfua_common_rs::paths;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Instant, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct DesktopAction {
    pub name: String,
    pub argv: Vec<String>,
    pub icon: String,
}

#[derive(Debug, Clone)]
pub struct CatalogItem {
    pub item_type: String, // "app" | "setting"
    pub key: String,
    pub name: String,
    pub nfold: String,
    pub words: Vec<String>,
    pub generic: String,
    pub comment: String,
    pub kfold: Vec<String>,
    pub kwords: Vec<String>,
    pub argv: Vec<String>,
    pub icon: String,
    pub desktop: String,
    pub terminal: bool,
    pub actions: Vec<DesktopAction>,
}

impl CatalogItem {
    pub fn to_json(&self) -> Value {
        let sub = if !self.generic.is_empty() {
            &self.generic
        } else {
            &self.comment
        };
        let actions_json: Vec<Value> = self
            .actions
            .iter()
            .map(|a| {
                json!({
                    "name": a.name,
                    "argv": a.argv,
                    "icon": a.icon,
                })
            })
            .collect();
        json!({
            "type": self.item_type,
            "key": self.key,
            "name": self.name,
            "sub": sub,
            "icon": self.icon,
            "argv": self.argv,
            "desktop": self.desktop,
            "terminal": self.terminal,
            "actions": actions_json,
        })
    }
}

/// Ordered XDG `.desktop` application directories (user first, Flatpak exports, then system).
pub fn app_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let data_home = paths::xdg_base(paths::XdgKind::Data);
    dirs.push(data_home.join("applications"));

    let user_flatpak = data_home.join("flatpak/exports/share/applications");
    if !dirs.contains(&user_flatpak) {
        dirs.push(user_flatpak);
    }

    let xdg_data_dirs_env = env::var("XDG_DATA_DIRS").ok().filter(|s| !s.is_empty());
    let explicit_xdg = xdg_data_dirs_env.is_some();
    let data_dirs = xdg_data_dirs_env.unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for part in data_dirs.split(':') {
        if !part.is_empty() {
            let p = PathBuf::from(part).join("applications");
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }

    // Include system Flatpak exports on real desktops (when XDG_DATA_DIRS is not overridden by a test sandbox)
    if !explicit_xdg {
        let sys_flatpak = PathBuf::from("/var/lib/flatpak/exports/share/applications");
        if sys_flatpak.is_dir() && !dirs.contains(&sys_flatpak) {
            dirs.push(sys_flatpak);
        }
    }
    dirs
}

fn current_desktops() -> HashSet<String> {
    env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_else(|_| "XFCE".into())
        .split(':')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn unescape_desktop_val(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

const MAX_DESKTOP_FILE_BYTES: u64 = 512 * 1024;

fn read_regular_nonblock_bounded(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_path` is valid NUL-terminated; O_NONBLOCK avoids hanging on FIFOs/pipes.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is a newly opened valid file descriptor.
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::with_capacity((meta.len().min(cap) as usize).min(65536));
    file.take(cap).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn parse_desktop_groups(path: &Path) -> HashMap<String, HashMap<String, String>> {
    let Some(bytes) = read_regular_nonblock_bounded(path, MAX_DESKTOP_FILE_BYTES) else {
        return HashMap::new();
    };
    let raw = String::from_utf8_lossy(&bytes);
    let mut groups: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut cur: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            let grp = trimmed[1..trimmed.len() - 1].to_string();
            groups.entry(grp.clone()).or_default();
            cur = Some(grp);
            continue;
        }
        if let Some(ref grp) = cur {
            if let Some((k, v)) = trimmed.split_once('=') {
                if let Some(map) = groups.get_mut(grp) {
                    map.entry(k.trim_end().to_string())
                        .or_insert_with(|| unescape_desktop_val(v.trim_start()));
                }
            }
        }
    }
    groups
}

fn is_true(v: Option<&String>) -> bool {
    v.map(|s| s.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn split_semi(v: Option<&String>) -> Vec<String> {
    v.map(|s| {
        s.split(';')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

fn split_shell_words(exec: &str) -> Vec<String> {
    let mut argv = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    for ch in exec.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            continue;
        }
        match quote {
            Some(q) if ch == q => quote = None,
            Some('"') if ch == '\\' => esc = true,
            Some(_) => cur.push(ch),
            None => match ch {
                '\\' => esc = true,
                '"' | '\'' => quote = Some(ch),
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        argv.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            },
        }
    }
    if !cur.is_empty() {
        argv.push(cur);
    }
    argv
}

fn strip_inline_field_codes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('%') => {
                    chars.next();
                    out.push('%');
                }
                Some(
                    'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm' | 'k',
                ) => {
                    chars.next();
                }
                _ => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn parse_exec_argv(exec: &str, name: &str, icon: &str, path: &str) -> Vec<String> {
    let parts = split_shell_words(exec);
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        match p.as_str() {
            "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            "%i" => {
                if !icon.is_empty() {
                    out.push("--icon".into());
                    out.push(icon.to_string());
                }
            }
            "%c" => out.push(name.to_string()),
            "%k" => out.push(path.to_string()),
            _ => {
                let cleaned = strip_inline_field_codes(&p);
                if !cleaned.is_empty() {
                    out.push(cleaned);
                }
            }
        }
    }
    while out.last().map(String::as_str) == Some("--") {
        out.pop();
    }
    out
}

fn executable_exists_in(
    prog: &str,
    home: &Path,
    exe_dir: Option<&Path>,
    path_var: &str,
) -> bool {
    if prog.is_empty() {
        return false;
    }
    let p = Path::new(prog);
    if p.is_absolute() {
        return p.is_file();
    }
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    search_dirs.push(home.join(".local/bin"));
    if let Some(ed) = exe_dir {
        let pb = ed.to_path_buf();
        if !search_dirs.contains(&pb) {
            search_dirs.push(pb);
        }
    }
    for dir in path_var.split(':').filter(|d| !d.is_empty()) {
        let pb = PathBuf::from(dir);
        if !search_dirs.contains(&pb) {
            search_dirs.push(pb);
        }
    }
    for d in ["/usr/local/bin", "/usr/bin", "/bin"] {
        let pb = PathBuf::from(d);
        if !search_dirs.contains(&pb) {
            search_dirs.push(pb);
        }
    }
    for dir in search_dirs {
        if dir.join(prog).is_file() {
            return true;
        }
    }
    false
}

fn executable_exists(prog: &str) -> bool {
    let home = paths::home_dir();
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from));
    let path_var = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    executable_exists_in(prog, &home, exe_dir.as_deref(), &path_var)
}

fn program_exists(argv: &[String]) -> bool {
    let mut slice: Vec<&str> = argv.iter().map(String::as_str).collect();
    if let Some(&first) = slice.first() {
        let base = Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first);
        if base == "env" {
            slice = slice
                .into_iter()
                .skip(1)
                .filter(|t| !t.contains('=') && !t.starts_with('-'))
                .collect();
        }
    }
    let Some(&prog) = slice.first() else {
        return true;
    };
    let prog_base = Path::new(prog)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(prog);
    if (prog_base.starts_with("python") || prog_base == "bash" || prog_base == "sh")
        && slice.len() > 1
    {
        let script = slice[1];
        if Path::new(script).is_absolute() && (script.ends_with(".py") || script.ends_with(".sh")) {
            return Path::new(script).exists();
        }
    }
    executable_exists(prog)
}

#[allow(clippy::too_many_arguments)]
fn make_item(
    item_type: &str,
    key: String,
    name: String,
    generic: String,
    comment: String,
    mut keywords: Vec<String>,
    argv: Vec<String>,
    icon: String,
    desktop: String,
    terminal: bool,
    actions: Vec<DesktopAction>,
) -> CatalogItem {
    let binary = argv
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();

    if !generic.is_empty() {
        keywords.push(generic.clone());
    }
    if !binary.is_empty()
        && !matches!(
            binary.as_str(),
            "env" | "sh" | "bash" | "python3" | "flatpak" | "snap"
        )
    {
        keywords.push(binary.clone());
    }
    let nfold = fold(&name);
    let tr = translit(&name);
    if tr != nfold && !tr.is_empty() {
        keywords.push(tr);
    }
    let kfold: Vec<String> = keywords.iter().map(|k| fold(k)).collect();
    let kwords: Vec<String> = keywords.iter().flat_map(|k| split_words(k)).collect();
    let words = split_words(&name);

    CatalogItem {
        item_type: item_type.to_string(),
        key,
        name,
        nfold,
        words,
        generic,
        comment,
        kfold,
        kwords,
        argv,
        icon,
        desktop,
        terminal,
        actions,
    }
}

const RETIRED_SETTINGS: &[&str] = &["xfce4-power-manager-settings"];

const SEARCHABLE_NODISPLAY: &[&str] = &[
    "nfua-sysprop-env",
    "nfua-sysprop-advanced",
    "nfua-restore-create",
];

const ALIAS_AS_SETTING: &[&str] = &[
    "pavucontrol",
    "nm-connection-editor",
    "blueman-manager",
    "system-config-printer",
    "qt6ct",
    "qt5ct",
    "nfua-startup",
    "nfua-tray",
    "xfce4-about",
    "gnome-disks",
    "lightdm-gtk-greeter-settings",
    "software-properties-gtk",
    "nvidia-settings",
];

fn settings_alias(binary: &str) -> Option<(Option<&'static str>, &'static str)> {
    match binary {
        "xfce4-display-settings" => Some((
            Some("Display settings"),
            "resolution refresh rate hz monitor screen scale scaling dpi orientation multiple displays",
        )),
        "xfce4-mouse-settings" => Some((
            Some("Mouse settings"),
            "pointer cursor speed touchpad scroll buttons",
        )),
        "xfce4-keyboard-settings" => Some((
            Some("Keyboard settings"),
            "shortcuts hotkeys layout language repeat delay typing",
        )),
        "xfce4-appearance-settings" => Some((
            Some("Themes and related settings"),
            "theme colors fonts icons dark mode appearance personalization style",
        )),
        "xfdesktop-settings" => Some((
            Some("Background settings"),
            "wallpaper desktop background picture slideshow personalization icons",
        )),
        "xfwm4-settings" => Some((
            Some("Window Manager"),
            "title bar window borders focus snap keyboard window shortcuts",
        )),
        "xfwm4-tweaks-settings" => Some((
            Some("Window Manager Tweaks"),
            "compositor transparency shadows vsync cycling alt tab placement",
        )),
        "xfwm4-workspace-settings" => Some((Some("Workspaces"), "virtual desktops task view")),
        "nfua-power" => Some((
            Some("Power Options"),
            "power plan sleep screen off display turn off power button powercfg balanced power saver",
        )),
        "xfce4-session-settings" => Some((
            Some("Session and Startup"),
            "startup apps autostart login logout saved session",
        )),
        "xfce4-mime-settings" => Some((
            Some("Default apps"),
            "default programs file associations open with browser mail choose default",
        )),
        "xfce4-settings-manager" => Some((
            Some("Settings"),
            "control panel all settings system preferences",
        )),
        "xfce4-settings-editor" => Some((Some("Settings Editor"), "xfconf advanced")),
        "xfce4-accessibility-settings" => Some((
            Some("Ease of Access settings"),
            "accessibility sticky keys mouse keys narrator magnifier",
        )),
        "xfce4-notifyd-config" => Some((
            Some("Notifications & actions"),
            "notification settings toasts do not disturb",
        )),
        "xfce4-screensaver-preferences" => {
            Some((Some("Lock screen settings"), "screen saver lock screen timeout"))
        }
        "xfce4-color-settings" => Some((Some("Color management"), "color profile icc calibration")),
        "thunar-volman-settings" => Some((
            Some("AutoPlay settings"),
            "removable drives usb autoplay media cameras",
        )),
        "xfce4-clipman-settings" => Some((Some("Clipboard settings"), "clipboard history")),
        "pavucontrol" => Some((
            Some("Sound settings"),
            "volume audio speakers microphone output input device mixer playback recording",
        )),
        "nm-connection-editor" => Some((
            Some("Network connections"),
            "wifi wi-fi ethernet vpn network adapter ip address dns proxy internet",
        )),
        "blueman-manager" => Some((
            Some("Bluetooth & other devices"),
            "bluetooth pair device headphones",
        )),
        "system-config-printer" => Some((
            Some("Printers & scanners"),
            "printer add printer print queue",
        )),
        "qt6ct" => Some((Some("Qt6 Settings"), "qt theme fonts style")),
        "qt5ct" => Some((Some("Qt5 Settings"), "qt theme fonts style")),
        "lightdm-gtk-greeter-settings" => Some((
            Some("Sign-in screen settings"),
            "login screen greeter lightdm",
        )),
        "gnome-disks" => Some((Some("Disks"), "partitions format drive disks storage")),
        "gparted" => Some((
            Some("Disk Management (GParted)"),
            "partitions format drive disks storage",
        )),
        "software-properties-gtk" => Some((
            Some("Software & Updates"),
            "repositories drivers updates sources",
        )),
        "nvidia-settings" => Some((
            Some("NVIDIA Control Panel"),
            "graphics gpu display driver gsync vsync",
        )),
        "xfce4-about" => Some((
            Some("About your PC"),
            "system information version specs about",
        )),
        "nfua-startup" => Some((
            Some("Startup apps"),
            "autoruns autostart startup programs login items msconfig",
        )),
        "nfua-tray" => Some((
            Some("Notification Area Icons"),
            "tray icons taskbar corner system icons",
        )),
        "nfua-taskmgr" => Some((
            None,
            "task manager processes performance taskmgr services startup app history resource monitor",
        )),
        "nfua-eventviewer" => Some((None, "event viewer logs errors journal eventvwr")),
        "timeshift-launcher" => Some((None, "system restore backup restore point snapshot")),
        "nfua-restore" => Some((
            None,
            "rstrui system restore restore point restore points system protection",
        )),
        "nfua-terminal" => Some((
            None,
            "cmd command prompt console terminal shell bash cli prompt",
        )),
        "nfua-explorer" => Some((
            None,
            "file explorer files folders this pc computer drives my computer",
        )),
        "nfua-settings" => Some((
            None,
            "settings control panel preferences system display audio network update",
        )),
        "nfua-calc" => Some((None, "calculator calc math hex converter")),
        "nfua-notepad" => Some((None, "notepad text editor notes txt")),
        "nfua-paint" => Some((None, "paint mspaint draw image editor crop picture")),
        "nfua-snip" => Some((None, "snip snipping tool screenshot capture screen")),
        "nfua-sound" => Some((None, "sound audio speakers volume mixer microphone mmsys")),
        "nfua-devmgr" => Some((None, "device manager devmgmt hardware drivers gpu")),
        "nfua-diskmgmt" => Some((None, "disk management diskmgmt partition format volume drive")),
        "nfua-services" => Some((None, "services services.msc systemd daemons")),
        "nfua-regedit" => Some((None, "registry editor regedit config keys")),
        "nfua-sysprop" => Some((None, "system properties sysdm environment variables path computer name")),
        "nfua-msinfo" => Some((None, "system information msinfo32 specs hardware cpu gpu ram bios")),
        "nfua-programs" => Some((None, "programs and features add remove uninstall apps appwiz")),
        "nfua-firewall" => Some((None, "firewall security ports ufw wf.msc")),
        "nfua-clock" => Some((None, "clock timer stopwatch alarm")),
        "nfua-update" => Some((None, "update upgrade system update check for updates")),
        "nfua-games" => Some((None, "games game library steam proton launch")),
        "nfua-syscheck" => Some((None, "syscheck stress test health benchmark burn")),
        "nfua-cleanup" => Some((None, "disk cleanup clean space cache temp")),
        "nfua-photoviewer" => Some((None, "photos photo viewer image gallery picture")),
        "nfua-compmgmt" => Some((None, "computer management compmgmt.msc mmc admin tools")),
        "nfua-accounts" => Some((None, "user accounts users password autologin netplwiz")),
        "galculator" => Some((None, "calculator calc")),
        "xfce4-taskmanager" => Some((None, "task manager processes")),
        "xfce4-terminal" => Some((None, "command prompt cmd console terminal")),
        "xfce4-appfinder" => Some((None, "run")),
        "baobab" => Some((None, "storage disk usage space")),
        _ => None,
    }
}

const BUILTIN_SETTINGS: &[(&str, &str, &str, &str, &str)] = &[
    (
        "set:display",
        "Display settings",
        "resolution refresh rate hz monitor screen scale scaling dpi orientation brightness",
        "nfua-settings --page display",
        "preferences-desktop-display",
    ),
    (
        "set:gpu-tuning",
        "GPU Tuning",
        "gpu tuning graphics vram floor clocks power limit watts powermizer anti jelly",
        "nfua-settings --page gpu-tuning",
        "video-display",
    ),
    (
        "set:sound",
        "Sound settings",
        "volume audio speakers microphone output input device mixer playback recording",
        "nfua-sound",
        "audio-volume-high",
    ),
    (
        "set:network",
        "Network & Internet",
        "wifi wi-fi ethernet vpn network adapter ip address dns proxy internet",
        "nfua-settings --page network",
        "network-workgroup",
    ),
    (
        "set:power",
        "Power Options",
        "power plan sleep screen off display turn off power button balanced",
        "nfua-power",
        "preferences-system-power",
    ),
    (
        "set:search-settings",
        "NFUA Search",
        "indexing options search settings index locations excluded folders rebuild index",
        "nfua-search",
        "system-search",
    ),
    (
        "set:personalization",
        "Themes and personalization",
        "theme colors fonts icons dark mode light mode wallpaper background",
        "nfua-settings --page personalization",
        "preferences-desktop-theme",
    ),
    (
        "set:date-time",
        "Date & time settings",
        "clock time zone timezone date format calendar",
        "nfua-settings --page date-time",
        "preferences-system-time",
    ),
    (
        "set:keyboard",
        "Keyboard settings",
        "shortcuts hotkeys layout language repeat delay typing",
        "nfua-settings --page keyboard",
        "preferences-desktop-keyboard",
    ),
    (
        "set:mouse",
        "Mouse & touchpad settings",
        "pointer cursor speed touchpad scroll buttons sensitivity polling",
        "nfua-settings --page mouse",
        "preferences-desktop-peripherals",
    ),
];

fn find_settings_bin() -> Option<String> {
    if let Some(override_bin) = env_override("SETTINGS_BIN") {
        return (!override_bin.is_empty()).then_some(override_bin);
    }
    if cfg!(test) {
        return None;
    }
    let local_bin = paths::home_dir().join(".local/bin/nfua-settings");
    if local_bin.is_file() {
        return Some(local_bin.to_string_lossy().into_owned());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("nfua-settings");
            if sibling.is_file() {
                return Some(sibling.to_string_lossy().into_owned());
            }
        }
    }
    for dir in std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
    {
        let cand = dir.join("nfua-settings");
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

/// Query `nfua-settings --list-pages --json` (auto-discovered on PATH or via `NFUA_SEARCH_SETTINGS_BIN`).
fn load_external_settings_pages() -> Vec<CatalogItem> {
    let Some(exe) = find_settings_bin() else {
        return Vec::new();
    };
    if !Path::new(&exe).is_file() {
        return Vec::new();
    }
    let Ok(out) = Command::new(&exe)
        .args(["--list-pages", "--json"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let arr = val
        .as_array()
        .or_else(|| val.get("pages").and_then(Value::as_array));
    let Some(pages) = arr else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for pg in pages {
        let Some(name) = pg.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(title) = pg
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let group = pg.get("group").and_then(Value::as_str).unwrap_or("");
        let mut kws = Vec::new();
        if let Some(al) = pg.get("aliases").and_then(Value::as_array) {
            for a in al.iter().filter_map(Value::as_str) {
                if !a.is_empty() {
                    kws.push(a.to_string());
                }
            }
        }
        if let Some(k) = pg.get("keywords").and_then(Value::as_str) {
            if !k.is_empty() {
                kws.push(k.to_string());
            }
        } else if let Some(karr) = pg.get("keywords").and_then(Value::as_array) {
            for k in karr.iter().filter_map(Value::as_str) {
                if !k.is_empty() {
                    kws.push(k.to_string());
                }
            }
        }
        if !group.is_empty() {
            kws.push(group.to_string());
        }
        kws.push("settings".into());
        let argv = pg
            .get("exec")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![exe.clone(), "--page".into(), name.to_string()]);
        let icon = pg
            .get("icon")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                pg.get("icon_file")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("preferences-system")
            .to_string();
        let generic = if group.is_empty() {
            "Settings".to_string()
        } else {
            format!("{group} settings")
        };
        items.push(make_item(
            "setting",
            format!("set:page:{name}"),
            title.to_string(),
            generic,
            String::new(),
            kws,
            argv,
            icon,
            String::new(),
            false,
            Vec::new(),
        ));
    }
    items
}

/// In-memory catalog of installed apps + settings pages.
#[derive(Debug, Default)]
pub struct Catalog {
    pub items: Vec<CatalogItem>,
    pub by_key: HashMap<String, usize>,
    pub app_count: usize,
    pub setting_count: usize,
}

impl Catalog {
    pub fn load() -> Self {
        let mut cat = Self::default();
        cat.reload();
        cat
    }

    pub fn reload(&mut self) {
        let desks = current_desktops();
        let mut seen = HashSet::new();
        let mut items = Vec::new();

        for dir in app_dirs() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".desktop"))
                .collect();
            names.sort();

            for fn_name in names {
                if !seen.insert(fn_name.clone()) {
                    continue;
                }
                let stem = fn_name.strip_suffix(".desktop").unwrap_or(&fn_name);
                let path = dir.join(&fn_name);
                let groups = parse_desktop_groups(&path);
                let Some(e) = groups.get("Desktop Entry") else {
                    continue;
                };
                if e.get("Type").map(String::as_str).unwrap_or("Application") != "Application"
                    || is_true(e.get("Hidden"))
                {
                    continue;
                }
                let only = split_semi(e.get("OnlyShowIn"));
                if !only.is_empty() && !only.iter().any(|d| desks.contains(d)) {
                    continue;
                }
                let never = split_semi(e.get("NotShowIn"));
                if never.iter().any(|d| desks.contains(d)) {
                    continue;
                }
                let Some(mut name) = e.get("Name").filter(|s| !s.is_empty()).cloned() else {
                    continue;
                };
                let Some(exec) = e.get("Exec").filter(|s| !s.is_empty()).cloned() else {
                    continue;
                };
                if let Some(te) = e.get("TryExec").filter(|s| !s.is_empty()) {
                    if !executable_exists(te) {
                        continue;
                    }
                }
                let cats: HashSet<String> = split_semi(e.get("Categories")).into_iter().collect();
                let mut is_setting = is_true(e.get("X-XFCE-SettingsDialog"))
                    || cats.contains("X-XFCE-SettingsDialog")
                    || (cats.contains("Settings") && cats.iter().any(|c| c.contains("XFCE")));
                let searchable = is_true(e.get("X-NFUA-Search"));
                let is_nodisplay_ok = SEARCHABLE_NODISPLAY.contains(&stem);
                if is_true(e.get("NoDisplay")) && !is_setting && !searchable && !is_nodisplay_ok {
                    continue;
                }

                let icon = e.get("Icon").cloned().unwrap_or_default();
                let path_str = path.to_string_lossy().into_owned();
                let argv = parse_exec_argv(&exec, &name, &icon, &path_str);
                if argv.is_empty() || !program_exists(&argv) {
                    continue;
                }
                let binary = argv
                    .first()
                    .and_then(|s| Path::new(s).file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if RETIRED_SETTINGS.contains(&binary) {
                    continue;
                }

                let mut generic = e.get("GenericName").cloned().unwrap_or_default();
                let comment = e.get("Comment").cloned().unwrap_or_default();
                let mut keywords = if is_nodisplay_ok {
                    Vec::new()
                } else {
                    split_semi(e.get("Keywords"))
                };
                // Add localized Ukrainian names/keywords for seamless bilingual (EN + UK) search
                for loc in ["uk"] {
                    for prefix in ["Name", "GenericName"] {
                        let k = format!("{prefix}[{loc}]");
                        if let Some(val) = e.get(&k).filter(|s| !s.is_empty()) {
                            keywords.push(val.clone());
                        }
                    }
                    let kk = format!("Keywords[{loc}]");
                    keywords.extend(split_semi(e.get(&kk)));
                }
                if !is_nodisplay_ok {
                    if let Some((alias_name, alias_kw)) = settings_alias(binary) {
                        keywords.push(alias_kw.to_string());
                        if let Some(an) = alias_name {
                            if is_setting || ALIAS_AS_SETTING.contains(&binary) {
                                if fold(an) != fold(&name) {
                                    keywords.push(name.clone());
                                }
                                is_setting = true;
                                if generic.is_empty() {
                                    generic = name;
                                }
                                name = an.to_string();
                            }
                        }
                    }
                }

                let mut actions = Vec::new();
                for act_id in split_semi(e.get("Actions")) {
                    let grp_key = format!("Desktop Action {act_id}");
                    if let Some(ag) = groups.get(&grp_key) {
                        if let (Some(aname), Some(aexec)) = (
                            ag.get("Name").filter(|s| !s.is_empty()),
                            ag.get("Exec").filter(|s| !s.is_empty()),
                        ) {
                            let aargv = parse_exec_argv(aexec, &name, &icon, &path_str);
                            if !aargv.is_empty() {
                                actions.push(DesktopAction {
                                    name: aname.clone(),
                                    argv: aargv,
                                    icon: ag.get("Icon").cloned().unwrap_or_default(),
                                });
                            }
                        }
                    }
                }

                let terminal = is_true(e.get("Terminal"));
                let item_type = if is_setting { "setting" } else { "app" };
                let key_prefix = if is_setting { "set" } else { "app" };
                let key = format!("{key_prefix}:{fn_name}");
                items.push(make_item(
                    item_type,
                    key,
                    name,
                    generic,
                    comment,
                    keywords,
                    argv,
                    icon,
                    path_str,
                    terminal,
                    actions,
                ));
            }
        }

        // Optional external nfua-settings pages (when NFUA_SEARCH_SETTINGS_BIN is set)
        let ext_pages = load_external_settings_pages();
        if !ext_pages.is_empty() {
            let page_names: HashSet<String> = ext_pages.iter().map(|p| p.nfold.clone()).collect();
            items.retain(|it| {
                !(it.item_type == "setting"
                    && !it.key.starts_with("set:page:")
                    && page_names.contains(&it.nfold))
            });
            items.extend(ext_pages);
        }

        // Built-in NFUA OS settings pages (deduplicated by key and folded title).
        let existing_keys: HashSet<String> = items.iter().map(|i| i.key.clone()).collect();
        let existing_setting_names: HashSet<String> = items
            .iter()
            .filter(|i| i.item_type == "setting")
            .map(|i| i.nfold.clone())
            .collect();
        for &(key, name, kw_str, cmd, icon) in BUILTIN_SETTINGS {
            if existing_keys.contains(key) || existing_setting_names.contains(&fold(name)) {
                continue;
            }
            let kws: Vec<String> = kw_str.split_whitespace().map(String::from).collect();
            let argv: Vec<String> = cmd.split_whitespace().map(String::from).collect();
            items.push(make_item(
                "setting",
                key.to_string(),
                name.to_string(),
                "System settings".into(),
                String::new(),
                kws,
                argv,
                icon.to_string(),
                String::new(),
                false,
                Vec::new(),
            ));
        }

        items.sort_by(|a, b| a.nfold.cmp(&b.nfold));

        let mut by_key = HashMap::with_capacity(items.len());
        let mut app_count = 0;
        let mut setting_count = 0;
        for (idx, it) in items.iter().enumerate() {
            by_key.insert(it.key.clone(), idx);
            if it.item_type == "app" {
                app_count += 1;
            } else {
                setting_count += 1;
            }
        }
        self.items = items;
        self.by_key = by_key;
        self.app_count = app_count;
        self.setting_count = setting_count;
    }

    pub fn get(&self, key: &str) -> Option<&CatalogItem> {
        self.by_key.get(key).and_then(|&i| self.items.get(i))
    }
}

// ----------------------------------------------------------------------------- GTK recently-used.xbel

struct XbelCache {
    path: PathBuf,
    mtime_ns: u128,
    checked: Instant,
    entries: Vec<(String, f64)>,
}

static XBEL_CACHE: Mutex<Option<XbelCache>> = Mutex::new(None);

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_iso_timestamp(s: &str) -> f64 {
    // Parse "YYYY-MM-DDTHH:MM:SS..." (UTC) into Unix epoch seconds.
    let base = s.trim().trim_end_matches('Z');
    let base = base.split('.').next().unwrap_or(base);
    let Some((date, time)) = base.split_once('T') else {
        return 0.0;
    };
    let dparts: Vec<i64> = date.split('-').filter_map(|p| p.parse().ok()).collect();
    let tparts: Vec<i64> = time.split(':').filter_map(|p| p.parse().ok()).collect();
    if dparts.len() != 3 || tparts.len() != 3 {
        return 0.0;
    }
    let (y, m, d) = (dparts[0], dparts[1], dparts[2]);
    let (hh, mm, ss) = (tparts[0], tparts[1], tparts[2]);
    // Range-check every field so a hostile `recently-used.xbel` stamp (e.g. a 19-digit year
    // or hour) can never overflow the i64 day / second arithmetic below.
    if !(0..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&d)
        || !(0..=24).contains(&hh)
        || !(0..=59).contains(&mm)
        || !(0..=60).contains(&ss)
    {
        return 0.0;
    }
    // Howard Hinnant civil-from-days inverse algorithm (UTC days since 1970-01-01)
    let yr = if m <= 2 { y - 1 } else { y };
    let era = yr.div_euclid(400);
    let yoe = yr - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days * 86_400 + hh * 3600 + mm * 60 + ss) as f64
}

fn extract_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let needle = format!("{attr}=\"");
    let pos = tag.find(&needle)?;
    let rest = &tag[pos + needle.len()..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn parse_xbel_file(path: &Path) -> Vec<(String, f64)> {
    let Ok(raw) = fs::read(path) else {
        return Vec::new();
    };
    let slice = &raw[..raw.len().min(8 << 20)];
    let text = String::from_utf8_lossy(slice);
    let mut map: HashMap<String, f64> = HashMap::new();
    let mut rest = text.as_ref();
    while let Some(pos) = rest.find("<bookmark ") {
        rest = &rest[pos + 10..];
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[..end];
        rest = &rest[end + 1..];
        let Some(href_raw) = extract_attr(tag, "href") else {
            continue;
        };
        let href = href_raw.replace("&amp;", "&");
        let Some(file_path) = href.strip_prefix("file://") else {
            continue;
        };
        let decoded = percent_decode(file_path);
        if decoded.is_empty() {
            continue;
        }
        let t_mod = extract_attr(tag, "modified")
            .map(parse_iso_timestamp)
            .unwrap_or(0.0);
        let t_vis = extract_attr(tag, "visited")
            .map(parse_iso_timestamp)
            .unwrap_or(0.0);
        let t = t_mod.max(t_vis);
        let entry = map.entry(decoded).or_insert(0.0);
        if t > *entry {
            *entry = t;
        }
    }
    let mut out: Vec<(String, f64)> = map.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

/// Read recently used local files from GTK's `$XDG_DATA_HOME/recently-used.xbel` (cached by mtime).
pub fn recent_xbel_files(limit: usize) -> Vec<(String, f64)> {
    let path = paths::xdg_base(paths::XdgKind::Data).join("recently-used.xbel");
    let now = Instant::now();
    if let Ok(guard) = XBEL_CACHE.lock() {
        if let Some(ref c) = *guard {
            if c.path == path && now.duration_since(c.checked).as_secs() < 5 {
                return c.entries.iter().take(limit).cloned().collect();
            }
        }
    }
    let mtime_ns = fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    if let Ok(mut guard) = XBEL_CACHE.lock() {
        if let Some(ref mut c) = *guard {
            if c.path == path && c.mtime_ns == mtime_ns {
                c.checked = now;
                return c.entries.iter().take(limit).cloned().collect();
            }
        }
        let entries = if mtime_ns > 0 {
            parse_xbel_file(&path)
        } else {
            Vec::new()
        };
        let out = entries.iter().take(limit).cloned().collect();
        *guard = Some(XbelCache {
            path,
            mtime_ns,
            checked: now,
            entries,
        });
        return out;
    }
    Vec::new()
}

// ----------------------------------------------------------------------------- Start Menu usage.json

struct MenuUsageCache {
    path: PathBuf,
    mtime_ns: u128,
    checked: Instant,
    counts: HashMap<String, f64>,
}

static MENU_USAGE_CACHE: Mutex<Option<MenuUsageCache>> = Mutex::new(None);

/// Read launch counts from Start Menu's `$XDG_CONFIG_HOME/nfua/startmenu/usage.json` (read-only).
pub fn startmenu_usage() -> HashMap<String, f64> {
    let path = paths::xdg_base(paths::XdgKind::Config).join("nfua/startmenu/usage.json");
    let now = Instant::now();
    if let Ok(guard) = MENU_USAGE_CACHE.lock() {
        if let Some(ref c) = *guard {
            if c.path == path && now.duration_since(c.checked).as_secs() < 10 {
                return c.counts.clone();
            }
        }
    }
    let mtime_ns = fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    if let Ok(mut guard) = MENU_USAGE_CACHE.lock() {
        if let Some(ref mut c) = *guard {
            if c.path == path && c.mtime_ns == mtime_ns {
                c.checked = now;
                return c.counts.clone();
            }
        }
        let mut counts = HashMap::new();
        if mtime_ns > 0 {
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                    for (k, v) in obj {
                        if let Some(fv) = v.as_f64() {
                            if fv.is_finite() && fv > 0.0 {
                                counts.insert(format!("app:{k}"), fv);
                            }
                        }
                    }
                }
            }
        }
        let out = counts.clone();
        *guard = Some(MenuUsageCache {
            path,
            mtime_ns,
            checked: now,
            counts,
        });
        return out;
    }
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_exec_argv_strips_field_codes() {
        assert_eq!(
            parse_exec_argv("/usr/bin/my-editor --new-window %U", "Ed", "icon", "/a.desktop"),
            vec!["/usr/bin/my-editor", "--new-window"]
        );
        assert_eq!(
            parse_exec_argv("\"my app\" --flag %i %c %f", "MyApp", "ed-icon", "/a.desktop"),
            vec!["my app", "--flag", "--icon", "ed-icon", "MyApp"]
        );
    }

    #[test]
    fn test_unescape_and_xbel_timestamp() {
        assert_eq!(unescape_desktop_val(r"Hello\sWorld\\Test"), "Hello World\\Test");
        assert!(parse_iso_timestamp("2026-12-01T12:00:00Z") > 1_700_000_000.0);
        // Hostile / malformed stamps are rejected without overflow panics.
        for bad in [
            "9223372036854775807-01-01T00:00:00Z",
            "2026-01-01T9223372036854775807:00:00Z",
            "2026-01-01T00:99:00Z",
            "2026-13-01T00:00:00",
            "",
            "T",
        ] {
            assert_eq!(parse_iso_timestamp(bad), 0.0, "{bad}");
        }
        assert_eq!(percent_decode("/tmp/hello%20world.txt"), "/tmp/hello world.txt");
    }

    #[test]
    fn test_executable_exists_finds_local_bin_and_current_exe_sibling() {
        let tmp = env::temp_dir().join(format!(
            "nfua-searchd-exec-exists-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let local_bin = tmp.join(".local/bin");
        let exe_dir = tmp.join("exe_dir");
        fs::create_dir_all(&local_bin).unwrap();
        fs::create_dir_all(&exe_dir).unwrap();
        fs::write(local_bin.join("nfua-calc"), "#!/bin/sh\n").unwrap();
        fs::write(exe_dir.join("nfua-sibling-tool"), "#!/bin/sh\n").unwrap();

        // Even when PATH omits ~/.local/bin (e.g. systemd user service), ~/.local/bin apps are found!
        assert!(executable_exists_in("nfua-calc", &tmp, None, "/usr/bin:/bin"));
        assert!(executable_exists_in(
            "nfua-sibling-tool",
            &tmp,
            Some(&exe_dir),
            "/usr/bin:/bin"
        ));
        assert!(!executable_exists_in(
            "definitely-nonexistent-nfua-bin-xyz",
            &tmp,
            Some(&exe_dir),
            "/usr/bin:/bin"
        ));

        let _ = fs::remove_dir_all(&tmp);
    }
}
