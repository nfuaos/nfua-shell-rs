//! Pure-Rust partition shrink planner for dual-boot installation (`ShrinkAndInstallAlong`).
//!
//! Computes MiB-aligned shrink bounds (`min_existing_bytes`, `min_nfua_bytes`), validates safety
//! invariants, and builds exact `ntfsresize` / `e2fsck -f` + `resize2fs` / `sfdisk` command plans
//! without ever touching real disks in unit tests.

use crate::plan::{GIB, MIN_ROOT_PART_BYTES};
use crate::probe::{disk_of_partition, partition_number, DiskInfo, PartInfo, LINUX_PARTTYPE};
use serde::{Deserialize, Serialize};

/// Binary mebibyte (`1024 * 1024`).
pub const MIB: u64 = 1024 * 1024;
/// Minimum source partition size eligible for dual-boot shrinking (40 GiB).
pub const MIN_SHRINK_SOURCE_BYTES: u64 = 40 * GIB;
/// Minimum floor size preserved for the existing OS partition after shrinking (16 GiB).
pub const MIN_EXISTING_FLOOR_BYTES: u64 = 16 * GIB;
/// Minimum space required for the new NFUA OS partition (20 GiB).
pub const MIN_NFUA_BYTES: u64 = 20 * GIB;

/// Supported resizable filesystem types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShrinkFs {
    Ntfs,
    Ext4,
}

impl ShrinkFs {
    /// Identify a resizable filesystem from `lsblk` `FSTYPE`.
    pub fn from_fstype(fstype: &str) -> Option<Self> {
        match fstype.trim().to_ascii_lowercase().as_str() {
            "ntfs" | "ntfs3" => Some(Self::Ntfs),
            "ext4" => Some(Self::Ext4),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ntfs => "ntfs",
            Self::Ext4 => "ext4",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Ntfs => "NTFS",
            Self::Ext4 => "ext4",
        }
    }
}

/// Quick-snap presets for the dual-boot split slider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShrinkPreset {
    Balanced,
    MaxNfua,
    CompactNfua,
}

/// Safe MiB-aligned resize bounds for an eligible partition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShrinkBounds {
    pub source_part: String,
    pub fs_type: ShrinkFs,
    pub old_size_bytes: u64,
    pub old_aligned_bytes: u64,
    pub used_bytes: u64,
    pub min_existing_bytes: u64,
    pub min_nfua_bytes: u64,
    pub max_nfua_bytes: u64,
}

impl ShrinkBounds {
    /// Clamp `desired_nfua_bytes` into `[min_nfua_bytes, max_nfua_bytes]` aligned to MiB.
    pub fn clamp_nfua(&self, desired_nfua_bytes: u64) -> u64 {
        let aligned = align_nearest_mib(desired_nfua_bytes);
        aligned.clamp(self.min_nfua_bytes, self.max_nfua_bytes)
    }

    /// Compute the MiB-aligned NFUA allocation for a quick-snap preset.
    pub fn preset_nfua(&self, preset: ShrinkPreset) -> u64 {
        match preset {
            ShrinkPreset::CompactNfua => self.min_nfua_bytes,
            ShrinkPreset::MaxNfua => self.max_nfua_bytes,
            ShrinkPreset::Balanced => {
                let mid = self.min_nfua_bytes + (self.max_nfua_bytes - self.min_nfua_bytes) / 2;
                align_down_mib(mid).clamp(self.min_nfua_bytes, self.max_nfua_bytes)
            }
        }
    }

    /// Existing partition size corresponding to `nfua_alloc_bytes`.
    pub fn existing_for_nfua(&self, nfua_alloc_bytes: u64) -> u64 {
        let clamped = self.clamp_nfua(nfua_alloc_bytes);
        self.old_aligned_bytes.saturating_sub(clamped)
    }

    /// Identify whether `nfua_alloc_bytes` matches a quick-snap preset (within 1 MiB).
    pub fn active_preset(&self, nfua_alloc_bytes: u64) -> Option<ShrinkPreset> {
        [ShrinkPreset::Balanced, ShrinkPreset::MaxNfua, ShrinkPreset::CompactNfua]
            .into_iter()
            .find(|&p| self.preset_nfua(p).abs_diff(nfua_alloc_bytes) <= MIB)
    }
}

/// Complete validated MiB-aligned shrink & dual-boot plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShrinkPlan {
    pub source_part: String,
    pub fs_type: ShrinkFs,
    pub old_size_bytes: u64,
    pub new_existing_bytes: u64,
    pub nfua_alloc_bytes: u64,
    pub resize_cmd_preview: Vec<String>,
}

/// Align `bytes` down to an exact MiB boundary.
pub const fn align_down_mib(bytes: u64) -> u64 {
    (bytes / MIB) * MIB
}

/// Align `bytes` up to an exact MiB boundary (saturating on overflow).
pub const fn align_up_mib(bytes: u64) -> u64 {
    bytes.div_ceil(MIB).saturating_mul(MIB)
}

