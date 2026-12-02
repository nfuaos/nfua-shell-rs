//! DaVinci Resolve (Free & Studio) guided setup module (`resolve_setup.py` parity).
//!
//! Zero redistribution of proprietary binaries: the user downloads the official Linux `.zip`
//! (or `.run`) installer locally and selects it in App Installer. This module:
//! - Inspects `.zip` archives (via pure-Rust ZIP central directory parsing, zip-slip protected)
//!   or direct `.run` installers to auto-detect Free vs Studio edition and version.
//! - Extracts the validated `.run` installer into a private `0700` staging directory and
//!   computes its SHA-256 checksum.
//! - Computes missing runtime & GPU-matched OpenCL packages (NVIDIA/AMD/Intel) so the UI can
//!   install them first and then invoke `io.github.nfuaos.Install1.InstallResolve`.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::catalog;
use crate::deb;
use crate::dpkg::InstalledPkg;

pub const MAX_ZIP_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_RUN_BYTES: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ResolveArchiveInfo {
    pub source_path: PathBuf,
    pub is_direct_run: bool,
    pub edition: String, // "Free" | "Studio"
    pub version: String,
    pub run_member: String,
    pub run_name: String,
    pub run_size: u64,
}

impl ResolveArchiveInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "ok": true,
            "zip_path": self.source_path.to_string_lossy(),
            "is_direct_run": self.is_direct_run,
            "edition": self.edition,
            "version": self.version,
            "run_member": self.run_member,
            "run_name": self.run_name,
            "run_size": self.run_size,
        })
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct StagedResolveInstaller {
    pub path: PathBuf,
    pub name: String,
    pub sha256: String,
    pub size: u64,
    pub edition: String,
    pub version: String,
    pub staging_dir: Option<PathBuf>,
}

/// Match `DaVinci_Resolve(?:_(Studio))?_([0-9][A-Za-z0-9._+-]*)_Linux.run`.
pub fn parse_run_filename(base: &str) -> Option<(bool, String)> {
    let rest = base.strip_prefix("DaVinci_Resolve_")?;
    let rest = rest.strip_suffix("_Linux.run")?;
    let (studio, ver) = if let Some(after) = rest.strip_prefix("Studio_") {
        (true, after)
    } else {
        (false, rest)
    };
    let b0 = ver.as_bytes().first().copied()?;
    if !b0.is_ascii_digit() {
        return None;
    }
    if !ver
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return None;
    }
    Some((studio, ver.to_string()))
}

struct ZipEntry {
    filename: String,
    uncompressed_size: u64,
    external_attr: u32,
}

