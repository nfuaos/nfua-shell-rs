//! Theme-aware PNG/SVG icon cache for NFUA Commander.
//!
//! Resolves:
//! - Real `breeze` (Light) / `breeze-dark` (Dark) action, device, and colorful MIME icons
//! - Real carried classic / esports / quick-access yellow folder PNGs (with hidden 50% opacity
//!   and crisp NFUA-cyan chamfered link badge)
//! - Clean procedural fallback rasterizers when running in minimal environments without icon packs

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};

use crate::fs_model::{is_archive, Entry};

const FOLDER_SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64];

pub struct CommanderIcons {
    pub loader: IconLoader,
    cache: HashMap<(String, u32, bool), Option<IconPixmap>>,
    folder_roots: Vec<PathBuf>,
    icon_theme_roots: Vec<PathBuf>,
    xdg_named_dirs: HashMap<PathBuf, &'static str>,
}

impl CommanderIcons {
    pub fn new() -> Self {
        Self {
            loader: IconLoader::new(),
            cache: HashMap::new(),
            folder_roots: discover_folder_icon_roots(),
            icon_theme_roots: discover_icon_theme_roots(),
            xdg_named_dirs: discover_xdg_named_dirs(),
        }
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        self.loader.clear();
    }

    /// Load a theme icon (toolbar, drive, menu, go-up, MIME) honoring Dark (`breeze-dark`) vs Light (`breeze`).
    pub fn load_themed(&mut self, name: &str, px: u32, light: bool, prefer_colorful: bool) -> Option<IconPixmap> {
        let sz = px.clamp(12, 128);
        let key = (
            format!("{name}:{}", if prefer_colorful { "c" } else { "a" }),
            sz,
            light,
        );
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }

        let theme_order: &[&str] = if light {
            &["breeze", "elementary-xfce", "Adwaita", "hicolor"]
        } else {
            &["breeze-dark", "elementary-xfce-dark", "breeze", "Adwaita", "hicolor"]
        };

        let found = self
            .find_in_themes(name, sz, theme_order, prefer_colorful)
            .or_else(|| self.loader.load(name, sz).cloned());