/// Align `bytes` to the nearest MiB boundary.
pub const fn align_nearest_mib(bytes: u64) -> u64 {
    bytes.saturating_add(MIB / 2) / MIB * MIB
}

/// Safe minimum size for the existing partition: `used_bytes + 10% safety buffer`, at least
/// `16 GiB`, rounded up to an exact MiB boundary.
pub fn min_existing_bytes(used_bytes: u64) -> u64 {
    let buffered = used_bytes.saturating_add(used_bytes.div_ceil(10));
    align_up_mib(buffered.max(MIN_EXISTING_FLOOR_BYTES))
}

/// Bytes consumed by rounding the end of an unaligned partition up to the next 1 MiB boundary
/// (using 512-byte sectors from `lsblk START`). Returns `0` when already 1 MiB-aligned or unknown.
pub fn start_sector_alignment_padding_bytes(start_sector_512: Option<u64>) -> u64 {
    const MIB_SECS_512: u64 = MIB / 512;
    let Some(start) = start_sector_512 else {
        return 0;
    };
    let rem = start % MIB_SECS_512;
    if rem == 0 {
        0
    } else {
        (MIB_SECS_512 - rem) * 512
    }
}

/// Compute safe resize bounds for `part`, rejecting ineligible partitions.
pub fn shrink_bounds(part: &PartInfo) -> Result<ShrinkBounds, String> {
    if part.is_esp {
        return Err(format!("EFI System Partition {} cannot be shrunk", part.path));
    }
    if let Some(m) = &part.mountpoint {
        return Err(format!("Partition {} is currently mounted at {m}; unmount it first", part.path));
    }
    if !part.active_holders.is_empty() {
        return Err(format!(
            "Partition {} is in use by active device mapping(s) ({}); close them first",
            part.path,
            part.active_holders.join(", ")
        ));
    }
    let fs_type = ShrinkFs::from_fstype(&part.fstype).ok_or_else(|| {
        format!(
            "Partition {} has filesystem {:?}; only NTFS and ext4 can be shrunk automatically",
            part.path, part.fstype
        )
    })?;
    if part.size_bytes < MIN_SHRINK_SOURCE_BYTES {
        return Err(format!(
            "Partition {} is {:.1} GiB; at least {:.1} GiB is required to shrink",
            part.path,
            part.size_bytes as f64 / GIB as f64,
            MIN_SHRINK_SOURCE_BYTES as f64 / GIB as f64
        ));
    }
    let used_bytes = part.used_bytes.ok_or_else(|| {
        format!(
            "Used space on {} ({}) is unknown; cannot safely shrink without probing free space",
            part.path,
            fs_type.display_label()
        )
    })?;
    if used_bytes > part.size_bytes {
        return Err(format!(
            "Partition {} reports more used space ({used_bytes} B) than its size ({} B)",
            part.path, part.size_bytes
        ));
    }
    let free_headroom = part.size_bytes.saturating_sub(used_bytes);
    if free_headroom < MIN_NFUA_BYTES {
        return Err(format!(
            "Partition {} has only {:.1} GiB free; at least {:.1} GiB free headroom is required",
            part.path,
            free_headroom as f64 / GIB as f64,
            MIN_NFUA_BYTES as f64 / GIB as f64
        ));
    }
    let align_pad = start_sector_alignment_padding_bytes(part.start_sector);
    let old_aligned_bytes = align_down_mib(part.size_bytes.saturating_sub(align_pad));
    let min_existing = min_existing_bytes(used_bytes);
    if old_aligned_bytes < min_existing.saturating_add(MIN_NFUA_BYTES) {
        return Err(format!(
            "Partition {} needs {:.1} GiB (used + 10% buffer) plus {:.1} GiB for NFUA OS",
            part.path,
            min_existing as f64 / GIB as f64,
            MIN_NFUA_BYTES as f64 / GIB as f64
        ));
    }
    let max_nfua_bytes = align_down_mib(old_aligned_bytes - min_existing);
    Ok(ShrinkBounds {
        source_part: part.path.clone(),
        fs_type,
        old_size_bytes: part.size_bytes,
        old_aligned_bytes,
        used_bytes,
        min_existing_bytes: min_existing,
        min_nfua_bytes: MIN_NFUA_BYTES,
        max_nfua_bytes,
    })
}

/// True when `part` can be shrunk safely to allocate at least `20 GiB` for NFUA OS.
pub fn is_shrink_eligible(part: &PartInfo) -> bool {
    shrink_bounds(part).is_ok()
}

