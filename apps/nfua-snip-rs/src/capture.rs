//! Fast MIT-SHM root capture, RandR monitor resolution, atomic PNG saving,
//! freedesktop recent-file recording, OCR (`tesseract`), and external app handoff
//! (`nfua-paint`, `org.freedesktop.FileManager1.ShowItems`).

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface;
use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::shm;
use x11rb::protocol::xproto::{ConnectionExt, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

/// RandR physical monitor rectangle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorRect {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Capture `(x, y, w, h)` from the X11 root window as packed BGRA32 bytes.
/// Uses zero-copy MIT-SHM (`shm::get_image`) when available and immediately detaches
/// the temporary SHM segment so no kernel segments leak.
pub fn grab_root_rect_bgra(
    conn: &RustConnection,
    root: Window,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    shm_ok: bool,
) -> Result<Vec<u8>, String> {
    let w = w.max(1);
    let h = h.max(1);
    let len = (w as usize) * (h as usize) * 4;

    if shm_ok {
        if let Some(buf) = try_shm_get_image(conn, root, x, y, w, h, len) {
            return Ok(buf);
        }
    }

    let rep = conn
        .get_image(ImageFormat::Z_PIXMAP, root, x, y, w, h, !0)
        .map_err(|e| format!("get_image: {e}"))?
        .reply()
        .map_err(|e| format!("get_image reply: {e}"))?;
    if rep.data.len() < len {
        return Err(format!("short get_image: {} < {len}", rep.data.len()));
    }
    Ok(rep.data)
}

fn try_shm_get_image(
    conn: &RustConnection,
    root: Window,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    len: usize,
) -> Option<Vec<u8>> {
    let seg = conn.generate_id().ok()?;
    let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600) };
    if shmid < 0 {
        return None;
    }
    let ptr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
    unsafe {
        libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
    }
    if ptr == usize::MAX as *mut libc::c_void || ptr.is_null() {
        return None;
    }
    if shm::attach(conn, seg, shmid as u32, false).is_err() {
        unsafe {
            libc::shmdt(ptr);
        }
        return None;
    }
    let res = shm::get_image(
        conn,
        root,
        x,
        y,
        w,
        h,
        !0,
        ImageFormat::Z_PIXMAP.into(),
        seg,
        0,
    )
    .ok()
    .and_then(|c| c.reply().ok());

    let out = res.map(|_| {
        let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
        slice.to_vec()
    });
    let _ = shm::detach(conn, seg);
    let _ = conn.flush();
    unsafe {
        libc::shmdt(ptr);
    }
    out
}

/// Zero-copy 4K root capture buffer backed directly by SysV SHM (reclaimed instantly
/// via `shmdt` on `Drop`, eliminating a 33 MB heap allocation + 8,192 page faults per snip)
/// with transparent `Vec<u8>` fallback when MIT-SHM is unavailable.
pub enum RawFrame {
    Shm { ptr: *mut u8, len: usize },
    Vec(Vec<u8>),
}

impl std::ops::Deref for RawFrame {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Shm { ptr, len } => unsafe { std::slice::from_raw_parts(*ptr, *len) },
            Self::Vec(v) => v,
        }
    }
}

impl Drop for RawFrame {
    fn drop(&mut self) {
        if let Self::Shm { ptr, .. } = self {
            if !ptr.is_null() {
                unsafe {
                    libc::shmdt((*ptr).cast());
                }
                *ptr = std::ptr::null_mut();
            }
        }
    }
}

impl RawFrame {
    pub fn into_vec(mut self) -> Vec<u8> {
        match &mut self {
            Self::Vec(v) => std::mem::take(v),
            Self::Shm { ptr, len } => unsafe { std::slice::from_raw_parts(*ptr, *len) }.to_vec(),
        }
    }
}

