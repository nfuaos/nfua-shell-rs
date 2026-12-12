//! Paint the NFUA OS 3×3 boot emblem straight into a Linux framebuffer device (`/dev/fbN`).
//!
//! Used from the initramfs (`init-top`, and udev on every new framebuffer while the GPU driver
//! takes over), where there is no display server, no DRM master and no Plymouth. The painter maps
//! the visible page, writes the emblem, pans the display so deferred-I/O drivers flush, unmaps and
//! exits. The pixels stay on screen: nothing is restored on exit, and the console is never
//! touched (fbcon's deferred takeover keeps waiting for console output that never comes).
//!
//! The mapping is shared with the kernel, the console and any other process that maps the
//! device, so no Rust reference to it is ever made: rows are rendered into owned memory
//! ([`nfua_bootlogo::Rows`]) and copied with bounds-checked volatile writes ([`Mapping::write`]).

use nfua_bootlogo::{Channel, Logo, PaintError, PixelFormat};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;

/// `FBIOGET_VSCREENINFO`
pub const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
/// `FBIOGET_FSCREENINFO`
pub const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;
/// `FBIOPAN_DISPLAY`
pub const FBIOPAN_DISPLAY: libc::c_ulong = 0x4606;
/// `FB_TYPE_PACKED_PIXELS`
pub const FB_TYPE_PACKED_PIXELS: u32 = 0;
/// `FB_VISUAL_TRUECOLOR`
pub const FB_VISUAL_TRUECOLOR: u32 = 2;

/// `struct fb_bitfield`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FbBitfield {
    pub offset: u32,
    pub length: u32,
    pub msb_right: u32,
}

/// `struct fb_var_screeninfo` (`<linux/fb.h>`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FbVarScreeninfo {
    pub xres: u32,
    pub yres: u32,
    pub xres_virtual: u32,
    pub yres_virtual: u32,
    pub xoffset: u32,
    pub yoffset: u32,
    pub bits_per_pixel: u32,
    pub grayscale: u32,
    pub red: FbBitfield,
    pub green: FbBitfield,
    pub blue: FbBitfield,
    pub transp: FbBitfield,
    pub nonstd: u32,
    pub activate: u32,
    pub height: u32,
    pub width: u32,
    pub accel_flags: u32,
    pub pixclock: u32,
    pub left_margin: u32,
    pub right_margin: u32,
    pub upper_margin: u32,
    pub lower_margin: u32,
    pub hsync_len: u32,
    pub vsync_len: u32,
    pub sync: u32,
    pub vmode: u32,
    pub rotate: u32,
    pub colorspace: u32,
    pub reserved: [u32; 4],
}

/// `struct fb_fix_screeninfo` (`<linux/fb.h>`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FbFixScreeninfo {
    pub id: [u8; 16],
    pub smem_start: libc::c_ulong,
    pub smem_len: u32,
    pub type_: u32,
    pub type_aux: u32,
    pub visual: u32,
    pub xpanstep: u16,
    pub ypanstep: u16,
    pub ywrapstep: u16,
    pub line_length: u32,
    pub mmio_start: libc::c_ulong,
    pub mmio_len: u32,
    pub accel: u32,
    pub capabilities: u16,
    pub reserved: [u16; 2],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<FbVarScreeninfo>() == 160);
    assert!(std::mem::size_of::<FbFixScreeninfo>() == 80);
};

/// Where and how to paint inside the mapped framebuffer memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FbLayout {
    /// Visible width / height.
    pub width: u32,
    pub height: u32,
    /// Bytes per row (`line_length`).
    pub stride: usize,
    /// Byte offset of the visible page's pixel (0, 0) (`yoffset`/`xoffset` panning).
    pub offset: usize,
    /// Bytes to map.
    pub map_len: usize,
    pub format: PixelFormat,
}