/// Build the preview command sequence for shrinking `source_part` and creating the NFUA OS
/// partition on its parent disk.
pub fn build_resize_cmd_preview(
    source_part: &str,
    fs_type: ShrinkFs,
    new_existing_bytes: u64,
    nfua_alloc_bytes: u64,
) -> Vec<String> {
    let new_mib = new_existing_bytes / MIB;
    let nfua_mib = nfua_alloc_bytes / MIB;
    let disk = disk_of_partition(source_part).unwrap_or_else(|| "<disk>".into());
    let num = partition_number(source_part).map_or_else(|| "<part>".into(), |n| n.to_string());
    let mut cmds = match fs_type {
        ShrinkFs::Ntfs => vec![
            format!("ntfsresize --no-action --size {new_mib}Mi {source_part}"),
            format!("ntfsresize --force --size {new_mib}Mi {source_part}"),
        ],
        ShrinkFs::Ext4 => vec![
            format!("e2fsck -f -p {source_part}"),
            format!("resize2fs {source_part} {new_mib}M"),
        ],
    };
    cmds.push(format!(
        "sfdisk --no-reread {disk}  # atomically shrink partition {num} to {new_mib}MiB and add {nfua_mib}MiB NFUA OS partition"
    ));
    cmds
}

/// Validate and construct an exact MiB-aligned [`ShrinkPlan`] given `desired_nfua_bytes`.
///
/// Strictly rejects allocations below `20 GiB` or shrinks that would leave the existing
/// partition smaller than `used + 10% buffer` (or `16 GiB`).
pub fn shrink_plan(part: &PartInfo, desired_nfua_bytes: u64) -> Result<ShrinkPlan, String> {
    let bounds = shrink_bounds(part)?;
    let nfua_alloc_bytes = align_down_mib(desired_nfua_bytes);
    if nfua_alloc_bytes < bounds.min_nfua_bytes {
        return Err(format!(
            "NFUA OS allocation ({:.1} GiB) is below the minimum {:.1} GiB",
            nfua_alloc_bytes as f64 / GIB as f64,
            bounds.min_nfua_bytes as f64 / GIB as f64
        ));
    }
    let Some(new_existing_bytes) = bounds.old_aligned_bytes.checked_sub(nfua_alloc_bytes) else {
        return Err(format!(
            "NFUA OS allocation ({:.1} GiB) exceeds partition {} ({:.1} GiB)",
            nfua_alloc_bytes as f64 / GIB as f64,
            part.path,
            bounds.old_aligned_bytes as f64 / GIB as f64
        ));
    };
    shrink_plan_exact(part, new_existing_bytes, nfua_alloc_bytes)
}

/// Validate and construct a [`ShrinkPlan`] from explicit `new_existing_bytes` and
/// `nfua_alloc_bytes` (used by `validate_plan` and `runner`).
pub fn shrink_plan_exact(
    part: &PartInfo,
    new_existing_bytes: u64,
    nfua_alloc_bytes: u64,
) -> Result<ShrinkPlan, String> {
    let bounds = shrink_bounds(part)?;
    if !new_existing_bytes.is_multiple_of(MIB) || !nfua_alloc_bytes.is_multiple_of(MIB) {
        return Err("Shrink sizes must be exact 1 MiB multiples".into());
    }
    if nfua_alloc_bytes < bounds.min_nfua_bytes {
        return Err(format!(
            "NFUA OS allocation ({:.1} GiB) must be at least {:.1} GiB",
            nfua_alloc_bytes as f64 / GIB as f64,
            bounds.min_nfua_bytes as f64 / GIB as f64
        ));
    }
    if new_existing_bytes < bounds.min_existing_bytes {
        return Err(format!(
            "Existing partition {} cannot shrink to {:.1} GiB (minimum safe size is {:.1} GiB)",
            part.path,
            new_existing_bytes as f64 / GIB as f64,
            bounds.min_existing_bytes as f64 / GIB as f64
        ));
    }
    let total = new_existing_bytes
        .checked_add(nfua_alloc_bytes)
        .ok_or_else(|| "Partition size sum overflow".to_string())?;
    if total > bounds.old_aligned_bytes {
        return Err(format!(
            "Shrunk size ({:.1} GiB) + NFUA OS ({:.1} GiB) exceeds partition {} ({:.1} GiB)",
            new_existing_bytes as f64 / GIB as f64,
            nfua_alloc_bytes as f64 / GIB as f64,
            part.path,
            bounds.old_aligned_bytes as f64 / GIB as f64
        ));
    }
    Ok(ShrinkPlan {
        source_part: part.path.clone(),
        fs_type: bounds.fs_type,
        old_size_bytes: part.size_bytes,
        new_existing_bytes,
        nfua_alloc_bytes,
        resize_cmd_preview: build_resize_cmd_preview(
            &part.path,
            bounds.fs_type,
            new_existing_bytes,
            nfua_alloc_bytes,
        ),
    })
}

/// Lowest unused partition number (`1..`) on `disk` (matching `sfdisk --append`).
pub fn next_unused_part_num(disk: &DiskInfo) -> u32 {
    let used: Vec<u32> = disk.partitions.iter().filter_map(|p| partition_number(&p.path)).collect();
    (1u32..).find(|n| !used.contains(n)).unwrap_or(1)
}

/// True when MBR `parttype` identifies an extended container partition (`0x05`, `0x0f`, `0x85`).
pub fn is_extended_mbr_parttype(parttype: &str) -> bool {
    matches!(
        parttype.trim().to_ascii_lowercase().as_str(),
        "0x5" | "0x05" | "0xf" | "0x0f" | "0x85" | "5" | "f" | "85"
    )
}

