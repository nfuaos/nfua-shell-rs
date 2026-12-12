//! Minimal PE/COFF reader and section appender for EFI images (PE32 and PE32+).
//!
//! Enough to turn the systemd EFI stub into a unified kernel image: new sections go after the
//! stub's last section, each at the next `SectionAlignment` boundary in memory and the next
//! `FileAlignment` boundary in the file; `NumberOfSections`, `SizeOfImage`,
//! `SizeOfInitializedData` and `CheckSum` are updated, and the stub's signature (certificate
//! table) is dropped because it no longer covers the image.

use std::fmt;

/// `IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ`
pub const SCN_DATA_READ: u32 = 0x4000_0040;
/// `IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_READ` (the embedded kernel; old EFI-handover kernels run in place)
pub const SCN_CODE_READ: u32 = 0x4000_0020;
/// `IMAGE_DLLCHARACTERISTICS_NX_COMPAT`
pub const DLL_NX_COMPAT: u16 = 0x0100;
/// `IMAGE_SUBSYSTEM_EFI_APPLICATION`
pub const SUBSYSTEM_EFI_APPLICATION: u16 = 10;
/// `IMAGE_FILE_MACHINE_AMD64`
pub const MACHINE_AMD64: u16 = 0x8664;
/// `IMAGE_SCN_CNT_CODE`, `IMAGE_SCN_CNT_INITIALIZED_DATA`
pub const SCN_CNT_CODE: u32 = 0x20;
pub const SCN_CNT_INITIALIZED_DATA: u32 = 0x40;
/// `IMAGE_SCN_MEM_EXECUTE`, `IMAGE_SCN_MEM_WRITE`
pub const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
pub const SCN_MEM_WRITE: u32 = 0x8000_0000;
/// Largest image this tool writes: PE32+ limits the image size to 2 GiB (PE/COFF specification,
/// optional header), and the file is never larger than the image.
pub const MAX_IMAGE: u64 = 0x8000_0000;
const SECTION_HEADER_LEN: usize = 40;
const DIR_SECURITY: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeError(pub String);

impl fmt::Display for PeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PeError {}

fn err<T>(s: impl Into<String>) -> Result<T, PeError> {
    Err(PeError(s.into()))
}

fn rd16(d: &[u8], o: usize) -> Result<u16, PeError> {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).ok_or_else(|| PeError(format!("truncated at {o:#x}")))
}

fn rd32(d: &[u8], o: usize) -> Result<u32, PeError> {
    d.get(o..o + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| PeError(format!("truncated at {o:#x}")))
}

fn wr16(d: &mut [u8], o: usize, v: u16) {
    d[o..o + 2].copy_from_slice(&v.to_le_bytes());
}

fn wr32(d: &mut [u8], o: usize, v: u32) {
    d[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

pub fn align_up(v: u64, a: u64) -> u64 {
    if a <= 1 {
        v
    } else {
        v.div_ceil(a) * a
    }
}

/// [`align_up`] that reports overflow instead of wrapping.
pub fn checked_align_up(v: u64, a: u64) -> Option<u64> {
    if a <= 1 {
        Some(v)
    } else {
        v.div_ceil(a).checked_mul(a)
    }
}

/// PE/COFF alignment rules: powers of two, `FileAlignment` 512 to 64 KiB and not above
/// `SectionAlignment`; below the page size both must be equal.
pub fn check_alignment(section_alignment: u32, file_alignment: u32) -> Result<(), PeError> {
    let (sa, fa) = (section_alignment, file_alignment);
    let ok = sa.is_power_of_two() && fa.is_power_of_two() && (512..=0x1_0000).contains(&fa) && fa <= sa && (sa >= 0x1000 || fa == sa);
    if ok {
        Ok(())
    } else {
        err(format!("bad alignment (section {sa:#x}, file {fa:#x})"))
    }
}

/// One section header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub virtual_size: u32,
    pub virtual_address: u32,
    pub size_of_raw_data: u32,
    pub pointer_to_raw_data: u32,
    pub characteristics: u32,
}

impl Section {
    /// Bytes of the section as loaded (`VirtualSize` bytes, clipped to the raw data).
    pub fn data<'a>(&self, image: &'a [u8]) -> &'a [u8] {
        let start = self.pointer_to_raw_data as usize;
        let len = self.virtual_size.min(self.size_of_raw_data) as usize;
        start.checked_add(len).and_then(|end| image.get(start..end)).unwrap_or(&[])
    }
}