/// Capture `(0, 0, w, h)` from root with ZERO intermediate 33 MB heap copy:
/// returns `RawFrame::Shm` directly from `shm::get_image` (with transparent
/// `RawFrame::Vec` fallback when MIT-SHM is unavailable). Dropping the returned
/// `RawFrame` immediately reclaims the SysV SHM mapping via `shmdt`.
pub fn capture_root_shm(
    conn: &RustConnection,
    root: Window,
    w: u16,
    h: u16,
    shm_ok: bool,
) -> Result<RawFrame, String> {
    let w = w.max(1);
    let h = h.max(1);
    let len = (w as usize) * (h as usize) * 4;

    if shm_ok {
        if let Some(raw) = try_shm_get_root_frame(conn, root, w, h, len) {
            return Ok(raw);
        }
    }

    let raw = grab_root_rect_bgra(conn, root, 0, 0, w, h, false)?;
    Ok(RawFrame::Vec(raw))
}

/// Capture `(0, 0, w, h)` from root with ZERO intermediate 33 MB heap copy:
/// returns `RawFrame::Shm` directly from `shm::get_image` while populating `surf_dst`
/// with SWAR `146/256` dimming (or un-dimmed copy for ColorPicker).
pub fn grab_root_and_prepare_overlay(
    conn: &RustConnection,
    root: Window,
    w: u16,
    h: u16,
    shm_ok: bool,
    surf_dst: &mut [u8],
    dim_surface: bool,
) -> Result<RawFrame, String> {
    let w = w.max(1);
    let h = h.max(1);
    let len = (w as usize) * (h as usize) * 4;
    if surf_dst.len() < len {
        return Err("overlay surface too small".into());
    }

    let raw = capture_root_shm(conn, root, w, h, shm_ok)?;
    if dim_surface {
        dim_slice_swar(&raw[..len], &mut surf_dst[..len]);
    } else {
        surf_dst[..len].copy_from_slice(&raw[..len]);
    }
    Ok(raw)
}

#[inline]
pub fn dim_slice_swar(src: &[u8], dst: &mut [u8]) {
    let n = src.len().min(dst.len()) / 4;
    // SAFETY: `src` and `dst` have at least `n * 4` bytes; unaligned read/write handles any alignment.
    let s_ptr = src.as_ptr() as *const u32;
    let d_ptr = dst.as_mut_ptr() as *mut u32;
    for i in 0..n {
        let p = unsafe { s_ptr.add(i).read_unaligned() }.to_le();
        let rb = ((p & 0x00ff_00ff) * 146) >> 8;
        let g = (((p >> 8) & 0x00ff) * 146) >> 8;
        let out = (rb & 0x00ff_00ff) | ((g & 0x00ff) << 8) | 0xff00_0000;
        unsafe { d_ptr.add(i).write_unaligned(out.to_le()) };
    }
}

fn try_shm_get_root_frame(
    conn: &RustConnection,
    root: Window,
    w: u16,
    h: u16,
    len: usize,
) -> Option<RawFrame> {
    let seg = conn.generate_id().ok()?;
    let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600) };
    if shmid < 0 {
        return None;
    }
    let ptr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
    unsafe {
        libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
    }
    if ptr == usize::MAX as *mut libc::c_void || ptr.is_null() {
        return None;
    }
    if shm::attach(conn, seg, shmid as u32, false).is_err() {
        unsafe {
            libc::shmdt(ptr);
        }
        return None;
    }
    let res = shm::get_image(
        conn,
        root,
        0,
        0,
        w,
        h,
        !0,
        ImageFormat::Z_PIXMAP.into(),
        seg,
        0,
    )
    .ok()
    .and_then(|c| c.reply().ok());

    let _ = shm::detach(conn, seg);
    if res.is_none() {
        let _ = conn.flush();
        unsafe {
            libc::shmdt(ptr);
        }
        return None;
    }

    Some(RawFrame::Shm {
        ptr: ptr.cast::<u8>(),
        len,
    })
}

/// Crop `(rx, ry, rw, rh)` from a full BGRA buffer into a tightly-packed BGRA image.
pub fn crop_bgra(
    bgra: &[u8],
    stride_w: u32,
    stride_h: u32,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
) -> (Vec<u8>, u32, u32) {
    let x0 = rx.min(stride_w.saturating_sub(1));
    let y0 = ry.min(stride_h.saturating_sub(1));
    let cw = rw.min(stride_w.saturating_sub(x0)).max(1);
    let ch = rh.min(stride_h.saturating_sub(y0)).max(1);
    let mut out = vec![0u8; (cw as usize) * (ch as usize) * 4];
    let src_stride = (stride_w as usize) * 4;
    let dst_stride = (cw as usize) * 4;
    for row in 0..ch as usize {
        let s = (y0 as usize + row) * src_stride + (x0 as usize) * 4;
        let d = row * dst_stride;
        if s + dst_stride <= bgra.len() {
            out[d..d + dst_stride].copy_from_slice(&bgra[s..s + dst_stride]);
        }
    }
    // Ensure opaque alpha byte
    for px in out.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    (out, cw, ch)
}

