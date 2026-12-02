//! Host x86-64 ISA level detection & program CPU compatibility checks.
//!
//! 1:1 with `nfua-programs/cpucheck.py` + `nfua_common/cpu.py` + `nfua_common/elf.py`:
//! - Reads `/proc/cpuinfo` (respecting `EnvCtx` sysroot) and intersects `flags` across all CPUs.
//! - Computes psABI x86-64 level (`0` unknown/non-x86, `1` baseline, `2`, `3`, `4`).
//! - Parses `cpu-needs.toml` rules (`match`, `needs`, `source`) from system and user config paths.
//! - Reads 64-bit x86-64 ELF `GNU_PROPERTY_X86_ISA_1_NEEDED` notes on program start executables.

use crate::inventory::{EnvCtx, Program};
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const LEVEL_1: &[&str] = &["lm", "cmov", "cx8", "fpu", "fxsr", "mmx", "sse", "sse2"];
const LEVEL_2: &[&str] = &["cx16", "lahf_lm", "popcnt", "pni", "sse4_1", "sse4_2", "ssse3"];
const LEVEL_3: &[&str] = &[
    "avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm", "movbe", "xsave",
];
const LEVEL_4: &[&str] = &["avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"];

const HEADLINE: &[(&str, &str)] = &[
    ("avx512f", "AVX-512"),
    ("avx2", "AVX2"),
    ("avx", "AVX"),
    ("fma", "FMA3"),
    ("sse4_2", "SSE4.2"),
    ("sse4_1", "SSE4.1"),
    ("ssse3", "SSSE3"),
    ("popcnt", "POPCNT"),
];

const BIN_DIRS: &[&str] = &[
    "/usr/bin/",
    "/usr/sbin/",
    "/usr/games/",
    "/bin/",
    "/sbin/",
    "/usr/local/bin/",
];

const MAX_FILES: usize = 64;
const MAX_CPUINFO: usize = 4 * 1024 * 1024;

const PT_NOTE: u32 = 4;
const PT_GNU_PROPERTY: u32 = 0x6474_e553;
const NT_GNU_PROPERTY_TYPE_0: u32 = 5;
const GNU_PROPERTY_X86_ISA_1_NEEDED: u32 = 0xc000_8002;
const MAX_NOTES: u64 = 65_536;
const MAX_PHNUM: u16 = 512;

/// Return all `/proc/cpuinfo` flags required by x86-64-v`level` (levels 1..=level).
pub fn level_flags(level: u8) -> Vec<&'static str> {
    let mut out = Vec::new();
    if level >= 1 {
        out.extend_from_slice(LEVEL_1);
    }
    if level >= 2 {
        out.extend_from_slice(LEVEL_2);
    }
    if level >= 3 {
        out.extend_from_slice(LEVEL_3);
    }
    if level >= 4 {
        out.extend_from_slice(LEVEL_4);
    }
    out
}

/// Parse `/proc/cpuinfo` text and return the intersection of `flags` across all CPU blocks.
/// Returns `None` if no `flags:` lines are present (e.g. non-x86 or unreadable).
pub fn parse_cpu_flags(text: &str) -> Option<HashSet<String>> {
    let mut sets: Vec<HashSet<String>> = Vec::new();
    for blk in text.split("\n\n") {
        for line in blk.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim() == "flags" {
                    let s: HashSet<String> = v.split_whitespace().map(String::from).collect();
                    sets.push(s);
                    break;
                }
            }
        }
    }
    let mut iter = sets.into_iter();
    let mut acc = iter.next()?;
    for s in iter {
        acc.retain(|f| s.contains(f));
    }
    Some(acc)
}

/// Read `/proc/cpuinfo` under `ctx` sysroot and return common CPU flags across all cores.
pub fn read_cpu_flags(ctx: &EnvCtx) -> Option<HashSet<String>> {
    let path = ctx.sys_path("/proc/cpuinfo");
    let f = File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_CPUINFO as u64).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    parse_cpu_flags(&text)
}

