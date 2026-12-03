//! Complete 1:1 catalog of all 12 NFUA Settings categories, 66 sub-pages,
//! every setting item wired to `SETTINGS-MAP.md` backends, `--list-pages --json`,
//! and sub-millisecond instant search.

use serde_json::{json, Value};

use crate::backends::SettingBinding;

pub const PATCH_NOTES_URL: &str = "https://nfuaos.org/patches";

pub const COMMUNITY_LINKS: [(&str, &str, &str, &str); 5] = [
    ("website", "Website", "https://nfuaos.org", "NFUA OS home page and documentation"),
    ("patches", "Patch Notes", PATCH_NOTES_URL, "Release notes and recent updates"),
    ("github", "GitHub", "https://github.com/nfuaos", "Source repositories and development"),
    ("issues", "Report a Bug", "https://github.com/nfuaos/nfua-os/issues", "File an issue or track bug reports"),
    ("discord", "Discord", "https://nfuaos.org/discord", "Join the community chat and support"),
];

/// Exact 37 accent colour swatches matching `nfua-settings/iconlook.py` (9x4 + Pure Black).
pub const ACCENT_SWATCHES: [&str; 37] = [
    "#0078d7", "#0063b1", "#8e8cd8", "#6b69d6", "#8764b8", "#744da9", "#b146c2", "#881798", "#e3008c",
    "#bf0077", "#c30052", "#e81123", "#ea005e", "#d13438", "#ca5010", "#da3b01", "#ef6950", "#ff8c00",
    "#f7630c", "#ffb900", "#10893e", "#107c10", "#00cc6a", "#00b294", "#018574", "#038387", "#00b7c3",
    "#0099bc", "#2d7d9a", "#567c73", "#486860", "#498205", "#69797e", "#515c6b", "#4c4a48", "#7a7574",
    "#000000",
];

#[derive(Debug, Clone)]
pub struct CategoryDef {
    pub id: &'static str,
    pub title: &'static str,
    pub desc: &'static str,
    pub icon: &'static str,
}

#[derive(Debug, Clone)]
pub struct PageDef {
    pub id: &'static str,
    pub cat_id: &'static str,
    pub title: &'static str,
    pub icon: &'static str,
    pub aliases: &'static [&'static str],
    pub keywords: &'static str,
    pub hidden_in_nav: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteTone {
    Dim,
    Warn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomKind {
    ColourModePreview,
    UiStyleSelector,
    ModernPalettePicker,
    AccentPalette,
    LiveWallpapers,
    StartLayout,
    StartSize,
    UpdateCard,
    UpdateAutoOptions,
    AboutCommunityCard,
    DisplayInfo,
    DisplayBrightness,
    DisplayVrrAndGpu,
    AdvancedDisplay,
    AdvancedDisplayMode,
    AdvancedDisplayDriver,
    ProtonFrameCap,
    SoundControls,
    StorageDrives,
    FontSmoothing,
    InstalledApps,
    MouseControls,
    VisualEffectsLive,
    A11yKeyboardLive,
    AutoPlayToggle,
    BatteryLive,
    PerfMitigations,
    PerfMemoryZram,
    SigninAutologin,
    AccountsYourInfo,
    AccountsOtherUsers,
    DateTimeLive,
    RegionLive,
    LanguageLive,
    KeyboardLayoutsLive,
    DefaultAppsLive,
    DefaultAppsLock,
    NetworkStatusLive,
    SteamShaderPrecache,
    GameModeStatus,
    SmoothGaming,
    PresetsStatus,
    TouchpadLive,
    BluetoothLive,
    NotifSenders,
}

#[derive(Debug, Clone)]
pub enum ItemAction {
    OpenPage(&'static str),
    OpenClassicSystem,
    CopySpecs,
    Spawn(&'static str, &'static [&'static str]),
    UnhideStart,
}

#[derive(Debug, Clone)]
pub enum ItemKind {
    Header {
        desc: &'static str,
    },
    Note {
        tone: NoteTone,
    },
    Toggle {
        binding: SettingBinding,
    },
    Choice {
        options: Vec<(String, String)>,
        binding: SettingBinding,
    },
    Slider {
        min: i64,
        max: i64,
        step: i64,
        suffix: &'static str,
        binding: SettingBinding,
    },
    Number {
        min: i64,
        max: i64,
        step: i64,
        suffix: &'static str,
        binding: SettingBinding,
    },
    Text {
        placeholder: &'static str,
        binding: SettingBinding,
    },
    Value {
        text: String,
    },
    Button {
        button_text: &'static str,
        action: ItemAction,
    },
    Link {
        action: ItemAction,
    },
    Expander {
        desc: &'static str,
    },
    Custom {
        kind: CustomKind,
    },
}

#[derive(Debug, Clone)]
pub struct PageItem {
    pub key: &'static str,
    pub label: &'static str,
    pub desc: &'static str,
    pub stored: &'static str,
    pub reload: &'static str,
    pub keywords: &'static str,
    pub under: Option<&'static str>,
    pub kind: ItemKind,
}

impl PageItem {
    fn base(key: &'static str, label: &'static str, kind: ItemKind) -> Self {
        Self {
            key,
            label,
            desc: "",
            stored: "",
            reload: "",
            keywords: "",
            under: None,
            kind,
        }
    }
    fn desc(mut self, d: &'static str) -> Self {
        self.desc = d;
        self
    }
    fn stored(mut self, s: &'static str, r: &'static str) -> Self {
        self.stored = s;
        self.reload = r;
        self
    }
    fn kw(mut self, k: &'static str) -> Self {
        self.keywords = k;
        self
    }
    fn under(mut self, u: &'static str) -> Self {
        self.under = Some(u);
        self
    }
}

pub const CATEGORIES: [CategoryDef; 12] = [
    CategoryDef {
        id: "system",
        title: "System",
        desc: "Display, notifications, clipboard, performance",
        icon: "settings-system",
    },
    CategoryDef {
        id: "devices",
        title: "Devices",
        desc: "Printers, mouse, keyboard",
        icon: "settings-devices",
    },
    CategoryDef {
        id: "network",
        title: "Network & Internet",
        desc: "Status, adapters, addresses",
        icon: "settings-network",
    },
    CategoryDef {
        id: "personalisation",
        title: "Personalisation",
        desc: "Background, taskbar, Start, colours",
        icon: "settings-personalisation",
    },
    CategoryDef {
        id: "apps",
        title: "Apps",
        desc: "Default apps, startup, app options",
        icon: "settings-apps",
    },
    CategoryDef {
        id: "accounts",
        title: "Accounts",
        desc: "Sign-in options, automatic sign-in",
        icon: "settings-accounts",
    },
    CategoryDef {
        id: "time",
        title: "Time & language",
        desc: "Clock, region, languages, keyboards",
        icon: "settings-time-language",
    },
    CategoryDef {
        id: "gaming",
        title: "Gaming",
        desc: "Game Mode, latency, overlay, presets, controllers",
        icon: "settings-gaming",
    },
    CategoryDef {
        id: "accessibility",
        title: "Accessibility",
        desc: "Vision, voice & dictation, keyboard ease",
        icon: "settings-ease-of-access",
    },
    CategoryDef {
        id: "phone",
        title: "Phone",
        desc: "Phone Link, mobile notifications, paired devices",
        icon: "settings-phone",
    },
    CategoryDef {
        id: "search",
        title: "Search",
        desc: "Index locations, permissions",
        icon: "settings-search",
    },
    CategoryDef {
        id: "update",
        title: "Update & security",
        desc: "Updates are manual; local patches",
        icon: "settings-update",
    },
];

pub const PAGES: &[PageDef] = &[
    // --- System (13) ---
    PageDef { id: "display", cat_id: "system", title: "Display", icon: "page-display", aliases: &["system"], keywords: "brightness gsync compositor resolution monitor variable refresh rate scale hidpi", hidden_in_nav: false },
    PageDef { id: "advanced-display", cat_id: "system", title: "Advanced display", icon: "page-advanced-display", aliases: &["display-advanced", "advanceddisplay", "input-lag"], keywords: "advanced display monitor resolution refresh rate hz input lag latency vrr vsync frame cap fps", hidden_in_nav: false },
    PageDef { id: "nightlight", cat_id: "system", title: "Night light", icon: "page-display", aliases: &["nightlight-settings", "display-nightlight"], keywords: "night light blue light filter warm colour schedule sunset strength", hidden_in_nav: false },
    PageDef { id: "sound", cat_id: "system", title: "Sound", icon: "page-sound", aliases: &["audio", "volume"], keywords: "sound audio master volume mute speakers headphones output input microphone mixer", hidden_in_nav: false },
    PageDef { id: "powersleep", cat_id: "system", title: "Power & sleep", icon: "page-power-sleep", aliases: &["power-sleep", "powersleep-settings", "power"], keywords: "power sleep screen off display timeout battery lid hibernate shut down wakeup password", hidden_in_nav: false },
    PageDef { id: "batterysaver", cat_id: "system", title: "Battery", icon: "page-power-sleep", aliases: &["battery", "batterysaver-settings", "batterysaver-usagedetails"], keywords: "battery saver level charge health wear limit threshold power profile laptop", hidden_in_nav: false },
    PageDef { id: "storage", cat_id: "system", title: "Storage", icon: "page-storage", aliases: &["storagesense", "disks"], keywords: "disks drives space free used health smart shares backups storage sense cleanup", hidden_in_nav: false },
    PageDef { id: "notifications", cat_id: "system", title: "Notifications & actions", icon: "page-notifications", aliases: &["quiethours", "focusassist", "actioncenter"], keywords: "notifications notification center focus assist dnd popups toast quick actions", hidden_in_nav: false },
    PageDef { id: "clipboard", cat_id: "system", title: "Clipboard", icon: "page-clipboard", aliases: &[], keywords: "clipboard history win+v persistence pinned clear", hidden_in_nav: false },
    PageDef { id: "events", cat_id: "system", title: "Event notifications", icon: "page-events", aliases: &["eventviewer"], keywords: "event viewer tray watcher errors critical badge", hidden_in_nav: false },
    PageDef { id: "multitasking", cat_id: "system", title: "Multitasking", icon: "page-multitasking", aliases: &[], keywords: "snap windows edge resize snap assist borders compositor", hidden_in_nav: false },
    PageDef { id: "alttab", cat_id: "system", title: "Alt+Tab switcher", icon: "page-alttab", aliases: &["alt-tab", "taskswitcher", "multitasking-alttab"], keywords: "alt tab task switcher window pictures thumbnails live fps", hidden_in_nav: false },
    PageDef { id: "about", cat_id: "system", title: "About", icon: "page-about", aliases: &[], keywords: "about pc version device name specs community support website patch notes github discord", hidden_in_nav: false },
    PageDef { id: "performance", cat_id: "system", title: "Performance", icon: "page-advanced-display", aliases: &["system-performance", "perf", "window-memory"], keywords: "performance cpu mitigations zram memory swap index benchmark boot restore", hidden_in_nav: false },

    // --- Devices (8) ---
    PageDef { id: "bluetooth", cat_id: "devices", title: "Bluetooth & other devices", icon: "settings-devices", aliases: &["bluetooth-devices", "connecteddevices"], keywords: "bluetooth adapter radio rfkill pair wireless devices", hidden_in_nav: false },
    PageDef { id: "printers", cat_id: "devices", title: "Printers & scanners", icon: "settings-devices", aliases: &["printers-scanners", "devices-printers", "devices"], keywords: "printers scanners print queue default ipp cups devices", hidden_in_nav: false },
    PageDef { id: "camera", cat_id: "devices", title: "Camera", icon: "settings-devices", aliases: &["devices-camera", "webcam", "privacy-camera"], keywords: "camera webcam video preview test v4l2 privacy", hidden_in_nav: false },
    PageDef { id: "mouse", cat_id: "devices", title: "Mouse", icon: "page-mouse", aliases: &["mousetouchpad", "mouse-settings", "easeofaccess-mouse"], keywords: "mouse primary button cursor speed wheel scroll lines pointer middle-click paste", hidden_in_nav: false },
    PageDef { id: "touchpad", cat_id: "devices", title: "Touchpad", icon: "page-mouse", aliases: &["devices-touchpad"], keywords: "touchpad trackpad tap to click natural scrolling palm rejection disable while typing", hidden_in_nav: false },
    PageDef { id: "autoplay", cat_id: "devices", title: "AutoPlay", icon: "page-storage", aliases: &["autoplay-settings"], keywords: "autoplay usb removable drive media devices safely remove eject", hidden_in_nav: false },
    PageDef { id: "typing", cat_id: "devices", title: "Typing", icon: "page-typing", aliases: &["keyboard"], keywords: "keyboard caps lock key repeat numlock xkb", hidden_in_nav: false },
    PageDef { id: "keyboard-shortcuts", cat_id: "devices", title: "Keyboard shortcuts", icon: "page-keyboard-shortcuts", aliases: &["shortcuts", "hotkeys", "keybindings"], keywords: "keyboard shortcuts hotkeys key bindings win alt ctrl", hidden_in_nav: false },

    // --- Network & Internet (7) ---
    PageDef { id: "network", cat_id: "network", title: "Status", icon: "page-network-adapter", aliases: &["network-status", "ncpa.cpl"], keywords: "network internet status ethernet wired wifi adapter ip gateway dns mac", hidden_in_nav: false },
    PageDef { id: "network-ethernet", cat_id: "network", title: "Ethernet", icon: "page-network-adapter", aliases: &["ethernet"], keywords: "ethernet wired cable lan adapter ip dns metered", hidden_in_nav: false },
    PageDef { id: "network-wifi", cat_id: "network", title: "Wi-Fi", icon: "settings-network", aliases: &["wifi", "network-wifisettings"], keywords: "wifi wireless wlan ssid hidden network", hidden_in_nav: false },
    PageDef { id: "network-airplanemode", cat_id: "network", title: "Airplane mode", icon: "settings-network", aliases: &["airplanemode", "airplane"], keywords: "airplane flight mode radios wireless bluetooth off", hidden_in_nav: false },
    PageDef { id: "network-mobilehotspot", cat_id: "network", title: "Mobile hotspot", icon: "settings-network", aliases: &["hotspot", "mobilehotspot"], keywords: "mobile hotspot share internet tethering", hidden_in_nav: false },
    PageDef { id: "network-vpn", cat_id: "network", title: "VPN", icon: "settings-network", aliases: &["vpn"], keywords: "vpn virtual private network wireguard openvpn", hidden_in_nav: false },
    PageDef { id: "network-proxy", cat_id: "network", title: "Proxy", icon: "settings-network", aliases: &["proxy"], keywords: "proxy server automatic pac manual http socks", hidden_in_nav: false },

    // --- Personalisation (10) ---
    PageDef { id: "background", cat_id: "personalisation", title: "Background", icon: "page-background", aliases: &["personalisation", "personalization", "personalization-background", "wallpaper", "live-wallpapers"], keywords: "wallpaper live wallpapers aurora silk starfield video loop desktop picture colour ambient hue shift", hidden_in_nav: false },
    PageDef { id: "desktop-icons", cat_id: "personalisation", title: "Desktop icons", icon: "page-desktop-icons", aliases: &["desktopicons", "desktop"], keywords: "desktop icons this pc recycle bin show icons grid", hidden_in_nav: false },
    PageDef { id: "colours", cat_id: "personalisation", title: "Colours", icon: "page-colours", aliases: &["colors", "personalization-colors"], keywords: "dark light mode theme color colour accent palette custom swatches icon style home layout ui style shell menu style classic modern soft fluent rounded floating modern palette modern color palette titanium neon oled obsidian midnight cobalt carbon pitch velvet abyss high-sep graphite nfua studio", hidden_in_nav: false },
    PageDef { id: "taskbar", cat_id: "personalisation", title: "Taskbar", icon: "page-taskbar", aliases: &[], keywords: "taskbar style classic modern alignment tray pinned buttons badges peek clock", hidden_in_nav: false },
    PageDef { id: "start", cat_id: "personalisation", title: "Start menu", icon: "page-start", aliases: &["personalization-start"], keywords: "start menu layout classic modern grid recent size compact normal large power button", hidden_in_nav: false },
    PageDef { id: "themes-icons", cat_id: "personalisation", title: "Themes & icons (NFUA Studio)", icon: "settings-personalisation", aliases: &["nfua-studio", "icons"], keywords: "themes icons icon pack nfua studio presets ui style shell menu style classic modern soft fluent rounded floating modern palette modern color palette titanium neon oled obsidian midnight cobalt carbon pitch velvet abyss high-sep graphite", hidden_in_nav: false },
    PageDef { id: "window-frames", cat_id: "personalisation", title: "Window frames", icon: "page-window-frames", aliases: &["themes", "frames"], keywords: "title bar theme xfwm4 borders rounded corners button style left right", hidden_in_nav: false },
    PageDef { id: "visual-effects", cat_id: "personalisation", title: "Visual effects", icon: "settings-personalisation", aliases: &["visualeffects", "performance-options"], keywords: "visual effects performance compositor transparency glass dragging", hidden_in_nav: false },
    PageDef { id: "lockscreen", cat_id: "personalisation", title: "Lock screen", icon: "page-lockscreen", aliases: &["lock-screen", "personalization-lock"], keywords: "lock screen background picture slideshow sign-in clock idle timeout win+l", hidden_in_nav: false },
    PageDef { id: "fonts", cat_id: "personalisation", title: "Fonts", icon: "page-fonts", aliases: &["personalization-fonts", "cleartype", "font-smoothing"], keywords: "fonts font smoothing cleartype antialias hard pixels crisp text", hidden_in_nav: false },

    // --- Apps (7) ---
    PageDef { id: "appsfeatures", cat_id: "apps", title: "Apps & features", icon: "settings-apps", aliases: &["apps", "apps-features", "optionalfeatures"], keywords: "apps features installed packages dpkg flatpak uninstall", hidden_in_nav: false },
    PageDef { id: "defaultapps", cat_id: "apps", title: "Default apps", icon: "page-default-apps", aliases: &["default-apps"], keywords: "default apps browser email photo viewer video player text editor", hidden_in_nav: false },
    PageDef { id: "defaultapps-filetype", cat_id: "apps", title: "Default apps by file type", icon: "page-file-type", aliases: &["default-apps-by-file-type", "filetypes"], keywords: "file types extensions mime associations", hidden_in_nav: false },
    PageDef { id: "defaultapps-protocol", cat_id: "apps", title: "Default apps by protocol", icon: "page-protocol", aliases: &["default-apps-by-protocol", "protocols"], keywords: "protocols url schemes http mailto", hidden_in_nav: false },
    PageDef { id: "startupapps", cat_id: "apps", title: "Startup", icon: "page-startup", aliases: &["startup"], keywords: "startup autostart login services daemons", hidden_in_nav: false },
    PageDef { id: "explorer", cat_id: "apps", title: "File Explorer options", icon: "page-explorer", aliases: &["folderoptions"], keywords: "file explorer hidden files extensions double click copy dialog", hidden_in_nav: false },
    PageDef { id: "app-options", cat_id: "apps", title: "App options", icon: "settings-apps", aliases: &[], keywords: "notepad paint photo viewer snip app options", hidden_in_nav: false },

    // --- Accounts (3) ---
    PageDef { id: "yourinfo", cat_id: "accounts", title: "Your info", icon: "settings-accounts", aliases: &["accounts", "nusrmgr.cpl"], keywords: "your info account picture name administrator local account", hidden_in_nav: false },
    PageDef { id: "otherusers", cat_id: "accounts", title: "Family & other users", icon: "page-family", aliases: &["family-group", "other-users", "netplwiz"], keywords: "family other users add remove account type", hidden_in_nav: false },
    PageDef { id: "signin", cat_id: "accounts", title: "Sign-in options", icon: "page-signin", aliases: &["signinoptions", "sign-in-options"], keywords: "sign in options automatic sign in autologin password require sign in lock", hidden_in_nav: false },

    // --- Time & language (5) ---
    PageDef { id: "dateandtime", cat_id: "time", title: "Date & time", icon: "settings-time-language", aliases: &["time", "datetime"], keywords: "clock date time format timezone ntp 24 hour calendar first day of week", hidden_in_nav: false },
    PageDef { id: "region", cat_id: "time", title: "Region", icon: "page-region", aliases: &["regionformatting", "dateandtime-region"], keywords: "region regional format locale numbers decimal dates country", hidden_in_nav: false },
    PageDef { id: "region-formats", cat_id: "time", title: "Change data formats", icon: "page-region", aliases: &["regionformatting-change"], keywords: "data formats short date long date units", hidden_in_nav: true },
    PageDef { id: "language", cat_id: "time", title: "Language", icon: "page-language", aliases: &["regionlanguage", "regionlanguage-languageoptions"], keywords: "language display language preferred languages english ukrainian", hidden_in_nav: false },
    PageDef { id: "keyboard-layouts", cat_id: "time", title: "Keyboard", icon: "page-typing", aliases: &["input-layouts", "language-keyboard"], keywords: "keyboard layouts input us ukrainian ctrl shift compose", hidden_in_nav: false },

    // --- Gaming (6) ---
    PageDef { id: "gaming-gamemode", cat_id: "gaming", title: "Game Mode", icon: "settings-gaming", aliases: &["gaming", "gamemode"], keywords: "game mode win+g cpu cores freeze background apps", hidden_in_nav: false },
    PageDef { id: "gaming-latency", cat_id: "gaming", title: "Performance & Latency", icon: "page-advanced-display", aliases: &["gaming-performance"], keywords: "latency fps vrr mitigations display link performance", hidden_in_nav: false },
    PageDef { id: "gaming-overlay", cat_id: "gaming", title: "Overlay & Capture", icon: "page-display", aliases: &["overlay", "capture"], keywords: "overlay alt+z replay record fps hud capture bitrate hotkeys", hidden_in_nav: false },
    PageDef { id: "gaming-presets", cat_id: "gaming", title: "Preset Wheel", icon: "page-colours", aliases: &["presets"], keywords: "presets wheel max fps smooth beauty profiles", hidden_in_nav: false },
    PageDef { id: "gaming-compat", cat_id: "gaming", title: "Compatibility & Storage", icon: "page-storage", aliases: &["gaming-storage"], keywords: "compatibility frame cap dxvk vkd3d games storage steam shader pre-caching", hidden_in_nav: false },
    PageDef { id: "gaming-controllers", cat_id: "gaming", title: "Controllers & Audio", icon: "page-sound", aliases: &["controllers", "gamepad"], keywords: "controller gamepad joystick stick button audio headset sound", hidden_in_nav: false },

    // --- Accessibility (3) ---
    PageDef { id: "a11y-vision", cat_id: "accessibility", title: "Vision & Display", icon: "page-display", aliases: &["accessibility", "ease", "easeofaccess-display"], keywords: "vision display scale contrast fonts mouse pointer visual effects", hidden_in_nav: false },
    PageDef { id: "a11y-voice", cat_id: "accessibility", title: "Voice & Dictation", icon: "page-sound", aliases: &["voice", "dictation", "speech"], keywords: "voice dictation speech whisper scroll lock menu microphone", hidden_in_nav: false },
    PageDef { id: "a11y-keyboard", cat_id: "accessibility", title: "Keyboard & Mouse", icon: "page-typing", aliases: &["easeofaccess-keyboard"], keywords: "sticky keys slow keys bounce keys mouse keys keyboard accessibility", hidden_in_nav: false },

    // --- Phone (1) ---
    PageDef { id: "phone-link", cat_id: "phone", title: "Phone Link", icon: "settings-phone", aliases: &["phone", "mobile-devices"], keywords: "phone link mobile notifications paired devices clipboard sync", hidden_in_nav: false },

    // --- Search (2) ---
    PageDef { id: "search-index", cat_id: "search", title: "Searching", icon: "settings-search", aliases: &["search"], keywords: "search index locations flyout layout compact full pause fullscreen cpu", hidden_in_nav: false },
    PageDef { id: "search-permissions", cat_id: "search", title: "Permissions & history", icon: "page-permissions", aliases: &["search-privacy"], keywords: "search privacy history web private browser profiles wine", hidden_in_nav: false },

    // --- Update & security (3) ---
    PageDef { id: "update", cat_id: "update", title: "Update", icon: "settings-update", aliases: &["updates"], keywords: "updates patches check for updates install now history undo patch notes release notes automatic", hidden_in_nav: false },
    PageDef { id: "backup", cat_id: "update", title: "Backup", icon: "page-storage", aliases: &["backup-restore", "filehistory", "sdclt"], keywords: "backup back up restore files versions drive schedule", hidden_in_nav: false },
    PageDef { id: "security", cat_id: "update", title: "Security", icon: "page-security", aliases: &[], keywords: "security firewall network protection ufw restore encryption secure boot", hidden_in_nav: false },
];

pub fn find_category(id: &str) -> Option<&'static CategoryDef> {
    CATEGORIES.iter().find(|c| c.id == id)
}

pub fn is_conditional_page_shown(page_id: &str) -> bool {
    match page_id {
        "batterysaver" => crate::sys_backends::has_battery(),
        "touchpad" => crate::sys_backends::has_touchpad(),
        "bluetooth" => crate::sys_backends::has_bluetooth(),
        _ => true,
    }
}

pub fn pages_in_category(cat_id: &str) -> Vec<&'static PageDef> {
    PAGES
        .iter()
        .filter(|p| p.cat_id == cat_id && !p.hidden_in_nav && is_conditional_page_shown(p.id))
        .collect()
}

pub fn first_page_of_category(cat_id: &str) -> Option<&'static PageDef> {
    PAGES
        .iter()
        .find(|p| p.cat_id == cat_id && !p.hidden_in_nav && is_conditional_page_shown(p.id))
        .or_else(|| PAGES.iter().find(|p| p.cat_id == cat_id))
}

pub fn find_page(raw: &str) -> Option<&'static PageDef> {
    let mut name = raw.trim().to_ascii_lowercase();
    if let Some(rest) = name.strip_prefix("ms-settings:") {
        name = rest.to_string();
    }
    if name.is_empty() || name == "home" {
        return None;
    }
    for p in PAGES {
        if p.id == name || p.aliases.contains(&name.as_str()) {
            return Some(p);
        }
    }
    if let Some(c) = CATEGORIES.iter().find(|c| c.id == name) {
        return first_page_of_category(c.id);
    }
    None
}

