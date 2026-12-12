//! Lossless screenshots and atomic file creation.
//!
//! 8-bit swapchains are written as RGB8 PNG with the stored bytes copied verbatim (bit-exact,
//! sRGB values are never re-encoded); 10-bit swapchains as 16-bit PNG. Files appear atomically
//! and never replace an existing file:
//! - an unnamed `O_TMPFILE`, synced, then linked under its final name;
//! - where the file system has no `O_TMPFILE` (exFAT, vfat, some network file systems): a
//!   uniquely named `O_EXCL` temp file, synced, then published by a hard link, else by
//!   `RENAME_NOREPLACE`, else by renaming over a placeholder reserved with `O_EXCL`.
//!
//! Every step works on one pinned directory fd. Only "name taken" moves on to the next name;
//! any other error is returned as it is.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Pixel layout of a captured slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelLayout {
    Bgra8,
    Rgba8,
    /// `A2B10G10R10_UNORM_PACK32` (little-endian words).
    A2b10g10r10,
}

impl PixelLayout {
    /// From a `VkFormat` value.
    pub fn from_vk(format: i32) -> Option<PixelLayout> {
        match format {
            44 | 50 => Some(PixelLayout::Bgra8),           // B8G8R8A8_UNORM / _SRGB
            37 | 43 | 51 | 57 => Some(PixelLayout::Rgba8), // R8G8B8A8_UNORM / _SRGB, A8B8G8R8_UNORM/_SRGB_PACK32
            64 => Some(PixelLayout::A2b10g10r10),
            _ => None,
        }
    }
}

/// Encode tightly packed pixels as PNG (`Software`/`Game` text chunks).
pub fn encode_png(px: &[u8], w: u32, h: u32, layout: PixelLayout, game: &str) -> Result<Vec<u8>, String> {
    let n = w as usize * h as usize;
    if px.len() < n * 4 {
        return Err("short image".into());
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_compression(png::Compression::Fast);
        enc.add_text_chunk("Software".into(), "NFUA".into()).map_err(|e| e.to_string())?;
        if !game.is_empty() {
            // iTXt carries UTF-8 (tEXt is Latin-1 only: Cyrillic or CJK names would fail).
            enc.add_itxt_chunk("Game".into(), game.into()).map_err(|e| e.to_string())?;
        }
        let data: Vec<u8> = match layout {
            PixelLayout::Bgra8 | PixelLayout::Rgba8 => {
                enc.set_color(png::ColorType::Rgb);
                enc.set_depth(png::BitDepth::Eight);
                enc.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
                let swap = layout == PixelLayout::Bgra8;
                let mut v = Vec::with_capacity(n * 3);
                for p in px[..n * 4].as_chunks::<4>().0 {
                    if swap {
                        v.extend_from_slice(&[p[2], p[1], p[0]]);
                    } else {
                        v.extend_from_slice(&p[..3]);
                    }
                }
                v
            }
            PixelLayout::A2b10g10r10 => {
                enc.set_color(png::ColorType::Rgb);
                enc.set_depth(png::BitDepth::Sixteen);
                let mut v = Vec::with_capacity(n * 6);
                for p in px[..n * 4].as_chunks::<4>().0 {
                    let x = u32::from_le_bytes(*p);
                    for c in [x & 0x3ff, (x >> 10) & 0x3ff, (x >> 20) & 0x3ff] {
                        let s = ((c << 6) | (c >> 4)) as u16;
                        v.extend_from_slice(&s.to_be_bytes());
                    }
                }
                v
            }
        };
        let mut wr = enc.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(&data).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Local time `(YYYYMMDD, HHMMSS)` and `YYYY-MM-DD_HH-MM-SS`.
pub fn local_stamp() -> (String, String) {
    let mut t: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut t);
        libc::localtime_r(&t, &mut tm);
    }
    let (y, mo, d, h, mi, s) = (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec);
    (format!("{y:04}{mo:02}{d:02}_{h:02}{mi:02}{s:02}"), format!("{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}"))
}

/// Which publication steps may be used (the fallbacks are forced in tests).
#[derive(Clone, Copy, Debug)]
pub struct Publish {
    pub tmpfile: bool,
    pub hardlink: bool,
    pub noreplace: bool,
}

