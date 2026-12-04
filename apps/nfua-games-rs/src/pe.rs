//! Pure-Rust PE32/PE64, MSI (OLE CFB), and ELF executable/installer inspector.
//!
//! Zero external dependencies beyond `std` and workspace `image` (for icon PNG conversion).
//! Reads only headers, resource directory, and bounded head/tail scan windows so multi-GB
//! game installers inspect in milliseconds.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const I386: u16 = 0x014C;
const AMD64: u16 = 0x8664;
const ARM64: u16 = 0xAA64;

const RT_ICON: u32 = 3;
const RT_RCDATA: u32 = 10;
const RT_GROUP_ICON: u32 = 14;
const RT_VERSION: u32 = 16;

const HEAD_SCAN: usize = 4 * 1024 * 1024;
const TAIL_SCAN: usize = 256 * 1024;
const MAX_RES: usize = 16 * 1024 * 1024;
const OLE_MAGIC: &[u8; 8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";
const ELF_MAGIC: &[u8; 4] = b"\x7fELF";

const INNO_MARKS: &[&[u8]] = &[
    b"Inno Setup Setup Data (",
    b"InnoSetupLdrWindow",
    b"Inno Setup Messages (",
    b"rDlPtS",
];
const NSIS_MARKS: &[&[u8]] = &[
    b"\xef\xbe\xad\xdeNullsoftInst",
    b"NullsoftInst",
    b"Nullsoft Install System",
];
const ISHIELD_MARKS: &[&[u8]] = &[b"InstallShield", b"ISSetupStream", b"_ISDEL"];
const WIX_MARKS: &[&[u8]] = &[b".wixburn", b"WixBundle", b"WixStdBA"];
const SFX_MARKS: &[&[u8]] = &[
    b"7z\xbc\xaf\x27\x1c",
    b"7-Zip SFX",
    b"WinRAR SFX",
    b"Rar!\x1a\x07",
    b"PK\x03\x04",
];

fn u16_le(b: &[u8], off: usize) -> u16 {
    if off + 2 > b.len() {
        return 0;
    }
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn u32_le(b: &[u8], off: usize) -> u32 {
    if off + 4 > b.len() {
        return 0;
    }
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn u64_le(b: &[u8], off: usize) -> u64 {
    if off + 8 > b.len() {
        return 0;
    }
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let mut u16s = Vec::with_capacity(bytes.len() / 2);
    for ch in bytes.chunks_exact(2) {
        let v = u16::from_le_bytes([ch[0], ch[1]]);
        if v == 0 {
            break;
        }
        u16s.push(v);
    }
    String::from_utf16_lossy(&u16s)
}

pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "inno" => "Inno Setup",
        "gog" => "GOG setup (Inno Setup)",
        "nsis" => "Nullsoft setup",
        "installshield" => "InstallShield setup",
        "wix" => "WiX setup bundle",
        "msi" => "MSI package",
        "sfx" => "self-extracting archive",
        "setup" => "setup (unknown kind)",
        "program" => "program",
        "linux" => "Linux executable",
        _ => "",
    }
}

pub fn is_setup_kind(kind: &str) -> bool {
    matches!(
        kind,
        "inno" | "gog" | "nsis" | "installshield" | "wix" | "msi" | "sfx" | "setup"
    )
}

#[derive(Debug, Clone)]
struct Section {
    name: String,
    va: u32,
    vsize: u32,
    rsize: u32,
    rptr: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ResKey {
    Id(u32),
    Name(String),
}

#[derive(Debug, Clone)]
struct ResLeaf {
    rva: u32,
    size: u32,
}

pub struct PeFile {
    path: std::path::PathBuf,
    size: u64,
    pub machine: u16,
    pub bits: u8,
    pub subsystem: u16,
    dirs: Vec<(u32, u32)>,
    sections: Vec<Section>,
    pub overlay: u64,
    resources: BTreeMap<ResKey, BTreeMap<ResKey, Vec<ResLeaf>>>,
}

impl PeFile {
    pub fn open(path: &Path) -> Result<Self, String> {
        let size = fs::metadata(path).map_err(|e| e.to_string())?.len();
        let mut f = File::open(path).map_err(|e| e.to_string())?;
        let mut head = [0u8; 4096];
        let hn = f.read(&mut head).map_err(|e| e.to_string())?;
        if hn < 64 || &head[..2] != b"MZ" {
            return Err("no MZ header".into());
        }
        let pe_off = u32_le(&head[..hn], 0x3C) as u64;
        if pe_off == 0 || pe_off + 24 > size.min(64 * 1024 * 1024) {
            return Err("bad PE offset".into());
        }
        f.seek(SeekFrom::Start(pe_off)).map_err(|e| e.to_string())?;
        let mut coff = [0u8; 24];
        f.read_exact(&mut coff).map_err(|_| "short PE header".to_string())?;
        if &coff[..4] != b"PE\0\0" {
            return Err("no PE signature".into());
        }
        let machine = u16_le(&coff, 4);
        let nsec = u16_le(&coff, 6).min(96) as usize;
        let opt_size = u16_le(&coff, 20) as usize;
        let mut opt = vec![0u8; opt_size];
        if opt_size > 0 {
            f.read_exact(&mut opt).map_err(|_| "short optional header".to_string())?;
        }
        let mut secs_raw = vec![0u8; nsec * 40];
        if nsec > 0 {
            let _ = f.read_exact(&mut secs_raw);
        }
        if opt.len() < 2 {
            return Err("no optional header".into());
        }
        let magic = u16_le(&opt, 0);
        let (bits, dd_off) = match magic {
            0x10B => (32u8, 96usize),
            0x20B => (64u8, 112usize),
            _ => return Err("unknown optional header".into()),
        };
        let subsystem = if opt.len() >= 70 { u16_le(&opt, 68) } else { 0 };
        let ndd = if opt.len() >= dd_off {
            u32_le(&opt, dd_off - 4).min(16) as usize
        } else {
            0
        };
        let mut dirs = Vec::with_capacity(ndd);
        for i in 0..ndd {
            let o = dd_off + 8 * i;
            if o + 8 <= opt.len() {
                dirs.push((u32_le(&opt, o), u32_le(&opt, o + 4)));
            }
        }
        let mut sections = Vec::with_capacity(nsec);
        let mut max_end = 0u64;
        for i in 0..(secs_raw.len() / 40) {
            let chunk = &secs_raw[i * 40..(i + 1) * 40];
            let name_end = chunk[..8].iter().position(|&b| b == 0).unwrap_or(8);
            let name = String::from_utf8_lossy(&chunk[..name_end]).into_owned();
            let vsize = u32_le(chunk, 8);
            let va = u32_le(chunk, 12);
            let rsize = u32_le(chunk, 16);
            let rptr = u32_le(chunk, 20);
            if rsize > 0 {
                max_end = max_end.max(rptr as u64 + rsize as u64);
            }
            sections.push(Section {
                name,
                va,
                vsize,
                rsize,
                rptr,
            });
        }
        let overlay = if max_end > 0 { max_end.min(size) } else { size };
        let mut pe = Self {
            path: path.to_path_buf(),
            size,
            machine,
            bits,
            subsystem,
            dirs,
            sections,
            overlay,
            resources: BTreeMap::new(),
        };
        pe.parse_resources();
        Ok(pe)
    }

    pub fn arch(&self) -> Option<&'static str> {
        match self.machine {
            I386 => Some("32-bit"),
            AMD64 => Some("64-bit"),
            ARM64 => Some("ARM64"),
            _ => match self.bits {
                32 => Some("32-bit"),
                64 => Some("64-bit"),
                _ => None,
            },
        }
    }

    fn rva_to_offset(&self, rva: u32) -> Option<u64> {
        for s in &self.sections {
            let span = s.vsize.max(s.rsize);
            if rva >= s.va && rva < s.va.saturating_add(span) {
                let delta = rva - s.va;
                if delta < s.rsize {
                    return Some(s.rptr as u64 + delta as u64);
                }
            }
        }
        None
    }

    fn read_at(&self, off: u64, n: usize) -> Vec<u8> {
        if off >= self.size || n == 0 {
            return Vec::new();
        }
        let cap = (n as u64).min(self.size - off) as usize;
        let Ok(mut f) = File::open(&self.path) else {
            return Vec::new();
        };
        if f.seek(SeekFrom::Start(off)).is_err() {
            return Vec::new();
        }
        let mut buf = vec![0u8; cap];
        let Ok(got) = f.read(&mut buf) else {
            return Vec::new();
        };
        buf.truncate(got);
        buf
    }

    fn parse_resources(&mut self) {
        if self.dirs.len() <= 2 || self.dirs[2].0 == 0 {
            return;
        }
        let (rva, size) = self.dirs[2];
        let Some(base) = self.rva_to_offset(rva) else {
            return;
        };
        let blob_len = if size == 0 { MAX_RES } else { (size as usize).min(MAX_RES) };
        let blob = self.read_at(base, blob_len);
        if blob.len() < 16 {
            return;
        }

        let read_dir = |o: usize| -> Vec<(ResKey, u32)> {
            if o + 16 > blob.len() {
                return Vec::new();
            }
            let n_named = u16_le(&blob, o + 12) as usize;
            let n_id = u16_le(&blob, o + 14) as usize;
            let total = (n_named + n_id).min(4096);
            let mut out = Vec::with_capacity(total);
            for i in 0..total {
                let e = o + 16 + i * 8;
                if e + 8 > blob.len() {
                    break;
                }
                let raw_name = u32_le(&blob, e);
                let data = u32_le(&blob, e + 4);
                let key = if raw_name & 0x8000_0000 != 0 {
                    let so = (raw_name & 0x7FFF_FFFF) as usize;
                    if so + 2 <= blob.len() {
                        let ln = u16_le(&blob, so) as usize;
                        let end = (so + 2 + ln * 2).min(blob.len());
                        ResKey::Name(decode_utf16le(&blob[so + 2..end]))
                    } else {
                        ResKey::Name("?".into())
                    }
                } else {
                    ResKey::Id(raw_name)
                };
                out.push((key, data));
            }
            out
        };

        for (tkey, tdata) in read_dir(0) {
            if tdata & 0x8000_0000 == 0 {
                continue;
            }
            let per = self.resources.entry(tkey).or_default();
            for (rkey, rdata) in read_dir((tdata & 0x7FFF_FFFF) as usize) {
                let mut leaves = Vec::new();
                let langs = if rdata & 0x8000_0000 != 0 {
                    read_dir((rdata & 0x7FFF_FFFF) as usize)
                } else {
                    vec![(ResKey::Id(0), rdata)]
                };
                for (_lkey, ldata) in langs {
                    if ldata & 0x8000_0000 != 0 {
                        continue;
                    }
                    let lo = (ldata & 0x7FFF_FFFF) as usize;
                    if lo + 16 > blob.len() {
                        continue;
                    }
                    let drva = u32_le(&blob, lo);
                    let dsize = u32_le(&blob, lo + 4);
                    leaves.push(ResLeaf { rva: drva, size: dsize });
                }
                if !leaves.is_empty() {
                    per.insert(rkey, leaves);
                }
            }
        }
    }

    fn resource_bytes(&self, rtype: u32, name: Option<u32>) -> Vec<u8> {
        let Some(per) = self.resources.get(&ResKey::Id(rtype)) else {
            return Vec::new();
        };
        let leaves = if let Some(id) = name {
            per.get(&ResKey::Id(id))
        } else {
            per.values().next()
        };
        let Some(first) = leaves.and_then(|v| v.first()) else {
            return Vec::new();
        };
        if first.size as usize > MAX_RES {
            return Vec::new();
        }
        let Some(off) = self.rva_to_offset(first.rva) else {
            return Vec::new();
        };
        self.read_at(off, first.size as usize)
    }

    pub fn version_info(&self) -> BTreeMap<String, String> {
        let blob = self.resource_bytes(RT_VERSION, None);
        if blob.is_empty() {
            return BTreeMap::new();
        }
        parse_version_info(&blob)
    }

    /// Extract best icon as `Some(("png", png_bytes))` or `Some(("ico", ico_bytes))`.
    pub fn best_icon(&self) -> Option<(&'static str, Vec<u8>)> {
        let group = self.resource_bytes(RT_GROUP_ICON, None);
        if group.len() < 6 {
            return None;
        }
        let typ = u16_le(&group, 2);
        let count = u16_le(&group, 4).min(64) as usize;
        if typ != 1 || count == 0 {
            return None;
        }
        let mut imgs: Vec<(u32, u32, u16, Vec<u8>)> = Vec::new();
        for i in 0..count {
            let o = 6 + i * 14;
            if o + 14 > group.len() {
                break;
            }
            let w = if group[o] == 0 { 256 } else { group[o] as u32 };
            let h = if group[o + 1] == 0 { 256 } else { group[o + 1] as u32 };
            let bits = u16_le(&group, o + 6);
            let nid = u16_le(&group, o + 12) as u32;
            let data = self.resource_bytes(RT_ICON, Some(nid));
            if !data.is_empty() {
                imgs.push((w, h, bits, data));
            }
        }
        if imgs.is_empty() {
            return None;
        }
        imgs.sort_by(|a, b| (b.0 * b.1, b.2).cmp(&(a.0 * a.1, a.2)));
        if imgs[0].3.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some(("png", imgs[0].3.clone()));
        }
        let n = imgs.len() as u16;
        let mut ico = Vec::new();
        ico.extend_from_slice(&0u16.to_le_bytes());
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&n.to_le_bytes());
        let mut data_block = Vec::new();
        let base_off = 6u32 + 16u32 * (n as u32);
        for (w, h, bits, blob) in &imgs {
            ico.push((*w % 256) as u8);
            ico.push((*h % 256) as u8);
            ico.push(0);
            ico.push(0);
            ico.extend_from_slice(&1u16.to_le_bytes());
            ico.extend_from_slice(&bits.to_le_bytes());
            ico.extend_from_slice(&(blob.len() as u32).to_le_bytes());
            ico.extend_from_slice(&(base_off + data_block.len() as u32).to_le_bytes());
            data_block.extend_from_slice(blob);
        }
        ico.extend_from_slice(&data_block);
        Some(("ico", ico))
    }

    pub fn detect_setup_kind(&self, info: &BTreeMap<String, String>, file_name: &str) -> (&'static str, Option<&'static str>) {
        let head = self.read_at(0, HEAD_SCAN);
        let tail = if self.overlay < self.size {
            self.read_at(self.overlay, TAIL_SCAN)
        } else {
            Vec::new()
        };
        let text = [
            "Comments",
            "FileDescription",
            "ProductName",
            "CompanyName",
            "OriginalFilename",
            "InternalName",
        ]
        .iter()
        .filter_map(|k| info.get(*k))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
        let low_text = text.to_ascii_lowercase();

        // Engine hint detection (Unreal Engine, Unity, Godot)
        let engine = detect_engine_hint(&self.path, &head, &low_text);

        let has_inno_rc = self
            .resources
            .get(&ResKey::Id(RT_RCDATA))
            .is_some_and(|m| m.contains_key(&ResKey::Id(11111)));
        let inno = INNO_MARKS
            .iter()
            .any(|m| find_bytes(&head, m) || find_bytes(&tail, m))
            || low_text.contains("inno setup")
            || has_inno_rc;
        if inno {
            let co = format!(
                "{} {}",
                info.get("CompanyName").map(String::as_str).unwrap_or(""),
                info.get("LegalCopyright").map(String::as_str).unwrap_or("")
            )
            .to_ascii_lowercase();
            let low_fn = file_name.to_ascii_lowercase();
            let gog = co.contains("gog")
                || (low_fn.starts_with("setup_") && low_fn.contains('(') && low_fn.contains(')'));
            return (if gog { "gog" } else { "inno" }, engine);
        }
        if NSIS_MARKS
            .iter()
            .any(|m| find_bytes(&tail, m) || find_bytes(&head, m))
            || low_text.contains("nullsoft")
        {
            return ("nsis", engine);
        }
        if self.sections.iter().any(|s| s.name == ".wixburn")
            || WIX_MARKS.iter().any(|m| find_bytes(&head, m))
        {
            return ("wix", engine);
        }
        if ISHIELD_MARKS
            .iter()
            .any(|m| find_bytes(&head, m) || find_bytes(&tail, m))
            || low_text.contains("installshield")
        {
            return ("installshield", engine);
        }
        let tail_prefix = &tail[..tail.len().min(4096)];
        if !tail.is_empty()
            && SFX_MARKS
                .iter()
                .any(|m| tail.starts_with(m) || find_bytes(tail_prefix, m))
        {
            return ("sfx", engine);
        }
        let words = format!(
            "{} {} {} {}",
            file_name,
            info.get("FileDescription").map(String::as_str).unwrap_or(""),
            info.get("InternalName").map(String::as_str).unwrap_or(""),
            info.get("OriginalFilename").map(String::as_str).unwrap_or("")
        )
        .to_ascii_lowercase();
        let has_setup_word = words
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| matches!(tok, "setup" | "install" | "installer" | "unpack"));
        if has_setup_word {
            return ("setup", engine);
        }
        ("program", engine)
    }
}