fn read_u16_le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn read_u32_le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Pure-Rust ZIP central directory reader (supports ZIP32 and standard EOCD).
fn list_zip_entries(path: &Path) -> Result<Vec<ZipEntry>, String> {
    let mut f = File::open(path).map_err(|e| format!("cannot read zip file: {e}"))?;
    let len = f
        .metadata()
        .map_err(|e| format!("cannot stat zip file: {e}"))?
        .len();
    if len < 22 {
        return Err("selected file is not a valid .zip archive".to_string());
    }
    let tail_len = len.min(65535 + 22) as usize;
    f.seek(SeekFrom::Start(len - tail_len as u64))
        .map_err(|e| format!("cannot seek zip file: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail)
        .map_err(|e| format!("cannot read zip trailer: {e}"))?;

    // Find End of Central Directory signature 0x06054b50 from the end
    let mut eocd_pos = None;
    let mut i = tail.len().saturating_sub(22);
    loop {
        if &tail[i..i + 4] == b"PK\x05\x06" {
            let comment_len = read_u16_le(&tail, i + 20) as usize;
            if i + 22 + comment_len == tail.len() {
                eocd_pos = Some(i);
                break;
            }
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    let eocd = eocd_pos.ok_or_else(|| "selected file is not a valid .zip archive".to_string())?;
    let cd_size = read_u32_le(&tail, eocd + 12) as u64;
    let cd_offset = read_u32_le(&tail, eocd + 16) as u64;

    // Fallback to `unzip -Z1` if ZIP64 sentinel values are present
    if cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return list_zip_entries_via_unzip(path);
    }
    if cd_offset + cd_size > len || cd_size > 64 * 1024 * 1024 {
        return Err("zip archive is corrupted or unreadable".to_string());
    }
    f.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("cannot seek central directory: {e}"))?;
    let mut cd = vec![0u8; cd_size as usize];
    f.read_exact(&mut cd)
        .map_err(|e| format!("cannot read central directory: {e}"))?;

    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos + 46 <= cd.len() {
        if &cd[pos..pos + 4] != b"PK\x01\x02" {
            break;
        }
        let uncomp = read_u32_le(&cd, pos + 24) as u64;
        let name_len = read_u16_le(&cd, pos + 28) as usize;
        let extra_len = read_u16_le(&cd, pos + 30) as usize;
        let comment_len = read_u16_le(&cd, pos + 32) as usize;
        let ext_attr = read_u32_le(&cd, pos + 38);
        let name_end = pos + 46 + name_len;
        if name_end > cd.len() {
            return Err("zip archive is corrupted or unreadable".to_string());
        }
        let filename = String::from_utf8_lossy(&cd[pos + 46..name_end]).into_owned();
        entries.push(ZipEntry {
            filename,
            uncompressed_size: uncomp,
            external_attr: ext_attr,
        });
        pos = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

fn list_zip_entries_via_unzip(path: &Path) -> Result<Vec<ZipEntry>, String> {
    let out = Command::new("unzip")
        .args(["-Z1", &path.to_string_lossy()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot inspect ZIP64 archive (unzip unavailable): {e}"))?;
    if !out.status.success() {
        return Err("zip archive is corrupted or unreadable".to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| ZipEntry {
            filename: l.to_string(),
            uncompressed_size: 0,
            external_attr: 0,
        })
        .collect())
}

fn check_zip_member_safe(e: &ZipEntry) -> Result<(), String> {
    if e.filename.is_empty() || e.filename.contains('\0') || e.filename.contains('\\') {
        return Err(format!("unsafe archive entry '{}'", e.filename));
    }
    if e.filename.starts_with('/') {
        return Err(format!("unsafe absolute archive path '{}'", e.filename));
    }
    if e.filename.split('/').any(|p| p == "..") {
        return Err(format!("unsafe archive path traversal '{}'", e.filename));
    }
    let mode = (e.external_attr >> 16) & 0o170000;
    if mode == 0o120000 {
        return Err(format!("archive contains unsupported symbolic link '{}'", e.filename));
    }
    if e.uncompressed_size > MAX_RUN_BYTES {
        return Err(format!("archive entry '{}' exceeds size limit", e.filename));
    }
    Ok(())
}

/// Inspect a local DaVinci Resolve `.zip` archive or `.run` installer (never executes it).
pub fn inspect_archive(path: &Path) -> Result<ResolveArchiveInfo, String> {
    let meta = fs::metadata(path).map_err(|_| "selected file does not exist".to_string())?;
    if !meta.is_file() {
        return Err("selected file is not a regular file".to_string());
    }
    if meta.len() > MAX_ZIP_BYTES {
        return Err("file exceeds size limit".to_string());
    }
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let base_name = abs
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Direct `.run` installer support
    if let Some((studio, version)) = parse_run_filename(&base_name) {
        return Ok(ResolveArchiveInfo {
            source_path: abs,
            is_direct_run: true,
            edition: if studio { "Studio" } else { "Free" }.to_string(),
            version,
            run_member: base_name.clone(),
            run_name: base_name,
            run_size: meta.len(),
        });
    }

    let entries = list_zip_entries(&abs)?;
    if entries.is_empty() {
        return Err("zip archive is empty".to_string());
    }
    let mut matches = Vec::new();
    for e in &entries {
        check_zip_member_safe(e)?;
        if e.filename.ends_with('/') {
            continue;
        }
        let b = Path::new(&e.filename)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some((studio, ver)) = parse_run_filename(&b) {
            matches.push((e, b, studio, ver));
        }
    }
    if matches.is_empty() {
        return Err("no official DaVinci_Resolve_*_Linux.run installer was found inside the zip".to_string());
    }
    if matches.len() > 1 {
        return Err("zip archive contains multiple .run installers; expected exactly one".to_string());
    }
    let (entry, run_name, run_studio, version) = matches.remove(0);
    let zip_studio = base_name
        .to_ascii_lowercase()
        .contains("davinci_resolve_studio_");
    let edition = if run_studio || zip_studio {
        "Studio"
    } else {
        "Free"
    }
    .to_string();

    Ok(ResolveArchiveInfo {
        source_path: abs,
        is_direct_run: false,
        edition,
        version,
        run_member: entry.filename.clone(),
        run_name,
        run_size: entry.uncompressed_size,
    })
}

/// Safely extract the validated `.run` installer from a `.zip` (or copy a direct `.run`)
/// into a private `0700` staging directory and compute its SHA-256 checksum.
pub fn extract_installer(
    src_path: &Path,
    dest_dir: Option<&Path>,
) -> Result<StagedResolveInstaller, String> {
    let info = inspect_archive(src_path)?;
    let base_dir = match dest_dir {
        Some(d) => d.to_path_buf(),
        None => paths::xdg_base(XdgKind::Cache).join("nfua/install/downloads/resolve"),
    };
    fs::create_dir_all(&base_dir)
        .map_err(|e| format!("could not create resolve staging base: {e}"))?;
    let _ = fs::set_permissions(&base_dir, fs::Permissions::from_mode(0o700));
    let stage_dir = base_dir.join(format!("resolve-stage-{}-{}", std::process::id(), deb::new_token()));
    fs::create_dir_all(&stage_dir)
        .map_err(|e| format!("could not create resolve staging dir: {e}"))?;
    let _ = fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o700));
    let out_path = stage_dir.join(&info.run_name);

    let res = (|| -> Result<StagedResolveInstaller, String> {
        if info.is_direct_run {
            fs::copy(&info.source_path, &out_path)
                .map_err(|e| format!("could not stage installer: {e}"))?;
        } else {
            // Stream single validated member with `unzip -p` directly to `out_path` (zero path traversal)
            let out_file = File::create(&out_path)
                .map_err(|e| format!("could not create staged installer: {e}"))?;
            let status = Command::new("unzip")
                .args([
                    "-p",
                    &info.source_path.to_string_lossy(),
                    &info.run_member,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::from(out_file))
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("could not run unzip: {e}"))?;
            if !status.status.success() {
                let err = String::from_utf8_lossy(&status.stderr).trim().to_string();
                return Err(if err.is_empty() {
                    "failed to extract DaVinci Resolve installer from zip".to_string()
                } else {
                    err
                });
            }
        }
        let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(0o700));
        let (size, sha256) = deb::sha256_file(&out_path)?;
        if size == 0 {
            return Err("extracted installer is empty".to_string());
        }
        Ok(StagedResolveInstaller {
            path: fs::canonicalize(&out_path).unwrap_or(out_path),
            name: info.run_name,
            sha256,
            size,
            edition: info.edition,
            version: info.version,
            staging_dir: Some(stage_dir.clone()),
        })
    })();

    if res.is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    res
}

/// Build the full `--resolve [ZIP_PATH] --json` output matching `resolve_setup.plan_install()`.
pub fn plan_install_json(
    zip_path: Option<&Path>,
    inst: &std::collections::HashMap<String, InstalledPkg>,
) -> Result<Value, String> {
    let st = catalog::resolve_status(inst);
    let mut doc = st.to_json();
    let archive_val = match zip_path {
        Some(p) => inspect_archive(p)?.to_json(),
        None => Value::Null,
    };
    if let Value::Object(ref mut m) = doc {
        m.insert("archive".to_string(), archive_val);
    }
    Ok(doc)
}