/// Errors with a short human message.
#[derive(Debug)]
pub enum SplashError {
    Io(&'static str, io::Error),
    Unsupported(String),
    Paint(PaintError),
}

impl std::fmt::Display for SplashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SplashError::Io(what, e) => write!(f, "{what}: {e}"),
            SplashError::Unsupported(s) => write!(f, "unsupported framebuffer: {s}"),
            SplashError::Paint(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SplashError {}

fn channel(b: FbBitfield) -> Result<Channel, SplashError> {
    if b.length > 8 || b.offset > 31 || b.msb_right != 0 {
        return Err(SplashError::Unsupported(format!("channel offset {} length {}", b.offset, b.length)));
    }
    Ok(Channel { offset: b.offset as u8, length: b.length as u8 })
}

fn unsupported<T>(s: impl Into<String>) -> Result<T, SplashError> {
    Err(SplashError::Unsupported(s.into()))
}

/// Check the device description and work out the painting layout. Every size is checked: the
/// visible page must lie inside the virtual page (panning included), no row may cross into the
/// next scanline, and the whole page must lie inside the device memory the driver reports
/// (`smem_len`; a driver that reports none is refused rather than guessed).
pub fn layout(var: &FbVarScreeninfo, fix: &FbFixScreeninfo) -> Result<FbLayout, SplashError> {
    if fix.type_ != FB_TYPE_PACKED_PIXELS {
        return unsupported(format!("type {} (packed pixels needed)", fix.type_));
    }
    if fix.visual != FB_VISUAL_TRUECOLOR {
        return unsupported(format!("visual {} (truecolor needed)", fix.visual));
    }
    if var.grayscale != 0 || var.nonstd != 0 {
        return unsupported("grayscale or non-standard pixels");
    }
    if var.bits_per_pixel > 32 {
        return unsupported(format!("{} bits per pixel", var.bits_per_pixel));
    }
    let format = PixelFormat {
        bits_per_pixel: var.bits_per_pixel as u8,
        red: channel(var.red)?,
        green: channel(var.green)?,
        blue: channel(var.blue)?,
        transp: channel(var.transp)?,
    };
    let Some(bpp) = format.bytes_per_pixel().filter(|_| format.is_valid()) else {
        return unsupported(format!("{} bits per pixel layout", var.bits_per_pixel));
    };
    if var.xres == 0 || var.yres == 0 {
        return unsupported("no visible area");
    }
    if fix.smem_len == 0 {
        return unsupported("the driver reports no framebuffer memory size");
    }
    let stride = fix.line_length as usize;
    let geometry = || format!(
        "{}x{} at +{}+{} in {}x{}, line length {}, memory {}",
        var.xres, var.yres, var.xoffset, var.yoffset, var.xres_virtual, var.yres_virtual, fix.line_length, fix.smem_len
    );
    // the visible window inside the virtual page
    let x_end = var.xoffset.checked_add(var.xres);
    let y_end = var.yoffset.checked_add(var.yres);
    if x_end.is_none_or(|e| e > var.xres_virtual) || y_end.is_none_or(|e| e > var.yres_virtual) {
        return unsupported(format!("visible page outside the virtual page: {}", geometry()));
    }
    // one visible row, panning included, inside one scanline
    let row_bytes = (var.xres as usize).checked_mul(bpp);
    let x_off = (var.xoffset as usize).checked_mul(bpp);
    let row_end = x_end.and_then(|e| (e as usize).checked_mul(bpp));
    let (Some(row_bytes), Some(x_off), Some(row_end)) = (row_bytes, x_off, row_end) else {
        return unsupported(format!("size overflow: {}", geometry()));
    };
    if row_end > stride {
        return unsupported(format!("a row crosses into the next scanline: {}", geometry()));
    }
    let offset = (var.yoffset as usize).checked_mul(stride).and_then(|o| o.checked_add(x_off));
    let end = offset.and_then(|o| nfua_bootlogo::span_bytes(stride, var.yres, row_bytes).and_then(|s| o.checked_add(s)));
    let map_len = fix.smem_len as usize;
    match (offset, end) {
        (Some(offset), Some(end)) if end <= map_len && map_len <= isize::MAX as usize => {
            Ok(FbLayout { width: var.xres, height: var.yres, stride, offset, map_len, format })
        }
        (_, Some(end)) => unsupported(format!("visible page ends at byte {end}, framebuffer has {map_len}")),
        _ => unsupported(format!("size overflow: {}", geometry())),
    }
}

/// Painting options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Fill the visible area with the background first.
    pub clear: bool,
    /// Integer zoom; `None` = automatic from the visible size.
    pub scale: Option<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Options { clear: true, scale: None }
    }
}