fn detect_engine_hint(path: &Path, head: &[u8], low_text: &str) -> Option<&'static str> {
    if let Some(parent) = path.parent() {
        if parent.join("UnityPlayer.dll").is_file()
            || parent.join("UnityCrashHandler64.exe").is_file()
            || parent.join("UnityCrashHandler32.exe").is_file()
        {
            return Some("unity");
        }
        if parent.join("Engine").is_dir()
            || parent
                .parent()
                .and_then(Path::parent)
                .is_some_and(|p| p.join("Engine").is_dir())
        {
            return Some("unreal");
        }
    }
    if find_bytes(head, b"UnityPlayer.dll") || low_text.contains("unity") {
        return Some("unity");
    }
    if find_bytes(head, b"UnrealEngine") || find_bytes(head, b"UE4Game") || low_text.contains("unreal engine") {
        return Some("unreal");
    }
    if find_bytes(head, b"Godot Engine") || low_text.contains("godot") {
        return Some("godot");
    }
    None
}

// ---------------------------------------------------------------------------
// VS_VERSION_INFO recursive tree parser
// ---------------------------------------------------------------------------

struct VerNode<'a> {
    key: String,
    value: &'a [u8],
    vtype: u16,
    rest: &'a [u8],
    children: Vec<VerNode<'a>>,
}