/// Parsed headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeInfo {
    pub pe32_plus: bool,
    pub machine: u16,
    pub subsystem: u16,
    pub dll_characteristics: u16,
    pub coff_off: usize,
    pub opt_off: usize,
    pub sect_off: usize,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub size_of_initialized_data: u32,
    pub size_of_code: u32,
    /// COFF symbol table (`PointerToSymbolTable`, `NumberOfSymbols`); zero in EFI images.
    pub symbol_table: (u32, u32),
    pub checksum: u32,
    /// File offset of the `CheckSum` field.
    pub checksum_off: usize,
    /// File offset of the security data directory entry (`None` when the table is too short).
    pub security_dir_off: Option<usize>,
    pub security_dir: (u32, u32),
    pub sections: Vec<Section>,
}

impl PeInfo {
    pub fn section(&self, name: &str) -> Option<&Section> {
        self.sections.iter().find(|s| s.name == name)
    }

    /// File offset just past the last section's raw data.
    pub fn raw_end(&self) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.size_of_raw_data > 0)
            .map(|s| u64::from(s.pointer_to_raw_data) + u64::from(s.size_of_raw_data))
            .max()
            .unwrap_or(u64::from(self.size_of_headers))
    }

    /// Memory offset just past the last section.
    pub fn virtual_end(&self) -> u64 {
        self.sections
            .iter()
            .map(|s| u64::from(s.virtual_address) + u64::from(s.virtual_size.max(s.size_of_raw_data)))
            .max()
            .unwrap_or(u64::from(self.size_of_headers))
    }
}

/// Parse the DOS, COFF and optional headers and the section table, checking every offset.
pub fn parse(d: &[u8]) -> Result<PeInfo, PeError> {
    if d.len() < 0x40 || &d[..2] != b"MZ" {
        return err("not a PE image (no MZ header)");
    }
    let pe = rd32(d, 0x3c)? as usize;
    if d.get(pe..pe + 4) != Some(b"PE\0\0") {
        return err("not a PE image (no PE signature)");
    }
    let coff = pe + 4;
    let machine = rd16(d, coff)?;
    let nsec = rd16(d, coff + 2)? as usize;
    let opt_size = rd16(d, coff + 16)? as usize;
    let opt = coff + 20;
    let magic = rd16(d, opt)?;
    let pe32_plus = match magic {
        0x20b => true,
        0x10b => false,
        m => return err(format!("unknown optional header magic {m:#x}")),
    };
    let symbol_table = (rd32(d, coff + 8)?, rd32(d, coff + 12)?);
    let size_of_code = rd32(d, opt + 4)?;
    let size_of_initialized_data = rd32(d, opt + 8)?;
    let section_alignment = rd32(d, opt + 32)?;
    let file_alignment = rd32(d, opt + 36)?;
    let size_of_image = rd32(d, opt + 56)?;
    let size_of_headers = rd32(d, opt + 60)?;
    let checksum_off = opt + 64;
    let checksum = rd32(d, checksum_off)?;
    let subsystem = rd16(d, opt + 68)?;
    let dll_characteristics = rd16(d, opt + 70)?;
    let (nrva_off, dd_off) = if pe32_plus { (opt + 108, opt + 112) } else { (opt + 92, opt + 96) };
    if nrva_off + 4 > opt + opt_size {
        return err("optional header too short");
    }
    let nrva = rd32(d, nrva_off)? as usize;
    let security_dir_off = (nrva > DIR_SECURITY && dd_off + (DIR_SECURITY + 1) * 8 <= opt + opt_size)
        .then_some(dd_off + DIR_SECURITY * 8);
    let security_dir = match security_dir_off {
        Some(o) => (rd32(d, o)?, rd32(d, o + 4)?),
        None => (0, 0),
    };
    if !section_alignment.is_power_of_two() || !file_alignment.is_power_of_two() || file_alignment > section_alignment {
        return err(format!("bad alignment (section {section_alignment:#x}, file {file_alignment:#x})"));
    }
    let sect_off = opt + opt_size;
    if sect_off + nsec * SECTION_HEADER_LEN > d.len() {
        return err("section table past end of file");
    }
    let mut sections = Vec::with_capacity(nsec);
    for i in 0..nsec {
        let o = sect_off + i * SECTION_HEADER_LEN;
        let raw_name = &d[o..o + 8];
        let end = raw_name.iter().position(|&b| b == 0).unwrap_or(8);
        let s = Section {
            name: String::from_utf8_lossy(&raw_name[..end]).into_owned(),
            virtual_size: rd32(d, o + 8)?,
            virtual_address: rd32(d, o + 12)?,
            size_of_raw_data: rd32(d, o + 16)?,
            pointer_to_raw_data: rd32(d, o + 20)?,
            characteristics: rd32(d, o + 36)?,
        };
        if s.size_of_raw_data > 0 && u64::from(s.pointer_to_raw_data) + u64::from(s.size_of_raw_data) > d.len() as u64 {
            return err(format!("section {} raw data past end of file", s.name));
        }
        sections.push(s);
    }
    Ok(PeInfo {
        pe32_plus,
        machine,
        subsystem,
        dll_characteristics,
        coff_off: coff,
        opt_off: opt,
        sect_off,
        section_alignment,
        file_alignment,
        size_of_image,
        size_of_headers,
        size_of_initialized_data,
        size_of_code,
        symbol_table,
        checksum,
        checksum_off,
        security_dir_off,
        security_dir,
        sections,
    })
}

