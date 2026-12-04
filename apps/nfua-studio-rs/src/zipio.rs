//! Zero-dependency safe ZIP reader & writer (Store + Deflate via `dlopen("libz.so.1")`)
//! with strict zip-slip, symlink, file-count, and uncompressed-size protection.

use std::ffi::CString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

pub const ZIP_MAX_BYTES: u64 = 200 * 1024 * 1024;
pub const ZIP_MAX_FILES: usize = 20_000;

const Z_OK: libc::c_int = 0;
const Z_STREAM_END: libc::c_int = 1;
const Z_FINISH: libc::c_int = 4;
const Z_DEFLATED: libc::c_int = 8;
const Z_DEFAULT_STRATEGY: libc::c_int = 0;

#[repr(C)]
struct ZStream {
    next_in: *const u8,
    avail_in: libc::c_uint,
    total_in: libc::c_ulong,
    next_out: *mut u8,
    avail_out: libc::c_uint,
    total_out: libc::c_ulong,
    msg: *const libc::c_char,
    state: *mut libc::c_void,
    zalloc: *mut libc::c_void,
    zfree: *mut libc::c_void,
    opaque: *mut libc::c_void,
    data_type: libc::c_int,
    adler: libc::c_ulong,
    reserved: libc::c_ulong,
}

type FnCrc32 = unsafe extern "C" fn(libc::c_ulong, *const u8, libc::c_uint) -> libc::c_ulong;
type FnInflateInit2 = unsafe extern "C" fn(
    *mut ZStream,
    libc::c_int,
    *const libc::c_char,
    libc::c_int,
) -> libc::c_int;
type FnInflate = unsafe extern "C" fn(*mut ZStream, libc::c_int) -> libc::c_int;
type FnInflateEnd = unsafe extern "C" fn(*mut ZStream) -> libc::c_int;
type FnDeflateInit2 = unsafe extern "C" fn(
    *mut ZStream,
    libc::c_int,
    libc::c_int,
    libc::c_int,
    libc::c_int,
    libc::c_int,
    *const libc::c_char,
    libc::c_int,
) -> libc::c_int;
type FnDeflate = unsafe extern "C" fn(*mut ZStream, libc::c_int) -> libc::c_int;
type FnDeflateEnd = unsafe extern "C" fn(*mut ZStream) -> libc::c_int;
type FnZlibVersion = unsafe extern "C" fn() -> *const libc::c_char;

struct ZlibApi {
    crc32: FnCrc32,
    inflate_init2: FnInflateInit2,
    inflate: FnInflate,
    inflate_end: FnInflateEnd,
    deflate_init2: FnDeflateInit2,
    deflate: FnDeflate,
    deflate_end: FnDeflateEnd,
    version: FnZlibVersion,
}

static ZLIB: OnceLock<Option<ZlibApi>> = OnceLock::new();

fn zlib() -> Option<&'static ZlibApi> {
    ZLIB.get_or_init(|| unsafe {
        let name = CString::new("libz.so.1").ok()?;
        let handle = libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if handle.is_null() {
            return None;
        }
        macro_rules! sym {
            ($s:literal, $t:ty) => {{
                let c = CString::new($s).ok()?;
                let p = libc::dlsym(handle, c.as_ptr());
                if p.is_null() {
                    return None;
                }
                std::mem::transmute::<*mut libc::c_void, $t>(p)
            }};
        }
        Some(ZlibApi {
            crc32: sym!("crc32", FnCrc32),
            inflate_init2: sym!("inflateInit2_", FnInflateInit2),
            inflate: sym!("inflate", FnInflate),
            inflate_end: sym!("inflateEnd", FnInflateEnd),
            deflate_init2: sym!("deflateInit2_", FnDeflateInit2),
            deflate: sym!("deflate", FnDeflate),
            deflate_end: sym!("deflateEnd", FnDeflateEnd),
            version: sym!("zlibVersion", FnZlibVersion),
        })
    })
    .as_ref()
}

