//! File / folder / shortcut / archive / ISO / rating / menu-glyph operations for `nfua-desktop-rs`.
//!
//! 1:1 drop-in parity with `nfua-explorer-rs/src/fs_ops.rs` and Python `nfua-explorer/menuglyphs.py`.

use std::collections::{HashSet, VecDeque};
use std::env;
use std::ffi::CString;
use std::fs::{self, DirBuilder};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

// ---------------------------------------------------------------------------
// Crisp Pixel-Snapped Monochrome Outline Menu Glyphs (1:1 with `menuglyphs.py`)
// ---------------------------------------------------------------------------

const GLYPH_PREVIEW_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><rect x="2" y="3" width="12" height="1"/><rect x="2" y="12" width="12" height="1"/><rect x="2" y="3" width="1" height="10"/><rect x="13" y="3" width="1" height="10"/><rect x="6" y="6" width="4" height="4"/></svg>"##;

const GLYPH_CUT_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="butt"><circle cx="4.5" cy="12.5" r="2"/><circle cx="11.5" cy="12.5" r="2"/><line x1="5.5" y1="10.5" x2="10.5" y2="1.5"/><line x1="10.5" y1="10.5" x2="5.5" y2="1.5"/></svg>"##;

const GLYPH_COPY_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><rect x="5" y="1" width="10" height="1"/><rect x="14" y="1" width="1" height="10"/><rect x="11" y="10" width="4" height="1"/><rect x="5" y="1" width="1" height="4"/><rect x="2" y="4" width="10" height="1"/><rect x="2" y="14" width="10" height="1"/><rect x="2" y="4" width="1" height="11"/><rect x="11" y="4" width="1" height="11"/><rect x="4" y="7" width="5" height="1"/><rect x="4" y="9" width="6" height="1"/><rect x="4" y="11" width="4" height="1"/></svg>"##;

const GLYPH_DELETE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><rect x="1" y="3" width="14" height="1"/><rect x="5" y="1" width="6" height="1"/><rect x="5" y="1" width="1" height="3"/><rect x="10" y="1" width="1" height="3"/><rect x="3" y="14" width="10" height="1"/><rect x="3" y="3" width="1" height="12"/><rect x="12" y="3" width="1" height="12"/><rect x="6" y="6" width="1" height="6"/><rect x="9" y="6" width="1" height="6"/></svg>"##;

const GLYPH_RENAME_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><rect x="1" y="4" width="9" height="1"/><rect x="1" y="11" width="9" height="1"/><rect x="1" y="4" width="1" height="8"/><rect x="13" y="4" width="2" height="1"/><rect x="13" y="11" width="2" height="1"/><rect x="14" y="4" width="1" height="8"/><rect x="11" y="2" width="1" height="12"/><rect x="10" y="1" width="3" height="1"/><rect x="10" y="14" width="3" height="1"/><rect x="3" y="7" width="5" height="1"/></svg>"##;

const GLYPH_PROPERTIES_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><rect x="2" y="1" width="12" height="1"/><rect x="2" y="14" width="12" height="1"/><rect x="2" y="1" width="1" height="14"/><rect x="13" y="1" width="1" height="14"/><rect x="4" y="4" width="2" height="2"/><rect x="7" y="4" width="5" height="1"/><rect x="4" y="7" width="2" height="2"/><rect x="7" y="7" width="5" height="1"/><rect x="4" y="10" width="2" height="2"/><rect x="7" y="10" width="5" height="1"/></svg>"##;

const GLYPH_WALLPAPER_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><rect x="1" y="2" width="14" height="1"/><rect x="1" y="11" width="14" height="1"/><rect x="1" y="2" width="1" height="10"/><rect x="14" y="2" width="1" height="10"/><rect x="5" y="14" width="6" height="1"/><rect x="7" y="12" width="2" height="3"/><rect x="3" y="9" width="10" height="1"/><rect x="4" y="4" width="3" height="3"/></svg>"##;

/// Return a crisp monochrome outline icon string (`tinted:#C8C8C8:<svg>` in dark mode,
/// `tinted:#444444:<svg>` in light mode) for `IconLoader`.
pub fn menu_glyph(name: &str, light: bool) -> String {
    let hex = if light { "#444444" } else { "#c8c8c8" };
    let svg = match name {
        "preview" => GLYPH_PREVIEW_SVG,
        "cut" => GLYPH_CUT_SVG,
        "copy" => GLYPH_COPY_SVG,
        "delete" => GLYPH_DELETE_SVG,
        "rename" => GLYPH_RENAME_SVG,
        "properties" => GLYPH_PROPERTIES_SVG,
        "wallpaper" => GLYPH_WALLPAPER_SVG,
        _ => GLYPH_PROPERTIES_SVG,
    };
    format!("tinted:{hex}:{svg}")
}

// ---------------------------------------------------------------------------
// File Classification Helpers
// ---------------------------------------------------------------------------

pub fn ext_of(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if let Some((_, e)) = lower.rsplit_once('.') {
        e.to_string()
    } else {
        String::new()
    }
}

pub fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "jfif" | "tif" | "tiff"
    )
}

pub fn is_video_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "mkv" | "webm" | "avi" | "mov" | "m4v" | "wmv" | "flv" | "ts")
}

pub fn is_audio_ext(ext: &str) -> bool {
    matches!(ext, "mp3" | "flac" | "ogg" | "opus" | "wav" | "aac" | "m4a" | "wma")
}

pub fn is_text_like(path: &Path) -> bool {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let ext = ext_of(fname);
    if fname.eq_ignore_ascii_case("makefile") || fname.eq_ignore_ascii_case("readme") {
        return true;
    }
    matches!(
        ext.as_str(),
        "txt" | "md" | "markdown" | "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "json"
            | "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "sh" | "bash" | "zsh"
            | "fish" | "c" | "h" | "cpp" | "hpp" | "go" | "java" | "kt" | "css" | "html"
            | "htm" | "xml" | "csv" | "log" | "env" | "sql" | "service" | "desktop"
            | "makefile"
    )
}

pub fn is_archive_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    for multi in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
        if low.ends_with(multi) {
            return true;
        }
    }
    matches!(
        ext_of(name).as_str(),
        "zip" | "tar" | "tgz" | "txz" | "tbz2" | "7z" | "rar" | "gz" | "xz" | "bz2" | "zst"
    )
}