/// The image carries an Authenticode signature: a certificate table (security directory) of
/// at least one `WIN_CERTIFICATE` header, inside the file. Says nothing about who signed it; the
/// firmware or shim decides that.
pub fn has_signature(d: &[u8]) -> bool {
    match parse(d) {
        Ok(i) => {
            let (off, len) = i.security_dir;
            off != 0 && len >= 8 && u64::from(off) + u64::from(len) <= d.len() as u64
        }
        Err(_) => false,
    }
}

/// The PE image checksum (`CheckSumMappedFile`): 16-bit one's-complement-style sum of the file
/// with the `CheckSum` field counted as zero, folded, plus the file length.
pub fn checksum(d: &[u8], checksum_off: usize) -> u32 {
    let mut sum: u64 = 0;
    let mut i = 0;
    while i < d.len() {
        let w = if i + 1 < d.len() { u16::from_le_bytes([d[i], d[i + 1]]) } else { u16::from(d[i]) };
        if !(i >= checksum_off && i < checksum_off + 4) {
            sum += u64::from(w);
            sum = (sum & 0xffff) + (sum >> 16);
        }
        i += 2;
    }
    sum = (sum & 0xffff) + (sum >> 16);
    (sum as u32).wrapping_add(d.len() as u32)
}

/// Replace the contents of an existing section in place (the new data must fit in its raw
/// size); `VirtualSize` becomes the new length, the rest of the raw area is zeroed.
pub fn replace_section(img: &mut [u8], name: &str, data: &[u8]) -> Result<(), PeError> {
    let info = parse(img)?;
    let Some(idx) = info.sections.iter().position(|s| s.name == name) else {
        return err(format!("no section {name}"));
    };
    let s = &info.sections[idx];
    if data.len() > s.size_of_raw_data as usize {
        return err(format!("{name}: {} bytes do not fit in {}", data.len(), s.size_of_raw_data));
    }
    let start = s.pointer_to_raw_data as usize;
    let end = start + s.size_of_raw_data as usize;
    img[start..start + data.len()].copy_from_slice(data);
    img[start + data.len()..end].fill(0);
    wr32(img, info.sect_off + idx * SECTION_HEADER_LEN + 8, data.len() as u32);
    Ok(())
}

/// A section to append.
#[derive(Debug, Clone, Copy)]
pub struct NewSection<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
    /// Section flags ([`SCN_DATA_READ`] or [`SCN_CODE_READ`]).
    pub characteristics: u32,
}

impl<'a> NewSection<'a> {
    pub fn data(name: &'a str, data: &'a [u8]) -> Self {
        NewSection { name, data, characteristics: SCN_DATA_READ }
    }
}

/// Where one appended section goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub virtual_address: u32,
    pub virtual_size: u32,
    pub pointer_to_raw_data: u32,
    pub size_of_raw_data: u32,
}

/// The complete layout of an image with sections appended, worked out before any byte is
/// allocated or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Bytes of the stub that are kept (headers and section data; any overlay is dropped).
    pub keep: usize,
    pub size_of_headers: u32,
    pub sections: Vec<Placement>,
    /// Length of the finished file.
    pub file_len: usize,
    pub size_of_image: u32,
}

fn too_big<T>(what: &str) -> Result<T, PeError> {
    err(format!("{what} does not fit in a {} GiB image", MAX_IMAGE >> 30))
}