        self.cache.insert(key, found.clone());
        found
    }

    /// Resolve icon for a file/directory row in a panel.
    pub fn icon_for_entry(
        &mut self,
        e: &Entry,
        px: u32,
        light: bool,
        yellow_folders: bool,
        folder_set: &str,
        browse_archives: bool,
    ) -> IconPixmap {
        let sz = px.clamp(12, 64);
        if e.up {
            if let Some(ic) = self.load_themed("go-up", sz, light, true) {
                return ic;
            }
            return draw_up_arrow_fallback(sz, light);
        }

        if e.is_dir {
            if yellow_folders {
                let pic = self.named_folder_pic(&e.path);
                if let Some(ic) = self.load_folder_set_icon(folder_set, pic, sz, e.hidden, e.is_link) {
                    return ic;
                }
            }
            if let Some(mut ic) = self.load_themed(
                if e.is_link { "folder-link" } else { "folder" },
                sz,
                light,
                true,
            ) {
                if e.hidden {
                    apply_half_opacity(&mut ic);
                }
                if e.is_link {
                    draw_link_badge(&mut ic);
                }
                return ic;
            }
            return draw_yellow_folder_fallback(sz, e.hidden, e.is_link, false);
        }

        if yellow_folders && browse_archives && is_archive(&e.name) {
            if folder_set != "quick-access" {
                if let Some(ic) =
                    self.load_folder_set_icon(folder_set, "folder-archive", sz, e.hidden, e.is_link)
                {
                    return ic;
                }
            }
        }

        for &mime_icon in mime_icon_candidates(e) {
            if let Some(ic) = self.load_themed(mime_icon, sz, light, true) {
                return ic;
            }
        }
        if let Some(ic) = self.load_themed("text-plain", sz, light, true) {
            return ic;
        }
        if let Some(ic) = self.load_themed("text-x-generic", sz, light, true) {
            return ic;
        }
        draw_file_fallback(sz, light, e)
    }

    fn named_folder_pic(&self, path: &Path) -> &'static str {
        let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.xdg_named_dirs.get(&real).copied().unwrap_or("folder")
    }

    fn load_folder_set_icon(
        &mut self,
        set_name: &str,
        pic_name: &str,
        sz: u32,
        hidden: bool,
        is_link: bool,
    ) -> Option<IconPixmap> {
        let actual_pic = if set_name == "quick-access" {
            if pic_name == "folder-archive" {
                return None;
            }
            "qa-folder"
        } else {
            pic_name
        };
        let key = (
            format!("fset:{set_name}:{actual_pic}:{hidden}:{is_link}"),
            sz,
            false,
        );
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }

        // Choose nearest size >= sz, else largest available
        let mut pick_size = *FOLDER_SIZES
            .iter()
            .find(|&&s| s >= sz)
            .unwrap_or(&64);
        let mut decoded: Option<IconPixmap> = None;
        for root in &self.folder_roots {
            let dir = root.join(set_name);
            let cand = dir.join(format!("{actual_pic}_{pick_size}.png"));
            if cand.is_file() {
                decoded = icon_loader::decode_icon_file(&cand, sz);
                if decoded.is_some() {
                    break;
                }
            }
            // Fallback to plain folder_<sz>.png if named picture isn't in set
            if actual_pic != "folder" {
                let fb = dir.join(format!("folder_{pick_size}.png"));
                if fb.is_file() {
                    decoded = icon_loader::decode_icon_file(&fb, sz);
                    if decoded.is_some() {
                        break;
                    }
                }
            }
            for &s in FOLDER_SIZES.iter().rev() {
                pick_size = s;
                let fb = dir.join(format!("{actual_pic}_{s}.png"));
                if fb.is_file() {
                    decoded = icon_loader::decode_icon_file(&fb, sz);
                    if decoded.is_some() {
                        break;
                    }
                }
            }
            if decoded.is_some() {
                break;
            }
        }

        if let Some(ref mut ic) = decoded {
            if hidden {
                apply_half_opacity(ic);
            }
            if is_link {
                draw_link_badge(ic);
            }
        }

        self.cache.insert(key, decoded.clone());
        decoded
    }

    fn find_in_themes(
        &self,
        name: &str,
        target_px: u32,
        themes: &[&str],
        prefer_colorful: bool,
    ) -> Option<IconPixmap> {
        let subdirs: &[&str] = if prefer_colorful {
            // Exact 1:1 with Python `colorful()` which prefers 64 -> 48 -> 32 for vivid colored Breeze icons
            &[
                "mimetypes/64",
                "mimetypes/32",
                "devices/64",
                "devices/32",
                "devices/24",
                "devices/22",
                "places/64",
                "places/48",
                "places/32",
                "apps/64",
                "apps/48",
                "apps/32",
                "actions/32",
                "actions/24",
                "actions/22",
                "actions/16",
                "status/64",
                "status/32",
                "status/24",
                "status/22",
            ]
        } else {
            &[
                "actions/22",
                "actions/24",
                "actions/32",
                "actions/16",
                "devices/64",
                "devices/22",
                "devices/16",
                "places/32",
                "places/22",
                "apps/64",
                "apps/48",
                "apps/32",
                "mimetypes/64",
                "mimetypes/32",
                "status/22",
            ]
        };

        for &theme in themes {
            for root in &self.icon_theme_roots {
                let tdir = root.join(theme);
                if !tdir.is_dir() {
                    continue;
                }
                for &sub in subdirs {
                    let sdir = tdir.join(sub);
                    for ext in ["svg", "png"] {
                        let cand = sdir.join(format!("{name}.{ext}"));
                        if cand.is_file() {
                            if let Some(ic) = icon_loader::decode_icon_file(&cand, target_px) {
                                return Some(ic);
                            }
                        }
                    }
                }
            }
        }
        None
    }
}

fn discover_folder_icon_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(over) = env::var("NFUA_COMMANDER_ICONS") {
        let p = PathBuf::from(over);
        if p.join("folders").is_dir() {
            roots.push(p.join("folders"));
        } else if p.is_dir() {
            roots.push(p);
        }
    }
    for sys in [
        "/usr/lib/nfua/nfua-commander/icons/folders",
        "/usr/share/nfua-commander/icons/folders",
    ] {
        let p = PathBuf::from(sys);
        if p.is_dir() {
            roots.push(p);
        }
    }
    // Check sibling `nfua-commander/icons/folders` next to workspace parent (portable, zero hardcoded usernames)
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().take(6) {
            let cand = anc.join("nfua-commander").join("icons").join("folders");
            if cand.is_dir() && !roots.contains(&cand) {
                roots.push(cand);
            }
        }
    }
    roots
}