/// Compute highest x86-64 psABI level (`0`..=`4`) satisfied by `flags`.
pub fn x86_level(flags: &HashSet<String>) -> u8 {
    if flags.is_empty() {
        return 0;
    }
    let levels: [&[&str]; 4] = [LEVEL_1, LEVEL_2, LEVEL_3, LEVEL_4];
    let mut lvl = 0u8;
    for (idx, req) in levels.iter().enumerate() {
        if req.iter().all(|f| flags.contains(*f)) {
            lvl = (idx + 1) as u8;
        } else {
            break;
        }
    }
    lvl
}

/// Parse a `needs` token from `cpu-needs.toml` into `(label, required_flags)`.
fn need_spec(raw: &str) -> Option<(&'static str, Vec<&'static str>)> {
    match raw.to_ascii_lowercase().as_str() {
        "avx" => Some(("AVX", vec!["avx"])),
        "avx2" => Some(("AVX2", vec!["avx2"])),
        "fma" => Some(("FMA3", vec!["fma"])),
        "avx512" => Some(("AVX-512", vec!["avx512f"])),
        "sse4.2" => Some(("SSE4.2", vec!["sse4_2"])),
        "x86-64-v2" => Some(("x86-64-v2", level_flags(2))),
        "x86-64-v3" => Some(("x86-64-v3", level_flags(3))),
        "x86-64-v4" => Some(("x86-64-v4", level_flags(4))),
        _ => None,
    }
}

fn headline_for(missing: &[&str], fallback: &str) -> String {
    for (flag, name) in HEADLINE {
        if missing.contains(flag) {
            return (*name).to_string();
        }
    }
    fallback.to_string()
}

/// A validated `[[program]]` entry from `cpu-needs.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedRule {
    pub matcher: String,
    pub needs: String,
    pub source: String,
    pub file: String,
}

fn unquote_toml_str(v: &str) -> Option<String> {
    let s = v.trim();
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            if c == '"' {
                return Some(out);
            }
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => out.push(other),
                    None => return None,
                }
            } else {
                out.push(c);
            }
        }
        None
    } else if let Some(rest) = s.strip_prefix('\'') {
        let end = rest.find('\'')?;
        Some(rest[..end].to_string())
    } else {
        None
    }
}

/// Parse `cpu-needs.toml` content into `(valid_rules, ignored_count)`.
pub fn parse_needs_toml(text: &str, file_label: &str) -> (Vec<NeedRule>, usize) {
    let mut rules = Vec::new();
    let mut ignored = 0usize;
    let mut in_program = false;
    let mut cur_match = String::new();
    let mut cur_needs = String::new();
    let mut cur_source = String::new();

    let flush = |in_prog: bool,
                 m: &mut String,
                 n: &mut String,
                 s: &mut String,
                 rules: &mut Vec<NeedRule>,
                 ignored: &mut usize| {
        if !in_prog {
            return;
        }
        let mm = m.trim().to_string();
        let nn = n.trim().to_ascii_lowercase();
        let ss = s.trim().to_string();
        m.clear();
        n.clear();
        s.clear();
        if mm.contains(':') && need_spec(&nn).is_some() && !ss.is_empty() {
            rules.push(NeedRule {
                matcher: mm,
                needs: nn,
                source: ss,
                file: file_label.to_string(),
            });
        } else {
            *ignored += 1;
        }
    };

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[program]]" || line.starts_with("[[program]] ") || line.starts_with("[[program]]#") {
            flush(
                in_program,
                &mut cur_match,
                &mut cur_needs,
                &mut cur_source,
                &mut rules,
                &mut ignored,
            );
            in_program = true;
            continue;
        }
        if line.starts_with('[') {
            flush(
                in_program,
                &mut cur_match,
                &mut cur_needs,
                &mut cur_source,
                &mut rules,
                &mut ignored,
            );
            in_program = false;
            continue;
        }
        if !in_program {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            if let Some(val) = unquote_toml_str(v) {
                match key {
                    "match" => cur_match = val,
                    "needs" => cur_needs = val,
                    "source" => cur_source = val,
                    _ => {}
                }
            }
        }
    }
    flush(
        in_program,
        &mut cur_match,
        &mut cur_needs,
        &mut cur_source,
        &mut rules,
        &mut ignored,
    );
    (rules, ignored)
}