/// Lay out `lens` (section names and lengths, in order) after the stub's sections, with checked 64-bit
/// arithmetic: every raw and virtual end, padded to its alignment, must stay within
/// [`MAX_IMAGE`], so `SizeOfImage` and every offset fit in 32 bits without wrapping.
pub fn plan_layout(stub: &[u8], info: &PeInfo, lens: &[(&str, u64)]) -> Result<Layout, PeError> {
    check_alignment(info.section_alignment, info.file_alignment).map_err(|e| PeError(format!("stub: {e}")))?;
    let fa = u64::from(info.file_alignment);
    let sa = u64::from(info.section_alignment);
    let total = info.sections.len() + lens.len();
    if total > 96 {
        return err("too many sections");
    }
    // Section headers: in the declared header area, or in zeroed, aligned slack up to the first
    // section (then SizeOfHeaders grows to cover it).
    let old_table_end = info.sect_off + info.sections.len() * SECTION_HEADER_LEN;
    let table_end = info.sect_off + total * SECTION_HEADER_LEN;
    let first_raw = info.sections.iter().filter(|s| s.size_of_raw_data > 0).map(|s| u64::from(s.pointer_to_raw_data)).min();
    let first_va = info.sections.iter().map(|s| u64::from(s.virtual_address)).min();
    let need_headers = checked_align_up(table_end as u64, fa).ok_or_else(|| PeError("header size overflow".into()))?;
    let mut size_of_headers = u64::from(info.size_of_headers);
    let slack_ok = stub.get(old_table_end..table_end).is_some_and(|b| b.iter().all(|&x| x == 0));
    let room = need_headers <= first_raw.unwrap_or(u64::MAX) && need_headers <= first_va.unwrap_or(u64::MAX) && need_headers <= stub.len() as u64;
    if !slack_ok || !room {
        return err(format!(
            "no room for {} more section headers (headers end at {:#x}, need {table_end:#x})",
            lens.len(),
            info.size_of_headers
        ));
    }
    size_of_headers = size_of_headers.max(need_headers);
    let keep = info.raw_end().max(size_of_headers);
    if keep > stub.len() as u64 {
        return err("stub: section data past the end of the file");
    }
    let virtual_end = info.virtual_end().max(u64::from(info.size_of_image)).max(size_of_headers);
    let mut next_raw = checked_align_up(keep, fa).filter(|v| *v <= MAX_IMAGE).map_or_else(|| too_big("the stub"), Ok)?;
    let mut next_va = checked_align_up(virtual_end, sa).filter(|v| *v <= MAX_IMAGE).map_or_else(|| too_big("the stub"), Ok)?;
    let mut sections = Vec::with_capacity(lens.len());
    for &(name, len) in lens {
        let what = format!("section {name}");
        if len == 0 || len > MAX_IMAGE {
            return if len == 0 { err(format!("{what} is empty")) } else { too_big(&what) };
        }
        let raw_size = checked_align_up(len, fa);
        let raw_end = raw_size.and_then(|r| next_raw.checked_add(r)).filter(|e| *e <= MAX_IMAGE);
        let va_end = next_va.checked_add(len).and_then(|e| checked_align_up(e, sa)).filter(|e| *e <= MAX_IMAGE);
        let (Some(raw_size), Some(raw_end), Some(va_end)) = (raw_size, raw_end, va_end) else {
            return too_big(&what);
        };
        // all four values are <= MAX_IMAGE (2 GiB), so the narrowing below is exact
        sections.push(Placement {
            virtual_address: next_va as u32,
            virtual_size: len as u32,
            pointer_to_raw_data: next_raw as u32,
            size_of_raw_data: raw_size as u32,
        });
        next_raw = raw_end;
        next_va = va_end;
    }
    if next_va > MAX_IMAGE || next_raw > MAX_IMAGE || size_of_headers > MAX_IMAGE {
        return too_big("the image");
    }
    let file_len = usize::try_from(next_raw).map_err(|_| PeError("image too large for this computer".into()))?;
    Ok(Layout { keep: keep as usize, size_of_headers: size_of_headers as u32, sections, file_len, size_of_image: next_va as u32 })
}

/// `SizeOfCode` and `SizeOfInitializedData` from the section table: the file-aligned raw sizes
/// of the code and of the initialized-data sections.
pub fn aggregate_sizes(sections: &[Section]) -> (u32, u32) {
    let sum = |flag: u32| -> u32 {
        let t: u64 = sections.iter().filter(|s| s.characteristics & flag != 0).map(|s| u64::from(s.size_of_raw_data)).sum();
        u32::try_from(t).unwrap_or(u32::MAX)
    };
    (sum(SCN_CNT_CODE), sum(SCN_CNT_INITIALIZED_DATA))
}

