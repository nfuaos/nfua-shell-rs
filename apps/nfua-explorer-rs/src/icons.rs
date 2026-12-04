//! 1:1 NFUA Explorer Icon & See-Through Folder Thumbnail loader.
//!
//! Resolves pre-rendered multi-size PNG icons from the Explorer icon pack
//! (`classic` / `esports` folder sets, drive icons, Quick Access icons, file-type cards,
//! padlock overlays for encrypted drives) with `nfua_common_rs::icon_loader::IconLoader`
//! fallback, bounded-memory image thumbnail decoding, and a non-blocking async
//! see-through folder preview compositor matching `widgets.py::_folder_with_pictures`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::SystemTime;

use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};

use crate::fs_ops;
use crate::status_info::StatusProbe;

const PNG_SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];
const THUMB_DISK_CACHE_LIMIT_BYTES: u64 = 160 * 1024 * 1024;
const THUMB_DISK_CACHE_TARGET_BYTES: u64 = 128 * 1024 * 1024;

const FOLDER_ICON_NAMES: &[&str] = &[
    "folder",
    "folder_open",
    "home",
    "desktop",
    "documents",
    "downloads",
    "music",
    "pictures",
    "videos",
    "zip_folder",
    "folder_media",
];

const COVER_NAMES: &[&str] = &["cover", "folder", "poster", "front", "thumb", "albumart"];
const FOLDER_SCAN_LOCAL: usize = 2000;
const FOLDER_SCAN_NET: usize = 300;
const FOLDER_SUBDIRS: usize = 4;

type FolderCacheKey = (PathBuf, i64, u32, String);
type MediaThumbKey = (PathBuf, u32);

struct FolderThumbReq {
    gen_id: u64,
    path: PathBuf,
    mtime: i64,
    px: u32,
    folder_set: String,
    base: IconPixmap,
}

struct FolderThumbResp {
    gen_id: u64,
    key: FolderCacheKey,
    pix: Option<IconPixmap>,
}

struct MediaThumbReq {
    gen_id: u64,
    path: PathBuf,
    mtime: i64,
    size: u64,
    px: u32,
}

struct MediaThumbResp {
    gen_id: u64,
    key: MediaThumbKey,
    pix: Option<IconPixmap>,
}

pub struct ExplorerIcons {
    pub loader: IconLoader,
    /// Free space and picture sizes for the status bar; delivered with the thumbnails.
    pub status: StatusProbe,
    icon_dir: Option<PathBuf>,
    folder_set: String,
    cache: HashMap<(String, u32), Option<IconPixmap>>,
    thumb_cache: HashMap<MediaThumbKey, Option<IconPixmap>>,
    thumb_pending: HashSet<MediaThumbKey>,
    thumb_gen: Arc<AtomicU64>,
    thumb_req_tx: mpsc::Sender<MediaThumbReq>,
    thumb_resp_rx: mpsc::Receiver<MediaThumbResp>,
    folder_thumb_cache: HashMap<FolderCacheKey, Option<IconPixmap>>,
    folder_pending: HashSet<FolderCacheKey>,
    folder_gen: Arc<AtomicU64>,
    req_tx: mpsc::Sender<FolderThumbReq>,
    resp_rx: mpsc::Receiver<FolderThumbResp>,
}