/// Encode a sub-rectangle of a BGRA32 image to PNG bytes.
/// `png_quality <= 85` uses fast zlib compression (matching Qt quality 80 = zlib level 1).
pub fn encode_bgra_png(
    bgra: &[u8],
    stride_w: u32,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
    png_quality: i64,
) -> Result<Vec<u8>, String> {
    let rw = rw.max(1);
    let rh = rh.max(1);
    let mut out = Vec::with_capacity(((rw * rh) as usize).min(2 * 1024 * 1024));
    {
        let mut enc = png::Encoder::new(&mut out, rw, rh);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(if png_quality <= 85 {
            png::Compression::Fast
        } else if png_quality >= 95 {
            png::Compression::Best
        } else {
            png::Compression::Default
        });
        let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
        let mut row_rgb = vec![0u8; (rw as usize) * 3];
        let mut stream = writer
            .stream_writer()
            .map_err(|e| format!("png stream: {e}"))?;
        for y in 0..rh {
            let src_off = (((ry + y) * stride_w + rx) as usize) * 4;
            let src_end = src_off + (rw as usize) * 4;
            if src_end > bgra.len() {
                return Err("source image out of bounds".into());
            }
            let src_row = &bgra[src_off..src_end];
            for (d, s) in row_rgb.as_chunks_mut::<3>().0.iter_mut().zip(src_row.as_chunks::<4>().0.iter()) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
            }
            stream
                .write_all(&row_rgb)
                .map_err(|e| format!("png row: {e}"))?;
        }
        stream.finish().map_err(|e| format!("png finish: {e}"))?;
    }
    Ok(out)
}

fn create_private_temp(dir: &Path, prefix: &str) -> Result<(PathBuf, File), String> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{prefix}.{pid}.{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot write {}: {e}", tmp.display())),
        }
    }
    Err(format!("cannot create unique temp file in {}", dir.display()))
}

fn replace_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    let Ok(src_c) = std::ffi::CString::new(src.as_os_str().as_bytes()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in path"));
    };
    let Ok(dst_c) = std::ffi::CString::new(dst.as_os_str().as_bytes()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in path"));
    };
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            src_c.as_ptr(),
            libc::AT_FDCWD,
            dst_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOSYS) {
        fs::hard_link(src, dst)?;
        let _ = fs::remove_file(src);
        return Ok(());
    }
    Err(err)
}

/// Write `data` atomically to `path` (private `0600` `create_new` + `O_NOFOLLOW` temp + rename).
pub fn write_atomic_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    if path.is_dir() {
        return Err(format!("{} is a folder", path.display()));
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)
                .map_err(|e| format!("cannot create {}: {e}", p.display()))?;
            p
        }
        _ => Path::new("."),
    };
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\0'))
        .unwrap_or("snip.png");
    let (tmp, mut f) = create_private_temp(parent, fname)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    if let Err(e) = f.write_all(data).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", path.display()));
    }
    drop(f);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot write {}: {e}", path.display())
    })
}

/// Write a new snip file `<prefix>_YYYYMMDD_HHMMSS_N.png` into `dir`, where `N` counts up
/// monotonically through the day (matching Python `write_new_file` 1:1) using exclusive
/// creation so concurrent snips never collide or leave truncated files.
/// Make a `file_prefix` setting safe as a single file-name part: path separators, NUL,
/// control characters and a leading dot (hidden file / `..` traversal) are replaced so a
/// snip can never be written outside `save_dir`. Empty -> `Snip`.
pub fn sanitize_file_prefix(prefix: &str) -> String {
    let mut out: String = prefix
        .chars()
        .map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c })
        .collect();
    while out.starts_with('.') {
        out.replace_range(..1, "_");
    }
    if out.trim().is_empty() {
        "Snip".into()
    } else {
        out
    }
}