/// Append `new` sections (in order) to an EFI image and return the new file.
///
/// Layout as systemd's `ukify`: each section at the next `SectionAlignment` boundary after the
/// previous one, raw data at the next `FileAlignment` boundary. The whole layout is checked
/// first ([`plan_layout`]); `SizeOfCode` and `SizeOfInitializedData` are recomputed from the
/// section flags, a COFF symbol table in the dropped overlay is cleared, `clear_dll` bits are
/// cleared in `DllCharacteristics` (e.g. NX_COMPAT when the embedded kernel lacks it), and the
/// checksum is recomputed. The result passes [`verify`].
pub fn append_sections(stub: &[u8], new: &[NewSection<'_>]) -> Result<Vec<u8>, PeError> {
    append_sections_with(stub, new, 0)
}

pub fn append_sections_with(stub: &[u8], new: &[NewSection<'_>], clear_dll: u16) -> Result<Vec<u8>, PeError> {
    let info = parse(stub)?;
    for s in new {
        if s.name.is_empty() || s.name.len() > 8 || !s.name.is_ascii() {
            return err(format!("section name {:?} must be 1 to 8 ASCII bytes", s.name));
        }
        if s.data.is_empty() {
            return err(format!("section {} is empty", s.name));
        }
        if info.section(s.name).is_some() || new.iter().filter(|o| o.name == s.name).count() > 1 {
            return err(format!("section {} already exists", s.name));
        }
    }
    let lens: Vec<(&str, u64)> = new.iter().map(|s| (s.name, s.data.len() as u64)).collect();
    let lay = plan_layout(stub, &info, &lens)?;
    // Keep headers + section data, drop any trailing overlay (the certificate table).
    let mut out = Vec::with_capacity(lay.file_len);
    out.extend_from_slice(&stub[..lay.keep]);
    for (i, (s, p)) in new.iter().zip(&lay.sections).enumerate() {
        out.resize(p.pointer_to_raw_data as usize, 0);
        out.extend_from_slice(s.data);
        out.resize(p.pointer_to_raw_data as usize + p.size_of_raw_data as usize, 0);
        let o = info.sect_off + (info.sections.len() + i) * SECTION_HEADER_LEN;
        let mut name = [0u8; 8];
        name[..s.name.len()].copy_from_slice(s.name.as_bytes());
        out[o..o + 8].copy_from_slice(&name);
        wr32(&mut out, o + 8, p.virtual_size);
        wr32(&mut out, o + 12, p.virtual_address);
        wr32(&mut out, o + 16, p.size_of_raw_data);
        wr32(&mut out, o + 20, p.pointer_to_raw_data);
        out[o + 24..o + 36].fill(0); // relocations / line numbers
        wr32(&mut out, o + 36, s.characteristics);
    }
    debug_assert_eq!(out.len(), lay.file_len);
    let total = info.sections.len() + new.len();
    wr16(&mut out, info.coff_off + 2, total as u16);
    wr32(&mut out, info.opt_off + 56, lay.size_of_image);
    wr32(&mut out, info.opt_off + 60, lay.size_of_headers);
    // a COFF symbol table that lived in the dropped overlay is gone
    let (sym_ptr, _) = info.symbol_table;
    if sym_ptr != 0 && sym_ptr as usize >= lay.keep {
        wr32(&mut out, info.coff_off + 8, 0);
        wr32(&mut out, info.coff_off + 12, 0);
    }
    if clear_dll != 0 {
        wr16(&mut out, info.opt_off + 70, info.dll_characteristics & !clear_dll);
    }
    if let Some(o) = info.security_dir_off {
        wr32(&mut out, o, 0);
        wr32(&mut out, o + 4, 0);
    }
    let all = parse(&out)?;
    let (code, init) = aggregate_sizes(&all.sections);
    wr32(&mut out, info.opt_off + 4, code);
    wr32(&mut out, info.opt_off + 8, init);
    wr32(&mut out, info.checksum_off, 0);
    let sum = checksum(&out, info.checksum_off);
    wr32(&mut out, info.checksum_off, sum);
    verify(&out)?;
    Ok(out)
}

/// Structural checks on a finished image: alignment rules, headers before the first section,
/// sections sorted, non-overlapping, aligned, inside the file and inside `SizeOfImage`, the
/// image within [`MAX_IMAGE`], no stale symbol table, and the checksum correct when non-zero.
pub fn verify(d: &[u8]) -> Result<PeInfo, PeError> {
    let info = parse(d)?;
    check_alignment(info.section_alignment, info.file_alignment)?;
    let fa = info.file_alignment;
    let sa = info.section_alignment;
    if u64::from(info.size_of_image) > MAX_IMAGE || d.len() as u64 > MAX_IMAGE {
        return too_big("the image");
    }
    if info.size_of_headers % fa != 0 {
        return err("SizeOfHeaders not file-aligned");
    }
    if (info.sect_off + info.sections.len() * SECTION_HEADER_LEN) as u64 > u64::from(info.size_of_headers) {
        return err("section table past SizeOfHeaders");
    }
    let mut prev_va_end = u64::from(info.size_of_headers);
    let mut prev_raw_end = u64::from(info.size_of_headers);
    for s in &info.sections {
        if s.virtual_address % sa != 0 {
            return err(format!("{}: virtual address {:#x} not section-aligned", s.name, s.virtual_address));
        }
        if u64::from(s.virtual_address) < prev_va_end {
            return err(format!("{}: overlaps the headers or the previous section in memory", s.name));
        }
        prev_va_end = u64::from(s.virtual_address) + u64::from(s.virtual_size.max(s.size_of_raw_data));
        if s.size_of_raw_data > 0 {
            if s.pointer_to_raw_data % fa != 0 || s.size_of_raw_data % fa != 0 {
                return err(format!("{}: raw data not file-aligned", s.name));
            }
            if u64::from(s.pointer_to_raw_data) < prev_raw_end {
                return err(format!("{}: overlaps the headers or the previous section in the file", s.name));
            }
            prev_raw_end = u64::from(s.pointer_to_raw_data) + u64::from(s.size_of_raw_data);
        }
    }
    let covered = checked_align_up(prev_va_end, u64::from(sa)).unwrap_or(u64::MAX);
    if u64::from(info.size_of_image) < covered || info.size_of_image % sa != 0 {
        return err(format!("SizeOfImage {:#x} does not cover the sections", info.size_of_image));
    }
    let (sym_ptr, nsym) = info.symbol_table;
    if sym_ptr != 0 && u64::from(sym_ptr) + u64::from(nsym) * 18 > d.len() as u64 {
        return err("COFF symbol table past the end of the file");
    }
    if info.checksum != 0 && info.checksum != checksum(d, info.checksum_off) {
        return err("checksum mismatch");
    }
    Ok(info)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A small but structurally real PE32+ EFI application: `.text`, `.data`, `.reloc`.
    pub fn fake_stub(with_cert: bool) -> Vec<u8> {
        let fa = 0x200usize;
        let sa = 0x1000u32;
        let headers = 0x400usize;
        let mut d = vec![0u8; headers];
        d[..2].copy_from_slice(b"MZ");
        d[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        d[0x80..0x84].copy_from_slice(b"PE\0\0");
        let coff = 0x84;
        wr16(&mut d, coff, 0x8664);
        wr16(&mut d, coff + 2, 3);
        wr16(&mut d, coff + 16, 240);
        wr16(&mut d, coff + 18, 0x22e);
        let opt = coff + 20;
        wr16(&mut d, opt, 0x20b);
        wr32(&mut d, opt + 4, 0x200); // SizeOfCode
        wr32(&mut d, opt + 8, 0x400); // SizeOfInitializedData
        wr32(&mut d, opt + 16, 0x1000); // entry
        wr32(&mut d, opt + 32, sa);
        wr32(&mut d, opt + 36, fa as u32);
        wr32(&mut d, opt + 56, 0x4000);
        wr32(&mut d, opt + 60, headers as u32);
        wr16(&mut d, opt + 68, SUBSYSTEM_EFI_APPLICATION);
        wr32(&mut d, opt + 108, 16);
        let sect = opt + 240;
        let secs: [(&[u8], u32, u32, u32); 3] = [(b".text", 0x1000, 0x180, 0x6000_0020), (b".data", 0x2000, 0x40, 0xc000_0040), (b".reloc", 0x3000, 0x0c, 0x4200_0040)];
        let mut raw = headers;
        for (i, (n, va, vs, ch)) in secs.iter().enumerate() {
            let o = sect + i * 40;
            d[o..o + n.len()].copy_from_slice(n);
            wr32(&mut d, o + 8, *vs);
            wr32(&mut d, o + 12, *va);
            wr32(&mut d, o + 16, fa as u32);
            wr32(&mut d, o + 20, raw as u32);
            wr32(&mut d, o + 36, *ch);
            raw += fa;
        }
        d.resize(raw, 0);
        for (i, b) in d[headers..].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        if with_cert {
            let cert_off = d.len();
            d.extend_from_slice(&[0xCC; 0x48]);
            let dd = opt + 112 + DIR_SECURITY * 8;
            wr32(&mut d, dd, cert_off as u32);
            wr32(&mut d, dd + 4, 0x48);
        }
        d
    }

    /// Independent checksum (the 32-bit dword variant): must agree with [`checksum`].
    fn checksum_dword(d: &[u8], off: usize) -> u32 {
        let mut buf = d.to_vec();
        buf[off..off + 4].fill(0);
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
        let mut sum: u64 = 0;
        for c in buf.as_chunks::<4>().0 {
            sum += u64::from(u32::from_le_bytes(*c));
            sum = (sum & 0xffff_ffff) + (sum >> 32);
        }
        sum = (sum & 0xffff) + (sum >> 16);
        sum += sum >> 16;
        sum &= 0xffff;
        (sum + d.len() as u64) as u32
    }

    #[test]
    fn checksum_matches_the_dword_algorithm() {
        for n in [0usize, 1, 2, 3, 77, 1000, 4097] {
            let d: Vec<u8> = (0..n + 0x100).map(|i| (i * 131 % 256) as u8).collect();
            assert_eq!(checksum(&d, 0x40), checksum_dword(&d, 0x40), "len {}", d.len());
        }
        let ff = vec![0xffu8; 4096];
        assert_eq!(checksum(&ff, 0x40), checksum_dword(&ff, 0x40));
    }

    #[test]
    fn parses_the_fake_stub() {
        let s = fake_stub(false);
        let i = parse(&s).unwrap();
        assert!(i.pe32_plus);
        assert_eq!(i.subsystem, SUBSYSTEM_EFI_APPLICATION);
        assert_eq!(i.sections.len(), 3);
        assert_eq!(i.section(".reloc").unwrap().virtual_address, 0x3000);
        assert_eq!(i.raw_end(), 0x400 + 3 * 0x200);
        verify(&s).unwrap();
    }

    #[test]
    fn appends_aligned_sections_and_round_trips() {
        let stub = fake_stub(true);
        let linux: Vec<u8> = (0..5000u32).map(|i| (i % 7) as u8).collect();
        let out = append_sections(
            &stub,
            &[
                NewSection::data(".osrel", b"ID=nfua\n"),
                NewSection::data(".cmdline", b"quiet"),
                NewSection::data(".linux", &linux),
            ],
        )
        .unwrap();
        let i = verify(&out).unwrap();
        assert_eq!(i.sections.len(), 6);
        let names: Vec<&str> = i.sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [".text", ".data", ".reloc", ".osrel", ".cmdline", ".linux"]);
        let os = i.section(".osrel").unwrap();
        assert_eq!(os.virtual_address, 0x4000);
        assert_eq!(os.pointer_to_raw_data, 0xa00);
        assert_eq!(os.characteristics, SCN_DATA_READ);
        assert_eq!(os.data(&out), b"ID=nfua\n");
        assert_eq!(i.section(".cmdline").unwrap().virtual_address, 0x5000);
        let lx = i.section(".linux").unwrap();
        assert_eq!(lx.virtual_address, 0x6000);
        assert_eq!(lx.virtual_size, 5000);
        assert_eq!(lx.size_of_raw_data, 0x1400);
        assert_eq!(lx.data(&out), &linux[..]);
        assert_eq!(i.size_of_image, 0x6000 + 0x2000);
        // aggregates recomputed from the section flags and file-aligned sizes
        assert_eq!(i.size_of_code, 0x200, ".text");
        assert_eq!(i.size_of_initialized_data, 0x200 + 0x200 + 0x200 + 0x200 + 0x1400, ".data .reloc .osrel .cmdline .linux");
        assert_eq!(i.security_dir, (0, 0), "stub signature dropped");
        assert_eq!(out.len(), 0xa00 + 0x200 + 0x200 + 0x1400, "no overlay left");
        assert_ne!(i.checksum, 0);
        assert_eq!(i.checksum, checksum_dword(&out, i.checksum_off));
        // the stub's own bytes are untouched
        assert_eq!(&out[0x400..0xa00], &stub[0x400..0xa00]);
    }

    #[test]
    fn refuses_bad_input() {
        let stub = fake_stub(false);
        assert!(append_sections(&stub, &[NewSection::data(".text", b"x")]).is_err());
        assert!(append_sections(&stub, &[NewSection::data(".toolongname", b"x")]).is_err());
        assert!(append_sections(&stub, &[NewSection::data(".a", b"")]).is_err());
        assert!(append_sections(&stub, &[NewSection::data(".a", b"1"), NewSection::data(".a", b"2")]).is_err());
        assert!(parse(b"MZ").is_err());
        assert!(parse(&[0u8; 512]).is_err());
        // no header room: 0x400 bytes of headers hold the 3 stub headers + at most 12 more
        let names: Vec<String> = (0..13).map(|i| format!(".s{i}")).collect();
        let many: Vec<NewSection> = names.iter().map(|n| NewSection::data(n, b"z")).collect();
        assert!(append_sections(&stub, &many[..12]).is_ok());
        let e = append_sections(&stub, &many).unwrap_err();
        assert!(e.0.contains("no room"), "{e}");
        // corrupted checksum is detected
        let mut out = append_sections(&stub, &[NewSection::data(".a", b"1")]).unwrap();
        let i = parse(&out).unwrap();
        out[i.checksum_off] ^= 1;
        assert!(verify(&out).is_err());
    }

    #[test]
    fn layout_never_wraps_size_of_image() {
        let stub = fake_stub(false);
        let info = parse(&stub).unwrap();
        // a section whose aligned end is exactly 4 GiB used to wrap SizeOfImage to 0; it is
        // refused before anything is allocated (only lengths are passed)
        let room = (1u64 << 32) - 0x4000;
        for len in [room, room - 1, room - 0xfff, u64::from(u32::MAX), 1 << 40, u64::MAX] {
            let e = plan_layout(&stub, &info, &[(".linux", len)]).unwrap_err();
            assert!(e.0.contains("does not fit"), "{len:#x}: {e}");
        }
        // the 2 GiB PE32+ image limit, exactly
        let max_len = MAX_IMAGE - 0x4000;
        let l = plan_layout(&stub, &info, &[(".linux", max_len)]).unwrap();
        assert_eq!(u64::from(l.size_of_image), MAX_IMAGE);
        assert!(plan_layout(&stub, &info, &[(".linux", max_len + 1)]).is_err());
        assert!(plan_layout(&stub, &info, &[(".a", max_len), (".b", 1)]).is_err(), "the sum counts too");
        // a stub that already claims a huge image
        let mut big = stub.clone();
        big[0x84 + 20 + 56..0x84 + 20 + 60].copy_from_slice(&0xffff_f000u32.to_le_bytes());
        let bi = parse(&big).unwrap();
        assert!(plan_layout(&big, &bi, &[(".a", 1)]).is_err());
        // checked alignment never overflows
        assert_eq!(checked_align_up(u64::MAX, 0x1000), None);
        assert_eq!(checked_align_up(0x1001, 0x1000), Some(0x2000));
    }

    #[test]
    fn alignment_rules() {
        assert!(check_alignment(0x1000, 0x200).is_ok());
        assert!(check_alignment(0x200, 0x200).is_ok(), "below page size: equal");
        assert!(check_alignment(0x400, 0x200).is_err(), "below page size and different");
        assert!(check_alignment(0x1000, 0x100).is_err(), "FileAlignment under 512");
        assert!(check_alignment(0x1000, 0x2000).is_err(), "FileAlignment above SectionAlignment");
        assert!(check_alignment(0x1000, 0x300).is_err(), "not a power of two");
        assert!(check_alignment(0x20000, 0x20000).is_err(), "FileAlignment above 64 KiB");
    }

    #[test]
    fn header_slack_is_used_and_symbol_table_cleared() {
        // SizeOfHeaders 0x200 holds the 3 stub headers + 0 more; the zeroed slack up to the
        // first section (0x400) takes the new ones, and SizeOfHeaders grows to cover them
        let mut stub = fake_stub(true);
        let opt = 0x84 + 20;
        stub[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes());
        // a COFF symbol table pointing into the certificate overlay
        let cert = u32::from_le_bytes(stub[opt + 112 + 32..opt + 112 + 36].try_into().unwrap());
        stub[0x84 + 8..0x84 + 12].copy_from_slice(&cert.to_le_bytes());
        stub[0x84 + 12..0x84 + 16].copy_from_slice(&2u32.to_le_bytes());
        let out = append_sections(&stub, &[NewSection::data(".osrel", b"ID=x\n"), NewSection::data(".linux", b"MZ")]).unwrap();
        let i = verify(&out).unwrap();
        assert_eq!(i.size_of_headers, 0x400);
        assert_eq!(i.symbol_table, (0, 0), "pointer into the dropped overlay cleared");
        // non-zero bytes in the slack are somebody's data: refused
        let mut dirty = stub.clone();
        dirty[0x84 + 20 + 240 + 3 * 40 + 5] = 0x42;
        assert!(append_sections(&dirty, &[NewSection::data(".osrel", b"x")]).unwrap_err().0.contains("no room"));
        // verify catches a section table that runs past SizeOfHeaders
        let mut short = out.clone();
        short[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes());
        let o = parse(&short).unwrap().checksum_off;
        short[o..o + 4].fill(0);
        assert!(verify(&short).is_err());
    }
}
