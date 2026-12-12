//! For the GNU Windows target:
//!
//! * static libgcc / winpthread, whatever RUSTFLAGS says, so the portable `.exe` needs only DLLs
//!   that ship with Windows;
//! * the resources of `res/nfua-probe.rc` (the NFUA 3×3 icon and the application manifest),
//!   compiled by `x86_64-w64-mingw32-windres` and linked into the `.exe`. Without windres the
//!   build stops: an `.exe` without its icon and manifest is not a release.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for f in ["res/nfua-probe.rc", "res/nfua-probe.ico", "res/nfua-probe.manifest"] {
        println!("cargo:rerun-if-changed={f}");
    }
    println!("cargo:rerun-if-env-changed=WINDRES");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" || env != "gnu" {
        return;
    }
    println!("cargo:rustc-link-arg=-static");
    println!("cargo:rustc-link-arg=-static-libgcc");
    let res = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR")).join("res");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("nfua-probe-res.o");
    let windres = std::env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".into());
    // Relative names from inside `res/`: no build path ends up in the object.
    let status = Command::new(&windres)
        .current_dir(&res)
        .args(["--codepage=65001", "-O", "coff", "-i", "nfua-probe.rc", "-o"])
        .arg(&out)
        .status()
        .unwrap_or_else(|e| panic!("{windres} is needed to embed the icon and manifest ({e}); install mingw-w64 binutils or set WINDRES"));
    assert!(status.success(), "{windres} failed on res/nfua-probe.rc");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