pub fn write_new_snip_file(dir: &Path, prefix: &str, png: &[u8]) -> Result<PathBuf, String> {
    let prefix = sanitize_file_prefix(prefix);
    let prefix = prefix.as_str();
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    let day = format!(
        "{:04}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    );
    let stamp = format!(
        "{}_{:02}{:02}{:02}",
        day, tm.tm_hour, tm.tm_min, tm.tm_sec
    );

    let day_prefix = format!("{prefix}_{day}_");
    let mut n: u32 = 1;
    if let Ok(entries) = fs::read_dir(dir) {
        for ent in entries.flatten() {
            if let Some(name) = ent.file_name().to_str() {
                if let Some(rest) = name.strip_prefix(&day_prefix) {
                    if let Some(body) = rest.strip_suffix(".png") {
                        // Expect HHMMSS_N
                        if body.len() >= 8 && body.as_bytes()[6] == b'_' {
                            if let Ok(num) = body[7..].parse::<u32>() {
                                if num < u32::MAX - 1024 {
                                    n = n.max(num + 1);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let (tmp, mut f) = create_private_temp(dir, prefix)?;
    if let Err(e) = f.write_all(png).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", tmp.display()));
    }
    drop(f);

    for _ in 0..10_000 {
        let path = dir.join(format!("{prefix}_{stamp}_{n}.png"));
        match replace_noreplace(&tmp, &path) {
            Ok(()) => {
                record_recent(&path);
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let Some(next) = n.checked_add(1) else {
                    break;
                };
                n = next;
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(format!("create {}: {e}", path.display()));
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(format!("cannot allocate unique filename in {}", dir.display()))
}

/// Record a saved PNG in `$XDG_DATA_HOME/recently-used.xbel` (best-effort, isolated to
/// `XDG_DATA_HOME` in tests so the real user desktop history is never touched).
pub fn record_recent(path: &Path) {
    if !path.is_file() {
        return;
    }
    let Ok(abs) = fs::canonicalize(path) else {
        return;
    };
    let xbel = paths::xdg_base(XdgKind::Data).join("recently-used.xbel");
    let Some(parent) = xbel.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let uri = format!("file://{}", percent_encode_path(&abs.to_string_lossy()));
    let now_iso = iso8601_utc_now();
    let bookmark = format!(
        "  <bookmark href=\"{uri}\" added=\"{now_iso}\" modified=\"{now_iso}\" visited=\"{now_iso}\">\n\
         \x20   <info>\n\
         \x20     <metadata owner=\"http://freedesktop.org\">\n\
         \x20       <mime:mime-type type=\"image/png\"/>\n\
         \x20       <bookmark:applications>\n\
         \x20         <bookmark:application name=\"nfua-snip\" exec=\"&apos;nfua-snip %u&apos;\" modified=\"{now_iso}\" count=\"1\"/>\n\
         \x20       </bookmark:applications>\n\
         \x20     </metadata>\n\
         \x20   </info>\n\
         \x20 </bookmark>\n"
    );

    let existing = fs::read_to_string(&xbel).unwrap_or_default();
    let updated = if let Some(idx) = existing.rfind("</xbel>") {
        let mut s = String::with_capacity(existing.len() + bookmark.len());
        s.push_str(&existing[..idx]);
        s.push_str(&bookmark);
        s.push_str(&existing[idx..]);
        s
    } else {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <xbel version=\"1.0\"\n\
             \x20     xmlns:bookmark=\"http://www.freedesktop.org/standards/desktop-bookmarks\"\n\
             \x20     xmlns:mime=\"http://www.freedesktop.org/standards/shared-mime-info\">\n\
             {bookmark}</xbel>\n"
        )
    };
    let _ = write_atomic_bytes(&xbel, updated.as_bytes());
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn iso8601_utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::gmtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Query active RandR monitors in physical root-window pixels.
pub fn query_monitors(conn: &RustConnection, root: Window, scr_w: u32, scr_h: u32) -> Vec<MonitorRect> {
    let mut out = Vec::new();
    if let Ok(ck) = randr::get_monitors(conn, root, true) {
        if let Ok(rep) = ck.reply() {
            for m in rep.monitors {
                let name = conn
                    .get_atom_name(m.name)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                    .unwrap_or_else(|| "screen".into());
                out.push(MonitorRect {
                    name,
                    x: m.x as i32,
                    y: m.y as i32,
                    w: m.width as u32,
                    h: m.height as u32,
                });
            }
        }
    }
    if out.is_empty() {
        out.push(MonitorRect {
            name: "screen".into(),
            x: 0,
            y: 0,
            w: scr_w,
            h: scr_h,
        });
    }
    out
}

/// Default filename prefix for instant full-screen screenshots (`--quick-save`).
pub const QUICK_SAVE_PREFIX: &str = "Screenshot";

/// Resolve the target (or pointer-active) monitor and return its PNG-encoded pixels.
#[allow(clippy::too_many_arguments)]
pub fn capture_full_monitor_png(
    conn: &RustConnection,
    root: Window,
    scr_w: u32,
    scr_h: u32,
    shm_ok: bool,
    at_arg: Option<&str>,
    mon_arg: Option<&str>,
    png_quality: i64,
) -> Result<Vec<u8>, String> {
    let mons = query_monitors(conn, root, scr_w, scr_h);
    let chosen = if let Some(name) = mon_arg {
        mons.iter()
            .find(|m| m.name == name)
            .cloned()
            .ok_or_else(|| {
                let names: Vec<&str> = mons.iter().map(|m| m.name.as_str()).collect();
                format!("no monitor named '{}' (there are: {})", name, names.join(", "))
            })?
    } else {
        let (px, py) = if let Some(at) = at_arg {
            let (xs, ys) = at.split_once(',').ok_or("--at wants X,Y (real pixels)")?;
            (
                xs.trim().parse::<i32>().map_err(|_| "bad X in --at")?,
                ys.trim().parse::<i32>().map_err(|_| "bad Y in --at")?,
            )
        } else {
            conn.query_pointer(root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| (r.root_x as i32, r.root_y as i32))
                .unwrap_or((mons[0].x, mons[0].y))
        };
        // Nearest monitor (0 distance if inside)
        mons.iter()
            .min_by_key(|m| {
                let dx = (m.x - px).max(0).max(px - (m.x + m.w as i32 - 1)) as i64;
                let dy = (m.y - py).max(0).max(py - (m.y + m.h as i32 - 1)) as i64;
                dx * dx + dy * dy
            })
            .cloned()
            .unwrap_or_else(|| mons[0].clone())
    };

    let bgra = grab_root_rect_bgra(
        conn,
        root,
        chosen.x as i16,
        chosen.y as i16,
        chosen.w as u16,
        chosen.h as u16,
        shm_ok,
    )?;
    let png_bytes = encode_bgra_png(&bgra, chosen.w, 0, 0, chosen.w, chosen.h, png_quality)?;
    drop(bgra);
    shm_surface::trim_heap();
    Ok(png_bytes)
}

/// Resolve the target monitor for `--full` and save an atomic PNG.
#[allow(clippy::too_many_arguments)]
pub fn do_full_shot(
    conn: &RustConnection,
    root: Window,
    scr_w: u32,
    scr_h: u32,
    shm_ok: bool,
    at_arg: Option<&str>,
    mon_arg: Option<&str>,
    out_path: &Path,
    png_quality: i64,
) -> Result<PathBuf, String> {
    let png_bytes =
        capture_full_monitor_png(conn, root, scr_w, scr_h, shm_ok, at_arg, mon_arg, png_quality)?;
    write_atomic_bytes(out_path, &png_bytes)?;
    record_recent(out_path);
    fs::canonicalize(out_path).or_else(|_| Ok(out_path.to_path_buf()))
}

/// Capture the active monitor and atomically save `Screenshot_YYYYMMDD_HHMMSS_N.png` into
/// `save_dir` (creating the folder if missing). Returns `(saved_path, png_bytes)`.
pub fn do_quick_save(
    conn: &RustConnection,
    root: Window,
    scr_w: u32,
    scr_h: u32,
    shm_ok: bool,
    save_dir: &Path,
    png_quality: i64,
) -> Result<(PathBuf, Vec<u8>), String> {
    let png_bytes = capture_full_monitor_png(conn, root, scr_w, scr_h, shm_ok, None, None, png_quality)?;
    let saved = write_new_snip_file(save_dir, QUICK_SAVE_PREFIX, &png_bytes)?;
    let path = fs::canonicalize(&saved).unwrap_or(saved);
    Ok((path, png_bytes))
}

/// Strip agent/harness variables before spawning desktop helper applications (`nfua-paint`, file manager).
pub fn clean_launch_env() -> Vec<(String, String)> {
    env::vars().filter(|(k, _)| !is_agent_env_key(k)).collect()
}

/// Variables that must never leak from an agent/harness session or a launcher into the
/// daemon or the apps it starts (same built-in hashed prefixes as `paths::in_automation`).
pub fn is_agent_env_key(k: &str) -> bool {
    nfua_common_rs::agent_gate::is_agent_env_key(k.as_bytes())
        || k == "SNIP_READY_FILE"
        || k == "SNIP_LAUNCHER"
}

/// Find a command on `$PATH`.
pub fn which(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            if let Ok(meta) = fs::metadata(&cand) {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 != 0 {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Open a saved snip file in Paint (`nfua-paint` or `paint`) detached from our daemon cgroup.
pub fn open_in_paint_app(path: &Path) {
    let exe = which("nfua-paint").or_else(|| which("paint"));
    let Some(cmd) = exe else {
        return;
    };
    let clean = clean_launch_env();
    let runtime = paths::runtime_dir();
    if let Some(srun) = which("systemd-run") {
        if runtime.join("systemd/private").exists() {
            let mut c = Command::new(&srun);
            c.env_clear()
                .envs(clean.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .args(["--user", "--collect"]);
            for key in [
                "DISPLAY",
                "XAUTHORITY",
                "QT_SCREEN_SCALE_FACTORS",
                "QT_SCALE_FACTOR",
                "QT_QPA_PLATFORM",
            ] {
                if let Some((_, val)) = clean.iter().find(|(k, _)| k == key) {
                    c.arg(format!("--setenv={key}={val}"));
                }
            }
            c.arg("--")
                .arg(&cmd)
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Ok(st) = c.status() {
                if st.success() {
                    return;
                }
            }
        }
    }
    let _ = Command::new("setsid")
        .arg("-f")
        .arg(&cmd)
        .arg(path)
        .env_clear()
        .envs(clean.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Reveal `path` in the desktop file manager (`org.freedesktop.FileManager1.ShowItems` or `xdg-open`).
pub fn show_in_folder(path: Option<&Path>, fallback_dir: &Path) {
    let clean = clean_launch_env();
    if let Some(p) = path {
        if p.exists() {
            if let Some(gdbus) = which("gdbus") {
                if let Ok(abs) = fs::canonicalize(p) {
                    let uri = format!("file://{}", percent_encode_path(&abs.to_string_lossy()));
                    let _ = Command::new("setsid")
                        .arg("-f")
                        .arg(&gdbus)
                        .args([
                            "call",
                            "--session",
                            "--dest",
                            "org.freedesktop.FileManager1",
                            "--object-path",
                            "/org/freedesktop/FileManager1",
                            "--method",
                            "org.freedesktop.FileManager1.ShowItems",
                            &format!("['{uri}']"),
                            "",
                        ])
                        .env_clear()
                        .envs(clean.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    return;
                }
            }
        }
    }
    let folder = path
        .and_then(|p| p.parent())
        .unwrap_or(fallback_dir);
    let _ = Command::new("setsid")
        .arg("-f")
        .arg("xdg-open")
        .arg(folder)
        .env_clear()
        .envs(clean.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Outcome of running OCR on a captured BGRA image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrOutcome {
    Text(String),
    NoText,
    MissingTesseract,
    TimedOut,
    Failed(String),
}

/// Resolve tesseract language argument (`"auto"` -> `"eng+ukr"` as installed).
pub fn resolve_ocr_langs(setting_val: &str) -> Option<String> {
    if setting_val != "auto" {
        let trimmed = setting_val.trim();
        if trimmed.is_empty()
            || trimmed.len() > 64
            || trimmed.starts_with('-')
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '.' | '-'))
        {
            return None;
        }
        return which("tesseract").map(|_| trimmed.to_string());
    }
    let tess = which("tesseract")?;
    let out = Command::new(tess)
        .arg("--list-langs")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let have: Vec<&str> = stdout.split_whitespace().collect();
    let langs: Vec<&str> = ["eng", "ukr"]
        .into_iter()
        .filter(|l| have.contains(l))
        .collect();
    if langs.is_empty() {
        None
    } else {
        Some(langs.join("+"))
    }
}

/// Prepare grayscale (auto-inverted if dark, 2x upscaled if `h < 600`) PNG bytes for `tesseract`.
pub fn encode_ocr_png(bgra: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let w = w.max(1);
    let h = h.max(1);
    let count = (w as usize) * (h as usize);
    let mut gray = vec![0u8; count];
    let mut sum: u64 = 0;
    for (i, px) in bgra.as_chunks::<4>().0.iter().take(count).enumerate() {
        let g = ((px[2] as u32 * 299 + px[1] as u32 * 587 + px[0] as u32 * 114) / 1000) as u8;
        gray[i] = g;
        sum += g as u64;
    }
    if count > 0 && (sum / count as u64) < 128 {
        for g in &mut gray {
            *g = 255 - *g;
        }
    }
    let (out_w, out_h, final_gray) = if h < 600 {
        let nw = w * 2;
        let nh = h * 2;
        let mut up = vec![0u8; (nw as usize) * (nh as usize)];
        for y in 0..nh as usize {
            let sy = y / 2;
            for x in 0..nw as usize {
                up[y * nw as usize + x] = gray[sy * w as usize + (x / 2)];
            }
        }
        (nw, nh, up)
    } else {
        (w, h, gray)
    };
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, out_w, out_h);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header().map_err(|e| format!("ocr png: {e}"))?;
        writer
            .write_image_data(&final_gray)
            .map_err(|e| format!("ocr png write: {e}"))?;
    }
    Ok(out)
}

/// Run `tesseract` synchronously with bounded timeout (used on a worker thread or fast one-shot).
pub fn run_ocr(bgra: &[u8], w: u32, h: u32, langs_setting: &str) -> OcrOutcome {
    let Some(langs) = resolve_ocr_langs(langs_setting) else {
        return OcrOutcome::MissingTesseract;
    };
    let Ok(png_bytes) = encode_ocr_png(bgra, w, h) else {
        return OcrOutcome::Failed("encode failed".into());
    };
    let timeout_ms: u64 = env::var("SNIP_OCR_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15_000)
        .max(20);

    let mut child = match Command::new("tesseract")
        .args(["stdin", "stdout", "-l", &langs, "--psm", "6"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return OcrOutcome::Failed(e.to_string()),
    };

    const MAX_OCR_STDOUT_BYTES: u64 = 8 * 1024 * 1024;
    // Drain stdout and feed stdin on dedicated threads so neither a large output nor a
    // stalled child ignoring stdin can hang past `timeout_ms`.
    let mut reader = child.stdout.take().map(|out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.take(MAX_OCR_STDOUT_BYTES).read_to_end(&mut buf);
            buf
        })
    });
    let mut writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&png_bytes);
        })
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                if let Some(h) = writer.take() {
                    let _ = h.join();
                }
                let raw = reader.take().and_then(|h| h.join().ok()).unwrap_or_default();
                let stdout = String::from_utf8_lossy(&raw);
                let mut lines: Vec<&str> = stdout.lines().map(|l| l.trim_end()).collect();
                while lines.last().is_some_and(|l| l.is_empty()) {
                    lines.pop();
                }
                let cleaned = lines.join("\n").trim_matches('\n').to_string();
                if cleaned.trim().is_empty() {
                    return OcrOutcome::NoText;
                }
                return OcrOutcome::Text(cleaned);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = writer.take() {
                        let _ = h.join();
                    }
                    if let Some(h) = reader.take() {
                        let _ = h.join(); // pipe closed by the kill: returns at once
                    }
                    return OcrOutcome::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = writer.take() {
                    let _ = h.join();
                }
                if let Some(h) = reader.take() {
                    let _ = h.join();
                }
                return OcrOutcome::Failed(e.to_string());
            }
        }
    }
}