fn discover_icon_theme_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let data_home = paths::xdg_base(XdgKind::Data).join("icons");
    if data_home.is_dir() {
        roots.push(data_home);
    }
    if let Ok(dirs) = env::var("XDG_DATA_DIRS") {
        for d in dirs.split(':') {
            if d.is_empty() {
                continue;
            }
            let p = PathBuf::from(d).join("icons");
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    for d in ["/usr/local/share/icons", "/usr/share/icons"] {
        let p = PathBuf::from(d);
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    }
    roots
}

fn discover_xdg_named_dirs() -> HashMap<PathBuf, &'static str> {
    let mut out = HashMap::new();
    let home = PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/".into()));
    let home_real = fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
    out.insert(home_real.clone(), "folder-home");

    let cfg = paths::xdg_base(XdgKind::Config).join("user-dirs.dirs");
    let Ok(raw) = fs::read_to_string(cfg) else {
        return out;
    };
    let mappings: &[(&str, &str)] = &[
        ("DESKTOP", "folder-desktop"),
        ("DOCUMENTS", "folder-documents"),
        ("DOWNLOAD", "folder-downloads"),
        ("MUSIC", "folder-music"),
        ("PICTURES", "folder-pictures"),
        ("VIDEOS", "folder-videos"),
    ];
    for line in raw.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("XDG_") else {
            continue;
        };
        let Some((key_part, val_part)) = rest.split_once('=') else {
            continue;
        };
        let Some(key) = key_part.strip_suffix("_DIR") else {
            continue;
        };
        let Some(&(_, icon_name)) = mappings.iter().find(|&&(k, _)| k == key) else {
            continue;
        };
        let val = val_part
            .trim()
            .trim_matches('"')
            .replace("$HOME", &home.to_string_lossy());
        if !val.starts_with('/') {
            continue;
        }
        let real = fs::canonicalize(&val).unwrap_or_else(|_| PathBuf::from(&val));
        if real != home_real {
            out.insert(real, icon_name);
        }
    }
    out
}

pub fn mime_icon_candidates(e: &Entry) -> &'static [&'static str] {
    let ext = e.ext.to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => &["application-pdf"],
        "md" | "markdown" => &["text-markdown", "text-plain"],
        "json" => &["application-json", "text-plain"],
        "html" | "htm" => &["text-html", "text-plain"],
        "xml" => &["application-xml", "text-xml", "text-plain"],
        "css" => &["text-css", "text-plain"],
        "rs" => &["text-rust", "text-x-script", "text-plain"],
        "py" => &["text-x-python", "text-x-script", "text-plain"],
        "sh" | "bash" | "zsh" => &["application-x-shellscript", "text-x-script", "text-plain"],
        "c" | "h" => &["text-x-csrc", "text-plain"],
        "cpp" | "cc" | "cxx" | "hpp" => &["text-x-c++src", "text-plain"],
        "js" | "mjs" => &["application-javascript", "text-x-script", "text-plain"],
        "ts" => &["application-x-typescript", "application-javascript", "text-plain"],
        "tif" | "tiff" => &["image-tiff", "image-x-generic"],
        "png" => &["image-png", "image-x-generic"],
        "jpg" | "jpeg" => &["image-jpeg", "image-x-generic"],
        "svg" => &["image-svg+xml", "image-x-generic"],
        "webp" | "gif" | "bmp" | "ico" => &["image-x-generic"],
        "mp4" | "m4v" => &["video-mp4", "video-x-generic"],
        "mkv" => &["video-x-matroska", "video-x-generic"],
        "webm" => &["video-webm", "video-x-generic"],
        "avi" => &["video-x-msvideo", "video-x-generic"],
        "mov" | "qt" => &["video-quicktime", "video-x-generic"],
        "mp3" => &["audio-mpeg", "audio-x-generic"],
        "flac" => &["audio-flac", "audio-x-generic"],
        "ogg" | "opus" => &["audio-x-vorbis+ogg", "audio-x-generic"],
        "wav" => &["audio-x-wav", "audio-x-generic"],
        "m4a" => &["audio-mp4", "audio-x-generic"],
        "zip" | "cbz" | "jar" | "apk" | "whl" => &["application-zip", "application-x-archive"],
        "tar" => &["application-x-tar", "application-x-archive"],
        "gz" | "tgz" => &["application-x-compressed-tar", "application-gzip", "application-x-archive"],
        "bz2" | "tbz" | "tbz2" => &["application-x-bzip-compressed-tar", "application-x-bzip", "application-x-archive"],
        "xz" | "txz" => &["application-x-xz-compressed-tar", "application-x-xz", "application-x-archive"],
        "zst" | "tzst" => &["application-x-zstd-compressed-tar", "application-zstd", "application-x-archive"],
        "7z" => &["application-x-7z-compressed", "application-x-archive"],
        "rar" | "cbr" => &["application-vnd.rar", "application-x-rar", "application-x-archive"],
        "deb" => &["application-vnd.debian.binary-package", "application-x-deb", "package-x-generic"],
        "rpm" => &["application-x-rpm", "package-x-generic"],
        "iso" => &["application-x-cd-image"],
        "desktop" => &["application-x-desktop"],
        "csv" | "ods" | "xlsx" => &["x-office-spreadsheet", "text-csv"],
        "doc" | "docx" | "odt" => &["x-office-document"],
        "txt" | "log" | "cfg" | "conf" | "ini" | "env" | "toml" | "yaml" | "yml" | "db" => {
            &["text-plain", "text-x-generic"]
        }
        _ if e.executable => &["application-x-executable", "text-plain"],
        _ => &["text-plain", "text-x-generic"],
    }
}

