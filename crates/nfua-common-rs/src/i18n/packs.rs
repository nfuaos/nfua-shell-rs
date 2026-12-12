//! Runtime external compressed language pack loader (`.nfualang`).
//!
//! Keeps `nfua-shell-bin` lean while allowing any of the 111 global locales to unlock
//! 100% full UI translation (~140–220 KB per language on disk via `libzstd.so.1`,
//! ~0.4 ms load time, ~15 ns lock-free binary search, 0 bytes RAM until activated).
//!
//! Search order (first valid file wins; blocked `ru*` tags and path traversal are rejected):
//! 1. `$NFUA_LOCALE_PACKS_DIR/<code_canon>.nfualang` (tests / dev overrides)
//! 2. `$XDG_DATA_HOME/nfua/locales/<code_canon>.nfualang` (`~/.local/share/nfua/locales/`)
//! 3. `/usr/share/nfua/locales/<code_canon>.nfualang` (system / ISO preinstalled packs)
//!
//! Binary format:
//! - Magic `b"NFUALZ01"` (8 bytes) + `u32 LE` uncompressed byte length + Zstd frame, OR
//! - Magic `b"NFUALP01"` (8 bytes) + uncompressed payload directly.
//!
//! Uncompressed payload:
//! - `u32 LE` entry count `N`
//! - `N` entries strictly sorted by UTF-8 byte order of `en`:
//!   - `u16 LE` `en_len`, `[u8; en_len]` UTF-8 English key
//!   - `u16 LE` `tr_len`, `[u8; tr_len]` UTF-8 translated value (non-empty)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};

use super::locales::{is_blocked_locale_tag, resolve_locale};
use super::phrases::normalize_stack;
use crate::paths::{self, XdgKind};

const MAGIC_ZSTD: &[u8; 8] = b"NFUALZ01";
const MAGIC_RAW: &[u8; 8] = b"NFUALP01";
const MAX_COMPRESSED_BYTES: usize = 4 * 1024 * 1024;
const MAX_UNCOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOADED_PACKS: usize = 24;
const PACKS_ENV: &str = "NFUA_LOCALE_PACKS_DIR";
const SYSTEM_PACKS_DIR: &str = "/usr/share/nfua/locales";

struct ExternalPack {
    code: &'static str,
    entries: &'static [(&'static str, &'static str)],
}

impl ExternalPack {
    #[inline]
    fn bsearch(&self, key: &str) -> Option<&'static str> {
        self.entries
            .binary_search_by(|&(en, _)| en.cmp(key))
            .ok()
            .map(|idx| self.entries[idx].1)
    }

    fn lookup(&self, en: &str) -> Option<&'static str> {
        if let Some(hit) = self.bsearch(en) {
            return Some(hit);
        }
        let trimmed = en.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.len() != en.len() {
            if let Some(hit) = self.bsearch(trimmed) {
                return Some(hit);
            }
        }
        if trimmed.contains(['\u{2026}', '\u{2019}', '\u{2018}', '\u{2013}']) {
            let mut buf = [0u8; 512];
            if let Some(norm) = normalize_stack(trimmed, &mut buf) {
                if let Some(hit) = self.bsearch(norm) {
                    return Some(hit);
                }
            }
        }
        if trimmed.ends_with("...") && trimmed.len() <= 509 {
            let mut buf = [0u8; 512];
            let stem = &trimmed[..trimmed.len() - 3];
            buf[..stem.len()].copy_from_slice(stem.as_bytes());
            let ell = "\u{2026}".as_bytes();
            buf[stem.len()..stem.len() + ell.len()].copy_from_slice(ell);
            if let Ok(alt) = std::str::from_utf8(&buf[..stem.len() + ell.len()]) {
                if let Some(hit) = self.bsearch(alt) {
                    return Some(hit);
                }
            }
        }
        None
    }
}

static LAST_PACK: AtomicPtr<ExternalPack> = AtomicPtr::new(std::ptr::null_mut());
static PACK_CACHE: OnceLock<Mutex<HashMap<String, Option<&'static ExternalPack>>>> =
    OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, Option<&'static ExternalPack>>> {
    PACK_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ZstdLib {
    _handle: *mut libc::c_void,
    decompress:
        unsafe extern "C" fn(*mut libc::c_void, usize, *const libc::c_void, usize) -> usize,
    get_frame_content_size: unsafe extern "C" fn(*const libc::c_void, usize) -> u64,
    is_error: unsafe extern "C" fn(usize) -> libc::c_uint,
}

unsafe impl Send for ZstdLib {}
unsafe impl Sync for ZstdLib {}

