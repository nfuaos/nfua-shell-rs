//! Fast cached PNG + SVG icon loader for NFUA OS Rust UI daemons.
//!
//! Resolves real application and slot icons from:
//! 1. Explicit absolute `.png` / `.svg` file paths.
//! 2. User-assigned NFUA icon slots (`~/.config/nfua/shell/icons.json`).
//! 3. `.desktop` entry `Icon=` fields across XDG `applications` directories.
//! 4. XDG icon themes (`$XDG_DATA_HOME/icons`, `$XDG_DATA_DIRS/icons`, `/usr/share/pixmaps`)
//!    supporting both raster PNGs and scalable SVGs (via `resvg` with `default-features = false`,
//!    zero `fontdb` system-font scan bloat).

use crate::assets;
use crate::paths::{self, XdgKind};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// Decoded icon in straight (un-premultiplied) RGBA8 format.
#[derive(Debug, Clone)]
pub struct IconPixmap {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

impl IconPixmap {
    /// `true` when the pixmap is empty or every pixel is fully transparent (alpha == 0).
    /// Such icons are treated as missing so callers fall back instead of drawing nothing.
    pub fn is_blank(&self) -> bool {
        self.w == 0 || self.h == 0 || self.rgba.chunks_exact(4).all(|px| px[3] == 0)
    }
}

/// Drop invisible decode results (`None` stays `None`, all-transparent becomes `None`).
pub fn reject_blank(pix: Option<IconPixmap>) -> Option<IconPixmap> {
    pix.filter(|p| !p.is_blank())
}

/// Cached PNG/SVG icon loader.
#[derive(Debug, Default)]
pub struct IconLoader {
    cache: HashMap<(String, u32), Option<IconPixmap>>,
    desktop_icon_cache: HashMap<String, Option<String>>,
    theme_chain: Option<Vec<String>>,
    max_entries: usize,
}

impl IconLoader {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            desktop_icon_cache: HashMap::new(),
            theme_chain: None,
            max_entries: 512,
        }
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        self.desktop_icon_cache.clear();
        self.theme_chain = None;
    }

    fn themes(&mut self) -> &[String] {
        if self.theme_chain.is_none() {
            self.theme_chain = Some(active_icon_theme_chain());
        }
        self.theme_chain.as_deref().unwrap_or(&[])
    }

    /// Resolve and load an icon by name, slot, `.desktop` ID, or absolute path at `target_px`.
    pub fn load(&mut self, key: &str, target_px: u32) -> Option<&IconPixmap> {
        let trimmed = key.trim();
        let sz = target_px.clamp(8, 512);
        if trimmed.is_empty() {
            return None;
        }
        let cache_key = (trimmed.to_string(), sz);
        if !self.cache.contains_key(&cache_key) {
            if self.cache.len() >= self.max_entries {
                self.cache.clear();
            }
            let loaded = self.resolve_and_decode(trimmed, sz);
            self.cache.insert(cache_key.clone(), loaded);
        }
        self.cache.get(&cache_key).and_then(|o| o.as_ref())
    }

    /// Try multiple candidate keys in priority order (e.g. explicit icon, desktop id, wm_class).
    pub fn load_any(&mut self, candidates: &[&str], target_px: u32) -> Option<IconPixmap> {
        for &cand in candidates {
            if let Some(icon) = self.load(cand, target_px) {
                return Some(icon.clone());
            }
        }
        None
    }

    fn resolve_and_decode(&mut self, key: &str, target_px: u32) -> Option<IconPixmap> {
        // 0. Accent/custom tinted icon syntax: "tinted:#rrggbb:<inline-svg | /abs/path | icon-name>"
        if let Some(rest) = key.strip_prefix("tinted:") {
            if let Some((hex, inner)) = rest.split_once(':') {
                let hex = hex.trim();
                let inner = inner.trim();
                if inner.starts_with("<svg") {
                    return decode_svg_bytes_tinted(inner.as_bytes(), target_px, hex);
                }
                let p = Path::new(inner);
                if p.is_absolute() && p.is_file() {
                    if let Ok(bytes) = fs::read(p) {
                        let is_svg = p
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case("svg"))
                            .unwrap_or(false)
                            || bytes.windows(4).take(64).any(|w| w == b"<svg");
                        if is_svg {
                            return decode_svg_bytes_tinted(&bytes, target_px, hex);
                        }
                    }
                }
                if let Some(mut pix) = self.resolve_and_decode(inner, target_px) {
                    if let Some((r, g, b)) = crate::theme::hex_to_rgb(hex) {
                        for px in pix.rgba.chunks_exact_mut(4) {
                            if px[3] > 0 {
                                px[0] = r;
                                px[1] = g;
                                px[2] = b;
                            }
                        }
                    }
                    return Some(pix);
                }
                return None;
            }
        }

        // 1. Direct absolute path
        let as_path = Path::new(key);
        if as_path.is_absolute() && as_path.is_file() {
            return decode_icon_file(as_path, target_px);
        }

        // 2. User slot override in icons.json
        if let Some(resolved) = assets::resolve_slot_png(key, target_px, false) {
            if let Some(pix) = decode_icon_file(&resolved.path, target_px) {
                return Some(pix);
            }
        }

        // 3. If key looks like a .desktop id or app id, check its Icon= field
        let mut names_to_try: Vec<String> = Vec::new();
        if let Some(desktop_icon) = self.lookup_desktop_icon(key) {
            let p = Path::new(&desktop_icon);
            if p.is_absolute() && p.is_file() {
                if let Some(pix) = decode_icon_file(p, target_px) {
                    return Some(pix);
                }
            }
            if !desktop_icon.is_empty() {
                names_to_try.push(desktop_icon);
            }
        }

        let clean = key.strip_suffix(".desktop").unwrap_or(key);
        if !names_to_try.iter().any(|n| n == clean) {
            names_to_try.push(clean.to_string());
        }
        let lower = clean.to_lowercase();
        if lower != clean && !names_to_try.iter().any(|n| n == &lower) {
            names_to_try.push(lower.clone());
        }
        let canonical = lower.strip_suffix("-rs").unwrap_or(&lower);
        if canonical != lower && !names_to_try.iter().any(|n| n == canonical) {
            names_to_try.push(canonical.to_string());
        }

        // 4. Smart freedesktop / NFUA aliases
        for alias in icon_aliases(canonical) {
            if !names_to_try.iter().any(|n| n == alias) {
                names_to_try.push((*alias).to_string());
            }
        }

        // 5. Search icon theme dirs (active Xfce theme + Inherits + fallbacks + NFUA app icons)
        let themes = self.themes().to_vec();
        for name in &names_to_try {
            if let Some(path) = resolve_icon_path_with_themes(name, target_px, &themes) {
                if let Some(pix) = decode_icon_file(&path, target_px) {
                    return Some(pix);
                }
            }
        }
        None
    }

    fn lookup_desktop_icon(&mut self, key: &str) -> Option<String> {
        let base = key.strip_suffix(".desktop").unwrap_or(key).trim();
        if base.is_empty() || base.contains('/') {
            return None;
        }
        if let Some(cached) = self.desktop_icon_cache.get(base) {
            return cached.clone();
        }
        let mut app_dirs = vec![paths::xdg_base(XdgKind::Data).join("applications")];
        let data_dirs =
            env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        for d in data_dirs.split(':') {
            if !d.is_empty() {
                app_dirs.push(PathBuf::from(d).join("applications"));
            }
        }
        let lower = base.to_lowercase();
        let file_candidates = [format!("{base}.desktop"), format!("{lower}.desktop")];
        let mut found: Option<String> = None;
        'outer: for dir in &app_dirs {
            for fname in &file_candidates {
                let p = dir.join(fname);
                if p.is_file() {
                    if let Ok(txt) = fs::read_to_string(&p) {
                        if let Some(icon) = parse_desktop_icon(&txt) {
                            found = Some(icon);
                            break 'outer;
                        }
                    }
                }
            }
        }
        self.desktop_icon_cache.insert(base.to_string(), found.clone());
        found
    }
}