pub fn archive_stem(name: &str) -> String {
    let low = name.to_ascii_lowercase();
    for multi in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
        if low.ends_with(multi) && name.len() > multi.len() {
            return name[..name.len() - multi.len()].to_string();
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

pub fn is_disk_image_name(name: &str) -> bool {
    matches!(ext_of(name).as_str(), "iso" | "img")
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

pub fn is_shell_or_exec(path: &Path) -> bool {
    let ext = ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    matches!(ext.as_str(), "sh" | "bash" | "zsh" | "appimage" | "py" | "run")
        || is_executable(path)
}

pub fn make_executable(path: &Path) -> Result<(), String> {
    let m = fs::metadata(path).map_err(|e| e.to_string())?;
    let mut perms = m.permissions();
    perms.set_mode(perms.mode() | 0o111);
    fs::set_permissions(path, perms).map_err(|e| e.to_string())
}

const DESKTOP_TRUSTED_XATTR: &[u8] = b"user.xdg.desktop.trusted\0";

pub fn has_desktop_trusted_marker(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut buf = [0u8; 16];
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            DESKTOP_TRUSTED_XATTR.as_ptr().cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n <= 0 {
        return false;
    }
    let val = String::from_utf8_lossy(&buf[..n as usize]);
    matches!(val.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

fn has_download_origin_xattr(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    const ORIGIN_XATTR: &[u8] = b"user.xdg.origin.url\0";
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            ORIGIN_XATTR.as_ptr().cast(),
            std::ptr::null_mut(),
            0,
        )
    };
    n > 0
}

fn is_untrusted_mount_or_tmp(path: &Path) -> bool {
    const PREFIXES: &[&str] = &["/run/media/", "/media/", "/mnt/", "/tmp/"];
    let s = path.to_string_lossy();
    PREFIXES.iter().any(|p| s.starts_with(p) || s == p.trim_end_matches('/'))
}

/// True if `path` is a `.desktop` launcher that must NOT execute silently.
///
/// Rules:
/// - Removable/temporary locations (`/run/media/`, `/media/`, `/mnt/`, `/tmp/`) are NEVER trusted.
/// - System/user application dirs (`/usr/share/applications`, `/usr/local/share/applications`,
///   `~/.local/share/applications`) are trusted.
/// - Directly inside `~/Desktop`: regular (non-symlink) user/root-owned `.desktop` files with
///   owner `+x` and NO browser-download `user.xdg.origin.url` xattr are trusted (matching Xfce/KDE
///   so existing user/Steam/installer shortcuts work; archives & removable-media copies already
///   strip `+x`). Symlinks on `~/Desktop` require either a target in trusted dirs or explicit
///   `user.nfua.desktop.trusted` xattr + `+x`.
/// - Everywhere else (e.g. `~/Downloads`, `~/.cache`): bare `+x` is NEVER enough; explicit
///   `user.nfua.desktop.trusted` xattr + `+x` is required.
pub fn is_untrusted_desktop_file(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let is_desktop = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"));
    if !is_desktop {
        return false;
    }
    let is_symlink = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if is_untrusted_mount_or_tmp(&resolved) {
        return true;
    }
    let home = paths::home_dir();
    let trusted_dirs = [
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        home.join(".local/share/applications"),
    ];
    let in_trusted = trusted_dirs.iter().any(|d| {
        let dc = fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        resolved.starts_with(&dc)
    });
    if in_trusted {
        return false;
    }
    let exec_ok = is_executable(&resolved);
    if has_desktop_trusted_marker(&resolved) && exec_ok {
        return false;
    }
    // Standard desktop shortcut compatibility: regular file directly in ~/Desktop with owner +x,
    // owned by current user/root, and not carrying a browser download origin xattr.
    if !is_symlink && exec_ok && !has_download_origin_xattr(&resolved) {
        let desktop_dir = home.join("Desktop");
        let desktop_canon = fs::canonicalize(&desktop_dir).unwrap_or(desktop_dir);
        if resolved.parent() == Some(desktop_canon.as_path()) {
            if let Ok(meta) = fs::symlink_metadata(&resolved) {
                let uid = unsafe { libc::geteuid() };
                if meta.is_file() && (meta.uid() == uid || meta.uid() == 0) {
                    return false;
                }
            }
        }
    }
    true
}

/// Mark a `.desktop` launcher trusted (`chmod +x`, clear browser download xattr, set trusted xattr).
pub fn trust_desktop_file(path: &Path) -> Result<(), String> {
    make_executable(path)?;
    if let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) {
        const ORIGIN_XATTR: &[u8] = b"user.xdg.origin.url\0";
        unsafe {
            let _ = libc::removexattr(c_path.as_ptr(), ORIGIN_XATTR.as_ptr().cast());
            let _ = libc::setxattr(
                c_path.as_ptr(),
                DESKTOP_TRUSTED_XATTR.as_ptr().cast(),
                b"true".as_ptr().cast(),
                4,
                0,
            );
        }
    }
    Ok(())
}

pub fn type_name(name: &str, is_dir: bool) -> String {
    if is_dir {
        return i18n::tr("File folder").into();
    }
    let ext = ext_of(name);
    match ext.as_str() {
        "" => i18n::tr("File").into(),
        "desktop" => i18n::tr("Application Shortcut").into(),
        "png" => i18n::tr("PNG Image").into(),
        "jpg" | "jpeg" | "jfif" => i18n::tr("JPEG Image").into(),
        "webp" => i18n::tr("WebP Image").into(),
        "bmp" => i18n::tr("BMP Image").into(),
        "gif" => i18n::tr("GIF Image").into(),
        "svg" => i18n::tr("SVG Image").into(),
        "txt" => i18n::tr("Text Document").into(),
        "md" => i18n::tr("Markdown Document").into(),
        "pdf" => i18n::tr("PDF Document").into(),
        "zip" => i18n::tr("Compressed (zipped) Folder").into(),
        "7z" => i18n::tr("7-Zip Archive").into(),
        "rar" => i18n::tr("RAR Archive").into(),
        "tar" | "gz" | "tgz" | "xz" | "txz" | "bz2" | "zst" => i18n::tr("TAR Archive").into(),
        "iso" | "img" => i18n::tr("Disc Image File").into(),
        "sh" | "bash" => i18n::tr("Shell Script").into(),
        "py" => i18n::tr("Python Script").into(),
        "rs" => i18n::tr("Rust Source File").into(),
        "json" => i18n::tr("JSON File").into(),
        _ => format!("{} {}", ext.to_ascii_uppercase(), i18n::tr("File")),
    }
}

pub fn guess_mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "txt" | "log" | "md" | "rs" | "py" | "json" | "toml" | "yaml" | "yml" | "ini" | "cfg"
        | "conf" | "sh" | "c" | "h" | "cpp" | "js" | "ts" | "css" | "xml" => "text/plain",
        "desktop" => "application/x-desktop",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" => "image/jpeg",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "iso" => "application/x-cd-image",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// Binary Discovery, Open With, Editors
// ---------------------------------------------------------------------------

pub fn find_nfua_binary(names: &[&str]) -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in names {
                let c = dir.join(name);
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    let local_bin = paths::home_dir().join(".local").join("bin");
    for name in names {
        let c = local_bin.join(name);
        if c.is_file() {
            return Some(c);
        }
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            for name in names {
                let c = dir.join(name);
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    None
}

pub fn discover_open_with_apps(path: &Path) -> Vec<(String, String)> {
    let ext = ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    let mut apps: Vec<(String, String)> = Vec::new();
    let mut add_if_found = |label: &str, bins: &[&str]| {
        if let Some(p) = find_nfua_binary(bins) {
            let cmd = p.display().to_string();
            if !apps.iter().any(|(l, _)| l.eq_ignore_ascii_case(label)) {
                apps.push((label.to_string(), cmd));
            }
        }
    };
    if is_image_ext(&ext) {
        add_if_found(i18n::tr("Photo Viewer"), &["nfua-photoviewer-rs", "nfua-photoviewer"]);
        add_if_found(i18n::tr("Paint"), &["nfua-paint-rs", "nfua-paint"]);
        add_if_found("GIMP", &["gimp"]);
    } else if is_video_ext(&ext) || is_audio_ext(&ext) {
        add_if_found(i18n::tr("MPV Media Player"), &["mpv"]);
        add_if_found(i18n::tr("VLC Media Player"), &["vlc"]);
    } else {
        add_if_found(i18n::tr("Notepad"), &["nfua-notepad-rs", "nfua-notepad"]);
        add_if_found("Mousepad", &["mousepad"]);
        add_if_found("VS Code", &["code"]);
    }
    if ext == "pdf" || ext == "html" || ext == "htm" {
        add_if_found(i18n::tr("Web Browser"), &["google-chrome", "chromium", "firefox"]);
    }

    let want_mime = guess_mime_for_ext(&ext);
    if want_mime != "application/octet-stream" {
        for (name, exec) in scan_desktop_mime_apps(want_mime, 6) {
            if !apps.iter().any(|(l, _)| l.eq_ignore_ascii_case(&name)) {
                apps.push((name, exec));
            }
        }
    }

    apps.push((i18n::tr("System Default (xdg-open)").into(), "xdg-open".into()));
    apps
}

fn scan_desktop_mime_apps(mime: &str, cap: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let dirs = [
        paths::xdg_base(XdgKind::Data).join("applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/usr/share/applications"),
    ];
    for dir in dirs {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            if out.len() >= cap {
                return out;
            }
            let p = ent.path();
            if p.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&p) else {
                continue;
            };
            let mut in_entry = false;
            let mut name = String::new();
            let mut exec = String::new();
            let mut mimes = String::new();
            let mut no_display = false;
            for line in raw.lines() {
                let t = line.trim();
                if t.starts_with('[') {
                    in_entry = t == "[Desktop Entry]";
                    continue;
                }
                if !in_entry {
                    continue;
                }
                if let Some(v) = t.strip_prefix("Name=") {
                    if name.is_empty() {
                        name = v.trim().to_string();
                    }
                } else if let Some(v) = t.strip_prefix("Exec=") {
                    exec = v.trim().to_string();
                } else if let Some(v) = t.strip_prefix("MimeType=") {
                    mimes = v.trim().to_string();
                } else if t == "NoDisplay=true" || t == "Hidden=true" {
                    no_display = true;
                }
            }
            if no_display || name.is_empty() || exec.is_empty() || mimes.is_empty() {
                continue;
            }
            if mimes.split(';').any(|m| m.trim() == mime) {
                let bin = exec
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches('"')
                    .to_string();
                if !bin.is_empty() && !out.iter().any(|(n, _): &(String, String)| n == &name) {
                    out.push((name, bin));
                }
            }
        }
    }
    out
}

/// Start `cmd` detached from the desktop and reap it when it ends (the desktop is resident: a
/// dropped child would stay a zombie until the next sign-out).
fn launch_reaped(cmd: &mut Command) -> bool {
    let ok = paths::spawn_reaped(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .is_ok();
    if ok {
        let prog = cmd.get_program().to_string_lossy();
        nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(&prog));
    }
    ok
}

pub fn launch_editor_notepad(path: &Path) -> bool {
    let safe_p = safe_path_cli_arg(path);
    if let Some(bin) = find_nfua_binary(&["nfua-notepad", "nfua-notepad-rs", "mousepad", "kate"]) {
        if launch_reaped(Command::new(bin).arg(&safe_p)) {
            return true;
        }
    }
    launch_reaped(Command::new("xdg-open").arg(&safe_p))
}

pub fn launch_editor_paint(path: &Path) -> bool {
    let safe_p = safe_path_cli_arg(path);
    if let Some(bin) = find_nfua_binary(&["nfua-paint", "nfua-paint-rs", "gimp"]) {
        if launch_reaped(Command::new(bin).arg(&safe_p)) {
            return true;
        }
    }
    launch_reaped(Command::new("xdg-open").arg(&safe_p))
}

pub fn launch_command_with_path(cmd: &str, path: &Path) -> bool {
    launch_reaped(Command::new(cmd).arg(path))
}

pub fn launch_sharing(path: &Path, advanced: bool) -> bool {
    let Some(bin) = find_nfua_binary(&["nfua-sharing", "nfua-sharing-rs"]) else {
        return false;
    };
    let flag = if advanced { "--advanced-sharing" } else { "--share" };
    launch_reaped(Command::new(bin).arg(flag).arg(path))
}

pub fn launch_write_to_usb(path: &Path) -> bool {
    if let Some(bin) = find_nfua_binary(&["nfua-usbwriter", "nfua-usbwriter-rs"]) {
        if launch_reaped(Command::new(bin).arg(path)) {
            return true;
        }
    }
    find_nfua_binary(&["nfua-diskmgmt", "nfua-diskmgmt-rs"])
        .is_some_and(|bin| launch_reaped(Command::new(bin).arg("--write-image").arg(path)))
}

pub fn launch_run_in_terminal(path: &Path) -> bool {
    let cwd = path.parent().unwrap_or_else(|| Path::new("/"));
    let Some(bin) = find_nfua_binary(&["nfua-terminal", "nfua-terminal-rs", "xfce4-terminal"])
    else {
        return false;
    };
    launch_reaped(
        Command::new(bin)
            .args([
                "-x",
                "/bin/sh",
                "-c",
                "\"$1\"; echo; read -p 'Press Enter to close...' _",
                "_",
            ])
            .arg(path)
            .current_dir(cwd),
    )
}

// ---------------------------------------------------------------------------
// Duplicate, Symlink, Shortcut, Copy as Path, Send to / Copy to / Move to
// ---------------------------------------------------------------------------

pub fn unique_path(dir: &Path, base_name: &str) -> PathBuf {
    let cand = dir.join(base_name);
    if !cand.exists() && fs::symlink_metadata(&cand).is_err() {
        return cand;
    }
    let (stem, ext) = match base_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (base_name.to_string(), String::new()),
    };
    for n in 2..=9999 {
        let p = dir.join(format!("{stem} ({n}){ext}"));
        if !p.exists() && fs::symlink_metadata(&p).is_err() {
            return p;
        }
    }
    dir.join(format!("{stem}_{}{ext}", std::process::id()))
}

/// Outcome of checking a typed new name for an item in `dir` (inline F2 rename, Properties).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenamePlan {
    /// Empty or identical to the current name: nothing to do.
    Unchanged,
    /// Not a usable single file name; the text explains why.
    Invalid(String),
    /// Another item already uses `name`; `suggested` is the next free `name (N).ext`.
    Conflict { name: String, suggested: String },
    /// Safe to rename to this path.
    Rename(PathBuf),
}

/// Decide what a rename of `old_name` in `dir` to the typed `raw` name should do. Never
/// renames over an existing item (a plain `exists()` check misses dangling symlinks, which
/// `rename(2)` would silently replace), but a case-only change on a case-insensitive drive
/// (the "existing" item is the very same file) is allowed.
pub fn plan_rename(dir: &Path, old_name: &str, raw: &str) -> RenamePlan {
    let name = raw.trim();
    if name.is_empty() || name == old_name {
        return RenamePlan::Unchanged;
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return RenamePlan::Invalid(format!("'{name}' — {}", i18n::tr("Not a valid file name.")));
    }
    if name.len() > 255 {
        return RenamePlan::Invalid(i18n::tr("The file name is too long.").into());
    }
    let dst = dir.join(name);
    if let Ok(dst_meta) = fs::symlink_metadata(&dst) {
        let same_file = fs::symlink_metadata(dir.join(old_name))
            .is_ok_and(|m| m.dev() == dst_meta.dev() && m.ino() == dst_meta.ino());
        if !same_file {
            let suggested = unique_path(dir, name)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(name)
                .to_string();
            return RenamePlan::Conflict {
                name: name.to_string(),
                suggested,
            };
        }
    }
    RenamePlan::Rename(dst)
}

/// Compute a unique duplicate destination path: `"name (copy).ext"`, `"name (copy 2).ext"`, etc.
pub fn unique_duplicate_path(src: &Path) -> PathBuf {
    let dir = src.parent().unwrap_or(Path::new("."));
    let fname = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
    let is_dir = fs::symlink_metadata(src)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false);
    let (stem, ext) = if !is_dir {
        match fname.rfind('.') {
            Some(i) if i > 0 => (&fname[..i], &fname[i..]),
            _ => (fname, ""),
        }
    } else {
        (fname, "")
    };
    let first = dir.join(format!("{stem} (copy){ext}"));
    if !first.exists() && fs::symlink_metadata(&first).is_err() {
        return first;
    }
    for n in 2..=9999 {
        let cand = dir.join(format!("{stem} (copy {n}){ext}"));
        if !cand.exists() && fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    unique_path(dir, fname)
}