impl ExplorerIcons {
    pub fn new(folder_set: &str) -> Self {
        let icon_dir = discover_icon_dir();
        let set = if folder_set == "esports" {
            "esports".to_string()
        } else {
            "classic".to_string()
        };
        let folder_gen = Arc::new(AtomicU64::new(1));
        let (req_tx, req_rx) = mpsc::channel::<FolderThumbReq>();
        let (resp_tx, resp_rx) = mpsc::channel::<FolderThumbResp>();
        let worker_gen = Arc::clone(&folder_gen);
        thread::Builder::new()
            .name("nfua-folder-thumbs".into())
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    if worker_gen.load(Ordering::Relaxed) != req.gen_id {
                        continue;
                    }
                    let pix = build_folder_preview(&req.path, req.px, &req.folder_set, &req.base);
                    let key = (req.path, req.mtime, req.px, req.folder_set);
                    if resp_tx
                        .send(FolderThumbResp {
                            gen_id: req.gen_id,
                            key,
                            pix,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .ok();

        // 2-thread async media thumbnail pool (images, video with filmstrip edges, PDF) + disk LRU cache
        let thumb_gen = Arc::new(AtomicU64::new(1));
        let (thumb_req_tx, thumb_req_rx) = mpsc::channel::<MediaThumbReq>();
        let (thumb_resp_tx, thumb_resp_rx) = mpsc::channel::<MediaThumbResp>();
        let shared_rx = Arc::new(Mutex::new(thumb_req_rx));
        let writes_counter = Arc::new(AtomicU64::new(0));
        for wi in 0..2 {
            let rx = Arc::clone(&shared_rx);
            let tx = thumb_resp_tx.clone();
            let tgen = Arc::clone(&thumb_gen);
            let wc = Arc::clone(&writes_counter);
            thread::Builder::new()
                .name(format!("nfua-media-thumb-{wi}"))
                .spawn(move || {
                    loop {
                        let req = {
                            let Ok(guard) = rx.lock() else {
                                break;
                            };
                            match guard.recv() {
                                Ok(r) => r,
                                Err(_) => break,
                            }
                        };
                        if tgen.load(Ordering::Relaxed) != req.gen_id {
                            continue;
                        }
                        let pix = load_or_generate_cached_thumb(
                            &req.path,
                            req.mtime,
                            req.size,
                            req.px,
                            &wc,
                        );
                        let key = (req.path, req.px);
                        if tx
                            .send(MediaThumbResp {
                                gen_id: req.gen_id,
                                key,
                                pix,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .ok();
        }

        Self {
            loader: IconLoader::new(),
            status: StatusProbe::new(),
            icon_dir,
            folder_set: set,
            cache: HashMap::new(),
            thumb_cache: HashMap::new(),
            thumb_pending: HashSet::new(),
            thumb_gen,
            thumb_req_tx,
            thumb_resp_rx,
            folder_thumb_cache: HashMap::new(),
            folder_pending: HashSet::new(),
            folder_gen,
            req_tx,
            resp_rx,
        }
    }

    pub fn set_folder_set(&mut self, set: &str) {
        let norm = if set == "esports" { "esports" } else { "classic" };
        if self.folder_set != norm {
            self.folder_set = norm.to_string();
            self.cache.clear();
            self.folder_thumb_cache.clear();
            self.folder_pending.clear();
            self.folder_gen.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn cancel_pending_folder_thumbs(&mut self) {
        self.folder_gen.fetch_add(1, Ordering::Relaxed);
        self.folder_pending.clear();
        while self.resp_rx.try_recv().is_ok() {}
        self.thumb_gen.fetch_add(1, Ordering::Relaxed);
        self.thumb_pending.clear();
        while self.thumb_resp_rx.try_recv().is_ok() {}
    }

    pub fn clear_caches(&mut self) {
        self.cache.clear();
        self.thumb_cache.clear();
        self.thumb_pending.clear();
        self.thumb_gen.fetch_add(1, Ordering::Relaxed);
        self.folder_thumb_cache.clear();
        self.folder_pending.clear();
        self.folder_gen.fetch_add(1, Ordering::Relaxed);
        self.loader.clear();
    }

    /// Drain completed async folder and media previews into the bounded caches.
    /// Returns `true` if any visible thumbnail finished and requires a repaint.
    pub fn poll_folder_thumbs(&mut self) -> bool {
        let cur_gen = self.folder_gen.load(Ordering::Relaxed);
        let mut updated = self.status.poll();
        while let Ok(resp) = self.resp_rx.try_recv() {
            self.folder_pending.remove(&resp.key);
            if resp.gen_id != cur_gen {
                continue;
            }
            if self.folder_thumb_cache.len() >= 256 {
                self.folder_thumb_cache.clear();
            }
            let has_pic = resp.pix.is_some();
            self.folder_thumb_cache.insert(resp.key, resp.pix);
            if has_pic {
                updated = true;
            }
        }
        let cur_tgen = self.thumb_gen.load(Ordering::Relaxed);
        while let Ok(resp) = self.thumb_resp_rx.try_recv() {
            self.thumb_pending.remove(&resp.key);
            if resp.gen_id != cur_tgen {
                continue;
            }
            if self.thumb_cache.len() >= 256 {
                self.thumb_cache.clear();
            }
            let has_pic = resp.pix.is_some();
            self.thumb_cache.insert(resp.key, resp.pix);
            if has_pic {
                updated = true;
            }
        }
        updated
    }

    pub fn has_pending_folder_thumbs(&self) -> bool {
        !self.folder_pending.is_empty() || !self.thumb_pending.is_empty() || self.status.is_waiting()
    }

    /// Request a see-through folder preview asynchronously (non-blocking).
    /// Returns `Some(composited_pixmap)` if ready, or `None` while loading / if folder has no media.
    pub fn load_folder_preview(&mut self, path: &Path, mtime: i64, px: u32) -> Option<IconPixmap> {
        let sz = px.clamp(32, 512);
        let key: FolderCacheKey = (path.to_path_buf(), mtime, sz, self.folder_set.clone());
        if let Some(hit) = self.folder_thumb_cache.get(&key) {
            return hit.clone();
        }
        if !self.folder_pending.contains(&key) {
            let base = self
                .load("folder", sz)
                .unwrap_or_else(|| synthesize_folder_base(sz));
            let gen_id = self.folder_gen.load(Ordering::Relaxed);
            self.folder_pending.insert(key);
            let _ = self.req_tx.send(FolderThumbReq {
                gen_id,
                path: path.to_path_buf(),
                mtime,
                px: sz,
                folder_set: self.folder_set.clone(),
                base,
            });
        }
        None
    }

    /// Synchronous folder preview builder (used by deterministic screenshots and unit tests).
    pub fn load_folder_preview_sync(&mut self, path: &Path, mtime: i64, px: u32) -> Option<IconPixmap> {
        let sz = px.clamp(32, 512);
        let key: FolderCacheKey = (path.to_path_buf(), mtime, sz, self.folder_set.clone());
        if let Some(hit) = self.folder_thumb_cache.get(&key) {
            return hit.clone();
        }
        let base = self
            .load("folder", sz)
            .unwrap_or_else(|| synthesize_folder_base(sz));
        let pix = build_folder_preview(path, sz, &self.folder_set, &base);
        if self.folder_thumb_cache.len() >= 256 {
            self.folder_thumb_cache.clear();
        }
        self.folder_thumb_cache.insert(key, pix.clone());
        pix
    }

    pub fn load(&mut self, name: &str, px: u32) -> Option<IconPixmap> {
        let sz = px.clamp(12, 512);
        let key = (name.to_string(), sz);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        if self.cache.len() >= 512 {
            self.cache.clear();
        }
        let pix = self.load_uncached(name, sz);
        self.cache.insert(key, pix.clone());
        pix
    }

    fn load_uncached(&mut self, name: &str, sz: u32) -> Option<IconPixmap> {
        if name == "drive_locked" || name == "drive_usb_locked" {
            let base_name = if name == "drive_usb_locked" {
                "drive_usb"
            } else {
                "drive"
            };
            if let Some(mut base) = self.load_uncached(base_name, sz) {
                overlay_padlock(&mut base);
                return Some(base);
            }
        }

        let alias = match name {
            "file_image" => "qa_pictures",
            "file_video" => "qa_videos",
            "file_media" => "qa_music",
            other => other,
        };

        if let Some(ref root) = self.icon_dir {
            if let Some(p) = find_pack_icon(root, &self.folder_set, alias, sz) {
                if let Some(pix) = icon_loader::decode_icon_file(&p, sz) {
                    return Some(pix);
                }
            }
        }

        // Fallback to system XDG IconLoader
        let xdg_fallback = match alias {
            "folder" | "qa_folder" => "folder",
            "desktop" | "qa_desktop" => "user-desktop",
            "downloads" | "qa_downloads" => "folder-download",
            "documents" | "qa_documents" => "folder-documents",
            "pictures" | "qa_pictures" => "folder-pictures",
            "music" | "qa_music" => "folder-music",
            "videos" | "qa_videos" => "folder-videos",
            "this_pc" => "computer",
            "quick_access" => "emblem-favorite",
            "network" => "network-workgroup",
            "trash_empty" => "user-trash",
            "trash_full" => "user-trash-full",
            "drive" | "drive_os" => "drive-harddisk",
            "drive_usb" => "drive-removable-media-usb",
            "drive_net" | "drive_disconnected" => "network-server",
            "drive_optical" | "disc_image" => "media-optical",
            "zip_folder" | "file_7z" | "file_tar" | "file_rar" => "package-x-generic",
            "file_app" | "file_exe" => "application-x-executable",
            "file_pdf" => "application-pdf",
            "file_txt" => "text-x-generic",
            other => other,
        };
        if let Some(p) = self.loader.load(xdg_fallback, sz).cloned() {
            return Some(p);
        }
        if alias == "folder" {
            return Some(synthesize_folder_base(sz));
        }
        None
    }

    /// Non-blocking async thumbnail request for images, videos, and PDFs.
    /// Returns immediately from memory cache or schedules background worker + disk cache.
    pub fn load_thumb(&mut self, path: &Path, sz: u32) -> Option<IconPixmap> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !is_thumbable_ext(&ext) {
            return None;
        }
        let px = sz.clamp(32, 512);
        let key = (path.to_path_buf(), px);
        if let Some(hit) = self.thumb_cache.get(&key) {
            return hit.clone();
        }
        if !self.thumb_pending.contains(&key) {
            let Ok(meta) = fs::metadata(path) else {
                self.thumb_cache.insert(key, None);
                return None;
            };
            let max_bytes = if fs_ops::is_image_ext(&ext) {
                64 * 1024 * 1024
            } else {
                8 * 1024 * 1024 * 1024
            };
            if meta.len() == 0 || meta.len() > max_bytes {
                self.thumb_cache.insert(key, None);
                return None;
            }
            let gen_id = self.thumb_gen.load(Ordering::Relaxed);
            self.thumb_pending.insert(key);
            let _ = self.thumb_req_tx.send(MediaThumbReq {
                gen_id,
                path: path.to_path_buf(),
                mtime: meta.mtime(),
                size: meta.len(),
                px,
            });
        }
        None
    }

    /// Synchronous thumbnail loader (used by Quick Look / deterministic screenshots).
    #[allow(dead_code)]
    pub fn load_thumb_sync(&mut self, path: &Path, sz: u32) -> Option<IconPixmap> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !is_thumbable_ext(&ext) {
            return None;
        }
        let px = sz.clamp(32, 512);
        let key = (path.to_path_buf(), px);
        if let Some(hit) = self.thumb_cache.get(&key) {
            return hit.clone();
        }
        let meta = fs::metadata(path).ok()?;
        let counter = AtomicU64::new(1);
        let pix = load_or_generate_cached_thumb(path, meta.mtime(), meta.len(), px, &counter);
        if self.thumb_cache.len() >= 256 {
            self.thumb_cache.clear();
        }
        self.thumb_cache.insert(key, pix.clone());
        pix
    }
}

pub fn is_thumbable_ext(ext: &str) -> bool {
    fs_ops::is_image_ext(ext) || fs_ops::is_video_ext(ext) || ext == "pdf"
}

fn thumb_cache_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Cache).join("nfua/explorer/thumbs")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn thumb_cache_file(path: &Path, mtime: i64, size: u64, px: u32) -> PathBuf {
    let key_s = format!("v2|{}|{}|{}|{}", path.to_string_lossy(), mtime, size, px);
    let h = fnv1a64(key_s.as_bytes());
    thumb_cache_dir().join(format!("{h:016x}.png"))
}

fn save_pixmap_png_atomic(pix: &IconPixmap, dest: &Path) {
    if pix.w == 0 || pix.h == 0 || pix.rgba.len() < (pix.w as usize * pix.h as usize * 4) {
        return;
    }
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = dest.with_extension(format!("tmp.{}", std::process::id()));
    let Ok(f) = fs::File::create(&tmp) else {
        return;
    };
    let mut enc = png::Encoder::new(f, pix.w, pix.h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut w) = enc.write_header() {
        if w.write_image_data(&pix.rgba).is_ok() {
            let _ = fs::rename(&tmp, dest);
            return;
        }
    }
    let _ = fs::remove_file(&tmp);
}

fn prune_thumb_disk_cache_lru() {
    let dir = thumb_cache_dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    for ent in rd.flatten() {
        let p = ent.path();
        if p.extension().and_then(|s| s.to_str()) != Some("png") {
            continue;
        }
        if let Ok(meta) = ent.metadata() {
            let len = meta.len();
            let ts = meta
                .accessed()
                .or_else(|_| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            total = total.saturating_add(len);
            files.push((p, len, ts));
        }
    }
    if total <= THUMB_DISK_CACHE_LIMIT_BYTES {
        return;
    }
    files.sort_by_key(|(_, _, ts)| *ts);
    for (p, len, _) in files {
        if total <= THUMB_DISK_CACHE_TARGET_BYTES {
            break;
        }
        if fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

fn overlay_filmstrip_edges(pix: &mut IconPixmap) {
    let w = pix.w as i32;
    let h = pix.h as i32;
    if w < 24 || h < 20 {
        return;
    }
    let bar_w = (w / 10).clamp(4, 14);
    let hole_h = (bar_w - 2).max(2);
    let hole_w = (bar_w - 2).max(2);
    let step = (hole_h * 2).max(5);

    let set_px = |rgba: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
        if x >= 0 && x < w && y >= 0 && y < h {
            let idx = ((y * w + x) * 4) as usize;
            if idx + 3 < rgba.len() {
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = a;
            }
        }
    };

    for y in 0..h {
        let in_hole_y = ((y + 1) % step) < hole_h;
        for bx in 0..bar_w {
            let in_hole_x = bx >= 1 && bx < 1 + hole_w;
            let (r, g, b) = if in_hole_y && in_hole_x {
                (225, 228, 234)
            } else {
                (22, 24, 28)
            };
            set_px(&mut pix.rgba, bx, y, r, g, b, 230);
            set_px(&mut pix.rgba, w - 1 - bx, y, r, g, b, 230);
        }
    }
}

fn decode_pdf_thumb(path: &Path, sz: u32) -> Option<IconPixmap> {
    let pid = std::process::id();
    let seq = fnv1a64(path.to_string_lossy().as_bytes()) & 0xffff_ffff;
    let prefix = std::env::temp_dir().join(format!("nfua-pdf-thumb-{pid}-{seq}"));
    let status = Command::new("pdftoppm")
        .args(["-png", "-f", "1", "-l", "1", "-singlefile", "-scale-to"])
        .arg(sz.to_string())
        .arg(path)
        .arg(&prefix)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    let png_path = PathBuf::from(format!("{}.png", prefix.display()));
    let res = if status.success() && png_path.is_file() {
        icon_loader::decode_icon_file(&png_path, sz)
    } else {
        None
    };
    let _ = fs::remove_file(&png_path);
    res
}

fn load_or_generate_cached_thumb(
    path: &Path,
    mtime: i64,
    size: u64,
    px: u32,
    writes_counter: &AtomicU64,
) -> Option<IconPixmap> {
    let cache_p = thumb_cache_file(path, mtime, size, px);
    if cache_p.is_file() {
        if let Some(pix) = icon_loader::decode_icon_file(&cache_p, px) {
            return Some(pix);
        }
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let pix = if ext == "pdf" {
        decode_pdf_thumb(path, px)
    } else if fs_ops::is_video_ext(&ext) {
        let mut p = decode_media_thumb(path, px)?;
        overlay_filmstrip_edges(&mut p);
        Some(p)
    } else {
        decode_media_thumb(path, px)
    }?;

    if !fs_ops::is_automated_session() {
        save_pixmap_png_atomic(&pix, &cache_p);
        let n = writes_counter.fetch_add(1, Ordering::Relaxed);
        if n % 64 == 0 {
            prune_thumb_disk_cache_lru();
        }
    }
    Some(pix)
}

/// Scan a folder for up to `max_pics` representative media files (1:1 with `widgets.py::_folder_media_list`).
pub fn scan_folder_media_paths(dir: &Path, max_pics: usize) -> Vec<PathBuf> {
    scan_folder_media_inner(dir, max_pics, 1)
}

fn scan_folder_media_inner(dir: &Path, max_pics: usize, depth: usize) -> Vec<PathBuf> {
    let net = fs_ops::is_network_mount(dir);
    let cap = if net { FOLDER_SCAN_NET } else { FOLDER_SCAN_LOCAL };
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut covers: Vec<PathBuf> = Vec::new();
    let mut images: Vec<(i64, String, PathBuf)> = Vec::new();
    let mut videos: Vec<(u64, PathBuf)> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();

    for ent in rd.flatten().take(cap) {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let p = ent.path();
        let Ok(ft) = ent.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if depth > 0 {
                subdirs.push(p);
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let ext = fs_ops::ext_of(&name);
        if fs_ops::is_image_ext(&ext) {
            let stem = name
                .rsplit_once('.')
                .map(|(s, _)| s.to_ascii_lowercase())
                .unwrap_or_default();
            if COVER_NAMES.contains(&stem.as_str()) {
                covers.push(p);
            } else {
                let mt = if net {
                    0
                } else {
                    ent.metadata().map(|m| m.mtime_nsec()).unwrap_or(0)
                };
                images.push((mt, name, p));
            }
        } else if fs_ops::is_video_ext(&ext) && !name.to_ascii_lowercase().contains("sample") {
            let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
            videos.push((sz, p));
        }
    }

    covers.sort();
    if net {
        images.sort_by(|a, b| fs_ops::natural_cmp(&a.1, &b.1).then_with(|| a.2.cmp(&b.2)));
    } else {
        images.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| fs_ops::natural_cmp(&a.1, &b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
    }

    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(c) = covers.into_iter().next() {
        out.push(c);
    }
    for (_, _, p) in images {
        if out.len() >= max_pics {
            break;
        }
        out.push(p);
    }
    if out.is_empty() && !videos.is_empty() {
        videos.sort_by_key(|(sz, _)| std::cmp::Reverse(*sz));
        if let Some((_, vp)) = videos.into_iter().next() {
            out.push(vp);
        }
    }
    if out.is_empty() && depth > 0 {
        subdirs.sort_by(|a, b| {
            let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
            fs_ops::natural_cmp(na, nb)
        });
        for sd in subdirs.into_iter().take(FOLDER_SUBDIRS) {
            let found = scan_folder_media_inner(&sd, 1, depth - 1);
            if !found.is_empty() {
                out.extend(found);
                break;
            }
        }
    }
    out.truncate(max_pics);
    out
}

/// Build the ffmpeg video-filter string for media thumbnails:
/// - Video files use aspect-fill center-crop so 16:9 / ultrawide frames fill the square filmstrip frame cleanly.
/// - Still images preserve original aspect ratio (`decrease`).
pub(crate) fn ffmpeg_thumb_vf(ext: &str, sz: u32) -> String {
    if fs_ops::is_video_ext(ext) {
        format!(
            "scale={sz}:{sz}:force_original_aspect_ratio=increase,crop={sz}:{sz}:(iw-{sz})/2:(ih-{sz})/2"
        )
    } else {
        format!("scale={sz}:{sz}:force_original_aspect_ratio=decrease")
    }
}

/// Decode an image (PNG/SVG natively in Rust; JPG/WEBP/GIF/BMP/video via ffmpeg PNG pipe).
pub fn decode_media_thumb(path: &Path, target_px: u32) -> Option<IconPixmap> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "png" | "svg") {
        return icon_loader::decode_icon_file(path, target_px.clamp(32, 512));
    }
    let sz = target_px.clamp(32, 512);
    let is_video = fs_ops::is_video_ext(&ext);
    let vf = ffmpeg_thumb_vf(&ext, sz);
    let run_ffmpeg = |seek_sec: Option<&str>| -> Option<Vec<u8>> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-loglevel", "error", "-nostdin"]);
        if let Some(ss) = seek_sec {
            cmd.args(["-ss", ss]);
        }
        cmd.arg("-i")
            .arg(path)
            .args(["-frames:v", "1", "-vf", &vf, "-f", "image2pipe", "-vcodec", "png", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let out = cmd.output().ok()?;
        if out.status.success() && !out.stdout.is_empty() {
            Some(out.stdout)
        } else {
            None
        }
    };
    let png_bytes = if is_video {
        run_ffmpeg(Some("00:00:01")).or_else(|| run_ffmpeg(Some("00:00:00")))
    } else {
        run_ffmpeg(None)
    }?;
    icon_loader::decode_png_bytes(&png_bytes, sz)
}

fn build_folder_preview(dir: &Path, px: u32, folder_set: &str, base: &IconPixmap) -> Option<IconPixmap> {
    let media_paths = scan_folder_media_paths(dir, 3);
    if media_paths.is_empty() {
        return None;
    }
    let mut pics: Vec<IconPixmap> = Vec::new();
    for mp in media_paths {
        if let Some(p) = decode_media_thumb(&mp, px.max(128)) {
            pics.push(p);
        }
    }
    if pics.is_empty() {
        return None;
    }
    Some(compose_folder_preview(base, &pics, folder_set))
}

/// Composite up to 3 content thumbnails onto the front face of a folder icon (1:1 with
/// Python `widgets.py::_folder_with_pictures`):
/// - Expands front flap color up to `8.0u` via `SourceAtop` (preserving folder tab & corners)
/// - Stacks 1..=3 rounded (`classic`) or chamfered (`esports`) cards peeking up-and-right
/// - Bilinear aspect-fill scaling with crisp antialiased clip edges + subtle card rim border.
pub fn compose_folder_preview(base: &IconPixmap, pics: &[IconPixmap], folder_set: &str) -> IconPixmap {
    let mut out = base.clone();
    let n = pics.len().min(3);
    if n == 0 || out.w < 16 || out.h < 16 {
        return out;
    }
    let w = out.w as usize;
    let h = out.h as usize;
    let s = out.w.min(out.h) as f32;
    let u = s / 32.0;

    // 1. Sample front-panel fill color at (16u, 20u) and expand front panel upward to 8.0u (SourceAtop)
    let sx = ((16.0 * u).round() as usize).min(w - 1);
    let sy = ((20.0 * u).round() as usize).min(h - 1);
    let sidx = (sy * w + sx) * 4;
    let front_r = out.rgba[sidx];
    let front_g = out.rgba[sidx + 1];
    let front_b = out.rgba[sidx + 2];
    let front_a = out.rgba[sidx + 3];
    if front_a > 40 {
        let y0 = (8.0 * u).floor().max(0.0) as usize;
        let y1 = (11.0 * u).ceil().min(h as f32) as usize;
        for y in y0..y1 {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                if out.rgba[idx + 3] > 20 {
                    out.rgba[idx] = front_r;
                    out.rgba[idx + 1] = front_g;
                    out.rgba[idx + 2] = front_b;
                }
            }
        }
    }

    // 2. Stack up to 3 cards inside the front face (back-most up & right, front-most bottom & left)
    let face_x = 3.1 * u;
    let face_y = 9.1 * u;
    let face_w = 25.8 * u;
    let face_h = 17.8 * u;
    let step = 1.1 * u;
    let card_w = (face_w - (n - 1) as f32 * step).max(4.0);
    let card_h = (face_h - (n - 1) as f32 * step).max(4.0);
    let classic = folder_set != "esports";
    let corner_r = 1.0 * u;
    let cut_c = 1.6 * u;
    let border_w = (s / 256.0).clamp(1.0, 2.2);

    for i in (0..n).rev() {
        let card_x = face_x + (i as f32) * step;
        let card_y = face_y + ((n - 1 - i) as f32) * step;
        let img = &pics[i];
        if img.w == 0 || img.h == 0 {
            continue;
        }
        // Aspect-fill (KeepAspectRatioByExpanding)
        let scale_fill = (card_w / img.w as f32).max(card_h / img.h as f32);
        let scaled_w = img.w as f32 * scale_fill;
        let scaled_h = img.h as f32 * scale_fill;
        let off_x = card_x - (scaled_w - card_w) * 0.5;
        let off_y = card_y - (scaled_h - card_h) * 0.35;

        let x0 = (card_x.floor() as i32 - 1).max(0) as usize;
        let y0 = (card_y.floor() as i32 - 1).max(0) as usize;
        let x1 = ((card_x + card_w).ceil() as i32 + 1).min(w as i32) as usize;
        let y1 = ((card_y + card_h).ceil() as i32 + 1).min(h as i32) as usize;

        for py in y0..y1 {
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let sdf = if classic {
                    rounded_rect_sdf(fx, fy, card_x, card_y, card_w, card_h, corner_r)
                } else {
                    chamfer_rect_sdf(fx, fy, card_x, card_y, card_w, card_h, cut_c)
                };
                if sdf > 0.75 {
                    continue;
                }
                let cov = (0.5 - sdf).clamp(0.0, 1.0);
                if cov <= 0.001 {
                    continue;
                }

                // Bilinear sample from source thumbnail
                let u_src = ((fx - off_x) / scale_fill).clamp(0.0, (img.w - 1) as f32);
                let v_src = ((fy - off_y) / scale_fill).clamp(0.0, (img.h - 1) as f32);
                let (mut sr, mut sg, mut sb, sa) = sample_bilinear(img, u_src, v_src);

                // Blend subtle dark 1-2px border around card perimeter
                let is_border = sdf > -border_w;
                if is_border {
                    let ba = 0.32_f32;
                    sr = (sr as f32 * (1.0 - ba)) as u8;
                    sg = (sg as f32 * (1.0 - ba)) as u8;
                    sb = (sb as f32 * (1.0 - ba)) as u8;
                }

                let eff_a = (sa as f32 / 255.0) * cov;
                let idx = (py * w + px) * 4;
                let dr = out.rgba[idx] as f32;
                let dg = out.rgba[idx + 1] as f32;
                let db = out.rgba[idx + 2] as f32;
                let da = out.rgba[idx + 3] as f32 / 255.0;
                let out_a = eff_a + da * (1.0 - eff_a);
                if out_a > 0.001 {
                    out.rgba[idx] = ((sr as f32 * eff_a + dr * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 1] = ((sg as f32 * eff_a + dg * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 2] = ((sb as f32 * eff_a + db * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    out
}

fn rounded_rect_sdf(px: f32, py: f32, rx: f32, ry: f32, rw: f32, rh: f32, rad: f32) -> f32 {
    let r = rad.min(rw * 0.5).min(rh * 0.5);
    let cx = rx + rw * 0.5;
    let cy = ry + rh * 0.5;
    let qx = (px - cx).abs() - (rw * 0.5 - r);
    let qy = (py - cy).abs() - (rh * 0.5 - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

fn chamfer_rect_sdf(px: f32, py: f32, rx: f32, ry: f32, rw: f32, rh: f32, cut: f32) -> f32 {
    let box_d = (rx - px)
        .max(px - (rx + rw))
        .max(ry - py)
        .max(py - (ry + rh));
    // Bottom-right diagonal cut: (x - (rx+rw)) + (y - (ry+rh)) + cut <= 0
    let diag = ((px - (rx + rw)) + (py - (ry + rh)) + cut) * std::f32::consts::FRAC_1_SQRT_2;
    box_d.max(diag)
}

fn sample_bilinear(img: &IconPixmap, u: f32, v: f32) -> (u8, u8, u8, u8) {
    let x0 = u.floor() as u32;
    let y0 = v.floor() as u32;
    let x1 = (x0 + 1).min(img.w - 1);
    let y1 = (y0 + 1).min(img.h - 1);
    let fx = u - x0 as f32;
    let fy = v - y0 as f32;
    let at = |x: u32, y: u32| -> [f32; 4] {
        let i = ((y * img.w + x) * 4) as usize;
        [
            img.rgba[i] as f32,
            img.rgba[i + 1] as f32,
            img.rgba[i + 2] as f32,
            img.rgba[i + 3] as f32,
        ]
    };
    let c00 = at(x0, y0);
    let c10 = at(x1, y0);
    let c01 = at(x0, y1);
    let c11 = at(x1, y1);
    let mut out = [0u8; 4];
    for k in 0..4 {
        let top = c00[k] * (1.0 - fx) + c10[k] * fx;
        let bot = c01[k] * (1.0 - fx) + c11[k] * fx;
        out[k] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
    }
    (out[0], out[1], out[2], out[3])
}

/// Synthesize a crisp classic yellow folder icon at `sz × sz` when no pack PNG is found.
pub fn synthesize_folder_base(sz: u32) -> IconPixmap {
    let s = sz.max(16);
    let mut rgba = vec![0u8; (s as usize) * (s as usize) * 4];
    let u = s as f32 / 32.0;
    for y in 0..s {
        for x in 0..s {
            let fx = x as f32 / u;
            let fy = y as f32 / u;
            let in_tab = (2.0..=13.5).contains(&fx) && (4.5..=8.5).contains(&fy);
            let in_back = (2.0..=30.0).contains(&fx) && (7.5..=28.0).contains(&fy);
            let in_front = (2.0..=30.0).contains(&fx) && (10.5..=28.0).contains(&fy);
            if !in_tab && !in_back {
                continue;
            }
            let idx = ((y * s + x) * 4) as usize;
            let (r, g, b) = if in_front {
                if fy < 11.4 {
                    (255, 224, 118)
                } else {
                    (246, 200, 74)
                }
            } else {
                (218, 165, 38)
            };
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    IconPixmap { w: s, h: s, rgba }
}

fn discover_icon_dir() -> Option<PathBuf> {
    if let Ok(p) = env::var("NFUA_EXPLORER_ICONS") {
        let pb = PathBuf::from(p);
        if pb.is_dir() {
            return Some(pb);
        }
    }
    let static_candidates = [
        PathBuf::from("/usr/lib/nfua/nfua-explorer/icons"),
        PathBuf::from("/usr/share/nfua/explorer/icons"),
        paths::xdg_base(XdgKind::Data).join("nfua/explorer/icons"),
    ];
    for c in static_candidates {
        if c.is_dir() {
            return Some(c);
        }
    }
    // Check sibling `nfua-explorer/icons` relative to current executable (portable across workspaces)
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().skip(1).take(6) {
            let cand = anc.join("nfua-explorer").join("icons");
            if cand.is_dir() {
                return Some(cand);
            }
        }
    }
    None
}

fn find_pack_icon(root: &Path, folder_set: &str, name: &str, target_px: u32) -> Option<PathBuf> {
    let (base, stem) = if name == "app" {
        (root.join("app"), "nfua-explorer")
    } else if FOLDER_ICON_NAMES.contains(&name) {
        (root.join("folders").join(folder_set), name)
    } else {
        (root.to_path_buf(), name)
    };
    if !base.is_dir() {
        return None;
    }

    // Exact size first, then smallest size >= target_px (downscale = crisp), then largest < target_px
    let exact = base.join(format!("{stem}_{target_px}.png"));
    if exact.is_file() {
        return Some(exact);
    }
    for &z in PNG_SIZES.iter().filter(|&&z| z > target_px) {
        let cand = base.join(format!("{stem}_{z}.png"));
        if cand.is_file() {
            return Some(cand);
        }
    }
    let svg = if name == "app" {
        base.join(format!("{stem}.svg"))
    } else {
        base.join("svg").join(format!("{stem}.svg"))
    };
    if svg.is_file() {
        return Some(svg);
    }
    for &z in PNG_SIZES.iter().rev().filter(|&&z| z < target_px) {
        let cand = base.join(format!("{stem}_{z}.png"));
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Overlay a crisp gold/amber padlock badge on the bottom-right of a drive icon (R10 BitLocker/LUKS).
fn overlay_padlock(pix: &mut IconPixmap) {
    let w = pix.w as i32;
    let h = pix.h as i32;
    if w < 16 || h < 16 {
        return;
    }
    let bw = (w * 42 / 100).max(8);
    let bh = (h * 34 / 100).max(7);
    let bx = w - bw - 1;
    let by = h - bh - 1;
    let shackle_h = (bh * 65 / 100).max(4);
    let shackle_w = (bw * 62 / 100).max(4);
    let sx = bx + (bw - shackle_w) / 2;
    let sy = (by - shackle_h + 1).max(0);
    let thick = (w / 16).max(2);

    let mut set_px = |x: i32, y: i32, r: u8, g: u8, b: u8| {
        if x >= 0 && x < w && y >= 0 && y < h {
            let idx = ((y * w + x) * 4) as usize;
            if idx + 3 < pix.rgba.len() {
                pix.rgba[idx] = r;
                pix.rgba[idx + 1] = g;
                pix.rgba[idx + 2] = b;
                pix.rgba[idx + 3] = 255;
            }
        }
    };

    // Shackle arch (dark outline + silver fill)
    for y in sy..by {
        for x in sx..(sx + shackle_w) {
            let border = y < sy + thick || x < sx + thick || x >= sx + shackle_w - thick;
            if border {
                set_px(x, y, 0xe0, 0xe6, 0xed);
            }
        }
    }
    // Padlock body (amber gold #eab308 with dark border #5c3d00)
    for y in by..(by + bh) {
        for x in bx..(bx + bw) {
            let edge = x == bx || x == bx + bw - 1 || y == by || y == by + bh - 1;
            if edge {
                set_px(x, y, 0x5c, 0x3d, 0x00);
            } else {
                set_px(x, y, 0xf5, 0xb8, 0x20);
            }
        }
    }
    // Keyhole dot
    let kx = bx + bw / 2;
    let ky = by + bh / 2;
    for dy in -1..=1 {
        for dx in -1..=1 {
            if dx == 0 || dy == 0 {
                set_px(kx + dx, ky + dy, 0x3a, 0x26, 0x00);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_solid_png(path: &Path, w: u32, h: u32, r: u8, g: u8, b: u8) {
        let f = fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(f, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let mut data = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            data.extend_from_slice(&[r, g, b, 255]);
        }
        writer.write_image_data(&data).unwrap();
    }

    #[test]
    fn test_seethrough_folder_preview_composites_peeking_pngs() {
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-fthumb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let photos = dir.join("Vacation");
        let empty = dir.join("EmptyFolder");
        fs::create_dir_all(&photos).unwrap();
        fs::create_dir_all(&empty).unwrap();

        write_solid_png(&photos.join("cover.png"), 64, 64, 24, 140, 240);
        write_solid_png(&photos.join("sunset.png"), 64, 64, 235, 75, 45);

        let found = scan_folder_media_paths(&photos, 3);
        assert_eq!(found.len(), 2);
        assert!(found[0].ends_with("cover.png"));
        assert!(scan_folder_media_paths(&empty, 3).is_empty());

        let mut icons = ExplorerIcons::new("classic");
        let comp = icons
            .load_folder_preview_sync(&photos, 1, 144)
            .expect("folder with PNGs must produce a see-through preview");
        assert_eq!(comp.w, 144);
        assert_eq!(comp.h, 144);

        // Center of front card must contain the blue cover thumbnail (high blue, low red)
        let cx = (comp.w as usize) / 2 - 4;
        let cy = (comp.h as usize) * 62 / 100;
        let idx = (cy * comp.w as usize + cx) * 4;
        assert!(
            comp.rgba[idx + 2] > 180 && comp.rgba[idx] < 80,
            "expected blue peeking cover thumbnail at ({cx},{cy}), got rgba=({},{},{},{})",
            comp.rgba[idx],
            comp.rgba[idx + 1],
            comp.rgba[idx + 2],
            comp.rgba[idx + 3]
        );

        // Empty folder returns None (uses plain folder icon)
        assert!(icons.load_folder_preview_sync(&empty, 1, 144).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_video_thumbnail_aspect_fill_crop_and_v2_cache_key() {
        // 1. Video uses aspect-fill center-crop; still images preserve aspect ratio (decrease)
        assert_eq!(
            ffmpeg_thumb_vf("mp4", 96),
            "scale=96:96:force_original_aspect_ratio=increase,crop=96:96:(iw-96)/2:(ih-96)/2"
        );
        assert_eq!(
            ffmpeg_thumb_vf("mkv", 192),
            "scale=192:192:force_original_aspect_ratio=increase,crop=192:192:(iw-192)/2:(ih-192)/2"
        );
        assert_eq!(
            ffmpeg_thumb_vf("jpg", 96),
            "scale=96:96:force_original_aspect_ratio=decrease"
        );
        assert_eq!(
            ffmpeg_thumb_vf("webp", 128),
            "scale=128:128:force_original_aspect_ratio=decrease"
        );

        // 2. Versioned cache key differs from legacy v1 unversioned key
        let sample_p = Path::new("/tmp/sample_clip.mp4");
        let legacy_h = fnv1a64(format!("{}|{}|{}|{}", sample_p.display(), 123, 456, 96).as_bytes());
        let v2_path = thumb_cache_file(sample_p, 123, 456, 96);
        assert_ne!(
            v2_path.file_name().and_then(|s| s.to_str()),
            Some(format!("{legacy_h:016x}.png").as_str()),
            "thumb_cache_file must use v2 version prefix to invalidate letterboxed thumbs"
        );

        // 3. End-to-end 16:9 synthetic video -> square 96x96 thumb with filmstrip sprockets and full top/bottom content
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-vthumb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let vid = dir.join("wide16x9.mp4");
        let gen = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x2288ee:s=320x180:d=1.5",
                "-c:v",
                "mpeg4",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&vid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if gen.map(|s| s.success()).unwrap_or(false) && vid.is_file() {
            let mut icons = ExplorerIcons::new("classic");
            let pix = icons
                .load_thumb_sync(&vid, 96)
                .expect("16:9 video must decode into a 96x96 thumbnail");
            assert_eq!(pix.w, 96);
            assert_eq!(pix.h, 96);

            let px_at = |x: u32, y: u32| -> (u8, u8, u8, u8) {
                let i = ((y * pix.w + x) * 4) as usize;
                (pix.rgba[i], pix.rgba[i + 1], pix.rgba[i + 2], pix.rgba[i + 3])
            };
            // Top and bottom interior rows (x=48, y=2 and y=93) must be opaque blue video content, NOT transparent/dark letterbox bars!
            let top = px_at(48, 2);
            let bot = px_at(48, 93);
            assert_eq!(top.3, 255, "top edge must be opaque, got {top:?}");
            assert_eq!(bot.3, 255, "bottom edge must be opaque, got {bot:?}");
            assert!(
                top.2 > 160 && top.0 < 90,
                "top row must contain cropped blue video frame, got {top:?}"
            );
            assert!(
                bot.2 > 160 && bot.0 < 90,
                "bottom row must contain cropped blue video frame, got {bot:?}"
            );
            // Left and right edges must have filmstrip sprocket overlay (alpha 230)
            assert_eq!(px_at(0, 10).3, 230, "left filmstrip edge expected");
            assert_eq!(px_at(95, 10).3, 230, "right filmstrip edge expected");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