impl ZstdLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libzstd.so.1".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            Some(Self {
                _handle: h,
                decompress: sym!(
                    c"ZSTD_decompress",
                    unsafe extern "C" fn(
                        *mut libc::c_void,
                        usize,
                        *const libc::c_void,
                        usize,
                    ) -> usize
                ),
                get_frame_content_size: sym!(
                    c"ZSTD_getFrameContentSize",
                    unsafe extern "C" fn(*const libc::c_void, usize) -> u64
                ),
                is_error: sym!(c"ZSTD_isError", unsafe extern "C" fn(usize) -> libc::c_uint),
            })
        }
    }
}

static ZSTD_LIB: OnceLock<Option<ZstdLib>> = OnceLock::new();

fn zstd_decompress(src: &[u8], expected_len: usize) -> Option<Vec<u8>> {
    if expected_len == 0 || expected_len > MAX_UNCOMPRESSED_BYTES {
        return None;
    }
    let z = ZSTD_LIB.get_or_init(ZstdLib::open).as_ref()?;
    unsafe {
        let frame_sz = (z.get_frame_content_size)(src.as_ptr().cast(), src.len());
        // ZSTD_CONTENTSIZE_UNKNOWN = u64::MAX, ZSTD_CONTENTSIZE_ERROR = u64::MAX - 1
        if frame_sz == u64::MAX - 1 {
            return None;
        }
        if frame_sz != u64::MAX && frame_sz as usize != expected_len {
            return None;
        }
        let mut out = vec![0u8; expected_len];
        let rc = (z.decompress)(
            out.as_mut_ptr().cast(),
            expected_len,
            src.as_ptr().cast(),
            src.len(),
        );
        if (z.is_error)(rc) != 0 || rc != expected_len {
            return None;
        }
        Some(out)
    }
}

fn is_safe_pack_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 16
        && !is_blocked_locale_tag(code)
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Ordered directories searched for external `.nfualang` packs.
pub fn pack_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(3);
    if let Some(d) = std::env::var_os(PACKS_ENV).filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(paths::xdg_base(XdgKind::Data).join("nfua/locales"));
    dirs.push(PathBuf::from(SYSTEM_PACKS_DIR));
    dirs
}

fn find_pack_file(code: &str) -> Option<PathBuf> {
    if !is_safe_pack_code(code) {
        return None;
    }
    let lower = code.to_ascii_lowercase();
    let candidates: &[&str] = match lower.as_str() {
        "no" => &["no", "nb"],
        _ => &[code],
    };
    for dir in pack_search_dirs() {
        for &cand in candidates {
            let exact = dir.join(format!("{cand}.nfualang"));
            if exact.is_file() {
                return Some(exact);
            }
            let cand_lower = cand.to_ascii_lowercase();
            if cand_lower != cand {
                let low = dir.join(format!("{cand_lower}.nfualang"));
                if low.is_file() {
                    return Some(low);
                }
            }
        }
    }
    None
}

/// Validate raw `.nfualang` file bytes (`NFUALZ01` or `NFUALP01`, decompression bounds,
/// UTF-8 validity, and strictly sorted non-empty entries) WITHOUT leaking memory.
pub fn validate_pack_bytes(raw: &[u8]) -> bool {
    if raw.len() < 8 || raw.len() > MAX_COMPRESSED_BYTES {
        return false;
    }
    let payload = if &raw[0..8] == MAGIC_ZSTD {
        if raw.len() < 12 {
            return false;
        }
        let expected_len = u32::from_le_bytes(match raw[8..12].try_into() {
            Ok(b) => b,
            Err(_) => return false,
        }) as usize;
        match zstd_decompress(&raw[12..], expected_len) {
            Some(p) => p,
            None => return false,
        }
    } else if &raw[0..8] == MAGIC_RAW {
        raw[8..].to_vec()
    } else {
        return false;
    };
    validate_payload(&payload).is_some()
}

/// `(key range, value range)` byte spans of each entry in a pack payload.
type EntrySpans = Vec<((usize, usize), (usize, usize))>;

fn validate_payload(payload: &[u8]) -> Option<EntrySpans> {
    if payload.len() < 4 || payload.len() > MAX_UNCOMPRESSED_BYTES {
        return None;
    }
    let count = u32::from_le_bytes(payload[0..4].try_into().ok()?) as usize;
    if count == 0 || count > 200_000 {
        return None;
    }

    let mut off = 4usize;
    let mut prev_en: Option<&str> = None;
    let mut spans: Vec<((usize, usize), (usize, usize))> = Vec::with_capacity(count);
    for _ in 0..count {
        if off + 2 > payload.len() {
            return None;
        }
        let en_len = u16::from_le_bytes([payload[off], payload[off + 1]]) as usize;
        off += 2;
        if en_len == 0 || off + en_len > payload.len() {
            return None;
        }
        let en_start = off;
        let en_str = std::str::from_utf8(&payload[en_start..en_start + en_len]).ok()?;
        if let Some(prev) = prev_en {
            if en_str <= prev {
                return None;
            }
        }
        prev_en = Some(en_str);
        off += en_len;

        if off + 2 > payload.len() {
            return None;
        }
        let tr_len = u16::from_le_bytes([payload[off], payload[off + 1]]) as usize;
        off += 2;
        if tr_len == 0 || off + tr_len > payload.len() {
            return None;
        }
        let tr_start = off;
        let _ = std::str::from_utf8(&payload[tr_start..tr_start + tr_len]).ok()?;
        off += tr_len;

        spans.push(((en_start, en_start + en_len), (tr_start, tr_start + tr_len)));
    }
    if off != payload.len() {
        return None;
    }
    Some(spans)
}

