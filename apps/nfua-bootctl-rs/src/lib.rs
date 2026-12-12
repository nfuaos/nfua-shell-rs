//! NFUA OS boot manager library: everything `nfua-bootctl` does, testable against fake roots.

pub mod assets;
pub mod config;
pub mod counter;
pub mod efivar;
pub mod fsx;
pub mod grub;
pub mod ops;
pub mod pe;
pub mod sdboot;
pub mod uki;

use std::sync::atomic::{AtomicU64, Ordering};

/// Kernel release strings we accept in paths, file names and boot scripts.
pub fn valid_kver(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 96
        && k.as_bytes()[0].is_ascii_alphanumeric()
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-~".contains(&b))
        // `nfua-<kver>-full.efi` is the full-driver image: a release ending in -full would be
        // ambiguous with it
        && !k.ends_with("-full")
}

/// Canonical-signed Ubuntu kernel flavour (the Secure Boot path).
pub fn is_generic(kver: &str) -> bool {
    kver.ends_with("-generic")
}

/// Process-unique counter for temp names.
pub fn unique() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_versions() {
        assert!(valid_kver("7.3.8-nfua2"));
        assert!(valid_kver("7.0.0-48-generic"));
        assert!(!valid_kver(""));
        assert!(!valid_kver("../x"));
        assert!(!valid_kver("-x"));
        assert!(!valid_kver("a b"));
        assert!(!valid_kver("7.3.8-full"), "ambiguous with the full-driver image name");
        assert!(is_generic("7.0.0-48-generic"));
        assert!(!is_generic("7.3.8-nfua2"));
    }
}