fn apply_half_opacity(ic: &mut IconPixmap) {
    for px in ic.rgba.chunks_exact_mut(4) {
        px[3] /= 2;
    }
}

/// NFUA cyan chamfered link badge in bottom-right corner (1:1 with `_link_badge` in twincmd.py).
fn draw_link_badge(ic: &mut IconPixmap) {
    let n = ic.w.min(ic.h) as i32;
    if n < 12 {
        return;
    }
    let b = ((n as f32 * 0.5).round() as i32).max(9);
    let c = (b / 4).max(2);
    let x0 = n - b;
    let y0 = n - b;
    let rim = [0x0b, 0x12, 0x20, 0xff];
    let cyan = [0x38, 0xbd, 0xf8, 0xff];

    let mut set_px = |px: i32, py: i32, col: [u8; 4]| {
        if px >= 0 && py >= 0 && (px as u32) < ic.w && (py as u32) < ic.h {
            let off = ((py as u32 * ic.w + px as u32) * 4) as usize;
            ic.rgba[off..off + 4].copy_from_slice(&col);
        }
    };

    let mut plate = |x: i32, y: i32, x1: i32, y1: i32, k: i32, col: [u8; 4]| {
        for yy in y..=y1 {
            let d = (k - (yy - y)).max(k - (y1 - yy)).max(0);
            for xx in (x + d)..=(x1 - d) {
                set_px(xx, yy, col);
            }
        }
    };

    plate(x0, y0, n - 1, n - 1, c, rim);
    plate(x0 + 1, y0 + 1, n - 2, n - 2, (c - 1).max(1), cyan);

    if b < 12 {
        let ox = x0 + (b - 5) / 2;
        let oy = y0 + (b - 5) / 2;
        let pat = ["..###", "...##", "..#.#", ".#...", "#...."];
        for (r, row) in pat.iter().enumerate() {
            for (col_i, ch) in row.bytes().enumerate() {
                if ch == b'#' {
                    set_px(ox + col_i as i32, oy + r as i32, rim);
                }
            }
        }
    } else {
        let m = (b / 4).max(2);
        let ax0 = x0 + m;
        let ay0 = n - 1 - m;
        let ax1 = n - 1 - m;
        let ay1 = y0 + m;
        let steps = (ax1 - ax0).max(ay0 - ay1).max(1);
        let t = (b / 8).max(1);
        for s in 0..=steps {
            let px = ax0 + (ax1 - ax0) * s / steps;
            let py = ay0 + (ay1 - ay0) * s / steps;
            for dy in 0..t {
                for dx in 0..t {
                    set_px(px + dx, py + dy, rim);
                }
            }
        }
        let head = ((ax1 - ax0) / 2).max(2);
        for d in 0..=head {
            for dy in 0..t {
                set_px(ax1 - d, ay1 + dy, rim);
                set_px(ax1 - dy, ay1 + d, rim);
            }
        }
    }
}