/// Load `cpu-needs.toml` rules from the standard system & user config locations.
pub fn load_needs(ctx: &EnvCtx) -> (Vec<NeedRule>, usize) {
    let mut paths = Vec::new();
    if let Ok(extra) = env::var("NFUA_PROGRAMS_CPU_NEEDS") {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            paths.push(PathBuf::from(trimmed));
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("cpu-needs.toml"));
        }
    }
    paths.push(PathBuf::from(ctx.sys_path("/usr/share/nfua/programs/cpu-needs.toml")));
    paths.push(
        PathBuf::from(&ctx.xdg_config_home)
            .join("nfua")
            .join("programs")
            .join("cpu-needs.toml"),
    );
    load_needs_from_paths(&paths)
}

pub fn load_needs_from_paths(paths: &[PathBuf]) -> (Vec<NeedRule>, usize) {
    let mut all = Vec::new();
    let mut ignored = 0usize;
    let mut seen = HashSet::new();
    for p in paths {
        if !p.is_file() {
            continue;
        }
        let canon = fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        if !seen.insert(canon) {
            continue;
        }
        match fs::read_to_string(p) {
            Ok(txt) => {
                let label = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("cpu-needs.toml");
                let (mut r, ign) = parse_needs_toml(&txt, label);
                all.append(&mut r);
                ignored += ign;
            }
            Err(_) => ignored += 1,
        }
    }
    (all, ignored)
}