/// Pre-flight MBR (`dos`) checks before shrinking `part` to create a new NFUA OS partition:
/// - Refuses shrinking logical partitions (`>= 5`) on MBR.
/// - Refuses 4-primary MBR disks when all 4 primary slots (`1..=4`) are already used (even when
///   one is an extended container, since space freed after a shrunk primary sits outside the
///   extended partition and cannot take a 5th primary slot; matches `compute_shrink_sfdisk_geom`).
pub fn check_mbr_shrink_eligibility(disk: &DiskInfo, part: &PartInfo, _nfua_alloc_bytes: u64) -> Result<(), String> {
    if !disk.pttype.eq_ignore_ascii_case("dos") {
        return Ok(());
    }
    if partition_number(&part.path).is_some_and(|n| n >= 5) {
        return Err(format!(
            "Cannot shrink logical partition {} on MBR disk {}: shrink a primary partition or convert to GPT",
            part.path, disk.path
        ));
    }
    let primaries = disk
        .partitions
        .iter()
        .filter(|q| partition_number(&q.path).is_some_and(|n| (1..=4).contains(&n)))
        .count();
    if primaries >= 4 {
        return Err(format!(
            "Cannot create a new partition on MBR disk {}: all 4 primary partition slots are already used",
            disk.path
        ));
    }
    Ok(())
}

fn default_sectorsize() -> u64 {
    512
}

/// One partition entry from `sfdisk -J`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SfdiskPart {
    pub node: String,
    pub start: u64,
    pub size: u64,
    #[serde(default, rename = "type")]
    pub parttype: String,
}

/// Partition table metadata returned by `sfdisk -J`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SfdiskTable {
    pub label: String,
    #[serde(default)]
    pub firstlba: u64,
    #[serde(default)]
    pub lastlba: u64,
    #[serde(default = "default_sectorsize")]
    pub sectorsize: u64,
    #[serde(default)]
    pub partitions: Vec<SfdiskPart>,
}

/// Parse `sfdisk -J` JSON output.
pub fn parse_sfdisk_json(json: &str) -> Result<SfdiskTable, String> {
    #[derive(Deserialize)]
    struct Wrap {
        partitiontable: SfdiskTable,
    }
    let w: Wrap = serde_json::from_str(json).map_err(|e| format!("sfdisk -J parse: {e}"))?;
    Ok(w.partitiontable)
}

/// Exact sector geometry for shrinking `source_part` and placing the new NFUA OS partition right
/// after it on an exact 1 MiB boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShrinkSfdiskGeom {
    pub sectorsize: u64,
    pub new_existing_sectors: u64,
    pub new_start_sector: u64,
    pub create_sectors: u64,
    pub create_mib: u64,
    pub is_gpt: bool,
}

/// Compute explicit 1 MiB-aligned `start=<sector>` and exact requested size after the shrunk
/// partition, refusing to silently create a partition smaller than requested or below minimum.
pub fn compute_shrink_sfdisk_geom(
    table: &SfdiskTable,
    source_part: &str,
    new_existing_bytes: u64,
    nfua_alloc_bytes: u64,
) -> Result<ShrinkSfdiskGeom, String> {
    let sectorsize = table.sectorsize.max(512);
    if !MIB.is_multiple_of(sectorsize) {
        return Err(format!("Unsupported disk sector size {sectorsize}"));
    }
    let mib_secs = MIB / sectorsize;
    let src = table
        .partitions
        .iter()
        .find(|p| p.node == source_part)
        .ok_or_else(|| format!("Partition {source_part} not found in sfdisk table"))?;

    let is_dos = table.label.eq_ignore_ascii_case("dos");
    let is_gpt = table.label.eq_ignore_ascii_case("gpt");
    if is_dos {
        if partition_number(&src.node).is_some_and(|n| n >= 5) {
            return Err(format!(
                "Cannot shrink logical partition {} on MBR disk automatically",
                src.node
            ));
        }
        let primaries = table
            .partitions
            .iter()
            .filter(|p| partition_number(&p.node).is_some_and(|n| (1..=4).contains(&n)))
            .count();
        if primaries >= 4 {
            return Err("MBR disk already has 4 primary partitions; cannot place new partition after shrunk source".into());
        }
    }

    let new_existing_sectors = new_existing_bytes / sectorsize;
    if new_existing_sectors > src.size {
        return Err(format!(
            "Target shrunk size ({new_existing_sectors} sectors) exceeds {} size ({} sectors)",
            src.node, src.size
        ));
    }
    let shrunk_end = src.start + new_existing_sectors;
    let new_start_sector = shrunk_end.div_ceil(mib_secs) * mib_secs;
    let src_orig_end = src.start + src.size;

    // Never collide with an existing partition following `src` or the GPT backup header.
    let next_start = table
        .partitions
        .iter()
        .filter(|p| p.node != src.node && p.start >= src_orig_end)
        .map(|p| p.start)
        .min()
        .unwrap_or(u64::MAX);
    if let Some(overlap) = table
        .partitions
        .iter()
        .find(|p| p.node != src.node && p.start > src.start && p.start < src_orig_end && !is_extended_mbr_parttype(&p.parttype))
    {
        return Err(format!("Overlapping partition {} detected after {}", overlap.node, src.node));
    }
    let last_usable = if is_gpt && table.lastlba > 0 { table.lastlba + 1 } else { u64::MAX };
    let end_limit = src_orig_end.min(next_start).min(last_usable);
    let avail_secs = end_limit.saturating_sub(new_start_sector);
    let avail_mib = avail_secs / mib_secs;
    let req_mib = nfua_alloc_bytes / MIB;

    if avail_mib < req_mib || avail_mib * MIB < MIN_NFUA_BYTES || avail_mib * MIB < MIN_ROOT_PART_BYTES {
        return Err(format!(
            "Insufficient aligned space after shrinking {}: {} MiB available at sector {new_start_sector}, {} MiB requested (minimum {} MiB)",
            src.node, avail_mib, req_mib, MIN_NFUA_BYTES / MIB
        ));
    }
    let create_mib = req_mib;
    let create_sectors = create_mib * mib_secs;

    Ok(ShrinkSfdiskGeom {
        sectorsize,
        new_existing_sectors,
        new_start_sector,
        create_sectors,
        create_mib,
        is_gpt,
    })
}