fn crc32_bytes(data: &[u8]) -> u32 {
    if let Some(api) = zlib() {
        let mut crc = unsafe { (api.crc32)(0, std::ptr::null(), 0) };
        for chunk in data.chunks(1 << 20) {
            crc = unsafe { (api.crc32)(crc, chunk.as_ptr(), chunk.len() as libc::c_uint) };
        }
        return crc as u32;
    }
    // Pure-Rust IEEE 802.3 CRC32 fallback
    let mut crc: u32 = 0xffff_ffff;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn raw_inflate(input: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    let api = zlib().ok_or_else(|| "libz.so.1 not available for zip inflate".to_string())?;
    let mut st: ZStream = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        (api.inflate_init2)(
            &mut st,
            -15, // raw deflate
            (api.version)(),
            std::mem::size_of::<ZStream>() as libc::c_int,
        )
    };
    if rc != Z_OK {
        return Err(format!("inflateInit2 failed ({rc})"));
    }
    let mut out = Vec::with_capacity(expected_len.min(16 * 1024 * 1024));
    let mut buf = vec![0u8; 32768];
    st.next_in = input.as_ptr();
    st.avail_in = input.len() as libc::c_uint;
    loop {
        st.next_out = buf.as_mut_ptr();
        st.avail_out = buf.len() as libc::c_uint;
        let ret = unsafe { (api.inflate)(&mut st, 0) };
        let produced = buf.len() - st.avail_out as usize;
        if out.len() + produced > ZIP_MAX_BYTES as usize {
            unsafe { (api.inflate_end)(&mut st) };
            return Err("the zip unpacks to more than 200 MB".to_string());
        }
        out.extend_from_slice(&buf[..produced]);
        if ret == Z_STREAM_END {
            break;
        }
        if ret != Z_OK {
            unsafe { (api.inflate_end)(&mut st) };
            return Err(format!("corrupt deflate stream ({ret})"));
        }
        if produced == 0 && st.avail_in == 0 {
            unsafe { (api.inflate_end)(&mut st) };
            return Err("truncated deflate stream".to_string());
        }
    }
    unsafe { (api.inflate_end)(&mut st) };
    Ok(out)
}

fn raw_deflate(input: &[u8]) -> Option<Vec<u8>> {
    let api = zlib()?;
    let mut st: ZStream = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        (api.deflate_init2)(
            &mut st,
            6,
            Z_DEFLATED,
            -15, // raw deflate
            8,
            Z_DEFAULT_STRATEGY,
            (api.version)(),
            std::mem::size_of::<ZStream>() as libc::c_int,
        )
    };
    if rc != Z_OK {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() / 2 + 64);
    let mut buf = vec![0u8; 32768];
    st.next_in = input.as_ptr();
    st.avail_in = input.len() as libc::c_uint;
    loop {
        st.next_out = buf.as_mut_ptr();
        st.avail_out = buf.len() as libc::c_uint;
        let ret = unsafe { (api.deflate)(&mut st, Z_FINISH) };
        let produced = buf.len() - st.avail_out as usize;
        out.extend_from_slice(&buf[..produced]);
        if ret == Z_STREAM_END {
            break;
        }
        if ret != Z_OK {
            unsafe { (api.deflate_end)(&mut st) };
            return None;
        }
    }
    unsafe { (api.deflate_end)(&mut st) };
    Some(out)
}

fn read_u16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Returns `true` if `path` looks like a ZIP archive (PK\x03\x04 or PK\x05\x06 magic).
pub fn is_zip_file(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    use std::io::Read;
    let mut hdr = [0u8; 4];
    if f.read_exact(&mut hdr).is_err() {
        return false;
    }
    hdr == [0x50, 0x4b, 0x03, 0x04] || hdr == [0x50, 0x4b, 0x05, 0x06]
}

fn is_unsafe_zip_name(name: &str) -> bool {
    if name.starts_with('/') || name.starts_with('\\') {
        return true;
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    for seg in name.split(['/', '\\']) {
        if seg == ".." {
            return true;
        }
    }
    for comp in Path::new(name).components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return true;
        }
    }
    false
}