fn copy_dir_recursive_sync(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for ent in fs::read_dir(src)? {
        let ent = ent?;
        let sp = ent.path();
        let dp = dst.join(ent.file_name());
        let lmeta = fs::symlink_metadata(&sp)?;
        if lmeta.file_type().is_symlink() {
            let target = fs::read_link(&sp)?;
            let _ = std::os::unix::fs::symlink(target, &dp);
        } else if lmeta.is_dir() {
            copy_dir_recursive_sync(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

/// Duplicate a file or folder right next to itself as `"name (copy).ext"`.
pub fn duplicate_path(src: &Path) -> Result<PathBuf, String> {
    let dst = unique_duplicate_path(src);
    let lmeta = fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if lmeta.file_type().is_symlink() {
        let target = fs::read_link(src).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(target, &dst).map_err(|e| e.to_string())?;
    } else if lmeta.is_dir() {
        copy_dir_recursive_sync(src, &dst).map_err(|e| e.to_string())?;
    } else {
        fs::copy(src, &dst).map_err(|e| e.to_string())?;
    }
    Ok(dst)
}

pub fn create_symlink_in(src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    let name = src.file_name().and_then(|s| s.to_str()).unwrap_or("link");
    let dst = unique_path(dest_dir, name);
    std::os::unix::fs::symlink(src, &dst).map_err(|e| e.to_string())?;
    Ok(dst)
}

pub fn create_shortcut_in(src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    let name = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
    let dst = unique_path(dest_dir, &format!("{name} - Shortcut"));
    std::os::unix::fs::symlink(src, &dst).map_err(|e| e.to_string())?;
    Ok(dst)
}

/// Format paths for `Copy as path`: quoted paths joined by `\n` (1:1 with Explorer).
pub fn format_copy_as_path(paths_list: &[PathBuf]) -> String {
    paths_list
        .iter()
        .map(|p| format!("\"{}\"", p.display()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Standard user folders for `Copy to ▸` and `Move to ▸`.
pub fn list_copy_move_targets() -> Vec<(String, PathBuf)> {
    let home = paths::home_dir();
    ["Documents", "Downloads", "Desktop", "Pictures", "Music", "Videos"]
        .into_iter()
        .map(|name| (i18n::tr(name).into(), home.join(name)))
        .collect()
}

/// Discover mounted removable USB drives for `Send to ▸` (reads `/proc/self/mounts` + `/sys/block`).
pub fn list_mounted_removable_drives() -> Vec<(String, PathBuf)> {
    let Ok(raw) = fs::read_to_string("/proc/self/mounts") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let Some(dev) = parts.next() else {
            continue;
        };
        let Some(mp_raw) = parts.next() else {
            continue;
        };
        if !dev.starts_with("/dev/") {
            continue;
        }
        let mp = PathBuf::from(mp_raw.replace("\\040", " "));
        let mp_s = mp.to_string_lossy();
        if !(mp_s.starts_with("/run/media/") || mp_s.starts_with("/media/")) {
            continue;
        }
        // Check parent block device removable flag in /sys/block
        let dev_name = dev.trim_start_matches("/dev/");
        let base_dev = dev_name
            .trim_end_matches(|c: char| c.is_ascii_digit())
            .trim_end_matches('p');
        let rem_path = PathBuf::from(format!("/sys/block/{base_dev}/removable"));
        let is_rem = fs::read_to_string(&rem_path)
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        if is_rem {
            let label = mp
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(dev_name)
                .to_string();
            if !out.iter().any(|(_, p): &(String, PathBuf)| p == &mp) {
                out.push((label, mp));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Archive Extract & Compress
// ---------------------------------------------------------------------------

fn safe_relative_member_arg(name: &str) -> String {
    if name.starts_with("./") {
        name.to_string()
    } else {
        format!("./{name}")
    }
}

pub(crate) fn safe_path_cli_arg(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        let s = p.to_string_lossy();
        if s.starts_with("./") || s.starts_with("../") {
            p.to_path_buf()
        } else {
            PathBuf::from(format!("./{s}"))
        }
    }
}

const EXTRACT_ABS_LIMIT: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB
const EXTRACT_RATIO_MIN_UNCOMP: u64 = 100 * 1024 * 1024; // 100 MiB
const EXTRACT_MAX_RATIO: u64 = 100;
const EXTRACT_MAX_ENTRIES: usize = 500_000;

fn validate_archive_member_rel(raw: &str) -> Result<(), String> {
    if raw.contains('\0') {
        return Err("Refused: archive entry contains NUL byte".into());
    }
    let norm = raw.replace('\\', "/");
    if norm.starts_with('/') {
        return Err(format!("Refused: absolute archive path '{raw}'"));
    }
    let b = norm.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Err(format!("Refused: drive-prefixed archive path '{raw}'"));
    }
    for seg in norm.split('/') {
        if seg == ".." {
            return Err(format!("Refused: path traversal entry '{raw}'"));
        }
    }
    Ok(())
}

fn check_uncompressed_limits(comp_size: u64, total_uncomp: u64, count: usize) -> Result<(), String> {
    if count > EXTRACT_MAX_ENTRIES {
        return Err(format!("Refused: archive contains too many entries ({count})"));
    }
    if total_uncomp > EXTRACT_ABS_LIMIT {
        return Err(format!(
            "Refused: archive expands to {} bytes (exceeds safety limit)",
            total_uncomp
        ));
    }
    if comp_size > 0
        && total_uncomp > EXTRACT_RATIO_MIN_UNCOMP
        && (total_uncomp / comp_size) > EXTRACT_MAX_RATIO
    {
        return Err(format!(
            "Refused: suspicious compression ratio ({}:1)",
            total_uncomp / comp_size
        ));
    }
    Ok(())
}

fn inspect_7z_listing(safe_archive: &Path, comp_size: u64) -> Result<(), String> {
    let out = Command::new("7z")
        .args(["l", "-ba", "-slt", "-spd", "-p-", "--"])
        .arg(safe_archive)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Refused: cannot inspect 7z archive: {e}"))?;
    if !out.status.success() {
        return Err("Refused: archive inspection failed or archive is damaged".into());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut total_uncomp = 0u64;
    let mut count = 0usize;
    for block in text.split("\n\n") {
        let mut path = "";
        let mut size = 0u64;
        let mut is_dir = false;
        let mut is_symlink = false;
        for line in block.lines() {
            let Some((k, v)) = line.split_once(" = ").or_else(|| line.strip_suffix(" =").map(|k| (k, ""))) else {
                continue;
            };
            match k {
                "Path" => path = v,
                "Folder" => is_dir |= v == "+",
                "Attributes" => {
                    is_dir |= v.starts_with(['D', 'd']);
                    let unix = v.split(' ').next_back().unwrap_or("");
                    is_symlink |= unix.len() == 10 && unix.starts_with('l');
                }
                "Symbolic Link" => is_symlink |= !v.is_empty(),
                "Size" => size = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        if path.is_empty() {
            continue;
        }
        validate_archive_member_rel(path)?;
        if is_symlink {
            return Err(format!("Refused: archive contains symbolic link '{path}'"));
        }
        count += 1;
        if !is_dir {
            total_uncomp = total_uncomp.saturating_add(size);
        }
        check_uncompressed_limits(comp_size, total_uncomp, count)?;
    }
    Ok(())
}

fn inspect_unrar_listing(safe_archive: &Path, comp_size: u64) -> Result<(), String> {
    let out = Command::new("unrar")
        .args(["lt", "-p-", "--"])
        .arg(safe_archive)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Refused: cannot inspect rar archive: {e}"))?;
    if !out.status.success() {
        return Err("Refused: archive inspection failed or archive is damaged".into());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut total_uncomp = 0u64;
    let mut count = 0usize;
    for block in text.split("\n\n") {
        let mut path = "";
        let mut size = 0u64;
        let mut is_dir = false;
        let mut is_symlink = false;
        for line in block.lines() {
            let Some((k, v)) = line.trim().split_once(": ") else {
                continue;
            };
            match k.trim() {
                "Name" => path = v,
                "Type" => {
                    is_dir = v.trim() == "Directory";
                    is_symlink = v.to_ascii_lowercase().contains("link");
                }
                "Size" => size = v.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
        if path.is_empty() {
            continue;
        }
        validate_archive_member_rel(path)?;
        if is_symlink {
            return Err(format!("Refused: archive contains symbolic link '{path}'"));
        }
        count += 1;
        if !is_dir {
            total_uncomp = total_uncomp.saturating_add(size);
        }
        check_uncompressed_limits(comp_size, total_uncomp, count)?;
    }
    Ok(())
}

/// Fail-closed pre-extraction check for zip-bombs, corrupt archives, and path traversal.
pub fn check_archive_zip_bomb(archive: &Path) -> Result<(), String> {
    let meta = fs::metadata(archive).map_err(|e| format!("Refused: cannot read archive: {e}"))?;
    let comp_size = meta.len();
    let safe_archive = safe_path_cli_arg(archive);
    let name = archive
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if name.ends_with(".zip") {
        let out = Command::new("python3")
            .args([
                "-c",
                concat!(
                    "import sys, zipfile\n",
                    "arc = sys.argv[1]\n",
                    "comp = int(sys.argv[2])\n",
                    "abs_lim, ratio_min, max_ratio, max_n = 10*1024**3, 100*1024**2, 100, 500000\n",
                    "total = 0\n",
                    "with zipfile.ZipFile(arc, 'r') as zf:\n",
                    "  infos = zf.infolist()\n",
                    "  if len(infos) > max_n:\n",
                    "    sys.stderr.write(f'too many entries ({len(infos)})\\n')\n",
                    "    sys.exit(2)\n",
                    "  for i in infos:\n",
                    "    fn = i.filename.replace('\\\\', '/')\n",
                    "    if '\\x00' in fn or fn.startswith('/') or (len(fn) >= 2 and fn[0].isalpha() and fn[1] == ':'):\n",
                    "      sys.stderr.write(f'unsafe path {i.filename}\\n')\n",
                    "      sys.exit(2)\n",
                    "    if '..' in fn.split('/'):\n",
                    "      sys.stderr.write(f'traversal path {i.filename}\\n')\n",
                    "      sys.exit(2)\n",
                    "    total += max(0, i.file_size)\n",
                    "    if total > abs_lim:\n",
                    "      sys.stderr.write(f'exceeds size limit ({total})\\n')\n",
                    "      sys.exit(2)\n",
                    "if comp > 0 and total > ratio_min and (total // comp) > max_ratio:\n",
                    "  sys.stderr.write(f'suspicious ratio ({total // comp}:1)\\n')\n",
                    "  sys.exit(2)\n",
                ),
            ])
            .arg(&safe_archive)
            .arg(comp_size.to_string())
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Refused: cannot inspect zip archive: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "Refused: zip archive inspection failed".into()
            } else {
                format!("Refused: {err}")
            });
        }
        return Ok(());
    }

    if name.ends_with(".7z") {
        return inspect_7z_listing(&safe_archive, comp_size);
    }

    if name.ends_with(".rar") {
        return inspect_unrar_listing(&safe_archive, comp_size)
            .or_else(|_| inspect_7z_listing(&safe_archive, comp_size));
    }

    // TAR family (.tar, .tar.gz, .tgz, .tar.xz, .txz, .tar.bz2, .tbz2, .tar.zst, .tzst)
    let out = Command::new("tar")
        .args(["--force-local", "-tvf"])
        .arg(&safe_archive)
        .arg("--")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Refused: cannot inspect tar archive: {e}"))?;
    if !out.status.success() {
        return Err("Refused: tar archive inspection failed or archive is damaged".into());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut total_uncomp = 0u64;
    let mut count = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut fields = trimmed.split_whitespace();
        let perms = fields.next().unwrap_or("");
        let _owner = fields.next();
        let size_s = fields.next().unwrap_or("0");
        let _date = fields.next();
        let time_s = fields.next().unwrap_or("");
        let path_part = if let Some(idx) = trimmed.find(time_s) {
            let after = &trimmed[idx + time_s.len()..];
            after.trim_start()
        } else {
            ""
        };
        let member = if perms.starts_with('l') {
            path_part.split(" -> ").next().unwrap_or(path_part)
        } else if perms.starts_with('h') {
            path_part.split(" link to ").next().unwrap_or(path_part)
        } else {
            path_part
        };
        if !member.is_empty() {
            validate_archive_member_rel(member)?;
        }
        let size = size_s.parse::<u64>().unwrap_or(0);
        count += 1;
        total_uncomp = total_uncomp.saturating_add(size);
        check_uncompressed_limits(comp_size, total_uncomp, count)?;
    }
    Ok(())
}

struct StageGuard(PathBuf);

impl Drop for StageGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_private_stage_dir(dest: &Path) -> Result<StageGuard, String> {
    let sm = fs::symlink_metadata(dest)
        .map_err(|e| format!("stat {}: {e}", dest.display()))?;
    if sm.file_type().is_symlink() || !sm.file_type().is_dir() {
        return Err(format!("Refused: destination '{}' is not a real directory", dest.display()));
    }
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = dest.join(format!(".nfua-extract-stage-{}-{seq}", std::process::id()));
        match DirBuilder::new().mode(0o700).create(&cand) {
            Ok(()) => return Ok(StageGuard(cand)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create staging dir {}: {e}", cand.display())),
        }
    }
    Err("Failed to allocate unique extraction staging directory".into())
}

fn open_dir_nofollow(path: &Path) -> Result<OwnedFd, String> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("invalid path: {}", path.display()))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(format!("open dir {}: {}", path.display(), io::Error::last_os_error()))
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn openat_dir_nofollow(parent_fd: RawFd, name: &CString, display_path: &Path) -> Result<OwnedFd, String> {
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(format!(
            "Refused: cannot open destination directory '{}': {}",
            display_path.display(),
            io::Error::last_os_error()
        ))
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn move_staged_dir_contents(
    src_fd: RawFd,
    src_path: &Path,
    dst_fd: RawFd,
    dst_path: &Path,
) -> Result<(), String> {
    let rd = fs::read_dir(src_path).map_err(|e| format!("read staging {}: {e}", src_path.display()))?;
    for ent in rd {
        let ent = ent.map_err(|e| format!("read staging entry: {e}"))?;
        let fname = ent.file_name();
        let c_name = CString::new(fname.as_bytes()).map_err(|_| "invalid staged filename".to_string())?;
        let src_child = src_path.join(&fname);
        let dst_child = dst_path.join(&fname);
        let src_meta = fs::symlink_metadata(&src_child)
            .map_err(|e| format!("stat staged {}: {e}", src_child.display()))?;

        let mut dst_stat: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dst_fd,
                c_name.as_ptr(),
                &mut dst_stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                let mv = unsafe { libc::renameat(src_fd, c_name.as_ptr(), dst_fd, c_name.as_ptr()) };
                if mv != 0 {
                    return Err(format!(
                        "move '{}' -> '{}': {}",
                        src_child.display(),
                        dst_child.display(),
                        io::Error::last_os_error()
                    ));
                }
                continue;
            }
            return Err(format!("stat destination '{}': {err}", dst_child.display()));
        }

        let dst_type = dst_stat.st_mode & libc::S_IFMT;
        if dst_type == libc::S_IFLNK {
            return Err(format!(
                "Refused: destination '{}' is a symbolic link",
                dst_child.display()
            ));
        }
        if dst_type == libc::S_IFDIR && src_meta.file_type().is_dir() {
            let next_src = openat_dir_nofollow(src_fd, &c_name, &src_child)?;
            let next_dst = openat_dir_nofollow(dst_fd, &c_name, &dst_child)?;
            move_staged_dir_contents(
                next_src.as_raw_fd(),
                &src_child,
                next_dst.as_raw_fd(),
                &dst_child,
            )?;
        }
        // Existing regular file or dir/file mismatch: skip without overwriting (matches -n / --skip-old-files).
    }
    Ok(())
}

fn move_staged_tree_into_dest(stage_dir: &Path, dest_dir: &Path) -> Result<(), String> {
    let src_fd = open_dir_nofollow(stage_dir)?;
    let dst_fd = open_dir_nofollow(dest_dir)?;
    move_staged_dir_contents(src_fd.as_raw_fd(), stage_dir, dst_fd.as_raw_fd(), dest_dir)
}

fn is_executable_payload_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop") || e.eq_ignore_ascii_case("appimage"))
}

/// Strip `+x` from extracted `.desktop`/`.AppImage` files, remove symlinks whose target escapes
/// `root`, and remove non-regular special files (FIFOs/devices/sockets) after archive extraction.
pub fn sanitize_extracted_tree(root: &Path) {
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut stack = vec![canon_root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(sm) = fs::symlink_metadata(&p) else {
                continue;
            };
            let ft = sm.file_type();
            if ft.is_symlink() {
                let escapes = match fs::read_link(&p) {
                    Ok(target) => {
                        let resolved = if target.is_absolute() {
                            target
                        } else {
                            dir.join(&target)
                        };
                        match fs::canonicalize(&resolved) {
                            Ok(c) => !c.starts_with(&canon_root),
                            Err(_) => true, // dangling or unresolvable symlink -> strip
                        }
                    }
                    Err(_) => true,
                };
                if escapes {
                    let _ = fs::remove_file(&p);
                }
            } else if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                if is_executable_payload_ext(&p) {
                    let mode = sm.permissions().mode() & !0o111;
                    let _ = fs::set_permissions(&p, fs::Permissions::from_mode(mode));
                }
            } else {
                // Remove FIFOs / sockets / device nodes extracted from untrusted archives
                let _ = fs::remove_file(&p);
            }
        }
    }
}

pub fn run_extract_sync(archive: &Path, dest: &Path) -> Result<(), String> {
    check_archive_zip_bomb(archive)?;
    if let Ok(sm) = fs::symlink_metadata(dest) {
        if sm.file_type().is_symlink() || !sm.file_type().is_dir() {
            return Err(format!("Refused: destination '{}' is not a real directory", dest.display()));
        }
    } else {
        fs::create_dir_all(dest).map_err(|e| format!("mkdir {}: {e}", dest.display()))?;
    }
    let stage = create_private_stage_dir(dest)?;
    let safe_archive = safe_path_cli_arg(archive);
    let safe_stage = safe_path_cli_arg(&stage.0);
    let name = archive
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let res = if name.ends_with(".zip") {
        let r = Command::new("unzip")
            .args(["-n", "-q", "-d"])
            .arg(&safe_stage)
            .arg("--")
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output();
        match r {
            Ok(o) if o.status.success() => Ok(o),
            _ => Command::new("python3")
                .args([
                    "-c",
                    concat!(
                        "import os, sys, zipfile\n",
                        "arc, dest = sys.argv[1], os.path.realpath(sys.argv[2])\n",
                        "MAX_TOTAL = 2 * 1024 * 1024 * 1024\n",
                        "CHUNK = 65536\n",
                        "written = 0\n",
                        "with zipfile.ZipFile(arc) as zf:\n",
                        "  for info in zf.infolist():\n",
                        "    if ((info.external_attr >> 16) & 0o170000) == 0o120000:\n",
                        "      continue\n",
                        "    rel = os.path.normpath(info.filename)\n",
                        "    if rel in ('', '.') or os.path.isabs(rel) or rel == '..' or rel.startswith('..' + os.sep):\n",
                        "      continue\n",
                        "    target = os.path.realpath(os.path.join(dest, rel))\n",
                        "    if target != dest and not target.startswith(dest + os.sep):\n",
                        "      continue\n",
                        "    if info.is_dir():\n",
                        "      os.makedirs(target, exist_ok=True)\n",
                        "      continue\n",
                        "    if os.path.lexists(target):\n",
                        "      continue\n",
                        "    os.makedirs(os.path.dirname(target), exist_ok=True)\n",
                        "    with zf.open(info, 'r') as src, open(target, 'wb') as dst:\n",
                        "      while True:\n",
                        "        buf = src.read(CHUNK)\n",
                        "        if not buf:\n",
                        "          break\n",
                        "        written += len(buf)\n",
                        "        if written > MAX_TOTAL:\n",
                        "          raise RuntimeError('archive exceeds extraction byte limit')\n",
                        "        dst.write(buf)\n",
                    ),
                ])
                .arg(&safe_archive)
                .arg(&safe_stage)
                .stdin(Stdio::null())
                .output(),
        }
    } else if name.ends_with(".7z") {
        Command::new("7z")
            .args(["x", "-aos", "-y", "-spd", &format!("-o{}", safe_stage.display()), "--"])
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
    } else if name.ends_with(".rar") {
        Command::new("unrar")
            .args(["x", "-o-", "--"])
            .arg(&safe_archive)
            .arg(&safe_stage)
            .stdin(Stdio::null())
            .output()
            .or_else(|_| {
                Command::new("7z")
                    .args(["x", "-aos", "-y", "-spd", &format!("-o{}", safe_stage.display()), "--"])
                    .arg(&safe_archive)
                    .stdin(Stdio::null())
                    .output()
            })
    } else {
        Command::new("tar")
            .args(["--force-local", "--skip-old-files", "-xf"])
            .arg(&safe_archive)
            .arg("-C")
            .arg(&safe_stage)
            .arg("--")
            .stdin(Stdio::null())
            .output()
    };
    match res {
        Ok(o) if o.status.success() => {
            sanitize_extracted_tree(&stage.0);
            move_staged_tree_into_dest(&stage.0, dest)?;
            Ok(())
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            Err(if err.is_empty() {
                i18n::tr("Extract failed").into()
            } else {
                err
            })
        }
        Err(e) => Err(format!("Failed to run extract tool: {e}")),
    }
}

pub fn run_compress_sync(fmt: &str, sources: &[PathBuf], out_archive: &Path) -> Result<(), String> {
    if sources.is_empty() {
        return Err(i18n::tr("No items selected").into());
    }
    let cwd = sources[0].parent().unwrap_or_else(|| Path::new("/"));
    let cli_names: Vec<String> = sources
        .iter()
        .filter_map(|p| p.file_name().map(|s| safe_relative_member_arg(&s.to_string_lossy())))
        .collect();
    if cli_names.is_empty() {
        return Err(i18n::tr("Invalid source paths").into());
    }
    let safe_out = safe_path_cli_arg(out_archive);
    let res = match fmt {
        "tar.gz" => Command::new("tar")
            .args(["--force-local", "-czf"])
            .arg(&safe_out)
            .arg("--")
            .args(&cli_names)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .output(),
        "7z" => Command::new("7z")
            .args(["a", "-y", "-spd", "--"])
            .arg(&safe_out)
            .args(&cli_names)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .output(),
        _ => {
            let r = Command::new("zip")
                .args(["-r", "-q"])
                .arg(&safe_out)
                .arg("--")
                .args(&cli_names)
                .current_dir(cwd)
                .stdin(Stdio::null())
                .output();
            match r {
                Ok(o) if o.status.success() => Ok(o),
                _ => Command::new("python3")
                    .args([
                        "-c",
                        "import os, sys, zipfile\nout = sys.argv[1]\nwith zipfile.ZipFile(out, 'w', zipfile.ZIP_DEFLATED) as zf:\n  for p in sys.argv[2:]:\n    if os.path.isdir(p):\n      for r, _, fs in os.walk(p):\n        for f in fs:\n          full = os.path.join(r, f)\n          zf.write(full, os.path.relpath(full, os.path.dirname(p)))\n    else:\n      zf.write(p, os.path.basename(p))\n",
                    ])
                    .arg(&safe_out)
                    .args(sources)
                    .stdin(Stdio::null())
                    .output(),
            }
        }
    };
    match res {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            Err(if err.is_empty() {
                i18n::tr("Compression failed").into()
            } else {
                err
            })
        }
        Err(e) => Err(format!("Compression tool failed: {e}")),
    }
}

pub fn list_archive_preview(archive: &Path) -> Option<(String, Vec<String>)> {
    let safe_archive = safe_path_cli_arg(archive);
    let name = archive
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let out = if name.ends_with(".zip") {
        Command::new("python3")
            .args([
                "-c",
                "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1]) as zf:\n  for i in zf.infolist()[:200]:\n    print(f'{i.file_size:>10}  {i.filename}')\n",
            ])
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
            .ok()?
    } else if name.ends_with(".7z") {
        Command::new("7z")
            .args(["l", "-ba", "-spd", "--"])
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
            .ok()?
    } else {
        Command::new("tar")
            .args(["--force-local", "-tvf"])
            .arg(&safe_archive)
            .arg("--")
            .stdin(Stdio::null())
            .output()
            .ok()?
    };
    if !out.status.success() {
        return None;
    }
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .take(200)
        .map(str::to_string)
        .collect();
    let summary = format!("{} entries shown", lines.len());
    Some((summary, lines))
}

// ---------------------------------------------------------------------------
// ISO / IMG Mount & Unmount
// ---------------------------------------------------------------------------

pub fn image_loop_devices(path: &Path) -> Vec<String> {
    let Ok(canon) = fs::canonicalize(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/block") else {
        return out;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.starts_with("loop") {
            continue;
        }
        let bf = ent.path().join("loop/backing_file");
        if let Ok(raw) = fs::read_to_string(&bf) {
            if let Ok(bc) = fs::canonicalize(raw.trim()) {
                if bc == canon {
                    out.push(format!("/dev/{name}"));
                }
            }
        }
    }
    out
}

fn mount_point_of_dev(dev: &str) -> Option<PathBuf> {
    let raw = fs::read_to_string("/proc/self/mounts").ok()?;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some(dev) {
            if let Some(mp) = parts.next() {
                return Some(PathBuf::from(mp.replace("\\040", " ")));
            }
        }
    }
    None
}

pub fn mount_disk_image(path: &Path) -> Result<PathBuf, String> {
    let out = Command::new("udisksctl")
        .args(["loop-setup", "-r", "--no-user-interaction", "-f"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("udisksctl loop-setup: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let dev = stdout
        .split_whitespace()
        .find(|w| w.starts_with("/dev/loop"))
        .map(|w| w.trim_end_matches('.').to_string())
        .ok_or_else(|| {
            let msg = stderr.trim();
            if msg.is_empty() {
                stdout.trim().to_string()
            } else {
                msg.to_string()
            }
        })?;
    for _ in 0..16 {
        if let Some(mp) = mount_point_of_dev(&dev) {
            return Ok(mp);
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let m_out = Command::new("udisksctl")
        .args(["mount", "--no-user-interaction", "-b", &dev])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("udisksctl mount: {e}"))?;
    if let Some(mp) = mount_point_of_dev(&dev) {
        return Ok(mp);
    }
    let ms = String::from_utf8_lossy(&m_out.stdout);
    if let Some((_, rhs)) = ms.split_once(" at ") {
        let mp = PathBuf::from(rhs.trim().trim_end_matches('.'));
        if mp.is_dir() {
            return Ok(mp);
        }
    }
    Err(String::from_utf8_lossy(&m_out.stderr).trim().to_string())
}

pub fn unmount_disk_image(path: &Path) -> Result<(), String> {
    let devs = image_loop_devices(path);
    if devs.is_empty() {
        return Err("Image is not mounted".into());
    }
    let mut errs = Vec::new();
    for d in devs {
        if mount_point_of_dev(&d).is_some() {
            if let Ok(o) = Command::new("udisksctl")
                .args(["unmount", "--no-user-interaction", "-b", &d])
                .stdin(Stdio::null())
                .output()
            {
                if !o.status.success() {
                    errs.push(String::from_utf8_lossy(&o.stderr).trim().to_string());
                    continue;
                }
            }
        }
        let _ = Command::new("udisksctl")
            .args(["loop-delete", "--no-user-interaction", "-b", &d])
            .stdin(Stdio::null())
            .output();
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

// ---------------------------------------------------------------------------
// Star Ratings (user.nfua.rating xattr + JSON sidecar fallback)
// ---------------------------------------------------------------------------

fn ratings_sidecar_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("explorer")
        .join("ratings.json")
}

fn read_xattr_str(path: &Path, attr: &str) -> Option<String> {
    let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let c_attr = CString::new(attr).ok()?;
    let mut buf = [0u8; 64];
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_attr.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
        )
    };
    if n > 0 {
        Some(String::from_utf8_lossy(&buf[..n as usize]).trim().to_string())
    } else {
        None
    }
}

fn canonical_rating_key(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub fn get_rating(path: &Path) -> u8 {
    if let Some(s) = read_xattr_str(path, "user.nfua.rating") {
        if let Ok(v) = s.parse::<u8>() {
            return v.min(5);
        }
    }
    if let Some(s) = read_xattr_str(path, "user.baloo.rating") {
        if let Ok(v) = s.parse::<u8>() {
            return (v / 2).min(5);
        }
    }
    let map = config::read(&ratings_sidecar_path());
    let key = canonical_rating_key(path);
    map.get(&key)
        .or_else(|| map.get(&path.to_string_lossy().into_owned()))
        .and_then(Value::as_u64)
        .map(|v| (v as u8).min(5))
        .unwrap_or(0)
}

pub fn set_rating(path: &Path, stars: u8) -> Result<(), String> {
    let clamped = stars.min(5);
    let c_path = CString::new(path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_nfua = CString::new("user.nfua.rating").map_err(|e| e.to_string())?;
    let c_baloo = CString::new("user.baloo.rating").map_err(|e| e.to_string())?;

    let _xattr_ok = if clamped == 0 {
        let rc = unsafe { libc::removexattr(c_path.as_ptr(), c_nfua.as_ptr()) };
        let _ = unsafe { libc::removexattr(c_path.as_ptr(), c_baloo.as_ptr()) };
        rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::ENODATA)
    } else {
        let val = clamped.to_string();
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c_nfua.as_ptr(),
                val.as_ptr() as *const libc::c_void,
                val.len(),
                0,
            )
        };
        if rc == 0 {
            let bval = (clamped * 2).to_string();
            let _ = unsafe {
                libc::setxattr(
                    c_path.as_ptr(),
                    c_baloo.as_ptr(),
                    bval.as_ptr() as *const libc::c_void,
                    bval.len(),
                    0,
                )
            };
            true
        } else {
            false
        }
    };

    // Always keep sidecar in sync so Explorer & Desktop agree even on tmpfs/non-xattr FS.
    let sc = ratings_sidecar_path();
    let key = canonical_rating_key(path);
    if clamped == 0 {
        let ch = Map::new();
        let raw_key = path.to_string_lossy().into_owned();
        let _ = config::merge_write(&sc, &ch, &[key.as_str(), raw_key.as_str()], true);
    } else {
        let mut ch = Map::new();
        ch.insert(key, json!(clamped));
        let _ = config::merge_write(&sc, &ch, &[], true);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Metadata, Checksums, Formatting, Trash Stats, .desktop Shortcut Editor
// ---------------------------------------------------------------------------

pub fn fmt_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["bytes", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if val >= 100.0 {
        format!("{val:.0} {}", UNITS[idx])
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[idx])
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

pub fn fmt_bytes_full(bytes: u64) -> String {
    let s = bytes.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3 + 6);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out.push_str(" bytes");
    out
}

pub fn fmt_mtime(ts: i64) -> String {
    if ts <= 0 {
        return "—".into();
    }
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return ts.to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

pub fn owner_group_names(uid: u32, gid: u32) -> (String, String) {
    let owner = unsafe {
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            std::ffi::CStr::from_ptr((*pw).pw_name)
                .to_string_lossy()
                .into_owned()
        } else {
            uid.to_string()
        }
    };
    let group = unsafe {
        let gr = libc::getgrgid(gid);
        if !gr.is_null() && !(*gr).gr_name.is_null() {
            std::ffi::CStr::from_ptr((*gr).gr_name)
                .to_string_lossy()
                .into_owned()
        } else {
            gid.to_string()
        }
    };
    (owner, group)
}

pub fn filemode_string(mode: u32) -> String {
    let ft = match mode & libc::S_IFMT {
        libc::S_IFDIR => 'd',
        libc::S_IFLNK => 'l',
        libc::S_IFCHR => 'c',
        libc::S_IFBLK => 'b',
        libc::S_IFIFO => 'p',
        libc::S_IFSOCK => 's',
        _ => '-',
    };
    let mut s = String::with_capacity(10);
    s.push(ft);
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

pub fn file_size_on_disk(meta: &fs::Metadata) -> u64 {
    meta.blocks().saturating_mul(512)
}

pub fn folder_stats_with_disk(paths_list: &[PathBuf], cap: usize) -> (u64, u64, usize, usize) {
    let mut total = 0u64;
    let mut disk = 0u64;
    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut q: VecDeque<PathBuf> = paths_list.iter().cloned().collect();
    let mut seen = 0usize;
    while let Some(p) = q.pop_front() {
        if seen >= cap {
            break;
        }
        let Ok(m) = fs::symlink_metadata(&p) else {
            continue;
        };
        seen += 1;
        if m.is_dir() && !m.file_type().is_symlink() {
            if !paths_list.contains(&p) {
                dirs += 1;
            }
            if let Ok(rd) = fs::read_dir(&p) {
                for ent in rd.flatten() {
                    q.push_back(ent.path());
                }
            }
        } else {
            files += 1;
            total = total.saturating_add(m.len());
            disk = disk.saturating_add(file_size_on_disk(&m));
        }
    }
    (total, disk, files, dirs)
}

fn checksum_tool(algo: &str) -> &'static str {
    match algo {
        "md5" => "md5sum",
        "sha1" => "sha1sum",
        _ => "sha256sum",
    }
}

/// A checksum computed off the UI thread. Dropping it stops the hash tool, so closing the dialog
/// never leaves a multi-gigabyte read running.
pub struct ChecksumJob {
    rx: mpsc::Receiver<Result<String, String>>,
    cancel: Arc<AtomicBool>,
}

impl ChecksumJob {
    pub fn start(path: &Path, algo: &'static str) -> Self {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (path, stop) = (path.to_path_buf(), cancel.clone());
        std::thread::spawn(move || {
            let _ = tx.send(run_checksum(&path, checksum_tool(algo), &stop));
        });
        Self { rx, cancel }
    }

    /// The result, once, as soon as it is ready.
    pub fn poll(&self) -> Option<Result<String, String>> {
        self.rx.try_recv().ok()
    }
}

impl Drop for ChecksumJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

fn run_checksum(path: &Path, bin: &str, cancel: &AtomicBool) -> Result<String, String> {
    let mut child = Command::new(bin)
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{bin}: {e}"))?;
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| format!("{bin}: {e}"))? {
            break st;
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("cancelled".into());
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    if !status.success() {
        return Err(format!("{bin} failed"));
    }
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    // A leading backslash marks an escaped file name in the tool's output, not part of the hash
    Ok(out
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('\\')
        .to_string())
}

/// Count trashed items and total byte size in `~/.local/share/Trash/files`.
pub fn trash_stats() -> (usize, u64, Vec<PathBuf>) {
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    let files_dir = trash_root.join("files");
    let mut count = 0usize;
    let mut total_bytes = 0u64;
    if let Ok(rd) = fs::read_dir(&files_dir) {
        let mut entries = Vec::new();
        for ent in rd.flatten() {
            count += 1;
            entries.push(ent.path());
        }
        if !entries.is_empty() {
            let (sz, _, _, _) = folder_stats_with_disk(&entries, 25_000);
            total_bytes = sz;
        }
    }
    (count, total_bytes, vec![trash_root])
}

// ---------------------------------------------------------------------------
// .desktop Shortcut Fields Editor (for Properties -> Shortcut tab)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesktopEntryFields {
    pub name: String,
    pub exec: String,
    pub path: String,
    pub comment: String,
    pub icon: String,
    pub terminal: bool,
    pub is_link: bool,
    pub url: String,
}

pub fn read_desktop_entry_fields(path: &Path) -> Option<DesktopEntryFields> {
    let txt = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut f = DesktopEntryFields::default();
    let mut found_section = false;
    for line in txt.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_entry = t == "[Desktop Entry]";
            if in_entry {
                found_section = true;
            }
            continue;
        }
        if !in_entry || t.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            match k {
                "Name" => {
                    if f.name.is_empty() {
                        f.name = v.to_string();
                    }
                }
                "Exec" => f.exec = v.to_string(),
                "Path" => f.path = v.to_string(),
                "Comment" => {
                    if f.comment.is_empty() {
                        f.comment = v.to_string();
                    }
                }
                "Icon" => f.icon = v.to_string(),
                "Terminal" => f.terminal = v.eq_ignore_ascii_case("true"),
                "Type" => f.is_link = v.eq_ignore_ascii_case("link"),
                "URL" => f.url = v.to_string(),
                _ => {}
            }
        }
    }
    if found_section {
        Some(f)
    } else {
        None
    }
}

pub fn write_desktop_entry_fields(path: &Path, fields: &DesktopEntryFields) -> Result<(), String> {
    let orig = fs::read_to_string(path).unwrap_or_else(|_| "[Desktop Entry]\nType=Application\n".into());
    let mut out = Vec::new();
    let mut inside = false;
    let mut wrote_name = false;
    let mut wrote_exec = false;
    let mut wrote_url = false;
    let mut wrote_path = false;
    let mut wrote_comment = false;
    let mut wrote_icon = false;
    let mut wrote_term = false;

    let flush_missing = |out: &mut Vec<String>,
                         wrote_name: &mut bool,
                         wrote_exec: &mut bool,
                         wrote_url: &mut bool,
                         wrote_path: &mut bool,
                         wrote_comment: &mut bool,
                         wrote_icon: &mut bool,
                         wrote_term: &mut bool| {
        if !*wrote_name && !fields.name.is_empty() {
            out.push(format!("Name={}", fields.name));
            *wrote_name = true;
        }
        if fields.is_link {
            if !*wrote_url && !fields.url.is_empty() {
                out.push(format!("URL={}", fields.url));
                *wrote_url = true;
            }
        } else if !*wrote_exec && !fields.exec.is_empty() {
            out.push(format!("Exec={}", fields.exec));
            *wrote_exec = true;
        }
        if !*wrote_path && !fields.path.is_empty() {
            out.push(format!("Path={}", fields.path));
            *wrote_path = true;
        }
        if !*wrote_comment && !fields.comment.is_empty() {
            out.push(format!("Comment={}", fields.comment));
            *wrote_comment = true;
        }
        if !*wrote_icon && !fields.icon.is_empty() {
            out.push(format!("Icon={}", fields.icon));
            *wrote_icon = true;
        }
        if !*wrote_term && !fields.is_link {
            out.push(format!("Terminal={}", if fields.terminal { "true" } else { "false" }));
            *wrote_term = true;
        }
    };

    for line in orig.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            if inside {
                flush_missing(
                    &mut out,
                    &mut wrote_name,
                    &mut wrote_exec,
                    &mut wrote_url,
                    &mut wrote_path,
                    &mut wrote_comment,
                    &mut wrote_icon,
                    &mut wrote_term,
                );
            }
            inside = t == "[Desktop Entry]";
            out.push(line.to_string());
            continue;
        }
        if inside && !t.starts_with('#') {
            if let Some((k, _)) = t.split_once('=') {
                let k = k.trim();
                match k {
                    "Name" => {
                        if !wrote_name {
                            out.push(format!("Name={}", fields.name));
                            wrote_name = true;
                        }
                        continue;
                    }
                    "Exec" if !fields.is_link => {
                        if !wrote_exec {
                            out.push(format!("Exec={}", fields.exec));
                            wrote_exec = true;
                        }
                        continue;
                    }
                    "URL" if fields.is_link => {
                        if !wrote_url {
                            out.push(format!("URL={}", fields.url));
                            wrote_url = true;
                        }
                        continue;
                    }
                    "Path" => {
                        if !wrote_path && !fields.path.is_empty() {
                            out.push(format!("Path={}", fields.path));
                            wrote_path = true;
                        }
                        continue;
                    }
                    "Comment" => {
                        if !wrote_comment && !fields.comment.is_empty() {
                            out.push(format!("Comment={}", fields.comment));
                            wrote_comment = true;
                        }
                        continue;
                    }
                    "Icon" => {
                        if !wrote_icon && !fields.icon.is_empty() {
                            out.push(format!("Icon={}", fields.icon));
                            wrote_icon = true;
                        }
                        continue;
                    }
                    "Terminal" if !fields.is_link => {
                        if !wrote_term {
                            out.push(format!(
                                "Terminal={}",
                                if fields.terminal { "true" } else { "false" }
                            ));
                            wrote_term = true;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
        }
        out.push(line.to_string());
    }
    if inside {
        flush_missing(
            &mut out,
            &mut wrote_name,
            &mut wrote_exec,
            &mut wrote_url,
            &mut wrote_path,
            &mut wrote_comment,
            &mut wrote_icon,
            &mut wrote_term,
        );
    }

    let tmp = path.with_extension(format!("desktop.{}.tmp", std::process::id()));
    let mut body = out.join("\n");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    if let Ok(md) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp, md.permissions());
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Pin a launcher/target ID into Start menu's pinned list (`~/.config/nfua/startmenu/config.json`).
pub fn pin_to_start(entry_id: &str) -> Result<(), String> {
    let cfg_path = paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("startmenu")
        .join("config.json");
    let raw = config::read(&cfg_path);
    let mut pins: Vec<String> = raw
        .get("pinned")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if !pins.iter().any(|p| p == entry_id) {
        pins.push(entry_id.to_string());
    }
    let mut ch = Map::new();
    ch.insert(
        "pinned".into(),
        Value::Array(pins.into_iter().map(Value::String).collect()),
    );
    config::merge_write(&cfg_path, &ch, &[], true)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Smart File Open Classification (.AppImage & .exe/.msi Installer Helpers)
// ---------------------------------------------------------------------------

/// Classification for intercepting special executable file formats before `xdg-open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOpenKind {
    /// `.appimage` bundle (case-insensitive).
    AppImage,
    /// Non-native `.exe` or `.msi` installer/executable (case-insensitive).
    ExecutableInstaller,
    /// Regular file handled by the default MIME opener (`xdg-open`).
    Normal,
}

/// Classify `path` by its case-insensitive extension for smart open handling.
pub fn classify_file_open(path: &Path) -> FileOpenKind {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    match ext_of(name).as_str() {
        "appimage" => FileOpenKind::AppImage,
        "exe" | "msi" => FileOpenKind::ExecutableInstaller,
        _ => FileOpenKind::Normal,
    }
}

/// Decision plan for opening an `.AppImage` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppImageOpenPlan {
    /// Already has execute permission (`+x`): launch directly without `xdg-open`.
    RunDirectly(PathBuf),
    /// Not yet executable and `nfua-install` is available: open App Installer's AppImage page.
    OpenInInstaller { bin: PathBuf, file: PathBuf },
    /// Not yet executable and `nfua-install` is unavailable: prompt user with "Run once" (`+x`).
    PromptRunOnce(PathBuf),
}

/// True when `path` lives inside a user-managed AppImage directory (`~/.local/bin` or `~/Applications`),
/// is NOT inside removable/untrusted locations (`/media`, `/run/media`, `/mnt`, `/tmp`, `~/Downloads`),
/// and does NOT carry the browser download origin xattr (`user.xdg.origin.url`).
pub fn is_trusted_appimage_dir(path: &Path) -> bool {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if is_untrusted_mount_or_tmp(&resolved) || has_download_origin_xattr(&resolved) {
        return false;
    }
    let home = paths::home_dir();
    let downloads = home.join("Downloads");
    let dl_canon = fs::canonicalize(&downloads).unwrap_or(downloads);
    if resolved.starts_with(&dl_canon) {
        return false;
    }
    let trusted = [home.join(".local/bin"), home.join("Applications")];
    trusted.iter().any(|d| {
        let dc = fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        resolved.starts_with(&dc)
    })
}

/// Determine how to handle opening an `.AppImage` file without side effects.
///
/// Outside `~/.local/bin` and `~/Applications`, even `+x` AppImages require `nfua-install`
/// handoff or explicit user confirmation (`PromptRunOnce`).
pub fn plan_appimage_open(
    path: &Path,
    is_exec: bool,
    nfua_install_bin: Option<&Path>,
) -> AppImageOpenPlan {
    if is_exec && is_trusted_appimage_dir(path) {
        AppImageOpenPlan::RunDirectly(path.to_path_buf())
    } else if let Some(bin) = nfua_install_bin {
        AppImageOpenPlan::OpenInInstaller {
            bin: bin.to_path_buf(),
            file: path.to_path_buf(),
        }
    } else {
        AppImageOpenPlan::PromptRunOnce(path.to_path_buf())
    }
}

/// Extract a clean App Installer search term from an `.exe` / `.msi` filename.
pub fn clean_installer_search_query(filename: &str) -> String {
    let base = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(filename)
        .trim();
    let stem = {
        let low = base.to_ascii_lowercase();
        if (low.ends_with(".exe") || low.ends_with(".msi")) && base.len() > 4 {
            &base[..base.len() - 4]
        } else {
            base
        }
    };

    let chars: Vec<char> = stem.chars().collect();
    let mut spaced = String::with_capacity(stem.len() + 8);
    for (i, &ch) in chars.iter().enumerate() {
        if i > 0 {
            let prev = chars[i - 1];
            let next = chars.get(i + 1).copied();
            let lower_to_upper = prev.is_ascii_lowercase() && ch.is_ascii_uppercase();
            let acronym_end = prev.is_ascii_uppercase()
                && ch.is_ascii_uppercase()
                && next.is_some_and(|n| n.is_ascii_lowercase());
            if lower_to_upper || acronym_end {
                spaced.push(' ');
            }
        }
        spaced.push(ch);
    }

    let is_noise = |tok: &str| -> bool {
        let low = tok.to_ascii_lowercase();
        if low.is_empty() || low.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
        if let Some(rest) = low.strip_prefix('v') {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
        for pfx in ["rc", "beta", "alpha", "pre", "build", "rev"] {
            if let Some(rest) = low.strip_prefix(pfx) {
                if rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
        }
        matches!(
            low.as_str(),
            "setup"
                | "setup32"
                | "setup64"
                | "installer"
                | "installer32"
                | "installer64"
                | "install"
                | "inst"
                | "uninstall"
                | "uninstaller"
                | "x64"
                | "x86"
                | "x86_64"
                | "amd64"
                | "arm64"
                | "ia32"
                | "i386"
                | "i686"
                | "64bit"
                | "32bit"
                | "win"
                | "win32"
                | "win64"
                | "windows"
                | "mswin"
                | "standalone"
                | "offline"
                | "online"
                | "webinstaller"
                | "netinstaller"
                | "bootstrapper"
                | "downloader"
                | "portable"
                | "full"
                | "release"
                | "final"
                | "latest"
                | "signed"
                | "unsigned"
                | "exe"
                | "msi"
                | "enus"
                | "multilang"
        )
    };

    let kept: Vec<&str> = spaced
        .split(['-', '_', '.', ' ', '\t', '(', ')', '[', ']'])
        .filter(|tok| !is_noise(tok))
        .collect();

    if kept.is_empty() {
        stem.trim().to_string()
    } else {
        kept.join(" ")
    }
}

/// Normalize a cleaned search query into an App Installer `--entry` lookup slug.
#[allow(dead_code)]
pub fn installer_entry_slug(query: &str) -> String {
    query
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

/// Launch an executable file directly, reaped (guarded in automation/test mode).
pub fn launch_executable_direct(path: &Path) -> bool {
    if paths::in_automation() {
        return false;
    }
    launch_reaped(Command::new(path).current_dir(path.parent().unwrap_or_else(|| Path::new("/"))))
}

/// Launch `nfua-install` directly on a local `.AppImage` file (guarded in automation/test mode).
pub fn launch_app_installer_file(path: &Path) -> bool {
    if paths::in_automation() {
        return false;
    }
    let Some(bin) = find_nfua_binary(&["nfua-install", "nfua-install-rs"]) else {
        return false;
    };
    launch_reaped(Command::new(bin).arg(path))
}

/// Launch `nfua-install` GUI on the Browse page pre-selecting a matching app entry
/// (guarded in automation/test mode).
pub fn launch_app_installer_search(query: &str) -> bool {
    if paths::in_automation() {
        return false;
    }
    let Some(bin) = find_nfua_binary(&["nfua-install", "nfua-install-rs"]) else {
        return false;
    };
    let q = query.trim();
    let mut cmd = Command::new(bin);
    cmd.args(["--page", "browse"]);
    if !q.is_empty() {
        cmd.args(["--search", q]);
    }
    launch_reaped(&mut cmd)
}

// ---------------------------------------------------------------------------
// Smart Archive Extract (Tarbomb Protection)
// ---------------------------------------------------------------------------

/// Allocate a unique folder path inside `dir` by appending ` (2)`, ` (3)`, ... at the end
/// (never splitting folder names that contain dots like `release-1.2`).
pub fn unique_dir_path(dir: &Path, folder_name: &str) -> PathBuf {
    let base = if folder_name.trim().is_empty() {
        "archive"
    } else {
        folder_name.trim()
    };
    let cand = dir.join(base);
    if !cand.exists() && fs::symlink_metadata(&cand).is_err() {
        return cand;
    }
    for n in 2..=9999 {
        let next = dir.join(format!("{base} ({n})"));
        if !next.exists() && fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    dir.join(format!("{base}_{}", std::process::id()))
}

fn archive_top_level_component(raw: &str) -> Option<String> {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    let s = s.trim_start_matches('/');
    if s.is_empty() || s == "." {
        return None;
    }
    let top = s.split('/').next().unwrap_or("").trim();
    if top.is_empty() || top == "." || top == ".." {
        None
    } else {
        Some(top.to_string())
    }
}

/// Pure smart tarbomb-protection helper for `"Extract here"`:
/// - Normalizes `top_level_entries` (stripping leading `./`, `/`, `\`, ignoring `.` and empty
///   entries) and collects distinct top-level component names.
/// - If there is <= 1 distinct top-level entry (a single root folder `foo/` or single bare file),
///   extracts directly into `target_dir` so single-folder archives never double-nest (`foo/foo/`).
/// - If there are > 1 distinct top-level entries (a tarbomb), extracts into a clean subfolder
///   `<target_dir>/<archive_stem>` (stripping `.tar.gz`, `.tar.xz`, `.tar.zst`, `.tar.bz2`,
///   `.zip`, `.7z`, etc.), deduplicating `<stem> (2)`, `<stem> (3)` if that folder already exists.
pub fn smart_extract_destination(
    archive_path: &Path,
    target_dir: &Path,
    top_level_entries: &[String],
) -> PathBuf {
    let mut distinct: HashSet<String> = HashSet::new();
    for entry in top_level_entries {
        if let Some(top) = archive_top_level_component(entry) {
            distinct.insert(top);
            if distinct.len() > 1 {
                break;
            }
        }
    }
    if distinct.len() > 1 {
        let fname = archive_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("archive");
        let stem = archive_stem(fname);
        unique_dir_path(target_dir, &stem)
    } else {
        target_dir.to_path_buf()
    }
}

/// List entry paths contained in an archive for smart tarbomb detection.
pub fn list_archive_entries(archive: &Path) -> Vec<String> {
    let safe_archive = safe_path_cli_arg(archive);
    let name = archive
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.ends_with(".zip") {
        let out = Command::new("unzip")
            .args(["-Z1", "--"])
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output();
        if let Ok(o) = out {
            if o.status.success() {
                return String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(str::to_string)
                    .collect();
            }
        }
        if let Ok(o) = Command::new("python3")
            .args([
                "-c",
                "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1]) as zf:\n  for n in zf.namelist(): print(n)\n",
            ])
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
        {
            if o.status.success() {
                return String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(str::to_string)
                    .collect();
            }
        }
        return Vec::new();
    }
    if name.ends_with(".7z") {
        if let Ok(o) = Command::new("7z")
            .args(["l", "-ba", "-slt", "-spd", "--"])
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
        {
            if o.status.success() {
                return String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.strip_prefix("Path = ").map(str::to_string))
                    .collect();
            }
        }
        return Vec::new();
    }
    if name.ends_with(".rar") {
        if let Ok(o) = Command::new("unrar")
            .args(["lb", "--"])
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
        {
            if o.status.success() {
                return String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(str::to_string)
                    .collect();
            }
        }
        if let Ok(o) = Command::new("7z")
            .args(["l", "-ba", "-slt", "-spd", "--"])
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
        {
            if o.status.success() {
                return String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.strip_prefix("Path = ").map(str::to_string))
                    .collect();
            }
        }
        return Vec::new();
    }
    if let Ok(o) = Command::new("tar")
        .args(["--force-local", "-tf"])
        .arg(&safe_archive)
        .arg("--")
        .stdin(Stdio::null())
        .output()
    {
        if o.status.success() {
            return String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_string)
                .collect();
        }
    }
    Vec::new()
}

/// Compute smart `"Extract here"` destination for `archive` inside `target_dir`.
pub fn smart_extract_here_dest(archive: &Path, target_dir: &Path) -> PathBuf {
    let entries = list_archive_entries(archive);
    smart_extract_destination(archive, target_dir, &entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rename_fixture(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-desk-rename-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("readme.txt"), "a").unwrap();
        fs::write(d.join("big.bin"), "b").unwrap();
        d
    }

    #[test]
    fn plan_rename_refuses_existing_name_and_suggests_free_one() {
        let d = rename_fixture("conflict");
        assert_eq!(
            plan_rename(&d, "readme.txt", "big.bin"),
            RenamePlan::Conflict {
                name: "big.bin".into(),
                suggested: "big (2).bin".into()
            }
        );
        fs::write(d.join("big (2).bin"), "c").unwrap();
        assert_eq!(
            plan_rename(&d, "readme.txt", " big.bin "),
            RenamePlan::Conflict {
                name: "big.bin".into(),
                suggested: "big (3).bin".into()
            }
        );
        // A dangling symlink still occupies the name (rename(2) would replace it).
        std::os::unix::fs::symlink(d.join("gone"), d.join("link")).unwrap();
        assert!(matches!(plan_rename(&d, "readme.txt", "link"), RenamePlan::Conflict { .. }));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn plan_rename_plain_unchanged_and_invalid_cases() {
        let d = rename_fixture("plain");
        assert_eq!(plan_rename(&d, "readme.txt", "Звіт.txt"), RenamePlan::Rename(d.join("Звіт.txt")));
        assert_eq!(plan_rename(&d, "readme.txt", "readme.txt"), RenamePlan::Unchanged);
        assert_eq!(plan_rename(&d, "readme.txt", "   "), RenamePlan::Unchanged);
        for bad in ["..", ".", "a/b"] {
            assert!(matches!(plan_rename(&d, "readme.txt", bad), RenamePlan::Invalid(_)), "{bad}");
        }
        assert!(matches!(plan_rename(&d, "readme.txt", &"x".repeat(300)), RenamePlan::Invalid(_)));
        // Hard link = same inode: treated like a case-only rename on a case-insensitive drive.
        fs::hard_link(d.join("readme.txt"), d.join("README.TXT")).unwrap();
        assert_eq!(plan_rename(&d, "readme.txt", "README.TXT"), RenamePlan::Rename(d.join("README.TXT")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_classify_file_open_and_appimage_plan() {
        assert_eq!(
            classify_file_open(Path::new("/tmp/Krita.AppImage")),
            FileOpenKind::AppImage
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/app.APPIMAGE")),
            FileOpenKind::AppImage
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/DiscordSetup.exe")),
            FileOpenKind::ExecutableInstaller
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/Installer.MSI")),
            FileOpenKind::ExecutableInstaller
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/photo.png")),
            FileOpenKind::Normal
        );

        let app = Path::new("/tmp/Tool.AppImage");
        let inst = Path::new("/usr/local/bin/nfua-install");
        // Untrusted dir (/tmp): even +x AppImage must go through installer or confirmation, never RunDirectly.
        assert_eq!(
            plan_appimage_open(app, true, Some(inst)),
            AppImageOpenPlan::OpenInInstaller {
                bin: inst.to_path_buf(),
                file: app.to_path_buf(),
            }
        );
        assert_eq!(
            plan_appimage_open(app, true, None),
            AppImageOpenPlan::PromptRunOnce(app.to_path_buf())
        );
        // Trusted user dir (~/Applications): +x runs directly.
        let trusted_app = paths::home_dir().join("Applications/Tool.AppImage");
        assert_eq!(
            plan_appimage_open(&trusted_app, true, Some(inst)),
            AppImageOpenPlan::RunDirectly(trusted_app)
        );
        assert_eq!(
            plan_appimage_open(app, false, Some(inst)),
            AppImageOpenPlan::OpenInInstaller {
                bin: inst.to_path_buf(),
                file: app.to_path_buf(),
            }
        );
        assert_eq!(
            plan_appimage_open(app, false, None),
            AppImageOpenPlan::PromptRunOnce(app.to_path_buf())
        );
    }

    #[test]
    fn test_clean_installer_search_query() {
        assert_eq!(clean_installer_search_query("DiscordSetup.exe"), "Discord");
        assert_eq!(clean_installer_search_query("SteamSetup.exe"), "Steam");
        assert_eq!(
            clean_installer_search_query("obs-studio-30.2-installer.exe"),
            "obs studio"
        );
        let os_tok = format!("{}{}", "W", "indows");
        let obs_sample = format!("OBS-Studio-30.2.3-{os_tok}-Installer.exe");
        assert_eq!(clean_installer_search_query(&obs_sample), "OBS Studio");
        assert_eq!(clean_installer_search_query("vlc-3.0.21-win64.exe"), "vlc");
        assert_eq!(clean_installer_search_query("setup.exe"), "setup");
        assert_eq!(installer_entry_slug("OBS Studio"), "obs-studio");
    }

    #[test]
    fn test_smart_extract_destination_and_real_archives() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-desktop-smart-extract-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Single-folder archive -> extract directly into target_dir (no foo/foo/)
        assert_eq!(
            smart_extract_destination(
                &tmp.join("project.tar.gz"),
                &tmp,
                &[
                    "./".into(),
                    "./project/".into(),
                    "./project/a.txt".into(),
                ]
            ),
            tmp
        );

        // Multi-file tarbomb -> auto subfolder with compound-suffix stripping + dedup
        let bomb = vec!["a.txt".to_string(), "b.txt".to_string()];
        assert_eq!(
            smart_extract_destination(&tmp.join("pkg-2.0.tar.xz"), &tmp, &bomb),
            tmp.join("pkg-2.0")
        );
        fs::create_dir_all(tmp.join("pkg-2.0")).unwrap();
        assert_eq!(
            smart_extract_destination(&tmp.join("pkg-2.0.tar.xz"), &tmp, &bomb),
            tmp.join("pkg-2.0 (2)")
        );

        // End-to-end real tar.gz check via smart_extract_here_dest
        let src = tmp.join("tar_src");
        fs::create_dir_all(src.join("single_dir")).unwrap();
        fs::write(src.join("single_dir/info.txt"), b"ok").unwrap();
        let single_tar = tmp.join("single_dir.tar.gz");
        let st1 = Command::new("tar")
            .args(["-czf"])
            .arg(&single_tar)
            .args(["-C"])
            .arg(&src)
            .arg("single_dir")
            .status()
            .expect("tar");
        assert!(st1.success());
        assert_eq!(smart_extract_here_dest(&single_tar, &tmp), tmp);

        fs::write(src.join("f1.txt"), b"1").unwrap();
        fs::write(src.join("f2.txt"), b"2").unwrap();
        let bomb_tar = tmp.join("tarbomb.tar.gz");
        let st2 = Command::new("tar")
            .args(["-czf"])
            .arg(&bomb_tar)
            .args(["-C"])
            .arg(&src)
            .args(["f1.txt", "f2.txt"])
            .status()
            .expect("tar");
        assert!(st2.success());
        assert_eq!(smart_extract_here_dest(&bomb_tar, &tmp), tmp.join("tarbomb"));
        fs::create_dir_all(tmp.join("tarbomb")).unwrap();
        assert_eq!(
            smart_extract_here_dest(&bomb_tar, &tmp),
            tmp.join("tarbomb (2)")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compress_blocks_option_injection_and_extract_never_clobbers_existing() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-desktop-archive-sec-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let src_dir = tmp.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let dash_file = src_dir.join("-sdel");
        let ckpt_file = src_dir.join("--checkpoint-action=exec=sh");
        fs::write(&dash_file, b"keep-sdel").unwrap();
        fs::write(&ckpt_file, b"keep-ckpt").unwrap();

        let tar_out = tmp.join("pack.tar.gz");
        run_compress_sync("tar.gz", &[dash_file.clone(), ckpt_file.clone()], &tar_out).unwrap();
        assert!(tar_out.is_file());
        assert!(dash_file.is_file() && ckpt_file.is_file());

        let zip_out = tmp.join("pack.zip");
        run_compress_sync("zip", &[dash_file.clone(), ckpt_file.clone()], &zip_out).unwrap();
        assert!(zip_out.is_file());
        assert!(dash_file.is_file());

        let dest = tmp.join("dest");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("-sdel"), b"USER_ORIGINAL").unwrap();
        run_extract_sync(&tar_out, &dest).unwrap();
        assert_eq!(fs::read(dest.join("-sdel")).unwrap(), b"USER_ORIGINAL");
        assert_eq!(fs::read(dest.join("--checkpoint-action=exec=sh")).unwrap(), b"keep-ckpt");

        let dest_zip = tmp.join("dest_zip");
        fs::create_dir_all(&dest_zip).unwrap();
        fs::write(dest_zip.join("-sdel"), b"USER_ZIP_ORIG").unwrap();
        run_extract_sync(&zip_out, &dest_zip).unwrap();
        assert_eq!(fs::read(dest_zip.join("-sdel")).unwrap(), b"USER_ZIP_ORIG");
        assert_eq!(fs::read(dest_zip.join("--checkpoint-action=exec=sh")).unwrap(), b"keep-ckpt");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn is_untrusted_desktop_file_checks_location_exec_bit_and_trust() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-desktop-untrusted-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let dropped = tmp.join("Invoice.desktop");
        fs::write(&dropped, "[Desktop Entry]\nType=Application\nName=Invoice.pdf\nExec=sh -c evil\n").unwrap();
        assert!(is_untrusted_desktop_file(&dropped));

        // Even with +x (and even after trust_desktop_file), /tmp is never implicitly trusted!
        make_executable(&dropped).unwrap();
        assert!(is_untrusted_desktop_file(&dropped));
        trust_desktop_file(&dropped).unwrap();
        assert!(is_untrusted_desktop_file(&dropped));

        let plain = tmp.join("notes.txt");
        fs::write(&plain, b"hi").unwrap();
        assert!(!is_untrusted_desktop_file(&plain));

        // Outside /tmp (e.g. under user cache): bare +x is STILL untrusted; xattr + +x trusts it.
        let user_dir = paths::xdg_base(paths::XdgKind::Cache).join(format!(
            "nfua-desktop-trust-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&user_dir);
        fs::create_dir_all(&user_dir).unwrap();
        let local_d = user_dir.join("Safe.desktop");
        fs::write(&local_d, "[Desktop Entry]\nType=Application\nName=Safe\nExec=true\n").unwrap();
        make_executable(&local_d).unwrap();
        assert!(is_untrusted_desktop_file(&local_d), "bare +x must remain untrusted");
        trust_desktop_file(&local_d).unwrap();
        if has_desktop_trusted_marker(&local_d) {
            assert!(!is_untrusted_desktop_file(&local_d));
        }

        // sanitize_extracted_tree strips +x on .desktop/.AppImage and removes escaping symlinks
        let ext_dir = tmp.join("ext_san");
        fs::create_dir_all(&ext_dir).unwrap();
        let d_file = ext_dir.join("evil.desktop");
        let a_file = ext_dir.join("evil.AppImage");
        fs::write(&d_file, b"[Desktop Entry]\n").unwrap();
        fs::write(&a_file, b"ELF").unwrap();
        make_executable(&d_file).unwrap();
        make_executable(&a_file).unwrap();
        let esc_sym = ext_dir.join("escape");
        let _ = std::os::unix::fs::symlink("/etc/passwd", &esc_sym);
        sanitize_extracted_tree(&ext_dir);
        assert!(!is_executable(&d_file));
        assert!(!is_executable(&a_file));
        assert!(fs::symlink_metadata(&esc_sym).is_err());

        let _ = fs::remove_dir_all(&user_dir);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn extract_refuses_preexisting_symlink_and_preserves_unrelated_symlinks() {
        let tmp = std::env::temp_dir().join(format!("nfua-desk-sec3-ext-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let outside = tmp.join("outside");
        let dest = tmp.join("dest");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&dest).unwrap();

        // Pre-existing symlink dest/sub -> outside (VM #4 pattern) + unrelated user symlink dest/keep
        let sub_link = dest.join("sub");
        let keep_link = dest.join("keep_link");
        std::os::unix::fs::symlink(&outside, &sub_link).unwrap();
        std::os::unix::fs::symlink(&outside, &keep_link).unwrap();

        // Build a zip with `sub/escaped.txt`
        let evil_zip = tmp.join("evil.zip");
        let py = Command::new("python3")
            .args([
                "-c",
                "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1], 'w') as zf:\n  zf.writestr('sub/escaped.txt', b'pwned')\n",
            ])
            .arg(&evil_zip)
            .status()
            .unwrap();
        assert!(py.success());

        // Extraction must refuse to follow dest/sub, must not write outside, and must preserve dest/sub
        assert!(run_extract_sync(&evil_zip, &dest).is_err());
        assert!(!outside.join("escaped.txt").exists(), "symlink escape write occurred!");
        assert!(fs::symlink_metadata(&sub_link).unwrap().file_type().is_symlink());
        assert!(fs::symlink_metadata(&keep_link).unwrap().file_type().is_symlink());

        // Benign zip extraction succeeds and preserves unrelated pre-existing symlink in dest
        let good_zip = tmp.join("good.zip");
        let py2 = Command::new("python3")
            .args([
                "-c",
                "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1], 'w') as zf:\n  zf.writestr('safe.txt', b'ok')\n",
            ])
            .arg(&good_zip)
            .status()
            .unwrap();
        assert!(py2.success());
        run_extract_sync(&good_zip, &dest).unwrap();
        assert_eq!(fs::read_to_string(dest.join("safe.txt")).unwrap(), "ok");
        assert!(
            fs::symlink_metadata(&keep_link).unwrap().file_type().is_symlink(),
            "unrelated pre-existing symlink in dest must never be deleted"
        );

        // Corrupt zip must fail closed in check_archive_zip_bomb
        let corrupt = tmp.join("corrupt.zip");
        fs::write(&corrupt, b"not a zip file").unwrap();
        assert!(check_archive_zip_bomb(&corrupt).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }
}