fn draw_yellow_folder_fallback(sz: u32, hidden: bool, is_link: bool, archive: bool) -> IconPixmap {
    let mut rgba = vec![0u8; (sz * sz * 4) as usize];
    let n = sz as i32;
    let mut fill = |x: i32, y: i32, w: i32, h: i32, col: [u8; 4]| {
        for py in y.max(0)..(y + h).min(n) {
            for px in x.max(0)..(x + w).min(n) {
                let off = ((py as u32 * sz + px as u32) * 4) as usize;
                rgba[off..off + 4].copy_from_slice(&col);
            }
        }
    };
    let border = [0xb8, 0x86, 0x0b, 0xff];
    let tab_col = [0xe8, 0xb8, 0x28, 0xff];
    let body_col = [0xf6, 0xc9, 0x3b, 0xff];
    let hi_col = [0xff, 0xe4, 0x7a, 0xff];

    let x0 = n / 10;
    let x1 = n - x0;
    let y0 = n / 6;
    let y1 = n - n / 8;
    let tab_w = (x1 - x0) * 45 / 100;
    let tab_h = (n / 7).max(2);
    fill(x0, y0, tab_w, tab_h + 2, border);
    fill(x0 + 1, y0 + 1, tab_w - 2, tab_h + 1, tab_col);
    fill(x0, y0 + tab_h, x1 - x0, y1 - (y0 + tab_h), border);
    fill(x0 + 1, y0 + tab_h + 1, x1 - x0 - 2, y1 - (y0 + tab_h) - 2, body_col);
    fill(x0 + 1, y0 + tab_h + 1, x1 - x0 - 2, (n / 12).max(1), hi_col);
    if archive {
        let zx = (x0 + x1) / 2 - 1;
        fill(zx, y0 + tab_h + 1, 3.max(n / 10), y1 - (y0 + tab_h) - 2, [0x70, 0x55, 0x10, 0xff]);
    }

    let mut ic = IconPixmap { w: sz, h: sz, rgba };
    if hidden {
        apply_half_opacity(&mut ic);
    }
    if is_link {
        draw_link_badge(&mut ic);
    }
    ic
}

fn draw_up_arrow_fallback(sz: u32, light: bool) -> IconPixmap {
    let mut rgba = vec![0u8; (sz * sz * 4) as usize];
    let col = if light {
        [0x23, 0x26, 0x29, 0xff]
    } else {
        [0xf0, 0xf0, 0xf0, 0xff]
    };
    let n = sz as i32;
    let mid = n / 2;
    let top = n / 4;
    let thick = (n / 12).max(2);
    for dy in 0..(n / 2) {
        let y = top + dy;
        for t in 0..thick {
            for &x in &[mid - dy - t, mid + dy + t] {
                if x >= 0 && x < n && y >= 0 && y < n {
                    let off = ((y as u32 * sz + x as u32) * 4) as usize;
                    rgba[off..off + 4].copy_from_slice(&col);
                }
            }
        }
    }
    IconPixmap { w: sz, h: sz, rgba }
}

fn draw_file_fallback(sz: u32, light: bool, e: &Entry) -> IconPixmap {
    let mut rgba = vec![0u8; (sz * sz * 4) as usize];
    let n = sz as i32;
    let mut fill = |x: i32, y: i32, w: i32, h: i32, col: [u8; 4]| {
        for py in y.max(0)..(y + h).min(n) {
            for px in x.max(0)..(x + w).min(n) {
                let off = ((py as u32 * sz + px as u32) * 4) as usize;
                rgba[off..off + 4].copy_from_slice(&col);
            }
        }
    };
    let x0 = n / 5;
    let x1 = n - x0;
    let y0 = n / 10;
    let y1 = n - y0;
    let bdr = if light { [0x70, 0x70, 0x70, 0xff] } else { [0xa0, 0xa0, 0xa0, 0xff] };
    let body = if light { [0xfa, 0xfa, 0xfa, 0xff] } else { [0xd8, 0xd8, 0xd8, 0xff] };
    fill(x0, y0, x1 - x0, y1 - y0, bdr);
    fill(x0 + 1, y0 + 1, x1 - x0 - 2, y1 - y0 - 2, body);
    let accent = match e.ext.to_ascii_lowercase().as_str() {
        "pdf" => [0xd9, 0x30, 0x25, 0xff],
        "sh" | "py" | "rs" => [0x2a, 0x7b, 0x4b, 0xff],
        "json" | "md" => [0x6f, 0x42, 0xc1, 0xff],
        _ => [0x4a, 0x86, 0xc8, 0xff],
    };
    fill(x0 + 2, y0 + 2, x1 - x0 - 4, (n / 5).max(3), accent);
    IconPixmap { w: sz, h: sz, rgba }
}