/// Safely unpack a ZIP archive into `into`, rejecting zip-slip, symlinks, >20000 files, >200MB.
/// If the archive wraps a single top-level directory containing `list_name`, steps into it.
pub fn safe_unzip(path: &Path, into: &Path, list_name: &str) -> Result<PathBuf, String> {
    // Refuse oversized archives before reading them into memory (a zip can never be larger
    // than its stored entries plus headers, so the unpack cap bounds the file too).
    let size = fs::metadata(path)
        .map_err(|e| format!("not a zip that can be read ({e})"))?
        .len();
    if size > ZIP_MAX_BYTES {
        return Err("the zip is larger than 200 MB".to_string());
    }
    let data = fs::read(path).map_err(|e| format!("not a zip that can be read ({e})"))?;
    if data.len() < 22 {
        return Err("not a zip that can be read (file too small)".to_string());
    }
    // Locate EOCD signature 0x06054b50 from the end (max comment 65535)
    let search_start = data.len().saturating_sub(65535 + 22);
    let mut eocd_pos = None;
    for pos in (search_start..=data.len() - 22).rev() {
        if read_u32(&data, pos) == Some(0x0605_4b50) {
            let comment_len = read_u16(&data, pos + 20).unwrap_or(0) as usize;
            if pos + 22 + comment_len == data.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| "not a zip that can be read (missing EOCD)".to_string())?;
    let total_entries = read_u16(&data, eocd + 10).unwrap_or(0) as usize;
    let cd_size = read_u32(&data, eocd + 12).unwrap_or(0) as usize;
    let cd_offset = read_u32(&data, eocd + 16).unwrap_or(0) as usize;
    if total_entries > ZIP_MAX_FILES {
        return Err(format!("the zip holds more than {ZIP_MAX_FILES} files"));
    }
    if cd_offset + cd_size > data.len() {
        return Err("not a zip that can be read (invalid central directory)".to_string());
    }

    // First pass: validate every entry before extracting anything
    struct Entry {
        name: String,
        method: u16,
        crc: u32,
        comp_size: usize,
        uncomp_size: usize,
        local_offset: usize,
        is_dir: bool,
    }
    let mut entries = Vec::with_capacity(total_entries);
    let mut total_uncomp: u64 = 0;
    let mut cursor = cd_offset;
    for _ in 0..total_entries {
        if read_u32(&data, cursor) != Some(0x0201_4b50) {
            return Err("not a zip that can be read (bad central directory header)".to_string());
        }
        let method = read_u16(&data, cursor + 10).ok_or("truncated zip")?;
        let crc = read_u32(&data, cursor + 16).ok_or("truncated zip")?;
        let comp_size = read_u32(&data, cursor + 20).ok_or("truncated zip")? as usize;
        let uncomp_size = read_u32(&data, cursor + 24).ok_or("truncated zip")? as usize;
        let name_len = read_u16(&data, cursor + 28).ok_or("truncated zip")? as usize;
        let extra_len = read_u16(&data, cursor + 30).ok_or("truncated zip")? as usize;
        let comment_len = read_u16(&data, cursor + 32).ok_or("truncated zip")? as usize;
        let ext_attr = read_u32(&data, cursor + 38).ok_or("truncated zip")?;
        let local_offset = read_u32(&data, cursor + 42).ok_or("truncated zip")? as usize;
        let name_bytes = data
            .get(cursor + 46..cursor + 46 + name_len)
            .ok_or("truncated zip name")?;
        let name = String::from_utf8_lossy(name_bytes).to_string();
        if is_unsafe_zip_name(&name) {
            return Err(format!("the zip has an unsafe name: {name}"));
        }
        if ((ext_attr >> 16) & 0o170000) == 0o120000 {
            return Err(format!("the zip holds a link: {name}"));
        }
        total_uncomp = total_uncomp.saturating_add(uncomp_size as u64);
        if total_uncomp > ZIP_MAX_BYTES {
            return Err("the zip unpacks to more than 200 MB".to_string());
        }
        entries.push(Entry {
            is_dir: name.ends_with('/'),
            name,
            method,
            crc,
            comp_size,
            uncomp_size,
            local_offset,
        });
        cursor += 46 + name_len + extra_len + comment_len;
    }

    fs::create_dir_all(into).map_err(|e| format!("cannot create extract folder: {e}"))?;
    for ent in entries {
        let dest = into.join(&ent.name);
        if ent.is_dir {
            fs::create_dir_all(&dest).map_err(|e| format!("extract mkdir failed: {e}"))?;
            continue;
        }
        if read_u32(&data, ent.local_offset) != Some(0x0403_4b50) {
            return Err("not a zip that can be read (bad local file header)".to_string());
        }
        let l_name = read_u16(&data, ent.local_offset + 26).ok_or("truncated local header")? as usize;
        let l_extra = read_u16(&data, ent.local_offset + 28).ok_or("truncated local header")? as usize;
        let payload_start = ent.local_offset + 30 + l_name + l_extra;
        let payload = data
            .get(payload_start..payload_start + ent.comp_size)
            .ok_or("truncated zip payload")?;
        let plain = match ent.method {
            0 => payload.to_vec(),
            8 => raw_inflate(payload, ent.uncomp_size)?,
            m => return Err(format!("unsupported zip compression method {m}")),
        };
        if crc32_bytes(&plain) != ent.crc {
            return Err(format!("CRC mismatch in zip entry {}", ent.name));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("extract mkdir failed: {e}"))?;
        }
        fs::write(&dest, &plain).map_err(|e| format!("extract write failed: {e}"))?;
    }

    // Step into single wrapper folder if list_name isn't directly in `into`
    let mut names: Vec<String> = fs::read_dir(into)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with("__MACOSX"))
        .collect();
    names.sort();
    if !names.iter().any(|n| n == list_name) && names.len() == 1 {
        let sub = into.join(&names[0]);
        if sub.is_dir() {
            return Ok(sub);
        }
    }
    Ok(into.to_path_buf())
}