fn replace_unquoted_size(line: &str, new_sectors: u64) -> Option<String> {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes && line[i..].starts_with("size=") {
            // Ensure token boundary (`start=..., size=...` or start of fields)
            let prev_ok = i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b',' | b':');
            if prev_ok {
                let mut j = i + 5;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let digits_start = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > digits_start {
                    return Some(format!("{}size={}{}", &line[..i], new_sectors, &line[j..]));
                }
            }
        }
        i += 1;
    }
    None
}

/// Rewrite an `sfdisk -d` dump into a `--no-act` simulation script that shrinks `source_part` and
/// appends the new NFUA OS partition at `geom.new_start_sector`.
pub fn build_sfdisk_noact_script(dump: &str, source_part: &str, geom: &ShrinkSfdiskGeom) -> Result<String, String> {
    let mut out = Vec::new();
    let mut matched = false;
    for raw in dump.lines() {
        let trimmed = raw.trim_start();
        let is_src = trimmed
            .strip_prefix(source_part)
            .is_some_and(|rest| rest.starts_with(':') || rest.starts_with(" :"));
        if is_src {
            let replaced = replace_unquoted_size(raw, geom.new_existing_sectors)
                .ok_or_else(|| format!("Could not locate size= field for {source_part} in sfdisk dump"))?;
            out.push(replaced);
            matched = true;
        } else {
            out.push(raw.to_string());
        }
    }
    if !matched {
        return Err(format!("Partition {source_part} missing from sfdisk -d output"));
    }
    if geom.is_gpt {
        out.push(format!(
            "start={}, size={}, type={}, name=\"NFUA OS\"",
            geom.new_start_sector,
            geom.create_sectors,
            LINUX_PARTTYPE.to_ascii_uppercase()
        ));
    } else {
        out.push(format!(
            "start={}, size={}, type=83",
            geom.new_start_sector, geom.create_sectors
        ));
    }
    Ok(out.join("\n") + "\n")
}

/// Verify `sfdisk --no-act` output actually created one more partition and did not hit MBR's
/// `"All partitions used."` silent no-op.
pub fn verify_sfdisk_noact_output(stdout: &str, expected_old_count: usize) -> Result<(), String> {
    if stdout.contains("All partitions used") {
        return Err("Partition table rejected new partition: All partitions used".into());
    }
    let created = stdout.lines().filter(|l| l.contains("Created a new partition")).count();
    if created != expected_old_count + 1 {
        return Err(format!(
            "sfdisk --no-act created {created} partitions, expected {} (old {expected_old_count} + 1)",
            expected_old_count + 1
        ));
    }
    Ok(())
}