fn parse_desktop_icon(text: &str) -> Option<String> {
    let mut in_entry = false;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') && l.ends_with(']') {
            in_entry = l == "[Desktop Entry]";
            continue;
        }
        if in_entry {
            if let Some(v) = l.strip_prefix("Icon=") {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn icon_aliases(name: &str) -> &'static [&'static str] {
    match name {
        "nfua-explorer" | "system-file-manager" | "file-manager" | "explorer" | "thunar" => {
            &["nfua-explorer", "system-file-manager", "folder"]
        }
        "this-pc" | "computer" | "nfua-explorer-this-pc" => {
            &["nfua-explorer-this-pc", "computer", "drive-harddisk"]
        }
        "home" | "user-home" => &["user-home", "folder-home", "folder"],
        "trash" | "user-trash" | "recycle-bin" => {
            &["user-trash", "user-trash-full", "edit-delete"]
        }
        "folder" | "inode-directory" => &["folder", "folder-blue", "inode-directory"],
        "nfua-settings" | "preferences-system" | "settings" => {
            &["nfua-settings-control", "nfua-settings", "preferences-system"]
        }
        "nfua-games" | "nfua-gamelib" | "applications-games" | "steam" => {
            &["nfua-games", "applications-games", "steam"]
        }
        "nfua-commander" => &["nfua-commander", "nfua-explorer", "system-file-manager"],
        "nfua-clock" => &["nfua-clock", "preferences-system-time", "clock"],
        "nfua-terminal" => &["nfua-terminal", "utilities-terminal", "terminal"],
        "nfua-sticky" => &["nfua-sticky", "nfua-notepad", "accessories-text-editor"],
        "nfua-macros" => &["nfua-macros", "nfua-keybinder", "input-keyboard"],
        "nfua-snip" => &["nfua-snip", "applets-screenshooter", "accessories-screenshot"],
        "nfua-lockscreen" => &["nfua-lockscreen", "system-lock-screen", "nfua-accounts"],
        "nfua-greeter" => &["nfua-greeter", "nfua-accounts", "system-users"],
        "nfua-hwsetup" => &["nfua-hwsetup", "nfua-devmgr", "preferences-system"],
        "nfua-voice" | "nfua-dictate" => &["nfua-voice", "audio-input-microphone", "nfua-sound"],
        "nfua-alttab" => &["nfua-alttab", "preferences-system-windows", "nfua-settings"],
        "nfua-osd" => &["nfua-osd", "nfua-sound", "audio-volume-high"],
        "nfua-taskbar" => &["nfua-taskbar", "nfua-settings-cp-taskbar", "nfua-settings"],
        "nfua-desktop" => &["nfua-desktop", "user-desktop", "nfua-explorer"],
        "nfua-calc" | "accessories-calculator" | "calculator" => {
            &["nfua-calc", "accessories-calculator"]
        }
        "nfua-notepad" | "accessories-text-editor" | "notepad" | "text-x-generic" => {
            &["nfua-notepad", "accessories-text-editor", "text-x-generic"]
        }
        "nfua-paint" | "applications-graphics" | "paint" => {
            &["nfua-paint", "applications-graphics"]
        }
        "nfua-taskmgr" | "utilities-system-monitor" | "taskmgr" => {
            &["nfua-taskmgr", "nfua-resmon", "utilities-system-monitor"]
        }
        "nfua-install" | "system-software-install" => {
            &["nfua-install", "system-software-install"]
        }
        "nfua-photoviewer" | "multimedia-photo-viewer" => {
            &["nfua-photoviewer", "multimedia-photo-viewer", "image-x-generic"]
        }
        "nfua-actioncenter" => &["nfua-actioncenter", "preferences-desktop-notification"],
        "nfua-search" => &["nfua-search", "system-search"],
        "nfua-clipboard" => &["nfua-clipboard", "edit-paste"],
        "utilities-terminal" | "xfce4-terminal" | "terminal" => {
            &["utilities-terminal", "org.xfce.terminal", "xfce4-terminal", "terminal"]
        }
        "web-browser" | "browser" => &[
            "web-browser",
            "internet-web-browser",
            "applications-internet",
            "nfua-network",
        ],
        "firefox" | "firefox-esr" | "org.mozilla.firefox" => &[
            "firefox",
            "firefox-esr",
            "org.mozilla.firefox",
            "web-browser",
            "internet-web-browser",
            "applications-internet",
            "nfua-network",
        ],
        "google-chrome" | "google-chrome-stable" => &[
            "google-chrome",
            "google-chrome-stable",
            "web-browser",
            "internet-web-browser",
            "applications-internet",
            "nfua-network",
        ],
        "chromium" | "chromium-browser" | "org.chromium.chromium" => &[
            "chromium",
            "chromium-browser",
            "org.chromium.Chromium",
            "web-browser",
            "internet-web-browser",
            "applications-internet",
            "nfua-network",
        ],
        "internet-chat" => &[
            "internet-group-chat",
            "im-irc",
            "dialog-messages",
            "applications-internet",
        ],
        "multimedia-video-player" | "mpv" | "vlc" => {
            &["mpv", "vlc", "multimedia-video-player", "applications-multimedia"]
        }
        _ => &[],
    }
}

const FALLBACK_THEMES: &[&str] = &[
    "hicolor",
    "breeze-dark",
    "breeze",
    "Papirus-Dark",
    "Papirus",
    "elementary-xfce-dark",
    "elementary-xfce",
    "Adwaita",
    "Tango",
];

fn icon_base_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    dirs.push(paths::xdg_base(XdgKind::Data).join("icons"));
    if let Ok(extra) = env::var("NFUA_ICON_DIRS") {
        for d in extra.split(':') {
            if !d.is_empty() {
                let pb = PathBuf::from(d);
                if !dirs.contains(&pb) {
                    dirs.push(pb);
                }
            }
        }
    }
    let data_dirs =
        env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in data_dirs.split(':') {
        if !d.is_empty() {
            let pb = PathBuf::from(d).join("icons");
            if !dirs.contains(&pb) {
                dirs.push(pb);
            }
        }
    }
    dirs
}