fn parse_ver_node(blob: &[u8], o: usize, end: usize) -> Option<(VerNode<'_>, usize)> {
    if o + 6 > end {
        return None;
    }
    let length = u16_le(blob, o) as usize;
    let vlen = u16_le(blob, o + 2) as usize;
    let vtype = u16_le(blob, o + 4);
    if length < 6 {
        return None;
    }
    let stop = (o + length).min(end);
    let k = o + 6;
    let mut key_end = k;
    while key_end + 1 < stop && !(blob[key_end] == 0 && blob[key_end + 1] == 0) {
        key_end += 2;
    }
    let key = decode_utf16le(&blob[k..key_end]);
    let p = ((key_end + 2 + 3) & !3).min(stop);
    let vbytes = if vtype == 1 { vlen * 2 } else { vlen };
    let vend = (p + vbytes).min(stop);
    let value = &blob[p..vend];
    let rest = &blob[p..stop];
    let mut c = (vend + 3) & !3;
    let mut children = Vec::new();
    while c < stop {
        let Some((child, nxt)) = parse_ver_node(blob, c, stop) else {
            break;
        };
        if nxt <= c {
            break;
        }
        children.push(child);
        c = (nxt + 3) & !3;
    }
    Some((
        VerNode {
            key,
            value,
            vtype,
            rest,
            children,
        },
        stop,
    ))
}