/// Locate the newly created partition device path from `sfdisk -J` before/after snapshots.
/// Requires an exact, unambiguous match on start sector, sector count, and (when provided)
/// partition number; never blindly falls back to an unrelated unfamiliar partition node.
pub fn find_new_sfdisk_partition(
    before: &SfdiskTable,
    after: &SfdiskTable,
    new_start_sector: u64,
    expected_sectors: u64,
    expected_part_num: Option<u32>,
) -> Option<String> {
    let old_nodes: std::collections::HashSet<&str> = before.partitions.iter().map(|p| p.node.as_str()).collect();
    let matches: Vec<&SfdiskPart> = after
        .partitions
        .iter()
        .filter(|p| !old_nodes.contains(p.node.as_str()))
        .filter(|p| p.start == new_start_sector && p.size == expected_sectors)
        .filter(|p| match expected_part_num {
            Some(want) => partition_number(&p.node) == Some(want),
            None => partition_number(&p.node).is_some(),
        })
        .collect();
    if matches.len() == 1 {
        Some(matches[0].node.clone())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_part(path: &str, fstype: &str, size_gib: u64, used_gib: Option<u64>) -> PartInfo {
        PartInfo {
            path: path.into(),
            name: path.trim_start_matches("/dev/").into(),
            size_bytes: size_gib * GIB,
            fstype: fstype.into(),
            used_bytes: used_gib.map(|u| u * GIB),
            ..Default::default()
        }
    }

    #[test]
    fn min_existing_uses_ten_percent_buffer_and_16_gib_floor() {
        // 5 GiB used -> 5.5 GiB -> clamped to 16 GiB floor
        assert_eq!(min_existing_bytes(5 * GIB), 16 * GIB);
        assert_eq!(min_existing_bytes(10 * GIB), 16 * GIB);
        // 20 GiB used -> 20 + 2 = 22 GiB (already MiB-aligned)
        assert_eq!(min_existing_bytes(20 * GIB), 22 * GIB);
        // non-MiB-aligned used rounds UP to MiB boundary above used + 10%
        let raw = 25 * GIB + 123_456;
        let min_ex = min_existing_bytes(raw);
        assert_eq!(min_ex % MIB, 0);
        assert!(min_ex >= raw + raw / 10);
    }

    #[test]
    fn eligibility_rejects_small_full_mounted_esp_and_unsupported() {
        // Too small (< 40 GiB)
        assert!(!is_shrink_eligible(&mk_part("/dev/sda1", "ntfs", 39, Some(5))));
        // Insufficient free headroom (< 20 GiB free)
        assert!(!is_shrink_eligible(&mk_part("/dev/sda1", "ntfs", 40, Some(21))));
        // 40 GiB with 20 GiB used: +10% buffer = 22 GiB min existing -> only 18 GiB left (< 20 GiB)
        assert!(!is_shrink_eligible(&mk_part("/dev/sda1", "ntfs", 40, Some(20))));
        // 40 GiB with 15 GiB used: 16.5 GiB min existing -> 23.5 GiB left -> eligible!
        assert!(is_shrink_eligible(&mk_part("/dev/sda1", "ntfs", 40, Some(15))));
        // Unknown used bytes
        assert!(!is_shrink_eligible(&mk_part("/dev/sda1", "ext4", 100, None)));
        // Unsupported filesystem (btrfs / exfat)
        assert!(!is_shrink_eligible(&mk_part("/dev/sda1", "btrfs", 100, Some(10))));
        // Mounted partition
        let mut mounted = mk_part("/dev/sda1", "ext4", 100, Some(10));
        mounted.mountpoint = Some("/mnt/data".into());
        assert!(!is_shrink_eligible(&mounted));
        // ESP
        let mut esp = mk_part("/dev/sda1", "vfat", 100, Some(1));
        esp.is_esp = true;
        assert!(!is_shrink_eligible(&esp));
    }

    #[test]
    fn shrink_plan_ntfs_and_ext4_commands_and_mib_alignment() {
        // Non-MiB-aligned raw size (500_000_000_000 bytes) still yields exact MiB-aligned plan
        let mut ntfs = mk_part("/dev/nvme0n1p3", "ntfs", 0, Some(150));
        ntfs.size_bytes = 500_000_000_000;
        let sp = shrink_plan(&ntfs, 100 * GIB + 777).unwrap();
        assert_eq!(sp.fs_type, ShrinkFs::Ntfs);
        assert_eq!(sp.new_existing_bytes % MIB, 0);
        assert_eq!(sp.nfua_alloc_bytes, 100 * GIB);
        assert_eq!(sp.nfua_alloc_bytes % MIB, 0);
        assert!(sp.new_existing_bytes + sp.nfua_alloc_bytes <= ntfs.size_bytes);
        assert!(sp.resize_cmd_preview.iter().any(|c| c.contains("ntfsresize") && c.contains("/dev/nvme0n1p3")));
        assert!(sp.resize_cmd_preview.iter().any(|c| c.contains("sfdisk --no-reread /dev/nvme0n1")));

        let ext4 = mk_part("/dev/sda2", "ext4", 200, Some(40));
        let sp_ext = shrink_plan(&ext4, 80 * GIB).unwrap();
        assert_eq!(sp_ext.fs_type, ShrinkFs::Ext4);
        assert_eq!(sp_ext.new_existing_bytes, 120 * GIB);
        assert_eq!(sp_ext.nfua_alloc_bytes, 80 * GIB);
        assert!(sp_ext.resize_cmd_preview.iter().any(|c| c.contains("e2fsck -f")));
        assert!(sp_ext.resize_cmd_preview.iter().any(|c| c.contains("resize2fs /dev/sda2")));
        assert!(sp_ext.resize_cmd_preview.iter().any(|c| c.contains("sfdisk --no-reread /dev/sda")));
    }

    #[test]
    fn shrink_plan_strictly_rejects_out_of_bounds() {
        let p = mk_part("/dev/nvme0n1p3", "ntfs", 100, Some(50));
        // min_existing = 55 GiB, max_nfua = 45 GiB, min_nfua = 20 GiB
        assert!(shrink_plan(&p, 19 * GIB).is_err(), "< 20 GiB for NFUA rejected");
        assert!(shrink_plan(&p, 20 * GIB - 1).is_err(), "< 20 GiB after align rejected");
        assert!(shrink_plan(&p, 46 * GIB).is_err(), "shrinking existing below used+10% rejected");
        assert!(shrink_plan(&p, 20 * GIB).is_ok());
        assert!(shrink_plan(&p, 45 * GIB).is_ok());
        // Exact bounds mismatch
        assert!(shrink_plan_exact(&p, 55 * GIB + 1, 44 * GIB).is_err(), "unaligned rejected");
        assert!(shrink_plan_exact(&p, 60 * GIB, 41 * GIB).is_err(), "sum > size rejected");
    }

    #[test]
    fn bounds_presets_and_clamping() {
        let p = mk_part("/dev/nvme0n1p3", "ntfs", 500, Some(100));
        let b = shrink_bounds(&p).unwrap();
        assert_eq!(b.min_existing_bytes, 110 * GIB);
        assert_eq!(b.min_nfua_bytes, 20 * GIB);
        assert_eq!(b.max_nfua_bytes, 390 * GIB);
        assert_eq!(b.preset_nfua(ShrinkPreset::CompactNfua), 20 * GIB);
        assert_eq!(b.preset_nfua(ShrinkPreset::MaxNfua), 390 * GIB);
        assert_eq!(b.preset_nfua(ShrinkPreset::Balanced), 205 * GIB);
        assert_eq!(b.clamp_nfua(5 * GIB), 20 * GIB);
        assert_eq!(b.clamp_nfua(490 * GIB), 390 * GIB);
        assert_eq!(b.existing_for_nfua(205 * GIB), 295 * GIB);
    }

    #[test]
    fn next_unused_part_num_finds_lowest_gap() {
        let d = DiskInfo {
            path: "/dev/nvme0n1".into(),
            partitions: vec![
                mk_part("/dev/nvme0n1p1", "vfat", 1, None),
                mk_part("/dev/nvme0n1p3", "ntfs", 100, None),
                mk_part("/dev/nvme0n1p4", "ext4", 50, None),
            ],
            ..Default::default()
        };
        assert_eq!(next_unused_part_num(&d), 2);
        let d2 = DiskInfo {
            path: "/dev/sda".into(),
            partitions: vec![
                mk_part("/dev/sda1", "vfat", 1, None),
                mk_part("/dev/sda2", "ntfs", 100, None),
            ],
            ..Default::default()
        };
        assert_eq!(next_unused_part_num(&d2), 3);
    }

    #[test]
    fn mbr_shrink_eligibility_refuses_logical_and_full_four_primary() {
        let mk_dos = |parts: Vec<PartInfo>| DiskInfo {
            path: "/dev/sda".into(),
            pttype: "dos".into(),
            size_bytes: 500 * GIB,
            partitions: parts,
            ..Default::default()
        };

        // 4 primary partitions, no extended -> refuse
        let p1 = mk_part("/dev/sda1", "ntfs", 200, Some(50));
        let p2 = mk_part("/dev/sda2", "ext4", 50, Some(10));
        let p3 = mk_part("/dev/sda3", "ext4", 50, Some(10));
        let p4 = mk_part("/dev/sda4", "ext4", 50, Some(10));
        let full4 = mk_dos(vec![p1.clone(), p2.clone(), p3.clone(), p4.clone()]);
        assert!(check_mbr_shrink_eligibility(&full4, &p1, 40 * GIB).unwrap_err().contains("4 primary"));

        // 3 primaries + extended (even with free space inside extended) + logical p5 ->
        // refuse both p1 (all 4 primary slots used, aligned with compute_shrink_sfdisk_geom) and p5 (logical)
        let mut ext_with_free = mk_part("/dev/sda4", "", 150, None);
        ext_with_free.parttype = "0x0f".into();
        let p5 = mk_part("/dev/sda5", "ntfs", 50, Some(10));
        let four_with_ext = mk_dos(vec![p1.clone(), p2.clone(), p3.clone(), ext_with_free, p5.clone()]);
        assert!(check_mbr_shrink_eligibility(&four_with_ext, &p1, 40 * GIB).unwrap_err().contains("4 primary"));
        assert!(check_mbr_shrink_eligibility(&four_with_ext, &p5, 20 * GIB).unwrap_err().contains("logical partition"));

        // 3 primaries + extended with kernel 1024B marker -> refuse
        let mut ext_k = mk_part("/dev/sda4", "", 0, None);
        ext_k.size_bytes = 1024;
        ext_k.parttype = "0x5".into();
        let kern_ext = mk_dos(vec![p1.clone(), p2.clone(), p3.clone(), ext_k, mk_part("/dev/sda5", "ntfs", 20, Some(5))]);
        assert!(check_mbr_shrink_eligibility(&kern_ext, &p1, 40 * GIB).is_err());

        // 3 primaries with free slot 4 -> allowed
        let three = mk_dos(vec![p1.clone(), p2, p3]);
        assert!(check_mbr_shrink_eligibility(&three, &p1, 40 * GIB).is_ok());

        // GPT always skips MBR rules
        let mut gpt4 = full4;
        gpt4.pttype = "gpt".into();
        assert!(check_mbr_shrink_eligibility(&gpt4, &p1, 40 * GIB).is_ok());
    }

    #[test]
    fn sfdisk_geom_alignment_slack_and_noact_script() {
        let j = r#"{
            "partitiontable": {
                "label": "gpt",
                "firstlba": 2048,
                "lastlba": 209715166,
                "sectorsize": 512,
                "partitions": [
                    {"node": "/dev/nvme0n1p1", "start": 2048, "size": 1048576, "type": "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"},
                    {"node": "/dev/nvme0n1p2", "start": 1050625, "size": 104857600, "type": "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"}
                ]
            }
        }"#;
        let t = parse_sfdisk_json(j).unwrap();
        // Unaligned p2 (start=1050625, 50 GiB): requesting 30 GiB + 20 GiB leaves only 20479 MiB
        // after rounding up to 1 MiB, so compute_shrink_sfdisk_geom MUST reject instead of silently
        // shrinking below requested/minimum size.
        assert!(compute_shrink_sfdisk_geom(&t, "/dev/nvme0n1p2", 30 * GIB, 20 * GIB).is_err());

        // When planned with start_sector accounted for, shrink_plan reserves the 1 MiB alignment
        // padding (30 GiB - 1 MiB existing + full 20 GiB NFUA OS), and compute_shrink_sfdisk_geom
        // produces the exact full 20 GiB!
        let mut p2 = mk_part("/dev/nvme0n1p2", "ntfs", 50, Some(10));
        p2.start_sector = Some(1_050_625);
        let sp = shrink_plan(&p2, 20 * GIB).unwrap();
        assert_eq!(sp.new_existing_bytes, 30 * GIB - MIB);
        assert_eq!(sp.nfua_alloc_bytes, 20 * GIB);
        let g = compute_shrink_sfdisk_geom(&t, "/dev/nvme0n1p2", sp.new_existing_bytes, sp.nfua_alloc_bytes).unwrap();
        assert_eq!(g.new_start_sector % 2048, 0);
        assert!(g.new_start_sector >= 1_050_625 + g.new_existing_sectors);
        assert_eq!(g.create_mib, 20 * 1024);
        assert_eq!(g.create_sectors, g.create_mib * 2048);

        let dump = "label: gpt\n\n/dev/nvme0n1p1 : start= 2048, size= 1048576, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=\"EFI\"\n/dev/nvme0n1p2 : start= 1050625, size= 104857600, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"size=99, Win\"\n";
        let script = build_sfdisk_noact_script(dump, "/dev/nvme0n1p2", &g).unwrap();
        assert!(script.contains(&format!("size={}, type=EBD0A0A2", g.new_existing_sectors)));
        assert!(script.contains("name=\"size=99, Win\""));
        assert!(script.contains(&format!("start={}, size={}, type={}, name=\"NFUA OS\"", g.new_start_sector, g.create_sectors, LINUX_PARTTYPE.to_ascii_uppercase())));

        // Verify MBR "All partitions used" rejection
        assert!(verify_sfdisk_noact_output("All partitions used.\n", 4).is_err());
        assert!(verify_sfdisk_noact_output("/dev/sda1: Created a new partition 1\n/dev/sda2: Created a new partition 2\n/dev/sda3: Created a new partition 3\n", 2).is_ok());

        // Verify find_new_sfdisk_partition requires exact geometry & number match (no blind fallback)
        let mut t_wrong_start = t.clone();
        t_wrong_start.partitions.push(SfdiskPart {
            node: "/dev/nvme0n1p3".into(),
            start: g.new_start_sector + 2048,
            size: g.create_sectors,
            parttype: LINUX_PARTTYPE.to_string(),
        });
        assert_eq!(find_new_sfdisk_partition(&t, &t_wrong_start, g.new_start_sector, g.create_sectors, Some(3)), None);

        let mut t_wrong_size = t.clone();
        t_wrong_size.partitions.push(SfdiskPart {
            node: "/dev/nvme0n1p3".into(),
            start: g.new_start_sector,
            size: g.create_sectors - 2048,
            parttype: LINUX_PARTTYPE.to_string(),
        });
        assert_eq!(find_new_sfdisk_partition(&t, &t_wrong_size, g.new_start_sector, g.create_sectors, Some(3)), None);

        let mut t_after = t.clone();
        t_after.partitions.push(SfdiskPart {
            node: "/dev/nvme0n1p3".into(),
            start: g.new_start_sector,
            size: g.create_sectors,
            parttype: LINUX_PARTTYPE.to_string(),
        });
        assert_eq!(find_new_sfdisk_partition(&t, &t_after, g.new_start_sector, g.create_sectors, Some(4)), None);
        assert_eq!(
            find_new_sfdisk_partition(&t, &t_after, g.new_start_sector, g.create_sectors, Some(3)).as_deref(),
            Some("/dev/nvme0n1p3")
        );
    }
}
