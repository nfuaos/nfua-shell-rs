//! EFI variables as efivarfs files: 4 attribute bytes, then the value.

use std::path::{Path, PathBuf};

/// systemd-boot loader interface vendor GUID.
pub const LOADER_GUID: &str = "4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
/// EFI global variable GUID (`SecureBoot`, `SetupMode`).
pub const GLOBAL_GUID: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";
/// `EFI_VARIABLE_NON_VOLATILE | BOOTSERVICE_ACCESS | RUNTIME_ACCESS`
pub const ATTR_NV_BS_RT: u32 = 0x07;

/// efivarfs directory under `root`.
pub fn dir(root: &Path) -> PathBuf {
    root.join("sys/firmware/efi/efivars")
}

/// Path of `<name>-<guid>` under `root`.
pub fn path(root: &Path, name: &str, guid: &str) -> PathBuf {
    dir(root).join(format!("{name}-{guid}"))
}

/// Raw value (attributes stripped), or `None` when absent or malformed.
pub fn read(root: &Path, name: &str, guid: &str) -> Option<Vec<u8>> {
    let d = std::fs::read(path(root, name, guid)).ok()?;
    (d.len() >= 4).then(|| d[4..].to_vec())
}

/// efivarfs file contents for a NUL-terminated UTF-16LE string variable.
pub fn encode_string(attrs: u32, s: &str) -> Vec<u8> {
    let mut v = attrs.to_le_bytes().to_vec();
    for u in s.encode_utf16() {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v.extend_from_slice(&[0, 0]);
    v
}

/// UTF-16LE value (attributes already stripped) up to the first NUL.
pub fn decode_string(value: &[u8]) -> Option<String> {
    let units: Vec<u16> = value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16(&units).ok()
}

pub fn read_string(root: &Path, name: &str, guid: &str) -> Option<String> {
    read(root, name, guid).and_then(|v| decode_string(&v))
}

/// Secure Boot state: `Some(true)` on, `Some(false)` off, `None` unknown (BIOS or no variable).
pub fn secure_boot(root: &Path) -> Option<bool> {
    read(root, "SecureBoot", GLOBAL_GUID).and_then(|v| v.first().map(|&b| b == 1))
}

/// Firmware is UEFI (`/sys/firmware/efi` exists under `root`).
pub fn is_uefi(root: &Path) -> bool {
    root.join("sys/firmware/efi").is_dir()
}

/// systemd-boot time stamps (`LoaderTimeInitUSec`, ...) in microseconds.
pub fn loader_time(root: &Path, name: &str) -> Option<u64> {
    read_string(root, name, LOADER_GUID)?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_round_trip() {
        let v = encode_string(ATTR_NV_BS_RT, "nfua-7.3.8-nfua2-full.efi");
        assert_eq!(&v[..4], &[7, 0, 0, 0]);
        assert_eq!(&v[v.len() - 2..], &[0, 0]);
        assert_eq!(v.len(), 4 + 2 * 25 + 2);
        assert_eq!(v[4], b'n');
        assert_eq!(v[5], 0);
        assert_eq!(decode_string(&v[4..]).as_deref(), Some("nfua-7.3.8-nfua2-full.efi"));
        assert_eq!(decode_string(&[b'a', 0, 0, 0, b'b', 0]).as_deref(), Some("a"));
    }
}