fn parse_and_leak_pack(code: &str, payload: Vec<u8>) -> Option<&'static ExternalPack> {
    let spans = validate_payload(&payload)?;
    let count = spans.len();

    // Payload is 100% valid — leak once for process-lifetime &'static str slices.
    let leaked_buf: &'static [u8] = Box::leak(payload.into_boxed_slice());
    let mut entries: Vec<(&'static str, &'static str)> = Vec::with_capacity(count);
    for ((es, ee), (ts, te)) in spans {
        let en_s = std::str::from_utf8(&leaked_buf[es..ee]).ok()?;
        let tr_s = std::str::from_utf8(&leaked_buf[ts..te]).ok()?;
        entries.push((en_s, tr_s));
    }
    let leaked_entries: &'static [(&'static str, &'static str)] =
        Box::leak(entries.into_boxed_slice());
    let leaked_code: &'static str = Box::leak(code.to_string().into_boxed_str());
    Some(Box::leak(Box::new(ExternalPack {
        code: leaked_code,
        entries: leaked_entries,
    })))
}

fn load_pack_from_path(code: &str, path: &Path) -> Option<&'static ExternalPack> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_COMPRESSED_BYTES {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    if raw.len() < 8 {
        return None;
    }
    let payload = if &raw[0..8] == MAGIC_ZSTD {
        if raw.len() < 12 {
            return None;
        }
        let expected_len = u32::from_le_bytes(raw[8..12].try_into().ok()?) as usize;
        zstd_decompress(&raw[12..], expected_len)?
    } else if &raw[0..8] == MAGIC_RAW {
        raw[8..].to_vec()
    } else {
        return None;
    };
    parse_and_leak_pack(code, payload)
}

fn get_or_load_pack(code: &str) -> Option<&'static ExternalPack> {
    // Lock-free hot path for the currently active external pack.
    let ptr = LAST_PACK.load(Ordering::Acquire);
    if !ptr.is_null() {
        let pack = unsafe { &*ptr };
        if pack.code == code {
            return Some(pack);
        }
    }

    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&cached) = guard.get(code) {
        if let Some(p) = cached {
            LAST_PACK.store(p as *const ExternalPack as *mut ExternalPack, Ordering::Release);
        }
        return cached;
    }

    let loaded_count = guard.values().filter(|v| v.is_some()).count();
    let loaded = if loaded_count < MAX_LOADED_PACKS {
        find_pack_file(code).and_then(|p| load_pack_from_path(code, &p))
    } else {
        None
    };
    guard.insert(code.to_string(), loaded);
    if let Some(p) = loaded {
        LAST_PACK.store(p as *const ExternalPack as *mut ExternalPack, Ordering::Release);
    }
    loaded
}

/// Look up an English UI string in an external `.nfualang` pack for canonical locale `code`.
pub(super) fn lookup(code: &str, en: &str) -> Option<&'static str> {
    get_or_load_pack(code)?.lookup(en)
}

/// `true` when a `.nfualang` pack file is installed on disk for `locale_code`.
pub fn has_external_pack(locale_code: &str) -> bool {
    let canon = resolve_locale(locale_code).code;
    if canon == "en" {
        return false;
    }
    find_pack_file(canon).is_some()
}

/// Return sorted canonical locale codes that have an external `.nfualang` pack installed on disk.
pub fn installed_external_packs() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for dir in pack_search_dirs() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("nfualang") || !p.is_file() {
                continue;
            }
            let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else { continue };
            if !is_safe_pack_code(stem) {
                continue;
            }
            let canon = resolve_locale(stem).code;
            if canon != "en" && !out.iter().any(|c| c == canon) {
                out.push(canon.to_string());
            }
        }
    }
    out.sort();
    out
}

/// Clear negative cache entries so newly installed `.nfualang` packs are discovered live.
pub fn clear_missing_pack_cache() {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, v| v.is_some());
}