pub fn is_classic_system_arg(raw: &str) -> bool {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("ms-settings:") {
        s = rest.to_string();
    }
    matches!(
        s.as_str(),
        "system-classic" | "classic-system" | "classic" | "control-system" | "sysdm.cpl" | "control-panel" | "control"
    )
}

fn opts(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

/// Build display scale options with "(Recommended)" attached dynamically from the
/// active screen height (`>= 2000px` → `200%`, else `100%`).
pub fn scale_options_for_height(screen_height_px: u32) -> Vec<(String, String)> {
    let rec_200 = screen_height_px >= 2000;
    opts(&[
        ("1.0", if rec_200 { "100%" } else { "100% (Recommended)" }),
        ("1.25", "125%"),
        ("1.5", "150%"),
        ("1.75", "175%"),
        ("2.0", if rec_200 { "200% (Recommended)" } else { "200%" }),
        ("2.25", "225%"),
        ("2.5", "250%"),
        ("3.0", "300%"),
    ])
}

/// Build the full list of interactive controls for any page ID.
pub fn build_page_items(page_id: &str, hw: &crate::sysdata::HardwareInfo) -> Vec<PageItem> {
    match page_id {
        // ============================================================ PERSONALISATION
        "background" => vec![
            PageItem::base(
                "wallpaper.mode",
                "Background",
                ItemKind::Choice {
                    options: opts(&[("picture", "Picture"), ("color", "Solid colour"), ("slideshow", "Slideshow")]),
                    binding: SettingBinding::json("desktop", "config.json", "wallpaper.mode", json!("picture")),
                },
            )
            .stored("~/.config/nfua/desktop/config.json → wallpaper.mode", "the desktop watches the file (live)")
            .kw("background wallpaper picture solid colour slideshow"),
            PageItem::base(
                "wallpaper.style",
                "Choose a fit",
                ItemKind::Choice {
                    options: opts(&[
                        ("fill", "Fill"),
                        ("fit", "Fit"),
                        ("stretch", "Stretch"),
                        ("tile", "Tile"),
                        ("center", "Centre"),
                        ("span", "Span"),
                    ]),
                    binding: SettingBinding::json("desktop", "config.json", "wallpaper.style", json!("fill")),
                },
            )
            .stored("~/.config/nfua/desktop/config.json → wallpaper.style", "the desktop watches the file (live)")
            .kw("wallpaper fit fill stretch tile center span"),
            PageItem::base(
                "wallpaper.personalise",
                "Picture and colour",
                ItemKind::Button {
                    button_text: "Open Personalise",
                    action: ItemAction::Spawn("nfua-desktop", &["--personalize"]),
                },
            )
            .desc("Choose the picture or the colour in the desktop's own Personalise window.")
            .kw("wallpaper choose browse picture colour"),
            PageItem::base(
                "wallpaper.live_header",
                "Live Wallpapers",
                ItemKind::Header {
                    desc: "Native 4K Rust animated scenes & mpv video loops with 0.00% CPU/GPU auto-pause.",
                },
            ),
            PageItem::base(
                "wallpaper.live_widget",
                "Live Wallpapers",
                ItemKind::Custom { kind: CustomKind::LiveWallpapers },
            )
            .kw("live wallpaper aurora silk starfield hue shift video loop mpv fps auto pause"),
            PageItem::base(
                "wallpaper_hue_shift",
                "Ambient wallpaper hue shift",
                ItemKind::Choice {
                    options: opts(&[("off", "Off"), ("slow", "Slow"), ("medium", "Medium"), ("fast", "Fast")]),
                    binding: SettingBinding::hook("desktop", "config.json", "wallpaper_hue_shift", "nfua-desktop", json!("off")),
                },
            )
            .desc("Subtle zero-compositor colour cycle; auto-pauses in games & fullscreen")
            .stored("nfua-desktop --set wallpaper_hue_shift", "the desktop applies it at once")
            .kw("ambient wallpaper hue shift colour cycle off slow medium fast"),
            PageItem::base("bg.related", "Related settings", ItemKind::Header { desc: "" }),
            PageItem::base(
                "background.colours",
                "Colours: Light or Dark mode",
                ItemKind::Link { action: ItemAction::OpenPage("colours") },
            )
            .kw("light dark mode theme colours"),
            PageItem::base(
                "background.frames",
                "Window frames: title bar colours, styles and rounded corners",
                ItemKind::Link { action: ItemAction::OpenPage("window-frames") },
            )
            .kw("title bar colour style rounded corners frame"),
            PageItem::base(
                "background.icons",
                "Change icons… (NFUA Studio)",
                ItemKind::Link { action: ItemAction::Spawn("nfua-studio", &["--page", "icons"]) },
            )
            .desc("Every icon of the system in one place: change, reset, icon packs.")
            .kw("icons icon pack studio"),
        ],

        "desktop-icons" => vec![
            PageItem::base(
                "desktop.show_icons",
                "Show desktop icons",
                ItemKind::Toggle {
                    binding: SettingBinding::json("desktop", "config.json", "show_icons", json!(true)),
                },
            )
            .desc("Same switch as Alt+C and View > Show desktop icons.")
            .stored("~/.config/nfua/desktop/config.json → show_icons", "live"),
            PageItem::base(
                "desktop.icon_size",
                "Icon size",
                ItemKind::Choice {
                    options: opts(&[
                        ("32", "Small icons (32)"),
                        ("48", "Medium icons (48)"),
                        ("64", "64"),
                        ("96", "Large icons (96)"),
                        ("128", "128"),
                        ("256", "Extra large icons (256)"),
                    ]),
                    binding: SettingBinding::json("desktop", "config.json", "icon_size", json!(48)),
                },
            )
            .stored("~/.config/nfua/desktop/config.json → icon_size", "live"),
            PageItem::base(
                "desktop.auto_arrange",
                "Auto arrange icons",
                ItemKind::Toggle {
                    binding: SettingBinding::json("desktop", "config.json", "auto_arrange", json!(false)),
                },
            ),
            PageItem::base(
                "desktop.align_to_grid",
                "Align icons to grid",
                ItemKind::Toggle {
                    binding: SettingBinding::json("desktop", "config.json", "align_to_grid", json!(true)),
                },
            ),
            PageItem::base("desktop.special_hdr", "Desktop icon settings", ItemKind::Header { desc: "" }),
            PageItem::base("special.pc", "My PC", ItemKind::Toggle { binding: SettingBinding::json("desktop", "config.json", "special.pc", json!(true)) }),
            PageItem::base("special.home", "User's Files", ItemKind::Toggle { binding: SettingBinding::json("desktop", "config.json", "special.home", json!(true)) }),
            PageItem::base("special.trash", "Recycle Bin", ItemKind::Toggle { binding: SettingBinding::json("desktop", "config.json", "special.trash", json!(true)) }),
            PageItem::base("special.network", "Network", ItemKind::Toggle { binding: SettingBinding::json("desktop", "config.json", "special.network", json!(false)) }),
            PageItem::base("desktop.beh_hdr", "Behaviour", ItemKind::Header { desc: "" }),
            PageItem::base("desktop.single_click", "Single-click to open an item", ItemKind::Toggle { binding: SettingBinding::json("desktop", "config.json", "single_click", json!(false)) }),
            PageItem::base("desktop.thumbnails", "Show thumbnails instead of icons", ItemKind::Toggle { binding: SettingBinding::json("desktop", "config.json", "thumbnails", json!(true)) }),
            PageItem::base("desktop.shortcut_arrow", "Show the shortcut arrow on launchers and links", ItemKind::Toggle { binding: SettingBinding::json("desktop", "config.json", "shortcut_arrow", json!(true)) }),
            PageItem::base("desktop.drop_text", "Text dropped on the desktop becomes a file", ItemKind::Toggle { binding: SettingBinding::json("desktop", "config.json", "drop_text", json!(true)) }),
        ],

        "colours" => vec![
            PageItem::base(
                "colour-mode",
                "Choose your colour",
                ItemKind::Custom { kind: CustomKind::ColourModePreview },
            )
            .kw("choose your color colour light dark custom theme mode shell app mode"),
            PageItem::base(
                "shell.ui_style",
                "Shell & Menu Style",
                ItemKind::Custom { kind: CustomKind::UiStyleSelector },
            )
            .desc("Switch between sharp Classic flyouts & menus and Modern (Soft Fluent) rounded floating surfaces.")
            .stored("~/.config/nfua/shell/theme.json → ui_style", "all running shell daemons switch live")
            .kw("ui style shell menu style classic modern soft fluent rounded floating cards flyouts search action center context menus"),
            PageItem::base(
                "shell.modern_palette",
                "Modern Color Palette",
                ItemKind::Custom { kind: CustomKind::ModernPalettePicker },
            )
            .desc("Pick a dark surface palette for Modern UI apps & shell menus, or customize individual color slots in NFUA Studio.")
            .stored("~/.config/nfua/shell/theme.json → modern_palette", "all running shell daemons switch live")
            .kw("modern palette modern color palette modern colour palette titanium neon oled obsidian midnight cobalt carbon pitch velvet abyss high-sep graphite dark surface theme studio"),
            PageItem::base(
                "colours.accent",
                "Choose your colour palette",
                ItemKind::Custom { kind: CustomKind::AccentPalette },
            )
            .kw("accent colour color palette highlight blue swatches window frames taskbar reset"),
            PageItem::base(
                "colours.apps_hdr",
                "Apps with a switch of their own",
                ItemKind::Header {
                    desc: "Each follows the choice above unless a look is pinned for it here (or in its own menu).",
                },
            ),
            PageItem::base(
                "tm.themeMode",
                "Task Manager",
                ItemKind::Choice {
                    options: opts(&[("follow", "Follow the shell"), ("dark", "Dark"), ("white", "White")]),
                    binding: SettingBinding::hook("taskmgr", "config.json", "themeMode", "nfua-taskmgr", json!("follow")),
                },
            ),
            PageItem::base(
                "np.theme",
                "Notepad",
                ItemKind::Choice {
                    options: opts(&[("follow", "Follow the shell"), ("dark", "Dark"), ("light", "Light")]),
                    binding: SettingBinding::hook("notepad", "settings.json", "theme", "nfua-notepad", json!("follow")),
                },
            ),
            PageItem::base(
                "colours.start",
                "Start menu left pane",
                ItemKind::Choice {
                    options: opts(&[("follow", "Follow the shell"), ("light", "Light"), ("dark", "Dark"), ("black", "Black")]),
                    binding: SettingBinding::hook("startmenu", "config.json", "left_theme", "nfua-startmenu", json!("follow")),
                },
            )
            .desc("Follow the shell keeps the white pane in both modes."),
            PageItem::base("colours.settings_hdr", "Settings app", ItemKind::Header { desc: "" }),
            PageItem::base(
                "settings.icon_style",
                "Settings' icons",
                ItemKind::Choice {
                    options: opts(&[("line", "Line"), ("sharp", "Sharp")]),
                    binding: SettingBinding::json("settings", "config.json", "icon_style", json!("line")),
                },
            )
            .desc("Line: rounded lines. Sharp: square corners. Both are drawn in the accent colour.")
            .stored("~/.config/nfua/settings/config.json → icon_style", "at once")
            .kw("icon style line sharp settings icons"),
            PageItem::base(
                "settings.home_layout",
                "Settings' Home page",
                ItemKind::Choice {
                    options: opts(&[("stacked", "Icon above the name"), ("side", "Icon beside the name")]),
                    binding: SettingBinding::json("settings", "config.json", "home_layout", json!("stacked")),
                },
            )
            .desc("Beside: a row per category with its icon on the left. Above: big icons with the name under them.")
            .stored("~/.config/nfua/settings/config.json → home_layout", "at once")
            .kw("home page layout tiles stacked side"),
            PageItem::base(
                "settings.show_details",
                "Show technical details",
                ItemKind::Toggle {
                    binding: SettingBinding::json("settings", "config.json", "show_details", json!(false)),
                },
            )
            .desc("Under every setting: the file or command it is stored in and how the app picks a change up.")
            .stored("~/.config/nfua/settings/config.json → show_details", "at once"),
        ],

        "taskbar" => vec![
            PageItem::base("tb.hdr", "Taskbar", ItemKind::Header { desc: "" }),
            PageItem::base(
                "tb.style",
                "Taskbar style",
                ItemKind::Choice {
                    options: opts(&[("classic", "Classic"), ("modern", "Modern")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "style", "nfua-taskbar", json!("classic")),
                },
            )
            .stored("nfua-taskbar --set style", "applied by the taskbar at once"),
            PageItem::base(
                "tb.alignment",
                "Taskbar alignment",
                ItemKind::Choice {
                    options: opts(&[("left", "Left"), ("center", "Centre")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "alignment", "nfua-taskbar", json!("left")),
                },
            )
            .stored("nfua-taskbar --set alignment", "applied by the taskbar at once"),
            PageItem::base(
                "tb.size",
                "Taskbar size",
                ItemKind::Choice {
                    options: opts(&[("small", "Small"), ("normal", "Normal"), ("large", "Large")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "size", "nfua-taskbar", json!("normal")),
                },
            ),
            PageItem::base(
                "tb.locked",
                "Lock the taskbar",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "locked", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.autohide",
                "Automatically hide the taskbar",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "autohide", "nfua-taskbar", json!(false)),
                },
            ),
            PageItem::base(
                "tb.accent",
                "Show accent colour on taskbar",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "accent", "nfua-taskbar", json!(false)),
                },
            ),
            PageItem::base(
                "tb.peek",
                "Use Peek to preview the desktop",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "peek.use_peek", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base("tb.items_hdr", "Taskbar items & system icons", ItemKind::Header { desc: "" }),
            PageItem::base(
                "tb.search_mode",
                "Search",
                ItemKind::Choice {
                    options: opts(&[("hidden", "Hidden"), ("icon", "Show search icon"), ("box", "Show search box")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "search.mode", "nfua-taskbar", json!("icon")),
                },
            ),
            PageItem::base(
                "tb.taskview",
                "Show Task View button",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "taskview.shown", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base("tb.sys_clock", "Clock", ItemKind::Toggle { binding: SettingBinding::hook("taskbar", "config.json", "system_icons.clock", "nfua-taskbar", json!(true)) }),
            PageItem::base("tb.sys_volume", "Volume", ItemKind::Toggle { binding: SettingBinding::hook("taskbar", "config.json", "system_icons.volume", "nfua-taskbar", json!(true)) }),
            PageItem::base("tb.sys_network", "Network", ItemKind::Toggle { binding: SettingBinding::hook("taskbar", "config.json", "system_icons.network", "nfua-taskbar", json!(true)) }),
            PageItem::base("tb.sys_power", "Power", ItemKind::Toggle { binding: SettingBinding::hook("taskbar", "config.json", "system_icons.battery", "nfua-taskbar", json!(true)) }),
            PageItem::base("tb.sys_layout", "Input indicator", ItemKind::Toggle { binding: SettingBinding::hook("taskbar", "config.json", "system_icons.layout", "nfua-taskbar", json!(true)) }),
            PageItem::base("tb.sys_ac", "Notification Center", ItemKind::Toggle { binding: SettingBinding::hook("taskbar", "config.json", "system_icons.actioncenter", "nfua-taskbar", json!(true)) }),
            PageItem::base("tb.start_hdr", "Start button", ItemKind::Header { desc: "" }),
            PageItem::base(
                "tb.start_effects",
                "Start button effects",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "start.logo_effects", "nfua-taskbar", json!(true)),
                },
            ).desc("Patterns for programs, timers, Game Mode and glows. Off keeps the plain logo."),
            PageItem::base(
                "tb.start_hover_glow",
                "Pointer over Start",
                ItemKind::Choice {
                    options: opts(&[("none", "No effect"), ("glow", "Glow")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "start.hover_effect", "nfua-taskbar", json!("none")),
                },
            ),
            PageItem::base(
                "tb.start_preset_glow",
                "Active preset glow behind Start logo",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "start.preset_glow", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.start_camera",
                "Show when a camera is in use",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "start.logo_camera", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.start_cfg",
                "Customize the Start button…",
                ItemKind::Link { action: ItemAction::Spawn("nfua-presets", &["--configure", "start"]) },
            ),
            PageItem::base("tb.apps_hdr", "App buttons", ItemKind::Header { desc: "" }),
            PageItem::base(
                "tb.combine",
                "Combine taskbar buttons",
                ItemKind::Choice {
                    options: opts(&[
                        ("always", "Always, hide labels"),
                        ("when_full", "When taskbar is full"),
                        ("never", "Never"),
                    ]),
                    binding: SettingBinding::hook("taskbar", "config.json", "tasks.combine", "nfua-taskbar", json!("always")),
                },
            ),
            PageItem::base(
                "tb.badges",
                "Show badges on taskbar buttons",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "tasks.badges", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.hover_list",
                "Show the window list when the pointer rests on an app",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "tasks.hover_list", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.previews",
                "Show window previews in the list",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "tasks.previews", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.middle_click",
                "Middle click on an app",
                ItemKind::Choice {
                    options: opts(&[("new", "Open a new window"), ("close", "Close it"), ("none", "Do nothing")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "tasks.middle_click", "nfua-taskbar", json!("new")),
                },
            ),
            PageItem::base(
                "tb.running_style",
                "Running apps look",
                ItemKind::Choice {
                    options: opts(&[("line", "Line"), ("button", "Button")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "tasks.running_style", "nfua-taskbar", json!("line")),
                },
            ),
            PageItem::base("tb.tray_hdr", "Notification area", ItemKind::Header { desc: "Icons next to the clock; each icon that is off waits behind the ^ arrow." }),
            PageItem::base(
                "tb.tray_all",
                "Always show all icons in the notification area",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "tray.show_all", "nfua-taskbar", json!(false)),
                },
            ),
            PageItem::base(
                "tb.tray_select",
                "Select which icons appear on the taskbar",
                ItemKind::Link { action: ItemAction::Spawn("nfua-tray", &[]) },
            ).desc("Manage individual notification area icons."),
            PageItem::base("tb.clock_hdr", "Clock and calendar", ItemKind::Header { desc: "" }),
            PageItem::base(
                "tb.clock_sec",
                "Show seconds in the taskbar clock",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "clock.seconds", "nfua-taskbar", json!(false)),
                },
            ),
            PageItem::base(
                "tb.clock_time",
                "Time format",
                ItemKind::Choice {
                    options: opts(&[("%H:%M", "13:05"), ("%H:%M:%S", "13:05:09"), ("%I:%M %p", "01:05 PM")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "clock.time", "nfua-taskbar", json!("%H:%M")),
                },
            ),
            PageItem::base(
                "tb.clock_date",
                "Date format",
                ItemKind::Choice {
                    options: opts(&[
                        ("%d.%m.%Y", "14.11.2026"),
                        ("%Y-%m-%d", "2026-11-14"),
                        ("%d/%m/%Y", "14/11/2026"),
                        ("%m/%d/%Y", "11/14/2026"),
                        ("%a %d %b", "Sat 14 Nov"),
                    ]),
                    binding: SettingBinding::hook("taskbar", "config.json", "clock.date", "nfua-taskbar", json!("%d.%m.%Y")),
                },
            ),
            PageItem::base("tb.vol_hdr", "Volume", ItemKind::Header { desc: "" }),
            PageItem::base(
                "tb.vol_keys",
                "Volume keys change the volume",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "volume.media_keys", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.vol_osd",
                "Show the volume pop-up on changes",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "volume.osd", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.vol_step",
                "Volume step",
                ItemKind::Number {
                    min: 1,
                    max: 50,
                    step: 1,
                    suffix: "%",
                    binding: SettingBinding::hook("taskbar", "config.json", "volume.step", "nfua-taskbar", json!(5)),
                },
            ),
            PageItem::base(
                "tb.vol_max",
                "Highest volume",
                ItemKind::Number {
                    min: 50,
                    max: 150,
                    step: 5,
                    suffix: "%",
                    binding: SettingBinding::hook("taskbar", "config.json", "volume.max", "nfua-taskbar", json!(100)),
                },
            ),
            PageItem::base("tb.drv_hdr", "AutoPlay and drives", ItemKind::Header { desc: "" }),
            PageItem::base(
                "tb.drives_enabled",
                "Safely Remove Hardware icon and AutoPlay",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "drives.enabled", "nfua-taskbar", json!(true)),
                },
            ),
            PageItem::base(
                "tb.drives_autoplay",
                "When a removable drive is plugged in",
                ItemKind::Choice {
                    options: opts(&[("ask", "Ask me"), ("open", "Open its folder"), ("nothing", "Do nothing")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "drives.autoplay", "nfua-taskbar", json!("ask")),
                },
            ),
            PageItem::base("taskbar.advanced", "Advanced", ItemKind::Expander { desc: "Additional taskbar options." }),
            PageItem::base(
                "tb.this_ws",
                "Show only windows from the active workspace",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "tasks.this_workspace_only", "nfua-taskbar", json!(false)),
                },
            )
            .under("taskbar.advanced"),
            PageItem::base(
                "tb.super_num",
                "Enable Win+1..9 taskbar app shortcuts",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("taskbar", "config.json", "tasks.super_number_keys", "nfua-taskbar", json!(true)),
                },
            )
            .under("taskbar.advanced"),
        ],

        "start" => vec![
            PageItem::base("start.hdr", "Look", ItemKind::Header { desc: "The menu updates immediately on change." }),
            PageItem::base("start.layout", "Start menu layout", ItemKind::Custom { kind: CustomKind::StartLayout })
                .kw("start menu layout classic 2-column modern grid full-grid"),
            PageItem::base(
                "start.modern_show_recent",
                "Show Recent row in Modern grid",
                ItemKind::Toggle {
                    binding: SettingBinding::hook("startmenu", "config.json", "modern_show_recent", "nfua-startmenu", json!(true)),
                },
            )
            .desc("Applies in Modern grid layout. Turn off for full-grid mode (Pinned apps fill 100% of the card).")
            .stored("nfua-startmenu --set modern_show_recent", "at once"),
            PageItem::base("start.size_preset", "Start menu size", ItemKind::Custom { kind: CustomKind::StartSize })
                .kw("start menu size preset compact normal large"),
            PageItem::base(
                "start.left_theme",
                "Left pane colour",
                ItemKind::Choice {
                    options: opts(&[("follow", "Follow the shell"), ("light", "Light"), ("dark", "Dark"), ("black", "Black")]),
                    binding: SettingBinding::hook("startmenu", "config.json", "left_theme", "nfua-startmenu", json!("follow")),
                },
            ),
            PageItem::base(
                "start.category_icons",
                "All Programs category icons",
                ItemKind::Choice {
                    options: opts(&[("multi", "Multi-colour"), ("nfua", "One-colour NFUA set")]),
                    binding: SettingBinding::hook("startmenu", "config.json", "category_icons", "nfua-startmenu", json!("multi")),
                },
            ),
            PageItem::base(
                "start.home_max",
                "Programs shown on the first page",
                ItemKind::Number {
                    min: 1,
                    max: 11,
                    step: 1,
                    suffix: "",
                    binding: SettingBinding::hook("startmenu", "config.json", "home_max", "nfua-startmenu", json!(9)),
                },
            ),
            PageItem::base("start.pwr_hdr", "Power button", ItemKind::Header { desc: "The button at the bottom of the menu's right column." }),
            PageItem::base(
                "start.power_button",
                "Power button",
                ItemKind::Choice {
                    options: opts(&[
                        ("shutdown", "Shut down"),
                        ("restart", "Restart"),
                        ("sleep", "Sleep"),
                        ("lock", "Lock"),
                        ("logoff", "Log off"),
                    ]),
                    binding: SettingBinding::hook("startmenu", "config.json", "power_button", "nfua-startmenu", json!("shutdown")),
                },
            ),
            PageItem::base(
                "start.unhide",
                "Show every program in the most-used list again",
                ItemKind::Button {
                    button_text: "Un-hide all",
                    action: ItemAction::UnhideStart,
                },
            ),
            PageItem::base("start.advanced", "Advanced", ItemKind::Expander { desc: "Exact pixel dimensions and hover delay." }),
            PageItem::base(
                "start.width",
                "Menu width",
                ItemKind::Number { min: 360, max: 1000, step: 10, suffix: "px", binding: SettingBinding::hook("startmenu", "config.json", "width", "nfua-startmenu", json!(407)) },
            ).under("start.advanced"),
            PageItem::base(
                "start.height",
                "Menu height",
                ItemKind::Number { min: 380, max: 1400, step: 10, suffix: "px", binding: SettingBinding::hook("startmenu", "config.json", "height", "nfua-startmenu", json!(490)) },
            ).under("start.advanced"),
            PageItem::base(
                "start.hover_ms",
                "Hover delay for All Programs, Back and submenus",
                ItemKind::Number { min: 0, max: 1000, step: 10, suffix: "ms", binding: SettingBinding::hook("startmenu", "config.json", "hover_ms", "nfua-startmenu", json!(180)) },
            ).under("start.advanced"),
        ],

        "themes-icons" => vec![
            PageItem::base(
                "themes.ui_style",
                "Shell & Menu Style",
                ItemKind::Custom { kind: CustomKind::UiStyleSelector },
            )
            .desc("Switch between sharp Classic flyouts & menus and Modern (Soft Fluent) rounded floating surfaces.")
            .stored("~/.config/nfua/shell/theme.json → ui_style", "all running shell daemons switch live")
            .kw("ui style shell menu style classic modern soft fluent rounded floating cards flyouts search action center context menus"),
            PageItem::base(
                "themes.modern_palette",
                "Modern Color Palette",
                ItemKind::Custom { kind: CustomKind::ModernPalettePicker },
            )
            .desc("Pick a dark surface palette for Modern UI apps & shell menus, or customize individual color slots in NFUA Studio.")
            .stored("~/.config/nfua/shell/theme.json → modern_palette", "all running shell daemons switch live")
            .kw("modern palette modern color palette modern colour palette titanium neon oled obsidian midnight cobalt carbon pitch velvet abyss high-sep graphite dark surface theme studio"),
            PageItem::base("themes.hdr", "Themes & icons", ItemKind::Header { desc: "Every icon of the system in one place: change, reset, import and export icons and icon packs." }),
            PageItem::base("themes.studio", "Icons (NFUA Studio)", ItemKind::Link { action: ItemAction::Spawn("nfua-studio", &["--page", "icons"]) }).desc("Change the icons of every app, one by one or as a pack."),
            PageItem::base("themes.presets", "Presets (NFUA Studio)", ItemKind::Link { action: ItemAction::Spawn("nfua-studio", &["--page", "presets"]) }).desc("Ready-made looks: icons and colours together."),
            PageItem::base("themes.frames", "Window frames", ItemKind::Link { action: ItemAction::OpenPage("window-frames") }),
            PageItem::base("themes.colours", "Colours and dark / light mode", ItemKind::Link { action: ItemAction::OpenPage("colours") }),
            PageItem::base("themes.effects", "Visual effects", ItemKind::Link { action: ItemAction::OpenPage("visual-effects") }),
        ],

        "window-frames" => vec![
            PageItem::base("frames.hdr", "Look", ItemKind::Header { desc: "Changes apply immediately to window frames." }),
            PageItem::base(
                "frames.corners",
                "Rounded corners",
                ItemKind::Choice {
                    options: opts(&[("0", "Off"), ("4", "Small"), ("8", "Medium"), ("12", "Large")]),
                    binding: SettingBinding::hook("frames", "settings.json", "corner_radius", "nfua-frames", json!(0)),
                },
            ).desc("Top corners only; maximized windows stay square."),
            PageItem::base(
                "frames.button_style",
                "Title bar buttons",
                ItemKind::Choice {
                    options: opts(&[("current", "Filled when the pointer is on them"), ("flat", "Flat: the glyph lights up"), ("outline", "Outlined")]),
                    binding: SettingBinding::hook("frames", "settings.json", "button_style", "nfua-frames", json!("current")),
                },
            ),
            PageItem::base(
                "frames.accent_border",
                "Show the accent colour on the active window's border",
                ItemKind::Toggle { binding: SettingBinding::hook("frames", "settings.json", "accent_border", "nfua-frames", json!(false)) },
            ),
            PageItem::base("frames.tb_hdr", "Title bar", ItemKind::Header { desc: "" }),
            PageItem::base(
                "frames.button_side",
                "Window buttons",
                ItemKind::Choice {
                    options: opts(&[("right", "Right (O|HMC, title left)"), ("left", "Left (title centred)")]),
                    binding: SettingBinding::hook("frames", "settings.json", "button_side", "nfua-frames", json!("right")),
                },
            ),
            PageItem::base(
                "frames.title_alignment",
                "Title text",
                ItemKind::Choice {
                    options: opts(&[("left", "Left"), ("center", "Centre"), ("right", "Right")]),
                    binding: SettingBinding::hook("frames", "settings.json", "title_alignment", "nfua-frames", json!("left")),
                },
            ),
            PageItem::base(
                "frames.show_app_icon",
                "Show the app icon in the title bar",
                ItemKind::Toggle { binding: SettingBinding::hook("frames", "settings.json", "show_app_icon", "nfua-frames", json!(true)) },
            ),
        ],

        "visual-effects" => vec![
            PageItem::base("vfx.hdr", "Visual effects", ItemKind::Header { desc: "Control how windows look and behave when moving, resizing, or using transparency." }),
            PageItem::base("vfx.live", "Window contents while dragging & resizing", ItemKind::Custom { kind: CustomKind::VisualEffectsLive })
                .kw("visual effects box_move box_resize drag resize xfconf compositor"),
            PageItem::base("vfx.note", "Transparency and glass frames show while window compositing is on (press F12 to toggle).", ItemKind::Note { tone: NoteTone::Dim }),
            PageItem::base("vfx.frames", "Window frames", ItemKind::Link { action: ItemAction::OpenPage("window-frames") }),
        ],

        "lockscreen" => vec![
            PageItem::base(
                "lock.background",
                "Background",
                ItemKind::Choice {
                    options: opts(&[("blue", "Blue (built in)"), ("wallpaper", "Desktop wallpaper"), ("picture", "Picture"), ("slideshow", "Slideshow")]),
                    binding: SettingBinding::hook("lockscreen", "config.json", "background", "nfua-lockscreen", json!("wallpaper")),
                },
            ),
            PageItem::base("lock.signin_picture", "Show the lock screen picture on the sign-in screen", ItemKind::Toggle { binding: SettingBinding::hook("lockscreen", "config.json", "signin_picture", "nfua-lockscreen", json!(true)) }),
            PageItem::base("lock.preview", "Preview the lock screen", ItemKind::Button { button_text: "Preview", action: ItemAction::Spawn("nfua-lockscreen", &["--preview"]) }).desc("A window that looks like the lock screen; it asks for no password."),
            PageItem::base("lock.clock_hdr", "Clock", ItemKind::Header { desc: "" }),
            PageItem::base("lock.clock_24h", "Use the 24-hour clock", ItemKind::Toggle { binding: SettingBinding::hook("lockscreen", "config.json", "clock_24h", "nfua-lockscreen", json!(true)) }),
            PageItem::base("lock.show_date", "Show the date", ItemKind::Toggle { binding: SettingBinding::hook("lockscreen", "config.json", "show_date", "nfua-lockscreen", json!(true)) }),
            PageItem::base("lock.signin_hdr", "Sign-in screen", ItemKind::Header { desc: "" }),
            PageItem::base("lock.show_network", "Show the network icon", ItemKind::Toggle { binding: SettingBinding::hook("lockscreen", "config.json", "show_network", "nfua-lockscreen", json!(true)) }),
            PageItem::base("lock.show_power", "Show the power button", ItemKind::Toggle { binding: SettingBinding::hook("lockscreen", "config.json", "show_power", "nfua-lockscreen", json!(true)) }),
            PageItem::base("lock.show_switch_user", "Show \"Other user\" (switch user)", ItemKind::Toggle { binding: SettingBinding::hook("lockscreen", "config.json", "show_switch_user", "nfua-lockscreen", json!(true)) }),
            PageItem::base("lock.timeout_hdr", "Screen timeout", ItemKind::Header { desc: "" }),
            PageItem::base(
                "lock.idle_minutes",
                "Lock the PC after",
                ItemKind::Number { min: 0, max: 720, step: 1, suffix: "min idle", binding: SettingBinding::hook("lockscreen", "config.json", "idle_minutes", "nfua-lockscreen", json!(0)) },
            ).desc("0 = never. Lock now: Win+L."),
        ],

        "fonts" => vec![
            PageItem::base("font-smoothing", "Smooth edges of screen fonts", ItemKind::Custom { kind: CustomKind::FontSmoothing })
                .kw("font smoothing antialias cleartype hard pixels crisp sharp text"),
            PageItem::base("fonts.related", "Related settings", ItemKind::Header { desc: "" }),
            PageItem::base("fonts.get-more", "Get more fonts (App Installer)", ItemKind::Link { action: ItemAction::Spawn("nfua-install", &["--page", "browse", "--entry", "classic-web-fonts"]) }).desc("Free font packages in App Installer."),
            PageItem::base("fonts-folder", "Fonts folder", ItemKind::Link { action: ItemAction::Spawn("nfua-fontmgr", &[]) }),
        ],

        // ============================================================ SYSTEM
        "display" => vec![
            PageItem::base("disp.bright_hdr", "Brightness and colour", ItemKind::Header { desc: "" }),
            PageItem::base(
                "disp.brightness",
                "Change brightness",
                ItemKind::Custom { kind: CustomKind::DisplayBrightness },
            ).kw("brightness dim night monitor slider ddc backlight"),
            PageItem::base(
                "display.nightlight",
                "Night light",
                ItemKind::Toggle {
                    binding: SettingBinding::on_off("osd", "nightlight-state.json", "on", "nfua-osd", &["nightlight", "on"], &["nightlight", "off"], json!(false)),
                },
            ).kw("night light blue light warm colour"),
            PageItem::base("display.nightlight-settings", "Night light settings", ItemKind::Link { action: ItemAction::OpenPage("nightlight") }),
            PageItem::base("disp.scale_hdr", "Scale and layout", ItemKind::Header { desc: "" }),
            PageItem::base(
                "display.scale",
                "Change the size of text, apps, and other items",
                ItemKind::Choice {
                    options: scale_options_for_height(hw.screen_height_px),
                    binding: SettingBinding::json(
                        "shell",
                        "scale.json",
                        "scale",
                        json!(if hw.screen_height_px >= 2000 { 2.0 } else { 1.0 }),
                    ),
                },
            )
            .desc("A new size applies to newly opened apps right away, and to everything after you sign out and back in.")
            .stored("~/.config/nfua/shell/scale.json", "at the next sign-in and newly opened apps")
            .kw("scale scaling size text apps dpi zoom 100 150 200 percent hidpi"),
            PageItem::base("display-info-live", "Display resolution and refresh rate", ItemKind::Custom { kind: CustomKind::DisplayInfo })
                .kw("resolution refresh rate hz mode monitor randr"),
            PageItem::base("display.mode_picker", "Resolution and refresh rate switcher", ItemKind::Custom { kind: CustomKind::AdvancedDisplayMode })
                .kw("display resolution refresh rate hz mode apply metamode xrandr"),
            PageItem::base("display.vrr_gpu", "Variable refresh rate & GPU power limit", ItemKind::Custom { kind: CustomKind::DisplayVrrAndGpu })
                .kw("variable refresh rate vrr gsync freesync gpu power limit watts nvidia"),
            PageItem::base("disp.multi_hdr", "Multiple displays", ItemKind::Header { desc: "" }),
            PageItem::base("display.project", "Project to a second screen or TV (Win+P)", ItemKind::Link { action: ItemAction::Spawn("nfua-project", &[]) })
                .desc("PC screen only, Duplicate, Extend or Second screen only."),
            PageItem::base(
                "display.project-auto",
                "Show these choices when a display is connected",
                ItemKind::Toggle { binding: SettingBinding::json("settings", "project.json", "auto_show", json!(true)) },
            ),
            PageItem::base("disp.other_hdr", "Other display settings", ItemKind::Header { desc: "" }),
            PageItem::base("display-advanced", "Advanced display settings", ItemKind::Link { action: ItemAction::OpenPage("advanced-display") })
                .desc("Monitor, resolution, refresh rate, variable refresh, and input lag settings."),
        ],

        "advanced-display" => {
            let mut items = vec![
                PageItem::base("advdisp.hdr", "Display information", ItemKind::Header { desc: "" }),
                PageItem::base(
                    "advdisp.info",
                    "Display information",
                    ItemKind::Custom { kind: CustomKind::AdvancedDisplay },
                )
                .kw("monitor edid connection hdmi displayport cable link health resolution refresh rate hz metamode colour format bit depth dithering scale gsync vrr freesync compositor sync to vblank vsync allow flipping graphics card gpu driver power cap frame cap fps input lag latency"),
                PageItem::base("advdisp.mode_hdr", "Resolution and refresh rate", ItemKind::Header { desc: "" }),
                PageItem::base(
                    "advdisp.mode",
                    "Display resolution and refresh rate",
                    ItemKind::Custom { kind: CustomKind::AdvancedDisplayMode },
                )
                .kw("display resolution refresh rate hz mode apply metamode xrandr"),
                PageItem::base(
                    "advdisp.vrr_driver",
                    "Variable refresh rate & Driver",
                    ItemKind::Custom { kind: CustomKind::AdvancedDisplayDriver },
                )
                .kw("variable refresh rate vrr gsync freesync sync to vblank vsync allow flipping page flip driver latency"),
                PageItem::base("advdisp.games_hdr", "Games", ItemKind::Header { desc: "" }),
                PageItem::base(
                    "display.auto_fps_sync",
                    "Auto-sync game FPS cap to display refresh rate (Hz - 3)",
                    ItemKind::Toggle { binding: SettingBinding::hook("presets", "settings.json", "auto_fps_sync", "nfua-presets", json!(false)) },
                )
                .stored("~/.config/nfua/presets/settings.json → auto_fps_sync", "at once (nfua-presets)")
                .kw("auto sync game fps cap refresh rate hz vrr presets dxvk vkd3d"),
                PageItem::base(
                    "advdisp.proton_cap",
                    "Frame cap for games (Proton)",
                    ItemKind::Custom { kind: CustomKind::ProtonFrameCap },
                )
                .desc("For games run through Proton (DXVK and VKD3D); native Linux games are not affected. 0 = no cap; otherwise 30 to 1000.")
                .stored("~/.config/environment.d/proton-fps-limit.conf → DXVK_FRAME_RATE, VKD3D_FRAME_RATE", "games started after the next login")
                .kw("frame cap fps limit proton dxvk vkd3d games steam"),
                PageItem::base("advdisp.rel", "Related settings", ItemKind::Header { desc: "" }),
                PageItem::base("advdisp.mouse", "Mouse", ItemKind::Link { action: ItemAction::OpenPage("mouse") })
                    .desc("Pointer speed and acceleration.")
                    .kw("mouse pointer"),
            ];
            if crate::adv_display::has_nvidia_driver_and_settings() {
                items.push(
                    PageItem::base(
                        "advdisp.nvidia",
                        "Graphics driver settings",
                        ItemKind::Link { action: ItemAction::Spawn("nvidia-settings", &[]) },
                    )
                    .desc("The graphics driver's own settings window.")
                    .kw("graphics driver settings display"),
                );
            }
            items.push(
                PageItem::base(
                    "advdisp.xfce",
                    "Xfce display settings",
                    ItemKind::Link { action: ItemAction::Spawn("xfce4-display-settings", &[]) },
                )
                .desc("Xfce's own window for resolution, rotation and several monitors.")
                .kw("xfce display"),
            );
            items
        }

        "nightlight" => vec![
            PageItem::base("nl.hdr", "Night light", ItemKind::Header { desc: "Warmer colours at night: less blue light, easier on the eyes in the dark." }),
            PageItem::base(
                "nightlight.on",
                "Night light",
                ItemKind::Toggle {
                    binding: SettingBinding::on_off("osd", "nightlight-state.json", "on", "nfua-osd", &["nightlight", "on"], &["nightlight", "off"], json!(false)),
                },
            ),
            PageItem::base(
                "nightlight.strength",
                "Strength",
                ItemKind::Slider { min: 0, max: 100, step: 5, suffix: "%", binding: SettingBinding::hook("osd", "config.json", "nightlight_strength", "nfua-osd", json!(45)) },
            ).desc("0 = daylight colours (6500 K), 100 = the warmest (2000 K)."),
            PageItem::base("nl.sched_hdr", "Schedule", ItemKind::Header { desc: "" }),
            PageItem::base(
                "nightlight.schedule",
                "Schedule night light",
                ItemKind::Choice {
                    options: opts(&[("off", "Off (only the switch)"), ("hours", "Set hours"), ("sunset", "Sunset to sunrise")]),
                    binding: SettingBinding::hook("osd", "config.json", "nightlight_schedule", "nfua-osd", json!("off")),
                },
            ),
            PageItem::base("nightlight.from", "Turn on", ItemKind::Text { placeholder: "21:00", binding: SettingBinding::hook("osd", "config.json", "nightlight_from", "nfua-osd", json!("21:00")) }),
            PageItem::base("nightlight.to", "Turn off", ItemKind::Text { placeholder: "07:00", binding: SettingBinding::hook("osd", "config.json", "nightlight_to", "nfua-osd", json!("07:00")) }),
            PageItem::base("nightlight.fade", "Fade", ItemKind::Number { min: 0, max: 600_000, step: 500, suffix: "ms", binding: SettingBinding::hook("osd", "config.json", "nightlight_fade_ms", "nfua-osd", json!(5000)) }),
        ],

        "sound" => vec![
            PageItem::base("sound.hdr", "Output & Input Devices", ItemKind::Header { desc: "Live PipeWire / PulseAudio device selection, volume, and mute controls (via pactl)." }),
            PageItem::base(
                "sound.live",
                "Audio devices & master volume",
                ItemKind::Custom { kind: CustomKind::SoundControls },
            ).kw("sound output input speakers headphones microphone volume mute pactl pipewire"),
            PageItem::base("sound.evt_hdr", "Event sounds", ItemKind::Header { desc: "" }),
            PageItem::base(
                "sound.event_sounds",
                "Enable event sounds",
                ItemKind::Toggle { binding: SettingBinding::hook("sound", "settings.json", "enable_event_sounds", "nfua-sound", json!(true)) },
            ).stored("~/.config/nfua/sound/settings.json", "applied at once"),
            PageItem::base("sound.adv_hdr", "Advanced sound options", ItemKind::Header { desc: "" }),
            PageItem::base("sound.mixer", "App volume and device preferences", ItemKind::Link { action: ItemAction::Spawn("nfua-taskbar", &["--mixer"]) }).desc("Opens the live per-app Volume Mixer."),
            PageItem::base("sound.cpl", "Sound Control Panel", ItemKind::Link { action: ItemAction::Spawn("nfua-sound", &[]) }).desc("Playback, Recording, Sounds, Communications and device properties."),
        ],

        "powersleep" => {
            let p_opts = opts(&[
                ("0", "Never"),
                ("1", "1 minute"),
                ("5", "5 minutes"),
                ("10", "10 minutes"),
                ("15", "15 minutes"),
                ("30", "30 minutes"),
                ("60", "1 hour"),
                ("120", "2 hours"),
            ]);
            let lid_opts = opts(&[
                ("nothing", "Do nothing"),
                ("sleep", "Sleep"),
                ("hibernate", "Hibernate"),
                ("shutdown", "Shut down"),
                ("display_off", "Turn off the display"),
            ]);
            let has_bat = crate::sys_backends::has_battery();
            let mut items = vec![
                PageItem::base("pwr.scr_hdr", "Screen", ItemKind::Header { desc: "" }),
            ];
            if has_bat {
                items.push(
                    PageItem::base(
                        "power.display_off_battery",
                        "On battery power, turn off after",
                        ItemKind::Choice {
                            options: p_opts.clone(),
                            binding: SettingBinding::hook("power", "config.json", "display_off_battery", "nfua-power", json!(5)),
                        },
                    )
                    .kw("battery screen off display timeout"),
                );
            }
            items.push(
                PageItem::base(
                    "power.display_off",
                    "When plugged in, turn off after",
                    ItemKind::Choice {
                        options: p_opts.clone(),
                        binding: SettingBinding::hook("power", "config.json", "display_off", "nfua-power", json!(0)),
                    },
                ),
            );
            items.push(PageItem::base("pwr.slp_hdr", "Sleep", ItemKind::Header { desc: "" }));
            if has_bat {
                items.push(
                    PageItem::base(
                        "power.sleep_after_battery",
                        "On battery power, PC goes to sleep after",
                        ItemKind::Choice {
                            options: p_opts.clone(),
                            binding: SettingBinding::hook("power", "config.json", "sleep_after_battery", "nfua-power", json!(15)),
                        },
                    )
                    .kw("battery sleep suspend timeout"),
                );
            }
            items.push(
                PageItem::base(
                    "power.sleep_after",
                    "When plugged in, PC goes to sleep after",
                    ItemKind::Choice {
                        options: p_opts,
                        binding: SettingBinding::hook("power", "config.json", "sleep_after", "nfua-power", json!(0)),
                    },
                ),
            );
            if has_bat {
                items.push(PageItem::base("pwr.lid_hdr", "Lid", ItemKind::Header { desc: "" }));
                items.push(
                    PageItem::base(
                        "power.lid_battery",
                        "When I close the lid (on battery)",
                        ItemKind::Choice {
                            options: lid_opts.clone(),
                            binding: SettingBinding::hook("power", "config.json", "lid_battery", "nfua-power", json!("sleep")),
                        },
                    )
                    .kw("lid close battery sleep hibernate"),
                );
                items.push(
                    PageItem::base(
                        "power.lid",
                        "When I close the lid (plugged in)",
                        ItemKind::Choice {
                            options: lid_opts,
                            binding: SettingBinding::hook("power", "config.json", "lid", "nfua-power", json!("sleep")),
                        },
                    )
                    .kw("lid close plugged in sleep hibernate"),
                );
            }
            items.extend([
                PageItem::base("pwr.wake_hdr", "Lock screen & wake-up", ItemKind::Header { desc: "" }),
                PageItem::base(
                    "power.idle_lock",
                    "Lock the PC after (idle)",
                    ItemKind::Number {
                        min: 0,
                        max: 720,
                        step: 1,
                        suffix: "min (0 = never)",
                        binding: SettingBinding::hook("lockscreen", "config.json", "idle_minutes", "nfua-lockscreen", json!(0)),
                    },
                )
                .desc("Set to 0 to never lock the PC automatically when idle.")
                .kw("lock screen idle timeout away never login screensaver"),
                PageItem::base(
                    "power.wakeup_password",
                    "Password protection on wakeup",
                    ItemKind::Toggle { binding: SettingBinding::hook("power", "config.json", "wakeup_password", "nfua-power", json!(true)) },
                ).desc("On: the lock screen locks before the PC sleeps, so waking it up asks for your password."),
                PageItem::base("pwr.rel_hdr", "Related settings", ItemKind::Header { desc: "" }),
                PageItem::base("power.more", "Additional power settings", ItemKind::Link { action: ItemAction::Spawn("nfua-power", &[]) }).desc("Power plans and what the power buttons do."),
                PageItem::base("power.lockscreen", "Lock screen settings", ItemKind::Link { action: ItemAction::OpenPage("lockscreen") }).desc("Background picture, clock, and sign-in screen."),
            ]);
            if has_bat {
                items.push(
                    PageItem::base("power.battery", "Battery settings", ItemKind::Link { action: ItemAction::OpenPage("batterysaver") })
                        .desc("Battery level, health, battery saver, and charge limit."),
                );
            }
            items
        }

        "batterysaver" => vec![
            PageItem::base("bat.hdr", "Battery", ItemKind::Header { desc: "Live charge, wear health, power profile, and charge limit." }),
            PageItem::base("bat.live", "Battery status & controls", ItemKind::Custom { kind: CustomKind::BatteryLive })
                .kw("battery level health saver powerprofilesctl charge limit threshold"),
            PageItem::base("bat.rel_hdr", "Related settings", ItemKind::Header { desc: "" }),
            PageItem::base("bat.ps", "Power & sleep settings", ItemKind::Link { action: ItemAction::OpenPage("powersleep") }),
        ],

        "storage" => vec![
            PageItem::base("stor.hdr", "Storage Sense", ItemKind::Header { desc: "Optional automatic cleanup. Off until you turn it on." }),
            PageItem::base(
                "storage.sense",
                "Storage Sense (auto-empty Trash older than 30 days & low-space notice)",
                ItemKind::Toggle { binding: SettingBinding::hook("cleanup", "settings.json", "storage_sense", "nfua-cleanup", json!(false)) },
            ).stored("~/.config/nfua/cleanup/settings.json", "at once"),
            PageItem::base("storage.cleanup", "Open Disk Cleanup", ItemKind::Link { action: ItemAction::Spawn("nfua-cleanup", &[]) }),
            PageItem::base("stor.drives_hdr", "Local storage drives", ItemKind::Header { desc: "" }),
            PageItem::base("storage.drives", "Storage", ItemKind::Custom { kind: CustomKind::StorageDrives }),
        ],

        "notifications" => vec![
            PageItem::base("ac.hdr", "Notifications", ItemKind::Header { desc: "" }),
            PageItem::base("ac.focus_assist", "Focus assist", ItemKind::Toggle { binding: SettingBinding::hook("actioncenter", "config.json", "dnd", "nfua-actioncenter", json!(false)) })
                .desc("No pop-ups; notifications still go to the Notification Center."),
            PageItem::base("ac.over_fs", "Show pop-ups over full-screen windows", ItemKind::Toggle { binding: SettingBinding::hook("actioncenter", "config.json", "toasts_over_fullscreen", "nfua-actioncenter", json!(false)) }),
            PageItem::base("ac.toast_ms", "Time a pop-up stays on screen", ItemKind::Number { min: 1000, max: 60000, step: 500, suffix: "ms", binding: SettingBinding::hook("actioncenter", "config.json", "toast_ms", "nfua-actioncenter", json!(5000)) }),
            PageItem::base("ac.open", "Open the Notification Center", ItemKind::Link { action: ItemAction::Spawn("nfua-actioncenter", &[]) }),
            PageItem::base("ac.senders_hdr", "Get notifications from these senders", ItemKind::Header { desc: "Choose whether each app shows pop-ups, stays quiet in the Notification Center, or is turned off." }),
            PageItem::base("ac.senders", "Notification senders", ItemKind::Custom { kind: CustomKind::NotifSenders })
                .kw("senders apps per-app mute quiet off notifications actioncenter"),
            PageItem::base("ac.advanced", "Advanced", ItemKind::Expander { desc: "Low-priority notification behaviour." }),
            PageItem::base("ac.low_toasts", "Show pop-ups for low-priority notifications", ItemKind::Toggle { binding: SettingBinding::hook("actioncenter", "config.json", "low_urgency_toasts", "nfua-actioncenter", json!(false)) }).under("ac.advanced"),
            PageItem::base("ac.keep_low", "Keep low-priority notifications in the Notification Center", ItemKind::Toggle { binding: SettingBinding::hook("actioncenter", "config.json", "keep_low_urgency", "nfua-actioncenter", json!(true)) }).under("ac.advanced"),
            PageItem::base("ac.tray_icon", "Show the Notification Center's own tray icon", ItemKind::Toggle { binding: SettingBinding::hook("actioncenter", "config.json", "tray_icon", "nfua-actioncenter", json!(false)) }).under("ac.advanced"),
        ],

        "clipboard" => vec![
            PageItem::base("clip.hdr", "Clipboard history", ItemKind::Header { desc: "" }),
            PageItem::base(
                "clip.position",
                "Where the history opens (Win+V, Insert)",
                ItemKind::Choice {
                    options: opts(&[
                        ("tray", "Above the taskbar clock"),
                        ("screen", "Centre of the screen"),
                        ("window", "Centre of the active window"),
                        ("mouse", "At the mouse pointer"),
                    ]),
                    binding: SettingBinding::hook("clipboard", "config.json", "position", "nfua-clipboard", json!("mouse")),
                },
            ),
            PageItem::base("clip.history_size", "Recent items kept", ItemKind::Number { min: 1, max: 500, step: 5, suffix: "", binding: SettingBinding::hook("clipboard", "config.json", "history_size", "nfua-clipboard", json!(50)) }),
            PageItem::base("clip.persistence", "Keep the history across restarts", ItemKind::Toggle { binding: SettingBinding::hook("clipboard", "config.json", "persistence", "nfua-clipboard", json!(true)) })
                .desc("Off: recent items are dropped when the clipboard history starts and quits. Pinned items stay."),
            PageItem::base("clip.open", "Open clipboard history", ItemKind::Link { action: ItemAction::Spawn("nfua-clipboard", &[]) }),
            PageItem::base("clip.advanced", "Advanced", ItemKind::Expander { desc: "Pinned limit and storage budget." }),
            PageItem::base("clip.pinned_limit", "Most items that can be pinned", ItemKind::Number { min: 1, max: 500, step: 5, suffix: "", binding: SettingBinding::hook("clipboard", "config.json", "pinned_limit", "nfua-clipboard", json!(50)) }).under("clip.advanced"),
            PageItem::base("clip.size_budget_mb", "Disk space for the recent items", ItemKind::Number { min: 16, max: 4096, step: 16, suffix: "MB", binding: SettingBinding::hook("clipboard", "config.json", "size_budget_mb", "nfua-clipboard", json!(256)) }).under("clip.advanced"),
        ],

        "events" => vec![
            PageItem::base("evt.hdr", "Event Viewer tray watcher", ItemKind::Header { desc: "" }),
            PageItem::base("evt.notify_crit", "Show a notification for Critical events", ItemKind::Toggle { binding: SettingBinding::hook("eventviewer", "watcher.json", "notify_critical", "nfua-eventviewer", json!(true)) }),
            PageItem::base(
                "evt.show_icon",
                "Show the tray icon",
                ItemKind::Choice {
                    options: opts(&[("critical", "Only while there are Critical events"), ("errors", "While there are errors"), ("always", "Always")]),
                    binding: SettingBinding::hook("eventviewer", "watcher.json", "show_icon", "nfua-eventviewer", json!("critical")),
                },
            ),
            PageItem::base("evt.open", "Open Event Viewer", ItemKind::Link { action: ItemAction::Spawn("nfua-eventviewer", &[]) }),
        ],

        "multitasking" => vec![
            PageItem::base("mt.hdr", "Snap windows", ItemKind::Header { desc: "" }),
            PageItem::base(
                "edge.no_invisible_borders",
                "No invisible window borders",
                ItemKind::Toggle { binding: SettingBinding::json("edge-grab", "settings.json", "no_invisible_borders", json!(true)) },
            ).desc("Chrome and GTK apps draw no shadow margin around their windows, so the visible edge is the real edge."),
            PageItem::base(
                "edge.keep_size",
                "Keep window size when the compositor turns on or off",
                ItemKind::Toggle { binding: SettingBinding::json("edge-grab", "settings.json", "keep_size_on_compositor_switch", json!(true)) },
            ),
            PageItem::base(
                "alttab.snap_assist",
                "When I snap a window, show what I can snap next to it",
                ItemKind::Toggle { binding: SettingBinding::hook("alttab", "config.json", "snap_assist", "nfua-alttab", json!(true)) },
            ).desc("Snap Assist: after snapping a window, the free area shows other windows."),
            PageItem::base("mt.alttab", "Alt+Tab switcher settings", ItemKind::Link { action: ItemAction::OpenPage("alttab") }),
        ],

        "alttab" => vec![
            PageItem::base("at.hdr", "Alt+Tab switcher", ItemKind::Header { desc: "" }),
            PageItem::base("alttab.delay", "Wait before the panel shows", ItemKind::Number { min: 0, max: 2000, step: 10, suffix: "ms", binding: SettingBinding::hook("alttab", "config.json", "show_delay_ms", "nfua-alttab", json!(80)) })
                .desc("A quicker tap switches without showing it; 0 = show at once."),
            PageItem::base("alttab.live", "Live pictures while the panel is open", ItemKind::Toggle { binding: SettingBinding::hook("alttab", "config.json", "live", "nfua-alttab", json!(true)) }),
            PageItem::base("alttab.ws", "Show only windows of the current workspace", ItemKind::Toggle { binding: SettingBinding::hook("alttab", "config.json", "this_workspace_only", "nfua-alttab", json!(false)) }),
            PageItem::base("alttab.sticky", "Ctrl+Alt+Tab keeps the panel open until Enter, Esc or a click", ItemKind::Toggle { binding: SettingBinding::hook("alttab", "config.json", "sticky", "nfua-alttab", json!(true)) }),
            PageItem::base("alttab.advanced", "Advanced", ItemKind::Expander { desc: "Thumbnail height, FPS, and scale." }),
            PageItem::base("alttab.thumb_h", "Picture height", ItemKind::Number { min: 48, max: 400, step: 4, suffix: "px", binding: SettingBinding::hook("alttab", "config.json", "thumb_height", "nfua-alttab", json!(140)) }).under("alttab.advanced"),
            PageItem::base("alttab.fps", "Live refreshes per second, per window", ItemKind::Number { min: 1, max: 60, step: 1, suffix: "fps", binding: SettingBinding::hook("alttab", "config.json", "live_fps", "nfua-alttab", json!(15)) }).under("alttab.advanced"),
            PageItem::base("alttab.snap", "Take a small picture of a window when it comes to the front", ItemKind::Toggle { binding: SettingBinding::hook("alttab", "config.json", "snapshot_on_focus", "nfua-alttab", json!(true)) }).under("alttab.advanced"),
        ],

        "about" => vec![
            PageItem::base("about.spec_hdr", "Device specifications", ItemKind::Header { desc: "" }),
            PageItem::base("about.dev_name", "Device name", ItemKind::Value { text: hw.hostname.clone() }),
            PageItem::base("about.cpu", "Processor", ItemKind::Value { text: hw.cpu_model.clone() }),
            PageItem::base("about.ram", "Installed RAM", ItemKind::Value { text: format!("{:.1} GB", hw.ram_usable_gb) }),
            PageItem::base(
                "about.copy-specs",
                "Shareable device summary (no usernames, hostnames, IPs, or serials)",
                ItemKind::Button { button_text: "Copy specs", action: ItemAction::CopySpecs },
            ).kw("copy specs share specifications hardware os cpu gpu ram display"),
            PageItem::base("about.sys_hdr", "System", ItemKind::Header { desc: "" }),
            PageItem::base("about.edition", "Edition", ItemKind::Value { text: hw.os_pretty.clone() }),
            PageItem::base("about.kernel", "Kernel", ItemKind::Value { text: hw.kernel.clone() }),
            PageItem::base("about.desktop", "Desktop", ItemKind::Value { text: format!("{} on {}", hw.desktop_env, hw.session_type) }),
            PageItem::base("about.taskmgr", "Open Task Manager", ItemKind::Link { action: ItemAction::Spawn("nfua-taskmgr", &["--show", "performance"]) }),
            PageItem::base("about.performance", "Performance & CPU Mitigations", ItemKind::Link { action: ItemAction::OpenPage("performance") }),
            PageItem::base("about.bench", "NFUA Performance Index", ItemKind::Link { action: ItemAction::Spawn("nfua-bench", &[]) }).desc("Measure CPU, memory, disk, and GPU scores."),
            PageItem::base("about.classic", "Classic Control Panel > System", ItemKind::Link { action: ItemAction::OpenClassicSystem }).desc("View basic information about your computer & ELO rating card."),
            PageItem::base("about.sysprop_adv", "Advanced system settings", ItemKind::Link { action: ItemAction::Spawn("nfua-sysprop", &["--tab", "advanced"]) })
                .desc("Performance options, user profiles, startup and recovery, and environment variables.")
                .kw("advanced system settings sysprop system properties environment variables startup recovery performance"),
            PageItem::base("about.devmgr", "Device Manager", ItemKind::Link { action: ItemAction::Spawn("nfua-devmgr", &[]) }),
            PageItem::base("about.com_hdr", "Community & Support", ItemKind::Header { desc: "Project website, release notes, source code, issue tracker, and community chat." }),
            PageItem::base("about.community", "Community & Support", ItemKind::Custom { kind: CustomKind::AboutCommunityCard })
                .kw("community support website patch notes github report a bug issues discord"),
        ],

        "performance" => vec![
            PageItem::base("perf.mit_hdr", "CPU Security Mitigations", ItemKind::Header { desc: "Control speculative-execution protections (takes effect at next reboot)." }),
            PageItem::base("perf.mitigations", "CPU Security Mitigations", ItemKind::Custom { kind: CustomKind::PerfMitigations })
                .kw("cpu mitigations spectre meltdown speculative execution safe default max performance grub"),
            PageItem::base("perf.mem_hdr", "Memory & ZRAM", ItemKind::Header { desc: "Live RAM, compressed swap (ZRAM), and kernel VM tuning." }),
            PageItem::base("perf.memory", "Memory & ZRAM", ItemKind::Custom { kind: CustomKind::PerfMemoryZram })
                .kw("memory ram zram compressed swap swappiness page-cluster"),
            PageItem::base("perf.bench_hdr", "NFUA Performance Index", ItemKind::Header { desc: "" }),
            PageItem::base("perf.bench", "Run NFUA Performance Index", ItemKind::Link { action: ItemAction::Spawn("nfua-bench", &[]) }).desc("Benchmark processor, memory, storage, and graphics performance."),
            PageItem::base("perf.tools_hdr", "Boot & Recovery tools", ItemKind::Header { desc: "" }),
            PageItem::base("perf.startup", "Startup and Recovery (GRUB & boot menu)", ItemKind::Link { action: ItemAction::Spawn("nfua-sysprop", &["--startup"]) }),
            PageItem::base("perf.restore", "System Restore", ItemKind::Link { action: ItemAction::Spawn("nfua-restore", &[]) }).desc("Create or roll back system restore snapshots."),
            PageItem::base("perf.cleanup", "Disk Cleanup", ItemKind::Link { action: ItemAction::Spawn("nfua-cleanup", &[]) }),
            PageItem::base("perf.resmon", "Resource Monitor", ItemKind::Link { action: ItemAction::Spawn("nfua-resmon", &[]) }).desc("Inspect live CPU, disk, memory, and network activity."),
            PageItem::base("perf.taskmgr", "Task Manager (Performance tab)", ItemKind::Link { action: ItemAction::Spawn("nfua-taskmgr", &["--show", "performance"]) }),
        ],

        // ============================================================ DEVICES
        "mouse" => vec![
            PageItem::base("mouse.hdr", "Mouse & Scroll Wheel", ItemKind::Header { desc: "Adjust primary button, pointer speed, middle-click paste, and scroll wheel sensitivity." }),
            PageItem::base("mouse.live", "Mouse & scroll wheel controls", ItemKind::Custom { kind: CustomKind::MouseControls })
                .kw("mouse primary button left handed cursor speed flat guard middle click paste scroll wheel lines nfua-scroll"),
            PageItem::base("mouse.rel", "Related settings", ItemKind::Header { desc: "" }),
            PageItem::base("mouse.props", "Additional mouse options (Mouse Properties)", ItemKind::Link { action: ItemAction::Spawn("nfua-settings", &["--mouse"]) }),
        ],

        "touchpad" => vec![
            PageItem::base("tp.hdr", "Touchpad", ItemKind::Header { desc: "Configure touchpad gestures, tap-to-click, natural scrolling, and palm rejection." }),
            PageItem::base("tp.live", "Touchpad controls", ItemKind::Custom { kind: CustomKind::TouchpadLive })
                .kw("touchpad tap to click natural scrolling palm rejection disable while typing"),
            PageItem::base("tp.note", "Pointer speed and wheel lines are configured on the Mouse page.", ItemKind::Note { tone: NoteTone::Dim }),
        ],

        "bluetooth" => vec![
            PageItem::base("bt.hdr", "Bluetooth & other devices", ItemKind::Header { desc: "View Bluetooth adapters and wireless radio status." }),
            PageItem::base("bt.live", "Bluetooth adapters", ItemKind::Custom { kind: CustomKind::BluetoothLive })
                .kw("bluetooth adapter hci rfkill soft hard block wireless"),
            PageItem::base("bt.devices", "Devices and Printers", ItemKind::Link { action: ItemAction::Spawn("nfua-devices", &[]) }),
            PageItem::base("bt.devmgr", "Device Manager", ItemKind::Link { action: ItemAction::Spawn("nfua-devmgr", &[]) }),
        ],

        "autoplay" => vec![
            PageItem::base("ap.hdr", "AutoPlay", ItemKind::Header { desc: "" }),
            PageItem::base("autoplay.use", "Use AutoPlay for all media and devices", ItemKind::Custom { kind: CustomKind::AutoPlayToggle })
                .desc("On: removable drives ask or open automatically. Off: sets drives.autoplay to nothing.")
                .kw("autoplay media devices removable drive"),
            PageItem::base(
                "autoplay.removable",
                "Removable drive",
                ItemKind::Choice {
                    options: opts(&[("ask", "Ask me every time"), ("open", "Open folder to view files (File Explorer)"), ("nothing", "Take no action")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "drives.autoplay", "nfua-taskbar", json!("ask")),
                },
            ),
            PageItem::base(
                "autoplay.tray_icon",
                "Safely Remove tray icon",
                ItemKind::Toggle { binding: SettingBinding::hook("taskbar", "config.json", "drives.enabled", "nfua-taskbar", json!(true)) },
            ).desc("Show the Safely Remove Hardware indicator in the notification area."),
            PageItem::base("autoplay.import", "Import photos and videos", ItemKind::Link { action: ItemAction::Spawn("nfua-import", &[]) }),
        ],

        "printers" => vec![
            PageItem::base("pr.hdr", "Printers & scanners", ItemKind::Header { desc: "Manage local and network printers and print queues." }),
            PageItem::base("pr.open", "Open Devices & Printers", ItemKind::Link { action: ItemAction::Spawn("nfua-devices", &["--printers"]) }).desc("Add printers, manage print queues, set default printer."),
        ],

        "camera" => vec![
            PageItem::base("cam.hdr", "Camera", ItemKind::Header { desc: "Check connected webcams with a compact live preview (only active while testing)." }),
            PageItem::base("cam.note", "V4L2 webcam devices (/dev/video*) are opened only while testing.", ItemKind::Note { tone: NoteTone::Dim }),
        ],

        "typing" => vec![
            PageItem::base("typ.hdr", "Keyboard", ItemKind::Header { desc: "" }),
            PageItem::base("typ.xkb", "Keyboard layouts", ItemKind::Value { text: "US + Ukrainian (Ctrl+Shift on release) · Caps Lock = Menu".into() }),
            PageItem::base("typ.numlock", "NumLock at login", ItemKind::Value { text: "On".into() }),
            PageItem::base("typ.shortcuts", "Keyboard shortcuts", ItemKind::Link { action: ItemAction::OpenPage("keyboard-shortcuts") }),
            PageItem::base("typ.xfce", "Xfce keyboard settings", ItemKind::Link { action: ItemAction::Spawn("xfce4-keyboard-settings", &[]) }),
            PageItem::base("typ.rel", "Related settings", ItemKind::Header { desc: "" }),
            PageItem::base("typ.mouse", "Mouse settings", ItemKind::Link { action: ItemAction::OpenPage("mouse") }),
        ],

        "keyboard-shortcuts" => vec![
            PageItem::base("ks.hdr", "Keyboard shortcuts", ItemKind::Header { desc: "Global desktop hotkeys and shell commands." }),
            PageItem::base("ks.win", "Start menu / Search / Action Center", ItemKind::Value { text: "Win · Win+S · Win+A · Win+V · Win+R · Win+P · Win+G · Alt+Tab".into() }),
            PageItem::base("ks.sys", "System utilities", ItemKind::Value { text: "Ctrl+Shift+Esc (Task Manager) · Print (Snip) · F12 (Compositor) · Ctrl+Alt+Del (CAD)".into() }),
            PageItem::base("ks.xfce", "Open Xfce Keyboard Shortcuts", ItemKind::Link { action: ItemAction::Spawn("xfce4-keyboard-settings", &[]) }),
        ],

        // ============================================================ NETWORK
        "network" => vec![
            PageItem::base("net.hdr", "Network status", ItemKind::Header { desc: "Live adapter status from NetworkManager / ip & sysfs." }),
            PageItem::base("net.live", "Network adapters & addresses", ItemKind::Custom { kind: CustomKind::NetworkStatusLive })
                .kw("network status adapter ethernet wifi ipv4 gateway dns mac link speed"),
            PageItem::base("net.chg_hdr", "Change your network settings", ItemKind::Header { desc: "" }),
            PageItem::base("net.adapters", "Change adapter options", ItemKind::Link { action: ItemAction::Spawn("nfua-network", &["--page", "adapters"]) }).desc("View network adapters and change connection settings."),
            PageItem::base("net.center", "Network and Sharing Center", ItemKind::Link { action: ItemAction::Spawn("nfua-network", &["--page", "status"]) }),
            PageItem::base("net.reset", "Network reset", ItemKind::Link { action: ItemAction::Spawn("nfua-network", &["--page", "reset"]) }),
            PageItem::base("net.sharing", "Change advanced sharing settings", ItemKind::Link { action: ItemAction::Spawn("nfua-sharing", &["--advanced"]) }),
            PageItem::base("net.firewall", "NFUA Firewall", ItemKind::Link { action: ItemAction::Spawn("nfua-firewall", &[]) }),
        ],
        p if p.starts_with("network-") => {
            let args: &'static [&'static str] = match p {
                "network-ethernet" => &["--page", "ethernet"],
                "network-wifi" => &["--page", "wifi"],
                "network-airplanemode" => &["--page", "airplane"],
                "network-mobilehotspot" => &["--page", "hotspot"],
                "network-vpn" => &["--page", "vpn"],
                "network-proxy" => &["--page", "proxy"],
                _ => &["--page", "status"],
            };
            vec![
                PageItem::base("net.sub.open", "Open Network Settings", ItemKind::Link { action: ItemAction::Spawn("nfua-network", args) }),
                PageItem::base("net.sub.note", "These settings live in the Network Settings app (nfua-network); Settings opens it on this page.", ItemKind::Note { tone: NoteTone::Dim }),
            ]
        }

        // ============================================================ APPS
        "appsfeatures" => vec![
            PageItem::base("apps.hdr", "Installed packages", ItemKind::Header { desc: "Native zero-subprocess /var/lib/dpkg/status reader." }),
            PageItem::base("apps.open_inst", "Open App Installer", ItemKind::Link { action: ItemAction::Spawn("nfua-install", &[]) }),
            PageItem::base("apps.open_prog", "Programs and Features", ItemKind::Link { action: ItemAction::Spawn("nfua-programs", &[]) }),
            PageItem::base("apps.list", "Installed Packages", ItemKind::Custom { kind: CustomKind::InstalledApps }),
        ],
        "defaultapps" | "defaultapps-filetype" | "defaultapps-protocol" => vec![
            PageItem::base("def.hdr", "Choose default apps", ItemKind::Header { desc: "Live XDG MIME defaults (gio mime / xdg-mime default). Paint is Open-with only." }),
            PageItem::base("def.lock", "Lock Default Apps", ItemKind::Custom { kind: CustomKind::DefaultAppsLock })
                .kw("lock default apps protect associations installer update hijack mimeapps"),
            PageItem::base("def.live", "Default applications", ItemKind::Custom { kind: CustomKind::DefaultAppsLive })
                .kw("default apps browser text editor photo viewer file manager video player music player pdf xdg-mime"),
            PageItem::base("def.xfce", "Open Default Applications", ItemKind::Link { action: ItemAction::Spawn("xfce4-mime-settings", &[]) }),
        ],
        "startupapps" => vec![
            PageItem::base("st.hdr", "Startup Apps", ItemKind::Header { desc: "Resident daemons and login autostart entries." }),
            PageItem::base("st.open", "Open NFUA Startup", ItemKind::Link { action: ItemAction::Spawn("nfua-startup", &[]) }),
        ],
        "explorer" => vec![
            PageItem::base("exp.hdr", "View", ItemKind::Header { desc: "" }),
            PageItem::base("exp.hidden", "Show hidden files and folders", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "config.json", "show_hidden", "nfua-explorer", json!(false)) }),
            PageItem::base("exp.ext", "Show file name extensions", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "config.json", "show_ext", "nfua-explorer", json!(true)) }),
            PageItem::base(
                "exp.view",
                "Default view",
                ItemKind::Choice {
                    options: opts(&[
                        ("xlarge", "Extra large icons"),
                        ("large", "Large icons"),
                        ("medium", "Medium icons"),
                        ("small", "Small icons"),
                        ("list", "List"),
                        ("details", "Details"),
                    ]),
                    binding: SettingBinding::hook("explorer", "config.json", "view", "nfua-explorer", json!("details")),
                },
            ).desc("For folders that have no view of their own."),
            PageItem::base("exp.folders_first", "Folders first", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "config.json", "folders_first", "nfua-explorer", json!(true)) }),
            PageItem::base(
                "exp.folder_icons",
                "Folder icons",
                ItemKind::Choice {
                    options: opts(&[("classic", "Classic"), ("esports", "Esports")]),
                    binding: SettingBinding::hook("explorer", "config.json", "folder_icons", "nfua-explorer", json!("classic")),
                },
            ),
            PageItem::base("exp.folder_previews", "Folder previews on folder icons", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "config.json", "folder_previews", "nfua-explorer", json!(true)) }),
            PageItem::base("exp.nav_visible", "Show the navigation pane", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "config.json", "nav_visible", "nfua-explorer", json!(true)) }),
            PageItem::base("exp.confirm_trash", "Ask before moving to the Recycle Bin", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "config.json", "confirm_trash", "nfua-explorer", json!(true)) }),
            PageItem::base("exp.double_click_up", "Double-click empty space to go up (..)", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "config.json", "double_click_up", "nfua-explorer", json!(true)) }),
            PageItem::base("exp.copy_hdr", "Copy and move window", ItemKind::Header { desc: "" }),
            PageItem::base("exp.copy_classic", "Use the classic copy window instead of the modern one", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "copydialog.json", "classic", "nfua-copydialog", json!(false)) }),
            PageItem::base("exp.copy_details", "Open the copy window with More details", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "copydialog.json", "more_details", "nfua-copydialog", json!(true)) }),
            PageItem::base("exp.copy_parallel", "Run several copies at the same time", ItemKind::Toggle { binding: SettingBinding::hook("explorer", "copydialog.json", "parallel", "nfua-copydialog", json!(false)) }).desc("Off: one after another."),
            PageItem::base("exp.open", "Open File Explorer", ItemKind::Link { action: ItemAction::Spawn("nfua-explorer", &[]) }),
        ],
        "app-options" => vec![
            PageItem::base("ao.np_hdr", "Notepad", ItemKind::Header { desc: "" }),
            PageItem::base(
                "ao.np_theme",
                "Theme",
                ItemKind::Choice {
                    options: opts(&[("follow", "Follow the shell"), ("dark", "Dark"), ("light", "Light")]),
                    binding: SettingBinding::hook("notepad", "settings.json", "theme", "nfua-notepad", json!("follow")),
                },
            ),
            PageItem::base("ao.np_wrap", "Word wrap", ItemKind::Toggle { binding: SettingBinding::hook("notepad", "settings.json", "wrap", "nfua-notepad", json!(false)) }),
            PageItem::base("ao.np_bar", "Status bar", ItemKind::Toggle { binding: SettingBinding::hook("notepad", "settings.json", "statusbar", "nfua-notepad", json!(true)) }),
            PageItem::base("ao.np_font_pt", "Font size", ItemKind::Number { min: 1, max: 200, step: 1, suffix: "pt", binding: SettingBinding::hook("notepad", "settings.json", "font_pt", "nfua-notepad", json!(11)) }),
            PageItem::base("ao.np_restore", "Restore unsaved text on start", ItemKind::Toggle { binding: SettingBinding::hook("notepad", "settings.json", "restore_unsaved", "nfua-notepad", json!(true)) }),
            PageItem::base("ao.np_keep", "Keep unsaved text when closing", ItemKind::Toggle { binding: SettingBinding::hook("notepad", "settings.json", "keep_on_close", "nfua-notepad", json!(true)) }),

            PageItem::base("ao.pv_hdr", "Photo Viewer", ItemKind::Header { desc: "" }),
            PageItem::base("ao.pv_info", "Info panel", ItemKind::Toggle { binding: SettingBinding::hook("photoviewer", "config.json", "info_panel", "nfua-photoviewer", json!(false)) }),
            PageItem::base("ao.pv_strip", "Thumbnail strip", ItemKind::Toggle { binding: SettingBinding::hook("photoviewer", "config.json", "filmstrip", "nfua-photoviewer", json!(false)) }),
            PageItem::base("ao.pv_smooth", "Smooth zooming", ItemKind::Toggle { binding: SettingBinding::hook("photoviewer", "config.json", "smooth_zoom", "nfua-photoviewer", json!(true)) }),
            PageItem::base("ao.pv_videos", "Show video clips of the folder", ItemKind::Toggle { binding: SettingBinding::hook("photoviewer", "config.json", "show_videos", "nfua-photoviewer", json!(true)) }),

            PageItem::base("ao.snip_hdr", "Snip", ItemKind::Header { desc: "" }),
            PageItem::base("ao.snip_delay", "Wait before every Print snip", ItemKind::Number { min: 0, max: 30, step: 1, suffix: "s", binding: SettingBinding::hook("snip", "settings.json", "default_delay", "nfua-snip", json!(0)) }),
            PageItem::base("ao.snip_png", "PNG quality", ItemKind::Number { min: 0, max: 100, step: 5, suffix: "", binding: SettingBinding::hook("snip", "settings.json", "png_quality", "nfua-snip", json!(80)) }),
            PageItem::base("ao.snip_marker", "Marker width in the editor", ItemKind::Number { min: 1, max: 20, step: 1, suffix: "px", binding: SettingBinding::hook("snip", "settings.json", "marker_width", "nfua-snip", json!(4)) }),

            PageItem::base("ao.tm_hdr", "Task Manager", ItemKind::Header { desc: "White mode is under Personalisation > Colours." }),
            PageItem::base(
                "ao.tm_tab",
                "Tab shown when it opens",
                ItemKind::Choice {
                    options: opts(&[
                        ("last", "Last"),
                        ("processes", "Processes"),
                        ("performance", "Performance"),
                        ("history", "History"),
                        ("startup", "Startup"),
                        ("users", "Users"),
                        ("details", "Details"),
                        ("services", "Services"),
                    ]),
                    binding: SettingBinding::hook("taskmgr", "config.json", "defaultTab", "nfua-taskmgr", json!("last")),
                },
            ),
            PageItem::base("ao.tm_ontop", "Always on top", ItemKind::Toggle { binding: SettingBinding::hook("taskmgr", "config.json", "alwaysOnTop", "nfua-taskmgr", json!(false)) }),
            PageItem::base(
                "ao.tm_speed",
                "Update speed",
                ItemKind::Choice {
                    options: opts(&[("0", "High (0.5 s)"), ("1", "Normal (1 s)"), ("2", "Low (4 s)"), ("3", "Paused")]),
                    binding: SettingBinding::hook("taskmgr", "config.json", "speed", "nfua-taskmgr", json!(1)),
                },
            ),
            PageItem::base("ao.tm_tray", "Show a tray icon with a CPU graph", ItemKind::Toggle { binding: SettingBinding::hook("taskmgr", "config.json", "trayIcon", "nfua-taskmgr", json!(true)) }),
            PageItem::base("ao.tm_keep", "Keep running in the background", ItemKind::Toggle { binding: SettingBinding::hook("taskmgr", "config.json", "keepRunning", "nfua-taskmgr", json!(true)) }),
            PageItem::base("ao.tm_confirm", "Always ask before ending a task", ItemKind::Toggle { binding: SettingBinding::hook("taskmgr", "config.json", "confirmEndTask", "nfua-taskmgr", json!(true)) }),
            PageItem::base(
                "ao.tm_span",
                "Graph time span",
                ItemKind::Choice {
                    options: opts(&[("60", "1 minute"), ("120", "2 minutes"), ("300", "5 minutes"), ("900", "15 minutes")]),
                    binding: SettingBinding::hook("taskmgr", "config.json", "span", "nfua-taskmgr", json!(60)),
                },
            ),

            PageItem::base("ao.paint_hdr", "Paint", ItemKind::Header { desc: "" }),
            PageItem::base("ao.paint_grid", "Pixel grid", ItemKind::Toggle { binding: SettingBinding::hook("paint", "config.json", "grid", "nfua-paint", json!(false)) }),
            PageItem::base("ao.paint_bar", "Status bar", ItemKind::Toggle { binding: SettingBinding::hook("paint", "config.json", "statusbar", "nfua-paint", json!(true)) }),
            PageItem::base("ao.paint_jpeg", "JPEG save quality", ItemKind::Number { min: 1, max: 100, step: 1, suffix: "%", binding: SettingBinding::hook("paint", "config.json", "jpeg_quality", "nfua-paint", json!(92)) }),
        ],

        // ============================================================ ACCOUNTS
        "yourinfo" => vec![
            PageItem::base("acc.hdr", "Your info", ItemKind::Header { desc: "" }),
            PageItem::base("acc.live", "Your info", ItemKind::Custom { kind: CustomKind::AccountsYourInfo })
                .kw("your info account picture avatar name administrator local account"),
            PageItem::base("acc.pic", "Create your picture", ItemKind::Button { button_text: "Browse for one", action: ItemAction::Spawn("nfua-accounts", &["--dialog", "picture"]) })
                .desc("Choose an account picture via User Accounts."),
            PageItem::base("acc.manage", "Manage user accounts (User Accounts)", ItemKind::Link { action: ItemAction::Spawn("nfua-accounts", &[]) }),
        ],
        "otherusers" => vec![
            PageItem::base("ou.hdr", "Other users", ItemKind::Header { desc: "Manage additional local accounts and group memberships." }),
            PageItem::base("ou.live", "Other accounts on this PC", ItemKind::Custom { kind: CustomKind::AccountsOtherUsers })
                .kw("family other users accounts administrator standard"),
            PageItem::base("ou.add", "Add someone else to this PC", ItemKind::Button { button_text: "Add someone else", action: ItemAction::Spawn("nfua-accounts", &["--dialog", "add"]) }),
            PageItem::base("ou.open", "Open User Accounts", ItemKind::Link { action: ItemAction::Spawn("nfua-accounts", &[]) }),
        ],
        "signin" => vec![
            PageItem::base("si.pw_hdr", "Password", ItemKind::Header { desc: "" }),
            PageItem::base("signin.password", "Change your account password", ItemKind::Button { button_text: "Change", action: ItemAction::Spawn("nfua-accounts", &["--dialog", "password"]) }).desc("Opens User Accounts' password box (nfua-accounts)."),
            PageItem::base("si.auto_hdr", "Automatic sign-in", ItemKind::Header { desc: "Sign straight into your desktop without typing a password on startup." }),
            PageItem::base("signin.auto", "Automatic sign-in", ItemKind::Custom { kind: CustomKind::SigninAutologin })
                .kw("automatic sign in autologin lightdm accountsservice password bypass"),
            PageItem::base("si.req_hdr", "Require sign-in", ItemKind::Header { desc: "" }),
            PageItem::base("signin.idle", "If you've been away, lock the PC after", ItemKind::Number { min: 0, max: 720, step: 1, suffix: "min (0 = never)", binding: SettingBinding::hook("lockscreen", "config.json", "idle_minutes", "nfua-lockscreen", json!(0)) }),
            PageItem::base("signin.lockscreen", "Lock screen settings", ItemKind::Link { action: ItemAction::OpenPage("lockscreen") }),
            PageItem::base("si.start_hdr", "Get started", ItemKind::Header { desc: "" }),
            PageItem::base("signin.welcome", "Run the setup again", ItemKind::Link { action: ItemAction::Spawn("nfua-welcome", &[]) }).desc("The first sign-in Welcome wizard."),
        ],

        // ============================================================ TIME & LANGUAGE
        "dateandtime" => vec![
            PageItem::base("dt.sys_hdr", "Date & time", ItemKind::Header { desc: "System clock, NTP synchronisation, shell clock format, and dual-boot RTC." }),
            PageItem::base("dt.live", "System clock & shell formats", ItemKind::Custom { kind: CustomKind::DateTimeLive })
                .kw("date time clock timezone ntp automatic 12 hour 24 hour week start dual boot local rtc timedatectl"),
            PageItem::base("dt.hdr", "Taskbar clock", ItemKind::Header { desc: "Clock and calendar format shown on the taskbar." }),
            PageItem::base(
                "clock.time",
                "Time format",
                ItemKind::Choice {
                    options: opts(&[("%H:%M", "13:05"), ("%H:%M:%S", "13:05:09"), ("%I:%M %p", "01:05 PM")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "clock.time", "nfua-taskbar", json!("%H:%M")),
                },
            ),
            PageItem::base(
                "clock.date",
                "Date format",
                ItemKind::Choice {
                    options: opts(&[
                        ("%d.%m.%Y", "14.11.2026"),
                        ("%Y-%m-%d", "2026-11-14"),
                        ("%d/%m/%Y", "14/11/2026"),
                        ("%m/%d/%Y", "11/14/2026"),
                        ("%a %d %b", "Sat 14 Nov"),
                    ]),
                    binding: SettingBinding::hook("taskbar", "config.json", "clock.date", "nfua-taskbar", json!("%d.%m.%Y")),
                },
            ),
            PageItem::base(
                "clock.week_start",
                "First day of the week in the calendar",
                ItemKind::Choice {
                    options: opts(&[("0", "Monday"), ("6", "Sunday"), ("5", "Saturday")]),
                    binding: SettingBinding::hook("taskbar", "config.json", "clock.week_start", "nfua-taskbar", json!(0)),
                },
            ),
        ],
        "region" | "region-formats" => vec![
            PageItem::base("reg.hdr", "Regional format", ItemKind::Header { desc: "System locale and shell-wide date, time, and calendar formats." }),
            PageItem::base("reg.live", "Regional format", ItemKind::Custom { kind: CustomKind::RegionLive })
                .kw("region locale localectl numbers dates clock week start"),
            PageItem::base("reg.dt", "Date & time settings", ItemKind::Link { action: ItemAction::OpenPage("dateandtime") }),
        ],
        "language" => vec![
            PageItem::base("lang.hdr", "Preferred languages", ItemKind::Header { desc: "Active display locale and installed system locales." }),
            PageItem::base("lang.live", "Display language & locales", ItemKind::Custom { kind: CustomKind::LanguageLive })
                .kw("language display locale localectl installed"),
            PageItem::base("lang.kb", "Keyboard layouts", ItemKind::Link { action: ItemAction::OpenPage("keyboard-layouts") }),
        ],
        "keyboard-layouts" => vec![
            PageItem::base("kbl.hdr", "Input layouts", ItemKind::Header { desc: "Live X11 keyboard layout, variant, and switching options (setxkbmap)." }),
            PageItem::base("kbl.live", "Active XKB layouts", ItemKind::Custom { kind: CustomKind::KeyboardLayoutsLive })
                .kw("keyboard layout variant options xkb setxkbmap ctrl shift"),
            PageItem::base("kbl.xfce", "Open Xfce Keyboard Settings", ItemKind::Link { action: ItemAction::Spawn("xfce4-keyboard-settings", &[]) }),
        ],

        // ============================================================ GAMING
        "gaming-gamemode" => vec![
            PageItem::base("gm.hdr", "Game Mode", ItemKind::Header { desc: "Frees CPU cores for the active game and freezes selected background apps (Win+G)." }),
            PageItem::base(
                "gaming.gamemode",
                "Game Mode",
                ItemKind::Toggle {
                    binding: SettingBinding::runtime_on_off("gamemode", "state.json", "on", "nfua-gamemode", &["--on"], &["--off"], json!(false)),
                },
            ),
            PageItem::base("gaming.gm.status", "Live Game Mode status", ItemKind::Custom { kind: CustomKind::GameModeStatus })
                .kw("game mode status frozen split active"),
            PageItem::base(
                "gaming.cpu_mode",
                "CPU core assignment",
                ItemKind::Choice {
                    options: opts(&[("auto", "Auto (by CPU topology)"), ("manual", "Manual core map"), ("off", "Off (no core split)")]),
                    binding: SettingBinding::hook("gamemode", "settings.json", "cpu_mode", "nfua-gamemode", json!("auto")),
                },
            ),
            PageItem::base("gm.tools_hdr", "Benchmarks & tools", ItemKind::Header { desc: "" }),
            PageItem::base("gaming.gm.open", "Open Game Mode & Frame-Time Comparison", ItemKind::Link { action: ItemAction::Spawn("nfua-gamemode", &[]) }),
            PageItem::base("gaming.gm.bench", "Run NFUA Performance Index", ItemKind::Link { action: ItemAction::Spawn("nfua-bench", &[]) }),
        ],
        "gaming-latency" => vec![
            PageItem::base("lat.hdr", "Display & Frame Pacing", ItemKind::Header { desc: "Key knobs affecting render queue depth and input latency." }),
            PageItem::base("lat.smooth", "Smooth Gaming (Refresh - 3 FPS + VSync)", ItemKind::Custom { kind: CustomKind::SmoothGaming })
                .kw("smooth gaming fps cap frame limit vsync tearing latency framepace pacing mailbox refresh"),
            PageItem::base("gaming.advdisp", "Advanced display settings", ItemKind::Link { action: ItemAction::OpenPage("advanced-display") }),
            PageItem::base("gaming.perfpage", "Configure CPU mitigations & ZRAM in System → Performance", ItemKind::Link { action: ItemAction::OpenPage("performance") }),
        ],
        "gaming-overlay" => vec![
            PageItem::base("ov.hdr", "Overlay & Capture", ItemKind::Header { desc: "Settings for nfua-overlay (Alt+Z panel, instant replay, FPS HUD, recording)." }),
            PageItem::base("gaming.ov.hotkeys", "Global overlay hotkeys", ItemKind::Toggle { binding: SettingBinding::hook("overlay", "settings.json", "hotkeys_enabled", "nfua-overlay", json!(false)) })
                .desc("Opt-in: enables global X11 hotkey grabs (Alt+Z panel, instant replay, recording, FPS HUD)."),
            PageItem::base(
                "gaming.ov.quality",
                "Quality preset",
                ItemKind::Choice {
                    options: opts(&[("low", "Low (20 Mbit/s)"), ("balanced", "Balanced (35 Mbit/s)"), ("high", "High (60 Mbit/s)"), ("custom", "Custom")]),
                    binding: SettingBinding::hook("overlay", "settings.json", "quality", "nfua-overlay", json!("balanced")),
                },
            ),
            PageItem::base(
                "gaming.ov.fps",
                "Capture frame rate",
                ItemKind::Choice {
                    options: opts(&[("60", "60 fps"), ("120", "120 fps"), ("160", "160 fps")]),
                    binding: SettingBinding::hook("overlay", "settings.json", "fps", "nfua-overlay", json!(60)),
                },
            ),
            PageItem::base(
                "gaming.ov.codec",
                "Video codec",
                ItemKind::Choice {
                    options: opts(&[("hevc", "HEVC (H.265)"), ("h264", "H.264"), ("av1", "AV1")]),
                    binding: SettingBinding::hook("overlay", "settings.json", "codec", "nfua-overlay", json!("hevc")),
                },
            ),
            PageItem::base("gaming.ov.replay", "Instant replay buffer", ItemKind::Number { min: 30, max: 1200, step: 10, suffix: "s", binding: SettingBinding::hook("overlay", "settings.json", "replay_seconds", "nfua-overlay", json!(60)) }),
            PageItem::base("gaming.ov.bitrate", "Bitrate", ItemKind::Number { min: 5, max: 200, step: 5, suffix: "Mbps", binding: SettingBinding::hook("overlay", "settings.json", "bitrate", "nfua-overlay", json!(35)) }),
            PageItem::base("gaming.ov.cursor", "Capture mouse cursor", ItemKind::Toggle { binding: SettingBinding::hook("overlay", "settings.json", "cursor", "nfua-overlay", json!(true)) }),
            PageItem::base("gaming.ov.audio", "Capture desktop audio", ItemKind::Toggle { binding: SettingBinding::hook("overlay", "settings.json", "desktop_audio", "nfua-overlay", json!(true)) }),
            PageItem::base("gaming.ov.mic", "Capture microphone", ItemKind::Toggle { binding: SettingBinding::hook("overlay", "settings.json", "mic", "nfua-overlay", json!(false)) }),
            PageItem::base("gaming.ov.panel", "Open Overlay panel (Alt+Z)", ItemKind::Link { action: ItemAction::Spawn("nfua-overlay", &[]) }),
        ],
        "gaming-presets" => vec![
            PageItem::base("pre.hdr", "Preset Wheel", ItemKind::Header { desc: "Quickly switch visual, GPU, fan, and frame-rate profiles from the radial wheel." }),
            PageItem::base("gaming.pre.status", "Live Preset Wheel status", ItemKind::Custom { kind: CustomKind::PresetsStatus })
                .kw("preset wheel active profile status"),
            PageItem::base("gaming.pre.osd", "Show confirmation on screen when switching", ItemKind::Toggle { binding: SettingBinding::hook("presets", "settings.json", "osd", "nfua-presets", json!(true)) }),
            PageItem::base(
                "gaming.pre.theme",
                "Wheel & editor theme",
                ItemKind::Choice {
                    options: opts(&[("follow", "Follow shell"), ("dark", "Dark"), ("light", "Light")]),
                    binding: SettingBinding::hook("presets", "settings.json", "theme", "nfua-presets", json!("follow")),
                },
            ),
            PageItem::base("gaming.pre.edit", "Open Preset Wheel Editor", ItemKind::Link { action: ItemAction::Spawn("nfua-presets", &["--configure"]) }),
        ],
        "gaming-compat" => vec![
            PageItem::base("cmp.hdr", "Compatibility Frame Cap", ItemKind::Header { desc: "Environment-level FPS limiters used by compatibility translation layers." }),
            PageItem::base("gaming.auto_fps_sync", "Auto-sync game FPS cap to display refresh rate (Hz - 3)", ItemKind::Toggle { binding: SettingBinding::hook("presets", "settings.json", "auto_fps_sync", "nfua-presets", json!(false)) }),
            PageItem::base("gaming.cap", "Global compatibility frame cap", ItemKind::Custom { kind: CustomKind::ProtonFrameCap })
                .kw("frame cap fps limit proton dxvk vkd3d compatibility"),
            PageItem::base("cmp.steam_hdr", "Steam Shader Pre-Caching", ItemKind::Header { desc: "Reads Steam's config.vdf ShaderCacheManager state." }),
            PageItem::base("gaming.steam.shader", "Steam Shader Pre-Caching", ItemKind::Custom { kind: CustomKind::SteamShaderPrecache })
                .kw("steam shader pre-caching cache vulkan dxvk"),
            PageItem::base("gaming.compat.games", "Open NFUA Games launcher", ItemKind::Link { action: ItemAction::Spawn("nfua-games", &[]) }),
            PageItem::base("gaming.compat.storage", "Storage settings", ItemKind::Link { action: ItemAction::OpenPage("storage") }),
        ],
        "gaming-controllers" => vec![
            PageItem::base("ctl.hdr", "Audio & Game Controllers", ItemKind::Header { desc: "" }),
            PageItem::base("gaming.audio.sound", "Sound settings", ItemKind::Link { action: ItemAction::OpenPage("sound") }),
            PageItem::base("gaming.audio.mmsys", "Classic Sound Dialog", ItemKind::Link { action: ItemAction::Spawn("nfua-sound", &[]) }),
        ],

        // ============================================================ ACCESSIBILITY
        "a11y-vision" => vec![
            PageItem::base("a11y.v_hdr", "Display & Visual Clarity", ItemKind::Header { desc: "" }),
            PageItem::base("a11y.display", "Scale of text, apps, and display", ItemKind::Link { action: ItemAction::OpenPage("display") }).desc("Adjust UI scaling (100%–300%) and resolution."),
            PageItem::base("a11y.fonts", "Fonts & text smoothing", ItemKind::Link { action: ItemAction::OpenPage("fonts") }).desc("Hard crisp pixels vs anti-aliasing."),
            PageItem::base("a11y.colours", "Colours & theme mode", ItemKind::Link { action: ItemAction::OpenPage("colours") }),
            PageItem::base("a11y.vfx", "Visual effects & transparency", ItemKind::Link { action: ItemAction::OpenPage("visual-effects") }),
            PageItem::base("a11y.mouse", "Mouse pointer & cursor scheme", ItemKind::Link { action: ItemAction::OpenPage("mouse") }),
        ],
        "a11y-voice" => {
            let models = opts(&[("large-v3-turbo", "Large v3 Turbo"), ("large-v3", "Large v3"), ("medium", "Medium"), ("small", "Small"), ("base", "Base")]);
            let devices = opts(&[("auto", "Automatic (GPU when ready)"), ("cuda", "GPU (CUDA)"), ("cpu", "CPU only")]);
            vec![
                PageItem::base("a11y.vc_hdr", "Voice commands (Menu / Super+C)", ItemKind::Header { desc: "Speak shell commands locally using Whisper." }),
                PageItem::base("voice.model", "Voice command model", ItemKind::Choice { options: models.clone(), binding: SettingBinding::hook("voice", "settings.json", "model", "nfua-voice", json!("large-v3-turbo")) }),
                PageItem::base("voice.device", "Execution device", ItemKind::Choice { options: devices.clone(), binding: SettingBinding::hook("voice", "settings.json", "device", "nfua-voice", json!("auto")) }),
                PageItem::base("a11y.dc_hdr", "Dictation (Scroll Lock)", ItemKind::Header { desc: "Speak text directly into any focused window." }),
                PageItem::base("dictate.model", "Dictation model", ItemKind::Choice { options: models, binding: SettingBinding::hook("dictate", "settings.json", "model", "nfua-dictate", json!("large-v3-turbo")) }),
                PageItem::base("dictate.live_text", "Show live preview pill while dictating", ItemKind::Toggle { binding: SettingBinding::hook("dictate", "settings.json", "live_text", "nfua-dictate", json!(true)) }),
            ]
        }
        "a11y-keyboard" => vec![
            PageItem::base("a11y.kb_hdr", "Keyboard accessibility", ItemKind::Header { desc: "Turn on typing helpers and keyboard pointer control." }),
            PageItem::base("a11y.kb.live", "Sticky, Slow, Bounce & Mouse Keys", ItemKind::Custom { kind: CustomKind::A11yKeyboardLive })
                .kw("sticky keys slow keys bounce keys mouse keys xfconf accessibility"),
            PageItem::base("a11y.typing", "Typing & keyboard layout", ItemKind::Link { action: ItemAction::OpenPage("typing") }),
        ],

        // ============================================================ PHONE
        "phone-link" => vec![
            PageItem::base("ph.hdr", "Phone Link", ItemKind::Header { desc: "Link mobile devices for notifications, media control, file sharing, and clipboard sync." }),
            PageItem::base("phone.open", "Open Phone Link", ItemKind::Link { action: ItemAction::Spawn("nfua-phonelink", &[]) }).desc("Pair new devices, view notifications, browse files, and manage sync options."),
        ],

        // ============================================================ SEARCH
        "search-index" => vec![
            PageItem::base("srch.box_hdr", "Search box", ItemKind::Header { desc: "" }),
            PageItem::base(
                "search.flyout_layout",
                "Search box layout",
                ItemKind::Choice {
                    options: opts(&[
                        ("auto", "Automatic (Compact on a small screen, else Full)"),
                        ("full", "Full (the preview pane beside the results)"),
                        ("compact", "Compact (one narrow list)"),
                    ]),
                    binding: SettingBinding::hook("search", "config.json", "flyout.layout", "nfua-search", json!("auto")),
                },
            ),
            PageItem::base("srch.what_hdr", "What to index", ItemKind::Header { desc: "Changing this makes the index re-check every location." }),
            PageItem::base("search.content", "Search inside files", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "content.enabled", json!(true)) }),
            PageItem::base("search.content_net", "Search inside files on network shares too", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "content.network", json!(false)) }),
            PageItem::base("search.hidden", "Index hidden files and folders", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "index_hidden", json!(false)) }),
            PageItem::base("srch.perf_hdr", "Indexer performance", ItemKind::Header { desc: "" }),
            PageItem::base("search.pause_fs", "Pause indexing while a full-screen window is open", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "pause.fullscreen", json!(true)) }),
            PageItem::base("search.pause_cpu", "Pause indexing when the processor is busier than", ItemKind::Number { min: 0, max: 100, step: 5, suffix: "%", binding: SettingBinding::json("search", "config.json", "pause.cpu_percent", json!(50)) }),
        ],
        "search-permissions" => vec![
            PageItem::base("sp.hist_hdr", "History", ItemKind::Header { desc: "" }),
            PageItem::base("search.history", "Remember my searches and opened items", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "results.history", json!(true)) }),
            PageItem::base("sp.web_hdr", "Web", ItemKind::Header { desc: "" }),
            PageItem::base("search.web", "Show \"Search the web\" in the results", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "web.enabled", json!(true)) }),
            PageItem::base("sp.priv_hdr", "Privacy rules for the index", ItemKind::Header { desc: "" }),
            PageItem::base("search.skip_priv", "Never read files only their owner may read", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "content.skip_private", json!(true)) }),
            PageItem::base("search.skip_prof", "Skip browser and app profile folders", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "skip_browser_profiles", json!(true)) }),
            PageItem::base("search.skip_wine", "Skip Wine and Proton prefixes", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "skip_wine_prefixes", json!(true)) }),
            PageItem::base("search.skip_mark", "Skip folders marked .nosearch, .noindex or CACHEDIR.TAG", ItemKind::Toggle { binding: SettingBinding::json("search", "config.json", "skip_marked", json!(true)) }),
        ],

        // ============================================================ UPDATE & SECURITY
        "update" => vec![
            PageItem::base("update.card", "Update status", ItemKind::Custom { kind: CustomKind::UpdateCard })
                .kw("update check install progress history undo clean nfua os ubuntu patch notes release notes changelog"),
            PageItem::base(
                "update.auto_hdr",
                "Automatic updates",
                ItemKind::Header {
                    desc: "Off on this PC until you turn it on. Backed by nfua-install --updates auto.",
                },
            ),
            PageItem::base(
                "update.auto_live",
                "Automatic updates schedule & options",
                ItemKind::Custom { kind: CustomKind::UpdateAutoOptions },
            ).kw("automatic updates auto update schedule daily weekly time security all notify install apt periodic"),
            PageItem::base("update.history", "View update history in App Installer", ItemKind::Link { action: ItemAction::Spawn("nfua-install", &["--page", "history"]) }),
            PageItem::base("update.eventviewer", "Open Event Viewer", ItemKind::Link { action: ItemAction::Spawn("nfua-eventviewer", &[]) }),
        ],

        "backup" => vec![
            PageItem::base("bak.hdr", "Back up using Backup and Restore", ItemKind::Header { desc: "Versioned backups of your files and settings to a folder or a drive, on a schedule or now." }),
            PageItem::base("backup.open", "Back up files or restore them", ItemKind::Link { action: ItemAction::Spawn("nfua-backup", &[]) }).desc("Opens Backup and Restore: choose the drive, what to back up and when."),
            PageItem::base("backup.storage", "Drives and their backup rows", ItemKind::Link { action: ItemAction::OpenPage("storage") }),
        ],

        "security" => vec![
            PageItem::base("sec.hdr", "Security at a glance", ItemKind::Header { desc: "NFUA Security shows whether this PC is protected, one area at a time." }),
            PageItem::base("security.open", "Open NFUA Security", ItemKind::Link { action: ItemAction::Spawn("nfua-security", &[]) }),
            PageItem::base("sec.areas_hdr", "Protection areas", ItemKind::Header { desc: "" }),
            PageItem::base("security.firewall", "Firewall & network protection", ItemKind::Link { action: ItemAction::Spawn("nfua-security", &["--page", "firewall"]) }),
            PageItem::base("security.updates", "Updates", ItemKind::Link { action: ItemAction::OpenPage("update") }),
            PageItem::base("security.restore", "Restore points", ItemKind::Link { action: ItemAction::Spawn("nfua-security", &["--page", "restore"]) }),
            PageItem::base("security.backup", "Backup", ItemKind::Link { action: ItemAction::OpenPage("backup") }),
            PageItem::base("security.encryption", "Device encryption", ItemKind::Link { action: ItemAction::Spawn("nfua-security", &["--page", "encryption"]) }),
            PageItem::base("security.secureboot", "Secure Boot", ItemKind::Link { action: ItemAction::Spawn("nfua-security", &["--page", "secureboot"]) }),
            PageItem::base("sec.fw_hdr", "Firewall settings", ItemKind::Header { desc: "" }),
            PageItem::base("security.allow", "Allow an app through firewall", ItemKind::Link { action: ItemAction::Spawn("nfua-firewall", &["--page", "apps"]) }),
            PageItem::base("security.advanced", "Advanced settings", ItemKind::Link { action: ItemAction::Spawn("nfua-firewall", &["--page", "advanced"]) }),
        ],

        _ => vec![PageItem::base("empty.note", "Settings page.", ItemKind::Note { tone: NoteTone::Dim })],
    }
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub page_id: &'static str,
    pub item_key: Option<&'static str>,
    pub display: String,
    pub score: i32,
}