impl Publish {
    pub const AUTO: Publish = Publish { tmpfile: true, hardlink: true, noreplace: true };
}

/// Write `bytes` into `dir` under the first free name `make(n)` (n = 0, 1, ...), atomically:
/// a reader never sees a partial file, and an existing file is never replaced.
pub fn write_new_file(dir: &Path, make: impl Fn(u32) -> String, bytes: &[u8]) -> io::Result<PathBuf> {
    write_new_file_with(dir, make, |f| f.write_all(bytes))
}

/// Like [`write_new_file`], with the contents streamed by `fill` (nothing is held in memory).
pub fn write_new_file_with(dir: &Path, make: impl Fn(u32) -> String, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<PathBuf> {
    write_new_file_opts(dir, make, fill, Publish::AUTO)
}

fn cstr(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn last_err() -> io::Error {
    io::Error::last_os_error()
}

fn is(e: &io::Error, codes: &[i32]) -> bool {
    e.raw_os_error().is_some_and(|c| codes.contains(&c))
}

fn open_dir(dir: &Path) -> io::Result<OwnedFd> {
    let c = CString::new(dir.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_DIRECTORY | libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(last_err());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat(dirfd: RawFd, name: &str, flags: i32) -> io::Result<File> {
    let c = cstr(name)?;
    let fd = unsafe { libc::openat(dirfd, c.as_ptr(), flags | libc::O_CLOEXEC, 0o644 as libc::c_uint) };
    if fd < 0 {
        return Err(last_err());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn unlinkat(dirfd: RawFd, name: &str) {
    if let Ok(c) = cstr(name) {
        unsafe { libc::unlinkat(dirfd, c.as_ptr(), 0) };
    }
}

/// Valid file name for `make(n)`: a single path component (never `/`, `.` or `..`).
fn checked_name(n: String) -> io::Result<String> {
    if n.is_empty() || n == "." || n == ".." || n.contains('/') || n.contains('\0') {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(n)
}

pub fn write_new_file_opts(dir: &Path, make: impl Fn(u32) -> String, fill: impl FnOnce(&mut File) -> io::Result<()>, how: Publish) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let dirf = open_dir(dir)?;
    let dfd = dirf.as_raw_fd();
    if how.tmpfile {
        match openat(dfd, ".", libc::O_TMPFILE | libc::O_WRONLY) {
            Ok(mut f) => {
                fill(&mut f)?;
                f.sync_all()?;
                let proc_path = cstr(&format!("/proc/self/fd/{}", f.as_raw_fd()))?;
                for n in 0..1000 {
                    let name = checked_name(make(n))?;
                    let target = cstr(&name)?;
                    if unsafe { libc::linkat(libc::AT_FDCWD, proc_path.as_ptr(), dfd, target.as_ptr(), libc::AT_SYMLINK_FOLLOW) } == 0 {
                        let _ = dirf_sync(&dirf);
                        return Ok(dir.join(name));
                    }
                    let e = last_err();
                    if !is(&e, &[libc::EEXIST]) {
                        return Err(e);
                    }
                }
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            // No O_TMPFILE on this file system (or this kernel): a named temp file instead.
            Err(e) if is(&e, &[libc::EOPNOTSUPP, libc::EISDIR, libc::EINVAL, libc::ENOENT]) => {}
            Err(e) => return Err(e),
        }
    }
    let (tmp, mut f) = create_temp(dfd)?;
    let done = (|| {
        fill(&mut f)?;
        f.sync_all()?;
        drop(f);
        publish_named(dfd, &tmp, &make, how)
    })();
    match done {
        Ok(name) => {
            let _ = dirf_sync(&dirf);
            Ok(dir.join(name))
        }
        Err(e) => {
            unlinkat(dfd, &tmp);
            Err(e)
        }
    }
}

fn dirf_sync(d: &OwnedFd) -> io::Result<()> {
    if unsafe { libc::fsync(d.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(last_err())
    }
}

/// A hidden, uniquely named temp file created with `O_EXCL | O_NOFOLLOW` (never an existing
/// file, never through a planted symlink).
fn create_temp(dfd: RawFd) -> io::Result<(String, File)> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        let name = format!(".nfua-capture-{}-{}-{:x}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed), ts.tv_nsec);
        match openat(dfd, &name, libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW) {
            Ok(f) => return Ok((name, f)),
            Err(e) if is(&e, &[libc::EEXIST]) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// Give the finished temp file `tmp` the first free name. Returns the name.
fn publish_named(dfd: RawFd, tmp: &str, make: &impl Fn(u32) -> String, how: Publish) -> io::Result<String> {
    let ctmp = cstr(tmp)?;
    let (mut hardlink, mut noreplace) = (how.hardlink, how.noreplace);
    for n in 0..1000 {
        let name = checked_name(make(n))?;
        let target = cstr(&name)?;
        if hardlink {
            if unsafe { libc::linkat(dfd, ctmp.as_ptr(), dfd, target.as_ptr(), 0) } == 0 {
                unlinkat(dfd, tmp);
                return Ok(name);
            }
            let e = last_err();
            if is(&e, &[libc::EEXIST]) {
                continue;
            }
            // exFAT / vfat have no hard links.
            if !is(&e, &[libc::EPERM, libc::EOPNOTSUPP, libc::ENOSYS, libc::EMLINK]) {
                return Err(e);
            }
            hardlink = false;
        }
        if noreplace {
            let r = unsafe { libc::syscall(libc::SYS_renameat2, dfd, ctmp.as_ptr(), dfd, target.as_ptr(), libc::RENAME_NOREPLACE) };
            if r == 0 {
                return Ok(name);
            }
            let e = last_err();
            if is(&e, &[libc::EEXIST]) {
                continue;
            }
            if !is(&e, &[libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP]) {
                return Err(e);
            }
            noreplace = false;
        }
        // Last resort: reserve the name exclusively, then rename over our own placeholder.
        match openat(dfd, &name, libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW) {
            Ok(placeholder) => {
                drop(placeholder);
                if unsafe { libc::renameat(dfd, ctmp.as_ptr(), dfd, target.as_ptr()) } == 0 {
                    return Ok(name);
                }
                let e = last_err();
                unlinkat(dfd, &name);
                return Err(e);
            }
            Err(e) if is(&e, &[libc::EEXIST]) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// Create a new, empty file under the first free name `make(n)` (an existing file is never
/// opened). Only "name taken" moves on; any other error is returned.
pub fn create_new_in(dir: &Path, make: impl Fn(u32) -> String) -> io::Result<(PathBuf, File)> {
    std::fs::create_dir_all(dir)?;
    for n in 0..1000 {
        let p = dir.join(checked_name(make(n))?);
        match File::options().write(true).create_new(true).open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// `Snip_YYYYMMDD_HHMMSS_N.png`, the same naming as the desktop snipping tool.
pub fn snip_name(stamp: &str, n: u32) -> String {
    format!("Snip_{stamp}_{}.png", n + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-capture-shot-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn png_is_bit_exact_rgb() {
        // 2x1 BGRA: pure red, then an arbitrary colour.
        let px = [0u8, 0, 255, 255, 10, 20, 30, 255];
        let png = encode_png(&px, 2, 1, PixelLayout::Bgra8, "CS2").unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(png));
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(&buf[..info.buffer_size()], &[255, 0, 0, 30, 20, 10]);
        let texts: Vec<_> = r.info().utf8_text.iter().map(|t| (t.keyword.clone(), t.get_text().unwrap())).collect();
        assert!(texts.contains(&("Game".into(), "CS2".into())));
    }

    #[test]
    fn ten_bit_goes_to_sixteen_bit_png() {
        let x: u32 = 0x3ff | (0x200 << 10) | (3 << 30); // R max, G half, B 0, A 3
        let png = encode_png(&x.to_le_bytes(), 1, 1, PixelLayout::A2b10g10r10, "").unwrap();
        let mut r = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!(info.bit_depth, png::BitDepth::Sixteen);
        assert_eq!(&buf[..6], &[0xff, 0xff, 0x80, 0x20, 0, 0]);
    }

    #[test]
    fn atomic_write_never_overwrites() {
        let d = scratch("atomic");
        let a = write_new_file(&d, |n| snip_name("20261210_120000", n), b"one").unwrap();
        let b = write_new_file(&d, |n| snip_name("20261210_120000", n), b"two").unwrap();
        assert_eq!(a.file_name().unwrap(), "Snip_20261210_120000_1.png");
        assert_eq!(b.file_name().unwrap(), "Snip_20261210_120000_2.png");
        assert_eq!(std::fs::read(&a).unwrap(), b"one");
        assert_eq!(std::fs::read(&b).unwrap(), b"two");
        let leftovers: Vec<_> = std::fs::read_dir(&d).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with('.')).collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn cyrillic_and_cjk_game_names_are_stored_as_utf8() {
        for game in ["Сталкер 2", "原神", "Ведьмак 3 — Дикая Охота"] {
            let png = encode_png(&[1, 2, 3, 255], 1, 1, PixelLayout::Rgba8, game).expect(game);
            let r = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
            let t = r.info().utf8_text.iter().find(|t| t.keyword == "Game").expect("iTXt chunk");
            assert_eq!(t.get_text().unwrap(), game);
        }
    }

    fn files(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    #[test]
    fn fallbacks_without_tmpfile_or_hard_links_stay_atomic_and_unique() {
        let modes = [
            ("link", Publish { tmpfile: false, hardlink: true, noreplace: true }),
            ("noreplace", Publish { tmpfile: false, hardlink: false, noreplace: true }),
            ("reserve", Publish { tmpfile: false, hardlink: false, noreplace: false }),
        ];
        for (tag, how) in modes {
            let d = scratch(tag);
            let a = write_new_file_opts(&d, |n| snip_name("20261210_120000", n), |f| f.write_all(b"one"), how).unwrap();
            let b = write_new_file_opts(&d, |n| snip_name("20261210_120000", n), |f| f.write_all(b"two"), how).unwrap();
            assert_ne!(a, b, "{tag}");
            assert_eq!(std::fs::read(&a).unwrap(), b"one", "{tag}");
            assert_eq!(std::fs::read(&b).unwrap(), b"two", "{tag}: never overwrote the first");
            assert_eq!(files(&d), vec!["Snip_20261210_120000_1.png", "Snip_20261210_120000_2.png"], "{tag}: no temp files left");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn concurrent_fallback_writers_never_share_a_temp_file() {
        let d = scratch("concurrent");
        std::fs::create_dir_all(&d).unwrap();
        let how = Publish { tmpfile: false, hardlink: true, noreplace: true };
        let hs: Vec<_> = (0..8u8)
            .map(|i| {
                let d = d.clone();
                std::thread::spawn(move || write_new_file_opts(&d, |n| format!("clip_{n}.mp4"), |f| f.write_all(&vec![i; 4096]), how).unwrap())
            })
            .collect();
        let mut got: Vec<(PathBuf, Vec<u8>)> = hs.into_iter().map(|h| h.join().unwrap()).map(|p| (p.clone(), std::fs::read(&p).unwrap())).collect();
        got.sort();
        got.dedup_by(|a, b| a.0 == b.0);
        assert_eq!(got.len(), 8, "every writer got its own name");
        for (_, data) in &got {
            assert!(data.len() == 4096 && data.iter().all(|&b| b == data[0]), "each file is one writer's bytes");
        }
        assert!(files(&d).iter().all(|n| !n.starts_with('.')), "no temp left");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn real_errors_are_reported_not_retried() {
        let d = scratch("ro");
        std::fs::create_dir_all(&d).unwrap();
        // A fill error (e.g. disk full while streaming) comes back as it is, and the temp goes.
        let e = write_new_file_opts(&d, |n| format!("x{n}"), |_| Err(io::Error::other("disk full")), Publish { tmpfile: false, ..Publish::AUTO }).unwrap_err();
        assert_eq!(e.to_string(), "disk full");
        assert!(files(&d).is_empty(), "temp removed");
        // A read-only directory: permission denied, not "every name taken".
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o500)).unwrap();
        let e = write_new_file(&d, |n| format!("x{n}"), b"z").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        let e = create_new_in(&d, |n| format!("r{n}.mkv")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn formats_map() {
        assert_eq!(PixelLayout::from_vk(44), Some(PixelLayout::Bgra8));
        assert_eq!(PixelLayout::from_vk(50), Some(PixelLayout::Bgra8));
        assert_eq!(PixelLayout::from_vk(37), Some(PixelLayout::Rgba8));
        assert_eq!(PixelLayout::from_vk(64), Some(PixelLayout::A2b10g10r10));
        assert_eq!(PixelLayout::from_vk(97), None, "FP16 needs tone mapping");
    }
}