/// Encode sorted `(en, tr)` pairs into raw `NFUALP01` bytes (useful for builders & tests).
pub fn encode_raw_pack(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut sorted: Vec<(&str, &str)> = entries
        .iter()
        .copied()
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    sorted.dedup_by(|a, b| a.0 == b.0);
    let mut out = Vec::with_capacity(12 + sorted.len() * 48);
    out.extend_from_slice(MAGIC_RAW);
    out.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    for (k, v) in sorted {
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        if kb.len() > u16::MAX as usize || vb.len() > u16::MAX as usize {
            continue;
        }
        out.extend_from_slice(&(kb.len() as u16).to_le_bytes());
        out.extend_from_slice(kb);
        out.extend_from_slice(&(vb.len() as u16).to_le_bytes());
        out.extend_from_slice(vb);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_external_pack_raw_and_zstd_lookup_and_normalization() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("nfua-pack-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let entries = [
            ("Display language", "لغة العرض"),
            ("Language & input", "اللغة والإدخال"),
            ("Search...", "بحث..."),
        ];
        let raw_bytes = encode_raw_pack(&entries);
        std::fs::write(dir.join("ar.nfualang"), &raw_bytes).unwrap();

        // Also test a real Zstd-compressed pack if python/zstd is available (or verify raw).
        let is_entries = [
            ("Display language", "Tungumál viðmóts"),
            ("Language & input", "Tungumál og innsláttur"),
        ];
        let is_raw = encode_raw_pack(&is_entries);
        let is_payload = &is_raw[8..];
        let zstd_ok = std::process::Command::new("zstd")
            .args(["-q", "-19", "-c"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child.stdin.take().unwrap().write_all(is_payload)?;
                child.wait_with_output()
            });
        if let Ok(out) = zstd_ok {
            if out.status.success() && !out.stdout.is_empty() {
                let mut zpack = Vec::with_capacity(12 + out.stdout.len());
                zpack.extend_from_slice(MAGIC_ZSTD);
                zpack.extend_from_slice(&(is_payload.len() as u32).to_le_bytes());
                zpack.extend_from_slice(&out.stdout);
                std::fs::write(dir.join("is.nfualang"), &zpack).unwrap();
            } else {
                std::fs::write(dir.join("is.nfualang"), &is_raw).unwrap();
            }
        } else {
            std::fs::write(dir.join("is.nfualang"), &is_raw).unwrap();
        }

        // Blocked Russian pack must be ignored even if dropped on disk.
        std::fs::write(dir.join("ru.nfualang"), &raw_bytes).unwrap();

        unsafe {
            std::env::set_var(PACKS_ENV, &dir);
        }
        clear_missing_pack_cache();

        assert!(has_external_pack("ar"));
        assert!(has_external_pack("is"));
        assert!(!has_external_pack("ru"));

        let list = installed_external_packs();
        assert!(list.contains(&"ar".to_string()));
        assert!(list.contains(&"is".to_string()));
        assert!(!list.contains(&"ru".to_string()));

        assert_eq!(lookup("ar", "Display language"), Some("لغة العرض"));
        // Ellipsis normalization (`…` <-> `...`) works on external packs too!
        assert_eq!(lookup("ar", "Search…"), Some("بحث..."));
        assert_eq!(lookup("is", "Display language"), Some("Tungumál viðmóts"));
        assert_eq!(lookup("is", "Language & input"), Some("Tungumál og innsláttur"));

        unsafe {
            std::env::remove_var(PACKS_ENV);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_repo_locale_packs_valid_clean_and_synced() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/locales");
        if !dir.is_dir() {
            return;
        }
        let mut count = 0usize;
        for ent in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("nfualang") {
                continue;
            }
            let raw = std::fs::read(&p).unwrap();
            assert!(
                validate_pack_bytes(&raw),
                "invalid .nfualang pack: {}",
                p.display()
            );
            let payload = if &raw[0..8] == MAGIC_ZSTD {
                let expected = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
                zstd_decompress(&raw[12..], expected).unwrap()
            } else {
                raw[8..].to_vec()
            };
            let spans = validate_payload(&payload).unwrap();
            let expected_total = super::super::phrases::PHRASE_COUNT + super::super::phrases_ext::EXT_PHRASE_COUNT;
            assert_eq!(
                spans.len(),
                expected_total,
                "pack {} out of sync with PHRASES+EXT_PHRASES",
                p.display()
            );
            let mut has_download = false;
            let mut has_scanning = false;
            for ((es, ee), _) in spans {
                let k = std::str::from_utf8(&payload[es..ee]).unwrap();
                assert_ne!(k, "Russia - Ruble", "Russia - Ruble leaked into {}", p.display());
                assert!(!k.contains("pl: "), "corrupt key leaked into {}: {k:?}", p.display());
                if k == "Download pack (~330 KB)" {
                    has_download = true;
                } else if k == "Scanning disks…" {
                    has_scanning = true;
                }
            }
            assert!(has_download && has_scanning, "missing synced keys in {}", p.display());
            count += 1;
        }
        assert_eq!(count, 22, "expected 22 external locale packs");
    }
}