/// Sub-millisecond instant search across all 66 pages, categories, aliases, and every setting item!
pub fn search_catalog(query: &str, hw: &crate::sysdata::HardwareInfo, limit: usize) -> Vec<SearchHit> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    let mut hits = Vec::new();

    // Classic System entry
    if words.iter().all(|w| {
        "classic control panel system elo performance index hardware edition"
            .contains(w)
    }) {
        hits.push(SearchHit {
            page_id: "system-classic",
            item_key: None,
            display: "System   —   Control Panel (Classic)".into(),
            score: 85,
        });
    }

    for p in PAGES {
        let cat_title = find_category(p.cat_id).map(|c| c.title).unwrap_or("");
        let title_low = p.title.to_ascii_lowercase();
        let hay = format!(
            "{} {} {} {} {}",
            title_low,
            cat_title.to_ascii_lowercase(),
            p.id,
            p.aliases.join(" "),
            p.keywords
        );
        if words.iter().all(|w| hay.contains(w)) {
            let score = if title_low == q {
                100
            } else if title_low.starts_with(&q) {
                90
            } else if title_low.contains(&q) {
                80
            } else {
                60
            };
            hits.push(SearchHit {
                page_id: p.id,
                item_key: None,
                display: format!("{}   —   {}", p.title, cat_title),
                score,
            });
        }

        // Also match every individual setting item inside the page
        for it in build_page_items(p.id, hw) {
            if matches!(it.kind, ItemKind::Note { .. } | ItemKind::Header { .. }) {
                continue;
            }
            let lbl_low = it.label.to_ascii_lowercase();
            let ihay = format!("{} {} {}", lbl_low, it.keywords, it.desc.to_ascii_lowercase());
            if words.iter().all(|w| ihay.contains(w)) {
                let score = if lbl_low == q {
                    95
                } else if lbl_low.starts_with(&q) {
                    75
                } else if lbl_low.contains(&q) {
                    65
                } else {
                    45
                };
                hits.push(SearchHit {
                    page_id: p.id,
                    item_key: Some(it.key),
                    display: format!("{}   —   {} › {}", it.label, cat_title, p.title),
                    score,
                });
            }
        }
    }

    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.display.cmp(&b.display)));
    hits.truncate(limit);
    hits
}