fn parse_version_info(blob: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some((root, _)) = parse_ver_node(blob, 0, blob.len()) else {
        return out;
    };
    if root.key != "VS_VERSION_INFO" {
        return out;
    }
    if root.value.len() >= 52 && u32_le(root.value, 0) == 0xFEEF_04BD {
        let ms = u32_le(root.value, 8);
        let ls = u32_le(root.value, 12);
        out.insert(
            "fixed".into(),
            format!(
                "{}.{}.{}.{}",
                ms >> 16,
                ms & 0xFFFF,
                ls >> 16,
                ls & 0xFFFF
            ),
        );
    }
    for kid in &root.children {
        if kid.key != "StringFileInfo" {
            continue;
        }
        for table in &kid.children {
            for entry in &table.children {
                let wide = entry.vtype == 1
                    || (entry.rest.len() >= 2 && entry.rest[1] == 0);
                let raw_txt = if wide {
                    decode_utf16le(entry.rest)
                } else {
                    entry.rest.iter().map(|&b| b as char).collect()
                };
                let text = raw_txt.split('\0').next().unwrap_or("").trim().to_string();
                if !text.is_empty() && !out.contains_key(&entry.key) {
                    out.insert(entry.key.clone(), text);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal OLE Compound File (.msi SummaryInformation) reader
// ---------------------------------------------------------------------------

fn msi_info(path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(mut f) = File::open(path) else {
        return out;
    };
    let Ok(size) = fs::metadata(path).map(|m| m.len()) else {
        return out;
    };
    let mut hdr = [0u8; 512];
    if f.read_exact(&mut hdr).is_err() || &hdr[..8] != OLE_MAGIC {
        return out;
    }
    let ssz_pow = u16_le(&hdr, 0x1E);
    let mssz_pow = u16_le(&hdr, 0x20);
    if ssz_pow > 12 || mssz_pow > ssz_pow {
        return out;
    }
    let ssz = 1usize << ssz_pow;
    let mssz = 1usize << mssz_pow;
    if ssz != 512 && ssz != 4096 {
        return out;
    }
    let nfat = u32_le(&hdr, 0x2C) as usize;
    let dir_start = u32_le(&hdr, 0x30);
    let cutoff = u32_le(&hdr, 0x38) as usize;
    let minifat_start = u32_le(&hdr, 0x3C);

    let read_sector = |file: &mut File, n: u32| -> Vec<u8> {
        if n >= 0xFFFF_FFFA {
            return Vec::new();
        }
        let off = (n as u64 + 1) * (ssz as u64);
        if off >= size {
            return Vec::new();
        }
        if file.seek(SeekFrom::Start(off)).is_err() {
            return Vec::new();
        }
        let mut buf = vec![0u8; ssz];
        let Ok(got) = file.read(&mut buf) else {
            return Vec::new();
        };
        buf.truncate(got);
        buf
    };

    let mut fat = Vec::new();
    for i in 0..nfat.min(109) {
        let sec = u32_le(&hdr, 0x4C + i * 4);
        let blob = read_sector(&mut f, sec);
        for c in blob.chunks_exact(4) {
            fat.push(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        }
    }

    let read_chain = |file: &mut File, start: u32, cap: usize| -> Vec<u8> {
        let mut data = Vec::new();
        let mut cur = start;
        let mut seen = HashSet::new();
        while cur < 0xFFFF_FFFA
            && (cur as usize) < fat.len()
            && seen.insert(cur)
            && data.len() < cap
        {
            data.extend_from_slice(&read_sector(file, cur));
            cur = fat[cur as usize];
        }
        data
    };

    let dirs = read_chain(&mut f, dir_start, 2 * 1024 * 1024);
    let mut entries = Vec::new();
    for chunk in dirs.chunks_exact(128) {
        let nl = u16_le(chunk, 0x40) as usize;
        let name = if nl >= 2 {
            decode_utf16le(&chunk[..(nl - 2).min(64)])
        } else {
            String::new()
        };
        let typ = chunk[0x42];
        let start = u32_le(chunk, 0x74);
        let ssize = u64_le(chunk, 0x78) as usize;
        entries.push((name, typ, start, ssize));
    }
    if entries.is_empty() {
        return out;
    }

    let want = "\u{0005}SummaryInformation";
    let mut summary_blob = Vec::new();
    for (name, typ, start, ssize) in entries.iter().skip(1) {
        if *typ != 2 || name != want || *ssize > 1024 * 1024 {
            continue;
        }
        if *ssize < cutoff {
            let root_start = entries[0].2;
            let root_size = entries[0].3.min(16 * 1024 * 1024);
            let mini = read_chain(&mut f, root_start, root_size);
            let mf_blob = read_chain(&mut f, minifat_start, 1024 * 1024);
            let minifat: Vec<u32> = mf_blob
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let mut cur = *start;
            let mut seen = HashSet::new();
            while cur < 0xFFFF_FFFA
                && (cur as usize) < minifat.len()
                && seen.insert(cur)
                && summary_blob.len() < *ssize
            {
                let a = (cur as usize) * mssz;
                let b = (a + mssz).min(mini.len());
                if a < b {
                    summary_blob.extend_from_slice(&mini[a..b]);
                }
                cur = minifat[cur as usize];
            }
            summary_blob.truncate(*ssize);
        } else {
            summary_blob = read_chain(&mut f, *start, *ssize);
            summary_blob.truncate(*ssize);
        }
        break;
    }

    if summary_blob.len() < 48 {
        return out;
    }
    let nsets = u32_le(&summary_blob, 24);
    if nsets < 1 {
        return out;
    }
    let off = u32_le(&summary_blob, 44) as usize;
    if off + 8 > summary_blob.len() {
        return out;
    }
    let count = u32_le(&summary_blob, off + 4).min(256) as usize;
    let mut props: BTreeMap<u32, String> = BTreeMap::new();
    for i in 0..count {
        let p = off + 8 + i * 8;
        if p + 8 > summary_blob.len() {
            break;
        }
        let pid = u32_le(&summary_blob, p);
        let poff = u32_le(&summary_blob, p + 4) as usize;
        let o = off + poff;
        if o + 8 > summary_blob.len() {
            continue;
        }
        let vt = u16_le(&summary_blob, o);
        if vt == 30 {
            let n = u32_le(&summary_blob, o + 4) as usize;
            let end = (o + 8 + n).min(summary_blob.len());
            let s = String::from_utf8_lossy(&summary_blob[o + 8..end])
                .split('\0')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !s.is_empty() {
                props.insert(pid, s);
            }
        }
    }
    for (pid, key) in [(3, "ProductName"), (4, "CompanyName"), (6, "Comments"), (2, "Title")] {
        if let Some(v) = props.get(&pid) {
            out.insert(key.into(), v.clone());
        }
    }
    if !out.contains_key("ProductName") {
        if let Some(t) = out.get("Title").cloned() {
            out.insert("ProductName".into(), t);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Public Inspect Result
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct InspectResult {
    pub path: String,
    pub file: String,
    pub size: u64,
    pub file_type: Option<String>,
    pub kind: Option<String>,
    pub kind_label: String,
    pub arch: Option<String>,
    pub gui: Option<bool>,
    pub engine: Option<String>,
    pub is_setup: bool,
    pub suggested_name: String,
    pub info: BTreeMap<String, String>,
    pub icon_fmt: Option<String>,
    pub icon_size: usize,
    pub error: String,
}

impl InspectResult {
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "file": self.file,
            "size": self.size,
            "type": self.file_type,
            "kind": self.kind,
            "kind_label": self.kind_label,
            "arch": self.arch,
            "gui": self.gui,
            "engine": self.engine,
            "is_setup": self.is_setup,
            "name": self.suggested_name,
            "info": self.info,
            "icon": self.icon_fmt.as_ref().map(|f| json!([f, self.icon_size])),
            "error": self.error,
        })
    }
}

fn suggest_game_name(path: &Path, info: &BTreeMap<String, String>) -> String {
    for k in ["ProductName", "FileDescription"] {
        if let Some(v) = info.get(k) {
            let clean = v.trim();
            let low = clean.to_ascii_lowercase();
            if !clean.is_empty()
                && !low.contains("inno setup")
                && !low.contains("nullsoft")
                && !low.contains("installshield")
                && clean.len() <= 80
            {
                return clean.to_string();
            }
        }
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("New Game");
    let cleaned = stem
        .replace(['_', '.'], " ")
        .split_whitespace()
        .filter(|w| !matches!(w.to_ascii_lowercase().as_str(), "setup" | "installer" | "install"))
        .collect::<Vec<_>>()
        .join(" ");
    if !cleaned.is_empty() {
        return cleaned;
    }
    if let Some(parent) = path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()) {
        if !parent.is_empty() {
            return parent.to_string();
        }
    }
    "New Game".into()
}

pub fn inspect(path: &Path) -> InspectResult {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let file = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let mut res = InspectResult {
        path: abs.to_string_lossy().into_owned(),
        file: file.clone(),
        size: 0,
        file_type: None,
        kind: None,
        kind_label: String::new(),
        arch: None,
        gui: None,
        engine: None,
        is_setup: false,
        suggested_name: suggest_game_name(path, &BTreeMap::new()),
        info: BTreeMap::new(),
        icon_fmt: None,
        icon_size: 0,
        error: String::new(),
    };

    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            res.error = e.to_string();
            return res;
        }
    };
    res.size = meta.len();

    let mut magic = [0u8; 20];
    let mn = match File::open(path).and_then(|mut f| f.read(&mut magic)) {
        Ok(n) => n,
        Err(e) => {
            res.error = e.to_string();
            return res;
        }
    };

    if mn >= 8 && &magic[..8] == OLE_MAGIC {
        let info = msi_info(path);
        res.file_type = Some("msi".into());
        res.kind = Some("msi".into());
        res.kind_label = kind_label("msi").into();
        res.is_setup = true;
        res.suggested_name = suggest_game_name(path, &info);
        res.info = info;
        return res;
    }

    if mn >= 4 && &magic[..4] == ELF_MAGIC {
        let arch = match magic.get(4).copied() {
            Some(1) => Some("32-bit".to_string()),
            Some(2) => Some("64-bit".to_string()),
            _ => None,
        };
        res.file_type = Some("elf".into());
        res.kind = Some("linux".into());
        res.kind_label = kind_label("linux").into();
        res.arch = arch;
        res.is_setup = false;
        return res;
    }

    if mn >= 2 && &magic[..2] == b"MZ" {
        match PeFile::open(path) {
            Ok(pe) => {
                let mut info = pe.version_info();
                let icon = pe.best_icon();
                let (kind, engine) = pe.detect_setup_kind(&info, &file);
                if kind == "sfx" {
                    let joined = info.values().cloned().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
                    if joined.contains("7-zip") || joined.contains("winrar") || joined.contains("igor pavlov") {
                        info.clear();
                    }
                }
                res.file_type = Some("pe".into());
                res.arch = pe.arch().map(String::from);
                res.gui = Some(pe.subsystem == 2);
                res.kind = Some(kind.into());
                res.kind_label = kind_label(kind).into();
                res.engine = engine.map(String::from);
                res.is_setup = is_setup_kind(kind);
                res.suggested_name = suggest_game_name(path, &info);
                res.info = info;
                if let Some((fmt, bytes)) = icon {
                    res.icon_fmt = Some(fmt.into());
                    res.icon_size = bytes.len();
                }
                return res;
            }
            Err(e) => {
                res.error = format!("not a program file ({e})");
                return res;
            }
        }
    }

    if mn >= 2 && &magic[..2] == b"#!" {
        res.file_type = Some("script".into());
        res.kind = Some("linux".into());
        res.kind_label = kind_label("linux").into();
        res.is_setup = false;
        return res;
    }

    res.error = "not a program or setup file".into();
    res
}

/// Extract the best icon from a PE executable and save it as a PNG file.
pub fn extract_icon_png(exe_path: &Path, out_png: &Path) -> Result<bool, String> {
    let Ok(pe) = PeFile::open(exe_path) else {
        return Ok(false);
    };
    let Some((fmt, bytes)) = pe.best_icon() else {
        return Ok(false);
    };
    if let Some(parent) = out_png.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if fmt == "png" {
        fs::write(out_png, &bytes).map_err(|e| e.to_string())?;
        return Ok(true);
    }
    match image::load_from_memory(&bytes) {
        Ok(img) => {
            img.save(out_png).map_err(|e| e.to_string())?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_pe(is_64: bool, subsystem: u16, overlay_bytes: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 512];
        // DOS header
        buf[0] = b'M';
        buf[1] = b'Z';
        let pe_off: u32 = 0x80;
        buf[0x3C..0x40].copy_from_slice(&pe_off.to_le_bytes());
        // PE signature + COFF header
        let o = pe_off as usize;
        buf[o..o + 4].copy_from_slice(b"PE\0\0");
        let machine: u16 = if is_64 { AMD64 } else { I386 };
        buf[o + 4..o + 6].copy_from_slice(&machine.to_le_bytes());
        buf[o + 6..o + 8].copy_from_slice(&1u16.to_le_bytes()); // 1 section
        let opt_size: u16 = if is_64 { 112 } else { 96 };
        buf[o + 20..o + 22].copy_from_slice(&opt_size.to_le_bytes());
        // Optional header
        let opt = o + 24;
        let magic: u16 = if is_64 { 0x20B } else { 0x10B };
        buf[opt..opt + 2].copy_from_slice(&magic.to_le_bytes());
        buf[opt + 68..opt + 70].copy_from_slice(&subsystem.to_le_bytes());
        // Section header (.text)
        let sec = opt + opt_size as usize;
        buf[sec..sec + 5].copy_from_slice(b".text");
        buf[sec + 8..sec + 12].copy_from_slice(&64u32.to_le_bytes()); // vsize
        buf[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // va
        buf[sec + 16..sec + 20].copy_from_slice(&64u32.to_le_bytes()); // rsize
        buf[sec + 20..sec + 24].copy_from_slice(&(512u32 - 64).to_le_bytes()); // rptr
        buf.extend_from_slice(overlay_bytes);
        buf
    }

    #[test]
    fn test_pe32_pe64_and_installer_detection() {
        let dir = std::env::temp_dir().join(format!("nfua-games-pe-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p64 = dir.join("setup_space_quest_(1234).exe");
        fs::write(&p64, build_minimal_pe(true, 2, b"Inno Setup Setup Data (6.2.0)")).unwrap();
        let r64 = inspect(&p64);
        assert_eq!(r64.file_type.as_deref(), Some("pe"));
        assert_eq!(r64.arch.as_deref(), Some("64-bit"));
        assert_eq!(r64.gui, Some(true));
        assert_eq!(r64.kind.as_deref(), Some("gog"));
        assert!(r64.is_setup);

        let p32 = dir.join("cool_game_installer.exe");
        fs::write(&p32, build_minimal_pe(false, 3, b"\xef\xbe\xad\xdeNullsoftInst")).unwrap();
        let r32 = inspect(&p32);
        assert_eq!(r32.arch.as_deref(), Some("32-bit"));
        assert_eq!(r32.gui, Some(false));
        assert_eq!(r32.kind.as_deref(), Some("nsis"));
        assert!(r32.is_setup);

        let p_unity = dir.join("MyGame.exe");
        fs::write(&p_unity, build_minimal_pe(true, 2, b"")).unwrap();
        fs::write(dir.join("UnityPlayer.dll"), b"stub").unwrap();
        let r_unity = inspect(&p_unity);
        assert_eq!(r_unity.kind.as_deref(), Some("program"));
        assert_eq!(r_unity.engine.as_deref(), Some("unity"));
        assert!(!r_unity.is_setup);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_and_corrupted_executables_never_panic() {
        let dir = std::env::temp_dir().join(format!("nfua-games-pe-chaos-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let good = build_minimal_pe(true, 2, b"overlay-bytes");
        let mut cases: Vec<Vec<u8>> = (0..good.len()).step_by(7).map(|n| good[..n].to_vec()).collect();
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        for _ in 0..200 {
            let mut c = good.clone();
            for _ in 0..8 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let i = (x as usize) % c.len();
                c[i] = (x >> 32) as u8;
            }
            cases.push(c);
        }
        cases.push(Vec::new());
        cases.push(b"MZ".to_vec());
        let path = dir.join("chaos.exe");
        let png = dir.join("chaos.png");
        for c in &cases {
            fs::write(&path, c).unwrap();
            let _ = PeFile::open(&path);
            let _ = inspect(&path);
            let _ = extract_icon_png(&path, &png);
        }
        let _ = inspect(&dir.join("missing.exe"));
        let _ = fs::remove_dir_all(&dir);
    }
}