/// Read the active Xfce/XDG icon theme from `~/.config/xfce4/xfconf/xfce-perchannel-xml/xsettings.xml`
/// (`/Net/IconThemeName`), or `NFUA_ICON_THEME` env override.
pub fn read_active_icon_theme() -> Option<String> {
    if let Ok(t) = env::var("NFUA_ICON_THEME") {
        let t = t.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let xsettings = paths::xdg_base(XdgKind::Config)
        .join("xfce4")
        .join("xfconf")
        .join("xfce-perchannel-xml")
        .join("xsettings.xml");
    let raw = fs::read_to_string(&xsettings).ok()?;
    parse_xsettings_icon_theme(&raw)
}

fn parse_xsettings_icon_theme(xml: &str) -> Option<String> {
    // Match: <property name="IconThemeName" type="string" value="breeze-dark-xfce"/>
    for line in xml.lines() {
        let l = line.trim();
        if !l.contains("IconThemeName") {
            continue;
        }
        if let Some(idx) = l.find("value=\"") {
            let rest = &l[idx + 7..];
            if let Some(end) = rest.find('"') {
                let val = rest[..end].trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn read_theme_inherits(theme_name: &str, dirs: &[PathBuf]) -> Vec<String> {
    let mut out = Vec::new();
    for base in dirs {
        let idx = base.join(theme_name).join("index.theme");
        let Ok(raw) = fs::read_to_string(&idx) else {
            continue;
        };
        let mut in_main = false;
        for line in raw.lines() {
            let l = line.trim();
            if l.starts_with('[') && l.ends_with(']') {
                in_main = l == "[Icon Theme]";
                continue;
            }
            if in_main {
                if let Some(val) = l.strip_prefix("Inherits=") {
                    for part in val.split(',') {
                        let p = part.trim();
                        if !p.is_empty() && !out.iter().any(|x| x == p) {
                            out.push(p.to_string());
                        }
                    }
                    return out;
                }
            }
        }
    }
    out
}

/// Active icon theme + recursive `Inherits=` chain + standard fallback themes (deduplicated).
pub fn active_icon_theme_chain() -> Vec<String> {
    let dirs = icon_base_dirs();
    let mut chain: Vec<String> = Vec::new();
    let push_unique = |t: String, list: &mut Vec<String>| {
        if !t.is_empty() && !list.iter().any(|x| x == &t) {
            list.push(t);
        }
    };

    if let Some(active) = read_active_icon_theme() {
        push_unique(active.clone(), &mut chain);
        let mut frontier = vec![active];
        for _ in 0..4 {
            let mut next = Vec::new();
            for cur in frontier {
                for parent in read_theme_inherits(&cur, &dirs) {
                    if !chain.iter().any(|x| x == &parent) {
                        chain.push(parent.clone());
                        next.push(parent);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
    }

    for &fb in FALLBACK_THEMES {
        push_unique(fb.to_string(), &mut chain);
    }
    chain
}

fn search_theme_in_dir(
    tdir: &Path,
    trimmed: &str,
    size_order: &[String],
    flat_size_order: &[String],
) -> Option<PathBuf> {
    if !tdir.is_dir() {
        return None;
    }
    const CATS: &[&str] = &[
        "apps",
        "places",
        "devices",
        "categories",
        "status",
        "actions",
        "mimetypes",
        "legacy",
    ];
    for sz in size_order {
        let sdir = tdir.join(sz);
        if !sdir.is_dir() {
            continue;
        }
        for cat in CATS {
            let png_cand = sdir.join(cat).join(format!("{trimmed}.png"));
            if png_cand.is_file() {
                return Some(png_cand);
            }
            let svg_cand = sdir.join(cat).join(format!("{trimmed}.svg"));
            if svg_cand.is_file() {
                return Some(svg_cand);
            }
        }
    }
    // Breeze / Elementary flat size folders: `<theme>/<cat>/<size>/<name>.{png,svg}`
    for cat in &["apps", "places", "devices", "categories", "actions", "status", "mimetypes"] {
        let cdir = tdir.join(cat);
        if !cdir.is_dir() {
            continue;
        }
        for sz in flat_size_order {
            let sdir = cdir.join(sz);
            if !sdir.is_dir() {
                continue;
            }
            for ext in &["png", "svg"] {
                let cand = sdir.join(format!("{trimmed}.{ext}"));
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    // Scalable / symbolic SVG folders (`<theme>/scalable/<cat>/<name>.svg`)
    for sub in &["scalable", "symbolic"] {
        let sdir = tdir.join(sub);
        if !sdir.is_dir() {
            continue;
        }
        for cat in CATS {
            let svg_cand = sdir.join(cat).join(format!("{trimmed}.svg"));
            if svg_cand.is_file() {
                return Some(svg_cand);
            }
            let sym_cand = sdir.join(cat).join(format!("{trimmed}-symbolic.svg"));
            if sym_cand.is_file() {
                return Some(sym_cand);
            }
        }
    }
    None
}

fn nfua_app_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(d) = env::var("NFUA_APPS_DIR") {
        let p = PathBuf::from(d);
        if !p.as_os_str().is_empty() && p.is_dir() {
            roots.push(p);
        }
    }
    let user_share = paths::xdg_base(XdgKind::Data).join(paths::ROOT);
    if user_share.is_dir() && !roots.contains(&user_share) {
        roots.push(user_share);
    }
    for sys in ["/usr/share/nfua", "/usr/lib/nfua"] {
        let p = PathBuf::from(sys);
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    }
    roots
}

fn find_sized_in_dir(dir: &Path, stem: &str, sizes: &[u32]) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    for &sz in sizes {
        for sep in ['_', '-'] {
            let cand = dir.join(format!("{stem}{sep}{sz}.png"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for ext in ["png", "svg"] {
        let cand = dir.join(format!("{stem}.{ext}"));
        if cand.is_file() {
            return Some(cand);
        }
    }
    let svg_sub = dir.join("svg").join(format!("{stem}.svg"));
    if svg_sub.is_file() {
        return Some(svg_sub);
    }
    None
}

/// Search NFUA packaged (`/usr/lib/nfua/nfua-*/icons`, `/usr/share/nfua/icons`) and
/// user data (`~/.local/share/nfua`, `$NFUA_APPS_DIR`) directories for exact NFUA app &
/// Control Panel icons.
fn resolve_nfua_app_icon(trimmed: &str, target_px: u32) -> Option<PathBuf> {
    if !trimmed.starts_with("nfua-") {
        return None;
    }
    const SIZES: &[u32] = &[16, 20, 22, 24, 32, 40, 44, 48, 64, 96, 128, 192, 256];
    let mut size_nums: Vec<u32> = Vec::with_capacity(SIZES.len() + 1);
    size_nums.push(target_px);
    for &z in SIZES {
        if z >= target_px && !size_nums.contains(&z) {
            size_nums.push(z);
        }
    }
    for &z in SIZES.iter().rev() {
        if z < target_px && !size_nums.contains(&z) {
            size_nums.push(z);
        }
    }

    // 1. `~/.local/share/nfua/icons` then `/usr/share/nfua/icons`
    let user_icons = paths::xdg_base(XdgKind::Data).join(paths::ROOT).join("icons");
    if let Some(p) = find_sized_in_dir(&user_icons, trimmed, &size_nums) {
        return Some(p);
    }
    let shared_dir = Path::new("/usr/share/nfua/icons");
    if let Some(p) = find_sized_in_dir(shared_dir, trimmed, &size_nums) {
        return Some(p);
    }

    let roots = nfua_app_roots();

    // 2. Control Panel icons: `nfua-settings-cp-<id>` -> `nfua-settings/assets/cpicons/<id>-<sz>.png`
    if let Some(cp_id) = trimmed.strip_prefix("nfua-settings-cp-") {
        for root in &roots {
            let cp_dir = root.join("nfua-settings").join("assets").join("cpicons");
            if let Some(p) = find_sized_in_dir(&cp_dir, cp_id, &size_nums) {
                return Some(p);
            }
        }
    }

    // 3. Start Menu link icons: `nfua-link-*` -> `nfua-startmenu/icons/links/<name>.svg`
    if trimmed.starts_with("nfua-link-") {
        for root in &roots {
            let links_dir = root.join("nfua-startmenu").join("icons").join("links");
            if let Some(p) = find_sized_in_dir(&links_dir, trimmed, &size_nums) {
                return Some(p);
            }
        }
    }

    // 4. Direct app repo `nfua-<app>/icons/app/` (e.g. `nfua-devmgr`, `app-devmgr`, `admin-accounts`)
    let short = trimmed.strip_prefix("nfua-").unwrap_or(trimmed);
    let app_folder = if let Some((base, _)) = short.split_once('-') {
        format!("nfua-{base}")
    } else {
        trimmed.to_string()
    };
    let stems = [
        trimmed.to_string(),
        format!("app-{short}"),
        format!("admin-{short}"),
        short.to_string(),
    ];
    for root in &roots {
        let base_app = root.join(&app_folder);
        for sub in ["icons/app", "icons"] {
            let dir = base_app.join(sub);
            if !dir.is_dir() {
                continue;
            }
            for stem in &stems {
                if let Some(p) = find_sized_in_dir(&dir, stem, &size_nums) {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Resolve an icon name to a `.png` or `.svg` file across active Xfce/XDG icon themes,
/// NFUA app icon directories, and `/usr/share/pixmaps`.
pub fn resolve_icon_path(name: &str, target_px: u32) -> Option<PathBuf> {
    let themes = active_icon_theme_chain();
    resolve_icon_path_with_themes(name, target_px, &themes)
}

fn resolve_icon_path_with_themes(
    name: &str,
    target_px: u32,
    themes: &[String],
) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let as_path = Path::new(trimmed);
    if as_path.is_absolute() {
        return if as_path.is_file() {
            Some(as_path.to_path_buf())
        } else {
            None
        };
    }

    let dirs = icon_base_dirs();

    // Prefer nearest larger-or-equal PNG size first, then smaller sizes.
    const SIZES: &[u32] = &[16, 20, 22, 24, 32, 40, 44, 48, 64, 96, 128, 192, 256, 512];
    let mut size_order: Vec<String> = Vec::with_capacity(SIZES.len() + 2);
    let mut flat_size_order: Vec<String> = Vec::with_capacity(SIZES.len() + 3);
    size_order.push(format!("{target_px}x{target_px}"));
    flat_size_order.push(target_px.to_string());
    for &z in SIZES {
        if z >= target_px {
            let tag = format!("{z}x{z}");
            if !size_order.contains(&tag) {
                size_order.push(tag);
            }
            let ftag = z.to_string();
            if !flat_size_order.contains(&ftag) {
                flat_size_order.push(ftag);
            }
        }
    }
    for &z in SIZES.iter().rev() {
        if z < target_px {
            let tag = format!("{z}x{z}");
            if !size_order.contains(&tag) {
                size_order.push(tag);
            }
            let ftag = z.to_string();
            if !flat_size_order.contains(&ftag) {
                flat_size_order.push(ftag);
            }
        }
    }
    flat_size_order.push("symbolic".to_string());

    // Pass 1: User local hicolor (`~/.local/share/icons/hicolor`) — user-installed NFUA/Steam icons win!
    let local_hicolor = paths::xdg_base(XdgKind::Data).join("icons").join("hicolor");
    if let Some(p) = search_theme_in_dir(&local_hicolor, trimmed, &size_order, &flat_size_order) {
        return Some(p);
    }

    // Pass 2: Active Xfce/XDG icon theme + Inherits chain + fallback themes across all icon base dirs.
    for theme in themes {
        for base in &dirs {
            if !base.is_dir() {
                continue;
            }
            let tdir = base.join(theme);
            if tdir == local_hicolor {
                continue;
            }
            if let Some(p) = search_theme_in_dir(&tdir, trimmed, &size_order, &flat_size_order) {
                return Some(p);
            }
        }
    }

    // Pass 3: NFUA packaged & user data app icon directories (`$NFUA_APPS_DIR`, `~/.local/share/nfua`, `/usr/share/nfua`, `/usr/lib/nfua`).
    if let Some(p) = resolve_nfua_app_icon(trimmed, target_px) {
        return Some(p);
    }

    // Pass 4: Direct files in `/usr/share/pixmaps` or custom dirs.
    let mut pix_dirs = dirs;
    pix_dirs.push(PathBuf::from("/usr/share/pixmaps"));
    for base in &pix_dirs {
        if !base.is_dir() {
            continue;
        }
        for ext in &["png", "svg"] {
            let direct = base.join(format!("{trimmed}.{ext}"));
            if direct.is_file() {
                return Some(direct);
            }
        }
    }
    None
}

/// Decode a `.png` or `.svg` file and scale/rasterize cleanly to `target_px × target_px` straight RGBA8.
pub fn decode_icon_file(path: &Path, target_px: u32) -> Option<IconPixmap> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = fs::read(path).ok()?;
    if ext == "svg" || ext == "svgz" {
        decode_svg_bytes(&bytes, target_px)
    } else if ext == "png" {
        decode_png_bytes(&bytes, target_px)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png_bytes(&bytes, target_px)
    } else if bytes.windows(4).take(64).any(|w| w == b"<svg") {
        decode_svg_bytes(&bytes, target_px)
    } else {
        None
    }
}

/// Decode PNG bytes and resize with bilinear filtering to fit inside `target_px × target_px`.
/// All-transparent images decode to `None` (treated as missing).
pub fn decode_png_bytes(bytes: &[u8], target_px: u32) -> Option<IconPixmap> {
    reject_blank(decode_png_bytes_raw(bytes, target_px))
}

fn decode_png_bytes_raw(bytes: &[u8], target_px: u32) -> Option<IconPixmap> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let sw = info.width;
    let sh = info.height;
    if sw == 0 || sh == 0 || sw > 4096 || sh > 4096 {
        return None;
    }
    let src = &buf[..info.buffer_size()];
    let mut rgba = vec![0u8; (sw as usize) * (sh as usize) * 4];
    match info.color_type {
        png::ColorType::Rgba => {
            rgba.copy_from_slice(src);
        }
        png::ColorType::Rgb => {
            for (i, ch) in src.chunks_exact(3).enumerate() {
                rgba[i * 4] = ch[0];
                rgba[i * 4 + 1] = ch[1];
                rgba[i * 4 + 2] = ch[2];
                rgba[i * 4 + 3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for (i, ch) in src.chunks_exact(2).enumerate() {
                rgba[i * 4] = ch[0];
                rgba[i * 4 + 1] = ch[0];
                rgba[i * 4 + 2] = ch[0];
                rgba[i * 4 + 3] = ch[1];
            }
        }
        png::ColorType::Grayscale => {
            for (i, &g) in src.iter().enumerate() {
                rgba[i * 4] = g;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = g;
                rgba[i * 4 + 3] = 255;
            }
        }
        png::ColorType::Indexed => return None,
    }
    if sw == target_px && sh == target_px {
        return Some(IconPixmap {
            w: sw,
            h: sh,
            rgba,
        });
    }
    Some(scale_rgba_fit(&rgba, sw, sh, target_px))
}

/// Rasterize SVG bytes cleanly into `target_px × target_px` straight RGBA8 using `resvg` (no `fontdb`).
/// All-transparent renders decode to `None` (treated as missing).
pub fn decode_svg_bytes(bytes: &[u8], target_px: u32) -> Option<IconPixmap> {
    reject_blank(decode_svg_bytes_raw(bytes, target_px))
}

fn decode_svg_bytes_raw(bytes: &[u8], target_px: u32) -> Option<IconPixmap> {
    let sz = target_px.clamp(8, 512);
    let opts = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(bytes, &opts).ok()?;
    let tsize = tree.size();
    let sw = tsize.width();
    let sh = tsize.height();
    if sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    let scale = (sz as f32 / sw).min(sz as f32 / sh);
    let dw = (sw * scale).round().max(1.0) as u32;
    let dh = (sh * scale).round().max(1.0) as u32;
    let ox = ((sz as f32 - sw * scale) * 0.5).max(0.0);
    let oy = ((sz as f32 - sh * scale) * 0.5).max(0.0);
    let mut pixmap = tiny_skia::Pixmap::new(sz, sz)?;
    let tf = tiny_skia::Transform::from_scale(scale, scale).post_translate(ox, oy);
    resvg::render(&tree, tf, &mut pixmap.as_mut());
    let _ = (dw, dh);
    // Un-premultiply tiny_skia premultiplied RGBA into straight RGBA8
    let mut out = vec![0u8; (sz as usize) * (sz as usize) * 4];
    for (src, dst) in pixmap.data().chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let a = src[3];
        if a == 0 {
            dst[0] = 0;
            dst[1] = 0;
            dst[2] = 0;
            dst[3] = 0;
        } else if a == 255 {
            dst.copy_from_slice(src);
        } else {
            let af = a as u32;
            dst[0] = ((src[0] as u32 * 255 + af / 2) / af).min(255) as u8;
            dst[1] = ((src[1] as u32 * 255 + af / 2) / af).min(255) as u8;
            dst[2] = ((src[2] as u32 * 255 + af / 2) / af).min(255) as u8;
            dst[3] = a;
        }
    }
    Some(IconPixmap {
        w: sz,
        h: sz,
        rgba: out,
    })
}

/// Rasterize SVG bytes tinted with `hex_color` (replaces `currentColor`, or recolors non-transparent
/// pixels if `currentColor` is absent). Guarantees crisp accent-tinted monochrome menu icons.
pub fn decode_svg_bytes_tinted(bytes: &[u8], target_px: u32, hex_color: &str) -> Option<IconPixmap> {
    let norm = crate::theme::parse_hex(hex_color)
        .unwrap_or_else(|| crate::theme::DEFAULT_ACCENT.to_string());
    if let Ok(text) = std::str::from_utf8(bytes) {
        if text.contains("currentColor") {
            let replaced = text.replace("currentColor", &norm);
            return decode_svg_bytes(replaced.as_bytes(), target_px);
        }
    }
    let mut pix = decode_svg_bytes(bytes, target_px)?;
    if let Some((r, g, b)) = crate::theme::hex_to_rgb(&norm) {
        for px in pix.rgba.chunks_exact_mut(4) {
            if px[3] > 0 {
                px[0] = r;
                px[1] = g;
                px[2] = b;
            }
        }
    }
    Some(pix)
}

fn scale_rgba_fit(src: &[u8], sw: u32, sh: u32, target_px: u32) -> IconPixmap {
    let sz = target_px.max(1);
    let scale = (sz as f32 / sw as f32).min(sz as f32 / sh as f32);
    let dw = ((sw as f32 * scale).round() as u32).clamp(1, sz);
    let dh = ((sh as f32 * scale).round() as u32).clamp(1, sz);
    let ox = (sz - dw) / 2;
    let oy = (sz - dh) / 2;
    let mut out = vec![0u8; (sz as usize) * (sz as usize) * 4];
    let sw_u = sw as usize;
    let sh_u = sh as usize;
    for y in 0..dh {
        let fy = ((y as f32 + 0.5) * (sh as f32) / (dh as f32) - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh_u - 1);
        let wy = fy - y0 as f32;
        for x in 0..dw {
            let fx =
                ((x as f32 + 0.5) * (sw as f32) / (dw as f32) - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw_u - 1);
            let wx = fx - x0 as f32;

            let i00 = (y0 * sw_u + x0) * 4;
            let i10 = (y0 * sw_u + x1) * 4;
            let i01 = (y1 * sw_u + x0) * 4;
            let i11 = (y1 * sw_u + x1) * 4;

            // Premultiplied bilinear interpolation prevents dark fringe halos on transparent edges
            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;

            let a00 = src[i00 + 3] as f32;
            let a10 = src[i10 + 3] as f32;
            let a01 = src[i01 + 3] as f32;
            let a11 = src[i11 + 3] as f32;
            let a = w00 * a00 + w10 * a10 + w01 * a01 + w11 * a11;

            let di = (((oy + y) as usize) * (sz as usize) + (ox + x) as usize) * 4;
            if a <= 0.5 {
                continue;
            }
            let r = (w00 * src[i00] as f32 * a00
                + w10 * src[i10] as f32 * a10
                + w01 * src[i01] as f32 * a01
                + w11 * src[i11] as f32 * a11)
                / a;
            let g = (w00 * src[i00 + 1] as f32 * a00
                + w10 * src[i10 + 1] as f32 * a10
                + w01 * src[i01 + 1] as f32 * a01
                + w11 * src[i11 + 1] as f32 * a11)
                / a;
            let b = (w00 * src[i00 + 2] as f32 * a00
                + w10 * src[i10 + 2] as f32 * a10
                + w01 * src[i01 + 2] as f32 * a01
                + w11 * src[i11 + 2] as f32 * a11)
                / a;
            out[di] = r.round().clamp(0.0, 255.0) as u8;
            out[di + 1] = g.round().clamp(0.0, 255.0) as u8;
            out[di + 2] = b.round().clamp(0.0, 255.0) as u8;
            out[di + 3] = a.round().clamp(0.0, 255.0) as u8;
        }
    }
    IconPixmap {
        w: sz,
        h: sz,
        rgba: out,
    }
}

/// Alpha-blend a straight RGBA8 `IconPixmap` onto an X11 BGRA32 surface buffer at `(dx, dy)`.
pub fn blit_rgba_to_bgra(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dx: i32,
    dy: i32,
    icon: &IconPixmap,
) {
    let dw = dst_w as i32;
    let dh = dst_h as i32;
    for sy in 0..icon.h as i32 {
        let py = dy + sy;
        if py < 0 || py >= dh {
            continue;
        }
        let srow = (sy as usize) * (icon.w as usize) * 4;
        let drow = (py as usize) * (dst_w as usize) * 4;
        for sx in 0..icon.w as i32 {
            let px = dx + sx;
            if px < 0 || px >= dw {
                continue;
            }
            let si = srow + (sx as usize) * 4;
            let a = icon.rgba[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = drow + (px as usize) * 4;
            if di + 3 >= dst.len() {
                continue;
            }
            let r = icon.rgba[si] as u32;
            let g = icon.rgba[si + 1] as u32;
            let b = icon.rgba[si + 2] as u32;
            if a == 255 {
                dst[di] = b as u8;
                dst[di + 1] = g as u8;
                dst[di + 2] = r as u8;
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = ((b * a + dst[di] as u32 * inv + 127) / 255) as u8;
                dst[di + 1] = ((g * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                dst[di + 2] = ((r * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_svg_rasterization_and_bgra_blit() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
            <rect x="0" y="0" width="32" height="32" fill="#0078d7"/>
        </svg>"##;
        let icon = decode_svg_bytes(svg, 48).expect("svg decode");
        assert_eq!(icon.w, 48);
        assert_eq!(icon.h, 48);
        // Center pixel must be #0078d7 (R=0, G=120, B=215, A=255)
        let ci = (24 * 48 + 24) * 4;
        assert_eq!(icon.rgba[ci], 0);
        assert_eq!(icon.rgba[ci + 1], 0x78);
        assert_eq!(icon.rgba[ci + 2], 0xd7);
        assert_eq!(icon.rgba[ci + 3], 255);

        let mut bgra = vec![0u8; 64 * 64 * 4];
        blit_rgba_to_bgra(&mut bgra, 64, 64, 8, 8, &icon);
        let di = (32 * 64 + 32) * 4;
        assert_eq!(bgra[di], 0xd7); // B
        assert_eq!(bgra[di + 1], 0x78); // G
        assert_eq!(bgra[di + 2], 0x00); // R
        assert_eq!(bgra[di + 3], 255);
    }

    #[test]
    fn test_png_decode_and_scale() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 16, 16);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            let mut pixels = vec![0u8; 16 * 16 * 4];
            for ch in pixels.chunks_exact_mut(4) {
                ch.copy_from_slice(&[240, 180, 40, 255]);
            }
            w.write_image_data(&pixels).unwrap();
        }
        let icon = decode_png_bytes(&png_bytes, 32).expect("png decode");
        assert_eq!(icon.w, 32);
        assert_eq!(icon.h, 32);
        let ci = (16 * 32 + 16) * 4;
        assert_eq!(icon.rgba[ci], 240);
        assert_eq!(icon.rgba[ci + 1], 180);
        assert_eq!(icon.rgba[ci + 2], 40);
        assert_eq!(icon.rgba[ci + 3], 255);
    }

    #[test]
    fn test_all_transparent_icons_are_treated_as_missing() {
        let blank = IconPixmap { w: 4, h: 4, rgba: vec![0u8; 4 * 4 * 4] };
        assert!(blank.is_blank());
        assert!(reject_blank(Some(blank)).is_none());
        let mut one = vec![0u8; 4 * 4 * 4];
        one[7] = 1;
        let visible = IconPixmap { w: 4, h: 4, rgba: one };
        assert!(!visible.is_blank());
        assert!(reject_blank(Some(visible)).is_some());
        assert!(IconPixmap { w: 0, h: 0, rgba: vec![] }.is_blank());

        // Fully transparent RGBA PNG decodes to None
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 8, 8);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[0u8; 8 * 8 * 4]).unwrap();
        }
        assert!(decode_png_bytes(&png_bytes, 16).is_none());

        // Empty / invisible SVG decodes to None; corrupt bytes too
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="none"/></svg>"#;
        assert!(decode_svg_bytes(svg, 16).is_none());
        assert!(decode_png_bytes(b"not a png", 16).is_none());

        // Loader falls back to the next candidate when the first file is blank
        let dir = std::env::temp_dir().join(format!("nfua-blank-icon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let blank_path = dir.join("blank.png");
        std::fs::write(&blank_path, &png_bytes).unwrap();
        let good_path = dir.join("good.svg");
        std::fs::write(
            &good_path,
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="red"/></svg>"#,
        )
        .unwrap();
        let mut loader = IconLoader::new();
        let got = loader
            .load_any(&[blank_path.to_str().unwrap(), good_path.to_str().unwrap()], 16)
            .expect("falls back to the visible icon");
        assert!(!got.is_blank());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_desktop_icon_entry() {
        let desktop = "[Desktop Entry]\nName=Demo\nIcon=nfua-explorer\n[Desktop Action New]\nIcon=other\n";
        assert_eq!(
            parse_desktop_icon(desktop).as_deref(),
            Some("nfua-explorer")
        );
    }

    #[test]
    fn test_tinted_svg_replaces_current_color() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32"><rect x="4" y="4" width="24" height="24" fill="currentColor"/></svg>"##;
        let mut loader = IconLoader::new();
        let key = format!("tinted:#0078d7:{svg}");
        let pix = loader.load(&key, 32).expect("tinted inline svg");
        let ci = (16 * 32 + 16) * 4;
        assert_eq!(pix.rgba[ci], 0x00);
        assert_eq!(pix.rgba[ci + 1], 0x78);
        assert_eq!(pix.rgba[ci + 2], 0xd7);
        assert_eq!(pix.rgba[ci + 3], 255);
    }

    #[test]
    fn test_parse_xsettings_icon_theme_and_nfua_dir_lookup() {
        let xml = r#"<?xml version="1.1" encoding="UTF-8"?>
<channel name="xsettings" version="1.0">
  <property name="Net" type="empty">
    <property name="ThemeName" type="string" value="Arc-Dark"/>
    <property name="IconThemeName" type="string" value="breeze-dark-xfce"/>
  </property>
</channel>"#;
        assert_eq!(
            parse_xsettings_icon_theme(xml).as_deref(),
            Some("breeze-dark-xfce")
        );

        // Verify temporary NFUA app icon directory lookup via NFUA_APPS_DIR
        let tmp = std::env::temp_dir().join(format!(
            "nfua-rust-lab-icon-test-{}",
            std::process::id()
        ));
        let app_dir = tmp.join("nfua-demoapp").join("icons").join("app");
        let _ = fs::create_dir_all(&app_dir);
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="#22aa44"/></svg>"##;
        let svg_path = app_dir.join("app-demoapp.svg");
        fs::write(&svg_path, svg).unwrap();
        let prev = env::var("NFUA_APPS_DIR").ok();
        env::set_var("NFUA_APPS_DIR", &tmp);
        let resolved = resolve_nfua_app_icon("nfua-demoapp", 32);
        if let Some(p) = prev {
            env::set_var("NFUA_APPS_DIR", p);
        } else {
            env::remove_var("NFUA_APPS_DIR");
        }
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(resolved, Some(svg_path));
    }

    #[test]
    fn test_firefox_never_aliases_to_chrome() {
        let ff = icon_aliases("firefox");
        assert!(ff.contains(&"firefox"));
        assert!(ff.contains(&"firefox-esr"));
        assert!(ff.contains(&"org.mozilla.firefox"));
        assert!(ff.contains(&"web-browser"));
        assert!(
            !ff.contains(&"google-chrome") && !ff.contains(&"chromium"),
            "firefox must never alias to chrome/chromium: {ff:?}"
        );

        let chrome = icon_aliases("google-chrome");
        assert!(!chrome.contains(&"firefox") && !chrome.contains(&"chromium"));
        assert!(chrome.contains(&"web-browser"));

        let chromium = icon_aliases("chromium");
        assert!(!chromium.contains(&"firefox") && !chromium.contains(&"google-chrome"));
        assert!(chromium.contains(&"web-browser"));
    }
}