/// Produce `--list-pages --json` output matching `nfua-settings/pagelist.py`.
pub fn list_pages_json() -> Value {
    let mut arr = Vec::new();
    for p in PAGES {
        let group = find_category(p.cat_id).map(|c| c.title).unwrap_or("");
        arr.push(json!({
            "name": p.id,
            "title": p.title,
            "group": group,
            "aliases": p.aliases,
            "keywords": p.keywords,
            "exec": ["nfua-settings", "--page", p.id],
            "kind": "page",
        }));
    }
    arr.push(json!({
        "name": "system-classic",
        "title": "System",
        "group": "Control Panel",
        "aliases": ["sysdm.cpl", "control-system"],
        "keywords": "system control panel view basic information about your computer processor ram elo performance index",
        "exec": ["nfua-settings", "--classic-system"],
        "kind": "classic",
        "icon": "nfua-settings-system",
    }));
    Value::Array(arr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysdata::load_hardware_info;

    #[test]
    fn test_catalog_counts_and_aliases() {
        assert_eq!(CATEGORIES.len(), 12);
        assert!(PAGES.len() >= 60);
        assert_eq!(find_page("ms-settings:personalization-colors").map(|p| p.id), Some("colours"));
        assert_eq!(find_page("wallpaper").map(|p| p.id), Some("background"));
        assert_eq!(find_page("updates").map(|p| p.id), Some("update"));
        assert!(is_classic_system_arg("sysdm.cpl"));
        assert!(is_classic_system_arg("classic-system"));
    }

    #[test]
    fn test_instant_search_finds_patch_notes_and_live_wallpapers() {
        let hw = load_hardware_info();
        let h1 = search_catalog("aurora silk", &hw, 10);
        assert!(h1.iter().any(|h| h.page_id == "background"), "search should find Live Wallpapers");
        let h2 = search_catalog("patch notes", &hw, 10);
        assert!(h2.iter().any(|h| h.page_id == "update" || h.page_id == "about"));
        let h3 = search_catalog("accent", &hw, 10);
        assert!(h3.iter().any(|h| h.page_id == "colours"));
        for q in [
            "UI style",
            "Modern",
            "Classic",
            "Soft Fluent",
            "modern palette",
            "titanium neon",
            "obsidian",
            "cobalt",
        ] {
            let hits = search_catalog(q, &hw, 10);
            assert!(
                hits.iter().any(|h| h.page_id == "colours" || h.page_id == "themes-icons"),
                "search for {q:?} should find Shell & Menu Style / Modern Color Palette on colours / themes-icons"
            );
        }
    }
}