/// Simple case-insensitive `*` and `?` glob match.
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn names_of(p: &Program) -> Vec<String> {
    match p.kind.as_str() {
        "deb" => p
            .packages
            .iter()
            .map(|n| format!("deb:{}", n.split(':').next().unwrap_or(n)))
            .collect(),
        "appimage" | "folder" => {
            let base = Path::new(&p.path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if base.is_empty() {
                Vec::new()
            } else {
                vec![format!("{}:{base}", p.kind)]
            }
        }
        "steam" => p
            .extra
            .get("appid")
            .filter(|a| !a.is_empty())
            .map(|a| vec![format!("steam:{a}")])
            .unwrap_or_default(),
        "snap" | "flatpak" => vec![p.key.clone()],
        _ => Vec::new(),
    }
}

fn rule_matches(rule: &NeedRule, p: &Program) -> bool {
    let Some((kind, pat)) = rule.matcher.split_once(':') else {
        return false;
    };
    names_of(p).iter().any(|n| {
        n.split_once(':')
            .is_some_and(|(nk, nv)| nk.eq_ignore_ascii_case(kind) && glob_match_ci(pat, nv))
    })
}

/// Read the `GNU_PROPERTY_X86_ISA_1_NEEDED` level (`1`..=`4`) from an x86-64 ELF binary.
pub fn elf_isa_needed(path: &Path) -> Option<u8> {
    let meta = fs::metadata(path).ok()?;
    let size = meta.len();
    if size < 64 {
        return None;
    }
    let mut f = File::open(path).ok()?;
    elf_isa_needed_from_reader(&mut f, size)
}

pub fn elf_isa_needed_from_reader<R: Read + Seek>(r: &mut R, size: u64) -> Option<u8> {
    let mut hdr = [0u8; 64];
    r.read_exact(&mut hdr).ok()?;
    // ELF magic, 64-bit (class=2), little-endian (data=1), EM_X86_64 (62)
    if &hdr[0..4] != b"\x7fELF" || hdr[4] != 2 || hdr[5] != 1 {
        return None;
    }
    let e_machine = u16::from_le_bytes([hdr[18], hdr[19]]);
    if e_machine != 62 {
        return None;
    }
    let e_phoff = u64::from_le_bytes(hdr[32..40].try_into().ok()?);
    let e_phentsize = u16::from_le_bytes([hdr[54], hdr[55]]);
    let e_phnum = u16::from_le_bytes([hdr[56], hdr[57]]);
    if e_phentsize < 56 || e_phnum == 0 || e_phnum > MAX_PHNUM {
        return None;
    }
    let ph_total = (e_phentsize as u64).checked_mul(e_phnum as u64)?;
    if e_phoff.checked_add(ph_total)? > size {
        return None;
    }
    r.seek(SeekFrom::Start(e_phoff)).ok()?;
    let mut ph_buf = vec![0u8; ph_total as usize];
    r.read_exact(&mut ph_buf).ok()?;

    let mut segs: Vec<(bool, u64, u64)> = Vec::new();
    for i in 0..(e_phnum as usize) {
        let base = i * (e_phentsize as usize);
        let p_type = u32::from_le_bytes(ph_buf[base..base + 4].try_into().ok()?);
        let p_offset = u64::from_le_bytes(ph_buf[base + 8..base + 16].try_into().ok()?);
        let p_filesz = u64::from_le_bytes(ph_buf[base + 32..base + 40].try_into().ok()?);
        if (p_type == PT_NOTE || p_type == PT_GNU_PROPERTY)
            && p_filesz > 0
            && p_filesz <= MAX_NOTES
            && p_offset.checked_add(p_filesz).is_some_and(|end| end <= size)
        {
            segs.push((p_type != PT_GNU_PROPERTY, p_offset, p_filesz));
        }
    }
    segs.sort_by_key(|s| s.0);
    for (_, off, len) in segs {
        r.seek(SeekFrom::Start(off)).ok()?;
        let mut buf = vec![0u8; len as usize];
        if r.read_exact(&mut buf).is_ok() {
            if let Some(lvl) = parse_gnu_property_notes(&buf) {
                return Some(lvl);
            }
        }
    }
    None
}

fn parse_gnu_property_notes(buf: &[u8]) -> Option<u8> {
    let mut i = 0usize;
    while i + 12 <= buf.len() {
        let namesz = u32::from_le_bytes(buf[i..i + 4].try_into().ok()?) as usize;
        let descsz = u32::from_le_bytes(buf[i + 4..i + 8].try_into().ok()?) as usize;
        let ntype = u32::from_le_bytes(buf[i + 8..i + 12].try_into().ok()?);
        let name_at = i + 12;
        let desc_at = name_at.checked_add((namesz + 3) & !3)?;
        let nxt = desc_at.checked_add((descsz + 7) & !7)?;
        if desc_at.checked_add(descsz)? > buf.len() {
            return None;
        }
        if ntype == NT_GNU_PROPERTY_TYPE_0
            && name_at + namesz <= buf.len()
            && &buf[name_at..name_at + namesz] == b"GNU\0"
        {
            let mut j = desc_at;
            let end = desc_at + descsz;
            while j + 8 <= end {
                let pr_type = u32::from_le_bytes(buf[j..j + 4].try_into().ok()?);
                let pr_size = u32::from_le_bytes(buf[j + 4..j + 8].try_into().ok()?) as usize;
                if pr_type == GNU_PROPERTY_X86_ISA_1_NEEDED && pr_size >= 4 && j + 12 <= end {
                    let bits = u32::from_le_bytes(buf[j + 8..j + 12].try_into().ok()?);
                    let mut best = None;
                    for k in 0..4u8 {
                        if (bits & (1u32 << k)) != 0 {
                            best = Some(k + 1);
                        }
                    }
                    return best;
                }
                let step = 8usize.checked_add((pr_size + 7) & !7)?;
                j = j.checked_add(step)?;
            }
        }
        i = nxt.max(i + 12);
    }
    None
}

fn is_executable_file(p: &Path) -> bool {
    let Ok(meta) = fs::metadata(p) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn package_bin_files(ctx: &EnvCtx, pkg: &str) -> Vec<PathBuf> {
    let base = PathBuf::from(ctx.sys_path("/var/lib/dpkg/info"));
    let bare = pkg.split(':').next().unwrap_or(pkg);
    for cand in [pkg, bare] {
        let lp = base.join(format!("{cand}.list"));
        if let Ok(content) = fs::read_to_string(&lp) {
            return content
                .lines()
                .filter(|line| BIN_DIRS.iter().any(|d| line.starts_with(d)))
                .map(|line| PathBuf::from(ctx.sys_path(line)))
                .collect();
        }
    }
    Vec::new()
}

fn start_files(ctx: &EnvCtx, p: &Program) -> Vec<PathBuf> {
    let mut cands = Vec::new();
    if p.kind == "deb" {
        for pkg in &p.packages {
            cands.extend(package_bin_files(ctx, pkg));
        }
    } else if p.kind == "folder" && !p.path.is_empty() {
        let top = PathBuf::from(&p.path);
        for d in [top.clone(), top.join("bin")] {
            if let Ok(rd) = fs::read_dir(&d) {
                let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                entries.sort();
                cands.extend(entries);
            }
        }
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for c in cands {
        let real = fs::canonicalize(&c).unwrap_or(c);
        if real.to_string_lossy().contains("/glibc-hwcaps/") {
            continue;
        }
        if !is_executable_file(&real) || !seen.insert(real.clone()) {
            continue;
        }
        out.push(real);
        if out.len() >= MAX_FILES {
            break;
        }
    }
    out
}

/// Host processor ISA checker (read-only, thread-safe).
#[derive(Debug, Clone)]
pub struct CpuChecker {
    pub flags: Option<HashSet<String>>,
    pub level: u8,
    pub rules: Vec<NeedRule>,
}

impl CpuChecker {
    pub fn new(ctx: &EnvCtx) -> Self {
        let flags = read_cpu_flags(ctx);
        let level = flags.as_ref().map(x86_level).unwrap_or(0);
        let (rules, _ignored) = load_needs(ctx);
        Self {
            flags,
            level,
            rules,
        }
    }

    #[cfg(test)]
    pub fn with_flags_and_rules(flags: Option<HashSet<String>>, rules: Vec<NeedRule>) -> Self {
        let level = flags.as_ref().map(x86_level).unwrap_or(0);
        Self {
            flags,
            level,
            rules,
        }
    }

    /// Fast TOML-only check (safe to run synchronously during scan).
    pub fn gap_from_rules(&self, p: &Program) -> Option<String> {
        let flags = self.flags.as_ref()?;
        if p.system || p.kind == "shell" {
            return None;
        }
        for rule in &self.rules {
            if rule_matches(rule, p) {
                if let Some((label, req)) = need_spec(&rule.needs) {
                    let missing: Vec<&str> = req
                        .into_iter()
                        .filter(|f| !flags.contains(*f))
                        .collect();
                    if !missing.is_empty() {
                        let head = headline_for(&missing, label);
                        return Some(format!("needs {head}: this processor doesn't have it"));
                    }
                }
            }
        }
        None
    }

    /// Full check: `cpu-needs.toml` rules + ELF `GNU_PROPERTY_X86_ISA_1_NEEDED` on start files.
    pub fn gap(&self, ctx: &EnvCtx, p: &Program) -> Option<String> {
        if let Some(g) = self.gap_from_rules(p) {
            return Some(g);
        }
        let flags = self.flags.as_ref()?;
        if p.system || p.kind == "shell" || self.level >= 4 {
            return None;
        }
        for f in start_files(ctx, p) {
            if let Some(lvl) = elf_isa_needed(&f) {
                if lvl > 1 {
                    let req = level_flags(lvl);
                    let missing: Vec<&str> = req
                        .into_iter()
                        .filter(|fl| !flags.contains(*fl))
                        .collect();
                    if !missing.is_empty() {
                        let label = format!("x86-64-v{lvl}");
                        let head = headline_for(&missing, &label);
                        return Some(format!("needs {head}: this processor doesn't have it"));
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_v2_flags() -> HashSet<String> {
        level_flags(2).into_iter().map(String::from).collect()
    }

    #[test]
    fn cpu_flags_intersection_and_levels() {
        let v3_line = level_flags(3).join(" ");
        let v2_line = level_flags(2).join(" ");
        let cpuinfo = format!(
            "processor\t: 0\nflags\t\t: {v3_line}\n\nprocessor\t: 1\nflags\t\t: {v2_line}\n"
        );
        let flags = parse_cpu_flags(&cpuinfo).expect("parsed");
        // Intersection of v3 and v2 is v2
        assert_eq!(x86_level(&flags), 2);
        assert!(flags.contains("sse4_2"));
        assert!(!flags.contains("avx2"));

        let v4: HashSet<String> = level_flags(4).into_iter().map(String::from).collect();
        assert_eq!(x86_level(&v4), 4);
        assert_eq!(parse_cpu_flags("processor: 0\nmodel: arm\n"), None);
    }

    #[test]
    fn parse_needs_toml_validates_and_matches() {
        let toml = r#"
# comment
[[program]]
match = "appimage:example-*.AppImage"
needs = "avx2"
source = "https://example.org/reqs"

[[program]]
match = "deb:no-source"
needs = "avx2"

[[program]]
match = "deb:bad-need"
needs = "quantum"
source = "https://example.org"
"#;
        let (rules, ignored) = parse_needs_toml(toml, "cpu-needs.toml");
        assert_eq!(rules.len(), 1);
        assert_eq!(ignored, 2);

        let checker = CpuChecker::with_flags_and_rules(Some(make_v2_flags()), rules);
        let mut p = Program::new("appimage:/opt/example-2.0.AppImage", "appimage", "Example");
        p.path = "/opt/example-2.0.AppImage".to_string();
        let gap = checker.gap_from_rules(&p);
        assert_eq!(
            gap.as_deref(),
            Some("needs AVX2: this processor doesn't have it")
        );

        // On a v3 host, AVX2 is present -> no gap
        let v3: HashSet<String> = level_flags(3).into_iter().map(String::from).collect();
        let checker_v3 = CpuChecker::with_flags_and_rules(Some(v3), checker.rules);
        assert_eq!(checker_v3.gap_from_rules(&p), None);
    }

    #[test]
    fn elf_gnu_property_x86_isa_needed_parses_v3() {
        // Synthetic 64-bit LE EM_X86_64 ELF with 1 PT_GNU_PROPERTY segment at offset 128
        let mut buf = vec![0u8; 256];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // 64-bit
        buf[5] = 1; // little-endian
        buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        buf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff = 64
        buf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize = 56
        buf[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum = 1

        // Program header at 64..120
        buf[64..68].copy_from_slice(&PT_GNU_PROPERTY.to_le_bytes());
        buf[72..80].copy_from_slice(&128u64.to_le_bytes()); // p_offset = 128
        buf[96..104].copy_from_slice(&32u64.to_le_bytes()); // p_filesz = 32

        // Note at 128: namesz=4 ("GNU\0"), descsz=16, type=5
        buf[128..132].copy_from_slice(&4u32.to_le_bytes());
        buf[132..136].copy_from_slice(&16u32.to_le_bytes());
        buf[136..140].copy_from_slice(&NT_GNU_PROPERTY_TYPE_0.to_le_bytes());
        buf[140..144].copy_from_slice(b"GNU\0");
        // Property descriptor at 144: type=GNU_PROPERTY_X86_ISA_1_NEEDED, size=4, bits=0b0100 (v3)
        buf[144..148].copy_from_slice(&GNU_PROPERTY_X86_ISA_1_NEEDED.to_le_bytes());
        buf[148..152].copy_from_slice(&4u32.to_le_bytes());
        buf[152..156].copy_from_slice(&0x4u32.to_le_bytes());

        let mut cur = Cursor::new(buf);
        assert_eq!(elf_isa_needed_from_reader(&mut cur, 256), Some(3));
    }
}