/// The emblem the painter puts on this layout.
pub fn logo_for(l: &FbLayout, opts: &Options) -> Logo {
    match opts.scale {
        Some(s) => Logo::with_scale(l.width, l.height, s),
        None => Logo::for_screen(l.width, l.height),
    }
}

/// A shared, writable mapping of a file or device; unmapped on drop (the pixels stay). It
/// hands out no slices: other parties can access the same memory at any time, which a Rust
/// reference would not allow. Writes go through [`Mapping::write`].
pub struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

impl Mapping {
    /// `mmap(len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)`.
    pub fn map(file: &File, len: usize) -> io::Result<Mapping> {
        if len == 0 || len > isize::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "mapping length out of range"));
        }
        // SAFETY: a fresh shared mapping of `len` bytes of an open fd; checked for MAP_FAILED.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(ptr) = NonNull::new(p.cast::<u8>()) else {
            return Err(io::Error::other("mmap returned a null address"));
        };
        Ok(Mapping { ptr, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copy `src` to byte `offset` of the mapping with volatile stores (aligned 8-byte words in
    /// the middle, single bytes at the edges), after checking the range lies inside it.
    pub fn write(&mut self, offset: usize, src: &[u8]) -> Result<(), SplashError> {
        let end = offset.checked_add(src.len()).filter(|e| *e <= self.len);
        if end.is_none() {
            return Err(SplashError::Paint(PaintError::BufferTooSmall { needed: offset.saturating_add(src.len()), have: self.len }));
        }
        // SAFETY: `offset + src.len() <= len` (checked above) and the mapping is `len` bytes of
        // readable and writable memory for the lifetime of `self`, so `dst..dst + src.len()` is
        // inside it; `len <= isize::MAX` (checked in `map`) keeps `add` in bounds.
        unsafe { write_volatile_bytes(self.ptr.as_ptr().add(offset), src) };
        Ok(())
    }
}

/// Volatile copy into memory that other parties may access (device or shared memory).
///
/// # Safety
/// `dst..dst + src.len()` must be valid for writes, and must not overlap `src`.
unsafe fn write_volatile_bytes(dst: *mut u8, src: &[u8]) {
    let mut i = 0;
    // leading bytes up to an 8-byte boundary
    while i < src.len() && !(dst as usize + i).is_multiple_of(8) {
        // SAFETY: i < src.len(), inside the range the caller guarantees.
        unsafe { std::ptr::write_volatile(dst.add(i), src[i]) };
        i += 1;
    }
    // aligned 8-byte words
    while i + 8 <= src.len() {
        let mut w = [0u8; 8];
        w.copy_from_slice(&src[i..i + 8]);
        // SAFETY: `dst + i` is 8-byte aligned (loop above) and `i + 8 <= src.len()`.
        unsafe { std::ptr::write_volatile(dst.add(i).cast::<u64>(), u64::from_ne_bytes(w)) };
        i += 8;
    }
    while i < src.len() {
        // SAFETY: i < src.len().
        unsafe { std::ptr::write_volatile(dst.add(i), src[i]) };
        i += 1;
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly the region `map` created.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

/// Paint into a mapping laid out as `l`: each visible row is rendered in owned memory and its
/// changed byte ranges are copied into the mapping.
pub fn paint_mapping(map: &mut Mapping, l: &FbLayout, opts: &Options) -> Result<Logo, SplashError> {
    if map.len() < l.map_len {
        return Err(SplashError::Paint(PaintError::BufferTooSmall { needed: l.map_len, have: map.len() }));
    }
    let logo = logo_for(l, opts);
    let rows = nfua_bootlogo::Rows::new(l.width, l.height, &l.format, &logo, opts.clear).map_err(SplashError::Paint)?;
    for y in 0..l.height {
        // y < height: inside the page `layout` checked against the mapping
        let row_off = (y as usize).checked_mul(l.stride).and_then(|o| o.checked_add(l.offset)).ok_or(SplashError::Paint(PaintError::TooLarge))?;
        let (src, spans) = rows.row(y);
        for (a, b) in spans {
            map.write(row_off + a, &src[a..b])?;
        }
    }
    Ok(logo)
}

/// Map `file` with the given device description and paint (the part shared by the real device
/// path and the tests, which use a plain file as fake framebuffer memory).
pub fn paint_file(file: &File, var: &FbVarScreeninfo, fix: &FbFixScreeninfo, opts: &Options) -> Result<(FbLayout, Logo), SplashError> {
    let l = layout(var, fix)?;
    let mut map = Mapping::map(file, l.map_len).map_err(|e| SplashError::Io("mmap", e))?;
    let logo = paint_mapping(&mut map, &l, opts)?;
    Ok((l, logo))
}

/// `/dev/fb0` from `fb0` (udev `%k`) or an absolute device path.
pub fn device_path(arg: &str) -> Option<PathBuf> {
    if let Some(n) = arg.strip_prefix("fb") {
        if !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()) {
            return Some(PathBuf::from(format!("/dev/{arg}")));
        }
        return None;
    }
    let p = Path::new(arg);
    (p.is_absolute() && !arg.contains("/../") && !arg.ends_with("/..")).then(|| p.to_path_buf())
}

/// Paint a real framebuffer device and pan it so deferred-I/O drivers flush at once.
pub fn paint_device(path: &Path, opts: &Options) -> Result<(FbLayout, Logo), SplashError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| SplashError::Io("open", e))?;
    let fd = file.as_raw_fd();
    let mut var = FbVarScreeninfo::default();
    let mut fix = FbFixScreeninfo::default();
    // SAFETY: both ioctls fill a struct of exactly the kernel's layout (size asserted above).
    if unsafe { libc::ioctl(fd, FBIOGET_VSCREENINFO as _, &mut var as *mut FbVarScreeninfo) } < 0 {
        return Err(SplashError::Io("FBIOGET_VSCREENINFO", io::Error::last_os_error()));
    }
    // SAFETY: see above.
    if unsafe { libc::ioctl(fd, FBIOGET_FSCREENINFO as _, &mut fix as *mut FbFixScreeninfo) } < 0 {
        return Err(SplashError::Io("FBIOGET_FSCREENINFO", io::Error::last_os_error()));
    }
    let out = paint_file(&file, &var, &fix, opts)?;
    // Same offsets as now: no visible move, but drivers with deferred I/O (DRM fbdev emulation)
    // push the damaged pages to the scanout immediately. Failure is harmless (no panning support).
    // SAFETY: FBIOPAN_DISPLAY reads a `fb_var_screeninfo`.
    let _ = unsafe { libc::ioctl(fd, FBIOPAN_DISPLAY as _, &mut var as *mut FbVarScreeninfo) };
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_bootlogo::{Rgb, BACKGROUND, BLUE, YELLOW};
    use std::collections::HashSet;
    use std::io::Read;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn bf(offset: u32, length: u32) -> FbBitfield {
        FbBitfield { offset, length, msb_right: 0 }
    }

    fn var(w: u32, h: u32, bpp: u32, r: (u32, u32), g: (u32, u32), b: (u32, u32), t: (u32, u32)) -> FbVarScreeninfo {
        FbVarScreeninfo {
            xres: w,
            yres: h,
            xres_virtual: w,
            yres_virtual: h * 2,
            bits_per_pixel: bpp,
            red: bf(r.0, r.1),
            green: bf(g.0, g.1),
            blue: bf(b.0, b.1),
            transp: bf(t.0, t.1),
            ..Default::default()
        }
    }

    fn fix(line_length: u32, smem_len: u32) -> FbFixScreeninfo {
        FbFixScreeninfo {
            type_: FB_TYPE_PACKED_PIXELS,
            visual: FB_VISUAL_TRUECOLOR,
            line_length,
            smem_len,
            ..Default::default()
        }
    }

    struct TempFb {
        path: PathBuf,
    }

    impl TempFb {
        fn new(len: usize, fillb: u8) -> (TempFb, File) {
            static N: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "nfua-splash-test-{}-{}.fb",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&path, vec![fillb; len]).unwrap();
            let f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            (TempFb { path }, f)
        }
        fn bytes(&self) -> Vec<u8> {
            let mut v = Vec::new();
            File::open(&self.path).unwrap().read_to_end(&mut v).unwrap();
            v
        }
    }

    impl Drop for TempFb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn decode(px: &[u8], v: &FbVarScreeninfo) -> Rgb {
        let mut word = 0u32;
        for (i, b) in px.iter().enumerate() {
            word |= u32::from(*b) << (8 * i);
        }
        let get = |c: FbBitfield| {
            let raw = (word >> c.offset) & ((1u32 << c.length) - 1);
            (raw << (8 - c.length)) as u8
        };
        Rgb(get(v.red), get(v.green), get(v.blue))
    }

    /// Paints a fake mmap'd framebuffer (a temp file) and checks every visible pixel.
    fn check_format(v: FbVarScreeninfo, pad: u32) {
        let bpp = v.bits_per_pixel / 8;
        let stride = v.xres * bpp + pad;
        let smem = stride * v.yres_virtual;
        let (fb, file) = TempFb::new(smem as usize, 0x5a);
        let (l, logo) = paint_file(&file, &v, &fix(stride, smem), &Options::default()).unwrap();
        drop(file);
        let mem = fb.bytes();
        let mut seen = HashSet::new();
        for y in 0..v.yres as usize {
            let row = l.offset + y * stride as usize;
            for x in 0..v.xres as usize {
                let p = &mem[row + x * bpp as usize..row + (x + 1) * bpp as usize];
                let want = logo.color_at(x as i64, y as i64, BACKGROUND);
                let got = decode(p, &v);
                if v.bits_per_pixel == 16 {
                    // 5/6-bit channels: compare after the same truncation
                    let t = |c: u8, n: u32| (c >> (8 - n)) << (8 - n);
                    assert_eq!(got, Rgb(t(want.0, v.red.length), t(want.1, v.green.length), t(want.2, v.blue.length)));
                } else {
                    assert_eq!(got, want, "({x},{y}) bpp {}", v.bits_per_pixel);
                }
                seen.insert(want);
            }
            // pitch padding untouched
            assert!(mem[row + (v.xres * bpp) as usize..row + stride as usize].iter().all(|&b| b == 0x5a));
        }
        assert_eq!(seen, HashSet::from([BACKGROUND, BLUE, YELLOW]));
        // the off-screen page (yoffset = 0 here, page 2 below) stays untouched
        let page2 = &mem[(stride * v.yres) as usize..];
        assert!(page2.iter().all(|&b| b == 0x5a));
    }

    #[test]
    fn xrgb8888_efifb_simpledrm() {
        check_format(var(640, 360, 32, (16, 8), (8, 8), (0, 8), (24, 0)), 0);
    }

    #[test]
    fn bgrx8888_with_pitch_padding() {
        check_format(var(320, 200, 32, (8, 8), (16, 8), (24, 8), (0, 0)), 64);
    }

    #[test]
    fn rgbx8888() {
        check_format(var(320, 240, 32, (24, 8), (16, 8), (8, 8), (0, 0)), 0);
    }

    #[test]
    fn rgb888_24bit_fallback() {
        check_format(var(333, 222, 24, (16, 8), (8, 8), (0, 8), (0, 0)), 3);
    }

    #[test]
    fn rgb565_16bit_fallback() {
        check_format(var(320, 240, 16, (11, 5), (5, 6), (0, 5), (0, 0)), 0);
    }

    #[test]
    fn panned_page_is_painted_at_its_offset() {
        let v = FbVarScreeninfo { yoffset: 100, ..var(200, 100, 32, (16, 8), (8, 8), (0, 8), (24, 0)) };
        let stride = 200 * 4;
        let smem = stride * 200;
        let (fb, file) = TempFb::new(smem as usize, 0x77);
        let (l, logo) = paint_file(&file, &v, &fix(stride, smem), &Options::default()).unwrap();
        drop(file);
        assert_eq!(l.offset, 100 * stride as usize);
        let mem = fb.bytes();
        assert!(mem[..l.offset].iter().all(|&b| b == 0x77), "page 0 untouched");
        let (cx, cy, _, col) = logo.cells()[4];
        let i = l.offset + cy as usize * stride as usize + cx as usize * 4;
        assert_eq!(decode(&mem[i..i + 4], &v), col);
    }

    #[test]
    fn no_clear_leaves_background_pixels() {
        let v = var(400, 300, 32, (16, 8), (8, 8), (0, 8), (24, 0));
        let stride = 1600;
        let (fb, file) = TempFb::new((stride * 600) as usize, 0x33);
        let opts = Options { clear: false, scale: Some(2) };
        let (_, logo) = paint_file(&file, &v, &fix(stride, stride * 600), &opts).unwrap();
        drop(file);
        assert_eq!(logo.scale, 2);
        let mem = fb.bytes();
        for y in 0..300usize {
            for x in 0..400usize {
                let i = y * stride as usize + x * 4;
                match logo.color_at(x as i64, y as i64, BACKGROUND) {
                    BACKGROUND => assert_eq!(&mem[i..i + 4], [0x33; 4]),
                    c => assert_eq!(decode(&mem[i..i + 4], &v), c),
                }
            }
        }
    }

    #[test]
    fn layout_refuses_what_it_cannot_paint() {
        let v = var(640, 480, 32, (16, 8), (8, 8), (0, 8), (24, 0));
        assert!(layout(&v, &FbFixScreeninfo { visual: 3, ..fix(2560, 2560 * 480) }).is_err(), "pseudocolor");
        assert!(layout(&v, &FbFixScreeninfo { type_: 1, ..fix(2560, 2560 * 480) }).is_err(), "planes");
        assert!(layout(&v, &fix(2000, 2560 * 480)).is_err(), "short line length");
        assert!(layout(&v, &fix(2560, 2560 * 100)).is_err(), "short memory");
        assert!(layout(&FbVarScreeninfo { bits_per_pixel: 8, ..v }, &fix(2560, 2560 * 480)).is_err(), "8 bpp channels overflow");
        let off = FbVarScreeninfo { yoffset: 481, ..v };
        assert!(layout(&off, &fix(2560, 2560 * 960)).is_err(), "panned past the virtual page");
        assert!(layout(&FbVarScreeninfo { yoffset: 480, ..v }, &fix(2560, 2560 * 480)).is_err(), "second page outside the memory");
        // a driver that reports no memory size is refused, never guessed
        assert!(layout(&v, &fix(2560, 0)).unwrap_err().to_string().contains("no framebuffer memory size"));
        assert!(layout(&FbVarScreeninfo { xres: 0, ..v }, &fix(2560, 2560 * 960)).is_err());
    }

    #[test]
    fn panning_is_checked_against_the_virtual_page_and_the_scanline() {
        let v = var(640, 480, 32, (16, 8), (8, 8), (0, 8), (24, 0));
        let f = fix(2560, 2560 * 960);
        // second page of a double-buffered framebuffer: fine
        let l = layout(&FbVarScreeninfo { yoffset: 480, ..v }, &f).unwrap();
        assert_eq!(l.offset, 480 * 2560);
        // a horizontal pan that would run each row into the next scanline (fits the memory)
        let wide = FbVarScreeninfo { xoffset: 8, xres_virtual: 648, ..v };
        let e = layout(&wide, &f).unwrap_err().to_string();
        assert!(e.contains("crosses into the next scanline"), "{e}");
        // the same pan with a wider line is fine
        assert_eq!(layout(&wide, &fix(2592, 2592 * 960)).unwrap().offset, 32);
        // panning beyond the virtual width / height
        assert!(layout(&FbVarScreeninfo { xoffset: 1, ..v }, &f).is_err(), "xres_virtual == xres: no room to pan");
        assert!(layout(&FbVarScreeninfo { yoffset: 481, ..v }, &f).is_err());
        // values that would wrap 32-bit (and, multiplied, 64-bit) arithmetic
        for bad in [
            FbVarScreeninfo { yoffset: u32::MAX, ..v },
            FbVarScreeninfo { xoffset: u32::MAX, xres_virtual: u32::MAX, ..v },
            FbVarScreeninfo { xres: u32::MAX, xres_virtual: u32::MAX, ..v },
            FbVarScreeninfo { yres: u32::MAX, yres_virtual: u32::MAX, ..v },
        ] {
            assert!(layout(&bad, &fix(u32::MAX, u32::MAX)).is_err(), "{bad:?}");
        }
        assert!(layout(&v, &fix(u32::MAX, u32::MAX)).is_err(), "4 GiB rows do not fit in 4 GiB");
        assert!(layout(&v, &fix(2560, u32::MAX)).is_ok(), "more memory than needed is fine");
    }

    #[test]
    fn mapping_writes_are_bounds_checked_volatile_copies() {
        let (fb, file) = TempFb::new(4096 + 3, 0);
        let mut m = Mapping::map(&file, 4096 + 3).unwrap();
        assert_eq!(m.len(), 4099);
        // unaligned start and length: byte edges + 8-byte words in the middle
        let src: Vec<u8> = (0..100u8).collect();
        m.write(5, &src).unwrap();
        m.write(4099 - 3, &[7, 8, 9]).unwrap();
        assert!(m.write(4097, &[1, 2, 3]).is_err(), "past the end");
        assert!(m.write(usize::MAX, &[1]).is_err(), "offset overflow");
        m.write(4099, &[]).unwrap();
        drop(m);
        drop(file);
        let mem = fb.bytes();
        assert_eq!(&mem[5..105], &src[..]);
        assert!(mem[..5].iter().all(|&b| b == 0) && mem[105..4096].iter().all(|&b| b == 0));
        assert_eq!(&mem[4096..], [7, 8, 9]);
        assert!(Mapping::map(&File::open(&fb.path).unwrap(), 0).is_err());
    }

    #[test]
    fn device_names() {
        assert_eq!(device_path("fb0"), Some(PathBuf::from("/dev/fb0")));
        assert_eq!(device_path("fb12"), Some(PathBuf::from("/dev/fb12")));
        assert_eq!(device_path("/dev/fb1"), Some(PathBuf::from("/dev/fb1")));
        assert_eq!(device_path("fb"), None);
        assert_eq!(device_path("fbx"), None);
        assert_eq!(device_path("../fb0"), None);
        assert_eq!(device_path("/dev/../etc/x"), None);
    }

    #[test]
    fn missing_device_is_a_clean_error() {
        let e = paint_device(Path::new("/nonexistent/fb9"), &Options::default()).unwrap_err();
        assert!(e.to_string().starts_with("open:"));
    }
}