/// Write a ZIP archive atomically from `(relative_archive_name, bytes)` entries.
pub fn write_zip(dest: &Path, items: &[(String, Vec<u8>)]) -> Result<(), String> {
    let mut out: Vec<u8> = Vec::new();
    struct CdRec {
        name: Vec<u8>,
        method: u16,
        crc: u32,
        comp_len: u32,
        uncomp_len: u32,
        offset: u32,
    }
    let mut cd = Vec::with_capacity(items.len());
    for (rel_name, plain) in items {
        let name_bytes = rel_name.as_bytes().to_vec();
        let crc = crc32_bytes(plain);
        let (method, payload): (u16, Vec<u8>) = match raw_deflate(plain) {
            Some(c) if c.len() < plain.len() => (8, c),
            _ => (0, plain.clone()),
        };
        let offset = out.len() as u32;
        let comp_len = payload.len() as u32;
        let uncomp_len = plain.len() as u32;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0x5421u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.extend_from_slice(&uncomp_len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&name_bytes);
        out.extend_from_slice(&payload);

        cd.push(CdRec {
            name: name_bytes,
            method,
            crc,
            comp_len,
            uncomp_len,
            offset,
        });
    }

    let cd_offset = out.len() as u32;
    for rec in &cd {
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&rec.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5421u16.to_le_bytes());
        out.extend_from_slice(&rec.crc.to_le_bytes());
        out.extend_from_slice(&rec.comp_len.to_le_bytes());
        out.extend_from_slice(&rec.uncomp_len.to_le_bytes());
        out.extend_from_slice(&(rec.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk start
        out.extend_from_slice(&0u16.to_le_bytes()); // int attr
        out.extend_from_slice(&(0o100644u32 << 16).to_le_bytes()); // ext attr
        out.extend_from_slice(&rec.offset.to_le_bytes());
        out.extend_from_slice(&rec.name);
    }
    let cd_size = (out.len() as u32) - cd_offset;
    let count = cd.len() as u16;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create parent dir: {e}"))?;
        }
    }
    let tmp = PathBuf::from(format!("{}.tmp{}", dest.display(), std::process::id()));
    fs::write(&tmp, &out).map_err(|e| format!("zip write failed: {e}"))?;
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("zip rename failed: {e}")
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-studio-zipio-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).expect("scratch dir");
        d
    }

    #[test]
    fn malformed_archives_are_refused_without_panicking() {
        let d = scratch("malformed");
        let out = d.join("out");
        let cases: &[(&str, &[u8])] = &[
            ("empty.zip", b""),
            ("short.zip", b"PK\x03\x04"),
            ("garbage.zip", &[0xffu8; 300]),
            // EOCD claiming one entry with a central directory far past the end.
            (
                "eocd.zip",
                b"PK\x05\x06\0\0\0\0\x01\0\x01\0\x10\0\0\0\xff\xff\xff\x7f\0\0",
            ),
        ];
        for (name, bytes) in cases {
            let p = d.join(name);
            fs::write(&p, bytes).expect("write case");
            assert!(safe_unzip(&p, &out, "list.json").is_err(), "{name} must be refused");
        }
        assert!(safe_unzip(&d.join("missing.zip"), &out, "list.json").is_err());
        assert!(!is_zip_file(&d.join("missing.zip")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn oversized_archive_is_refused_before_reading() {
        let d = scratch("oversized");
        let p = d.join("huge.zip");
        // Sparse file: no real disk use, but larger than the unpack cap.
        let f = fs::File::create(&p).expect("create");
        f.set_len(ZIP_MAX_BYTES + 1).expect("set_len");
        drop(f);
        let err = safe_unzip(&p, &d.join("out"), "list.json").unwrap_err();
        assert!(err.contains("larger than"), "{err}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn traversal_names_are_unsafe() {
        for bad in ["../x", "a/../../x", "/etc/x", "\\x", "C:x", "a\\..\\x"] {
            assert!(is_unsafe_zip_name(bad), "{bad}");
        }
        for ok in ["pack/list.json", "icons/a..b.svg", "x"] {
            assert!(!is_unsafe_zip_name(ok), "{ok}");
        }
    }
}
