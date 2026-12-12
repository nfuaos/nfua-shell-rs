//! Unit-test fence: `cargo test -p nfua-power-rs` never reaches the developer's real files or the
//! live system services.
//!
//! Before `main` (while the test process is still single-threaded) every XDG base the crate
//! resolves (`XDG_CONFIG_HOME`, `XDG_RUNTIME_DIR`, `XDG_STATE_HOME`, `XDG_DATA_HOME`,
//! `XDG_CACHE_HOME`) points into a private `/tmp/nfua-power-unit-<pid>` folder that is removed at
//! exit, and the inherited bus addresses are dropped. Together with the `cfg(test)` refusals in
//! `power::system_bus_with` and `gpu_tune::Gate`, no test can write `~/.config/nfua/power/config.json`
//! or call `io.github.nfuaos.Gpu1` on the real system bus.

use std::ffi::CString;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

const PREFIX: &str = "nfua-power-unit-";

/// The XDG variables the fence owns, with the sub-folder each points at.
pub const FENCED_XDG: &[(&str, &str)] = &[
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_RUNTIME_DIR", "run"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_CACHE_HOME", "cache"),
];

/// Inherited variables that would point a test at the live session or system bus.
const SCRUBBED_ENV: &[&str] = &["DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS"];

/// The private per-process root.
pub fn base_dir() -> PathBuf {
    PathBuf::from("/tmp").join(format!("{PREFIX}{}", std::process::id()))
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// A folder we own and that is no link: `create` makes it `0700`, an existing one must already be ours.
fn private_dir(p: &Path) -> bool {
    match fs::DirBuilder::new().mode(0o700).create(p) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => fs::symlink_metadata(p)
            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink() && m.uid() == euid() && m.mode() & 0o077 == 0),
        Err(_) => false,
    }
}

/// Remove fence folders of earlier test processes that are gone.
fn sweep_stale() {
    let Ok(rd) = fs::read_dir("/tmp") else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix(PREFIX)).and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(md) = fs::symlink_metadata(e.path()) else { continue };
        if md.is_dir() && md.uid() == euid() && !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

#[used]
#[link_section = ".init_array"]
static FENCE_TEST_ENV: extern "C" fn() = fence_test_env;

extern "C" fn fence_test_env() {
    sweep_stale();
    let base = base_dir();
    let ok = private_dir(&base) && FENCED_XDG.iter().all(|(_, sub)| private_dir(&base.join(sub)));
    if !ok {
        // Fail closed: never run a test against the real XDG folders.
        eprintln!("nfua-power-rs tests: cannot create the private {} fence; aborting", base.display());
        std::process::abort();
    }
    for (k, sub) in FENCED_XDG {
        let v = base.join(sub);
        if let (Ok(k), Ok(v)) = (CString::new(*k), CString::new(v.as_os_str().as_encoded_bytes())) {
            // SAFETY: called from `.init_array` before any thread exists; both strings are
            // NUL-terminated and live across the call.
            unsafe { libc::setenv(k.as_ptr(), v.as_ptr(), 1) };
        }
    }
    for k in SCRUBBED_ENV {
        if let Ok(k) = CString::new(*k) {
            // SAFETY: as above, single-threaded and NUL-terminated.
            unsafe { libc::unsetenv(k.as_ptr()) };
        }
    }
    // SAFETY: registering a plain `extern "C"` function; it runs once at process exit.
    unsafe { libc::atexit(remove_base_dir) };
}

/// The test process leaves nothing behind in `/tmp`.
extern "C" fn remove_base_dir() {
    let _ = fs::remove_dir_all(base_dir());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_and_config_paths_resolve_inside_the_fence() {
        let base = base_dir();
        assert!(base.is_dir(), "the fence folder exists for the whole test run");
        let md = fs::symlink_metadata(&base).unwrap();
        assert_eq!((md.uid(), md.mode() & 0o777), (euid(), 0o700));
        // Other tests may point XDG_CONFIG_HOME at their own temp folders for a moment; the paths
        // this test checks are the ones the fence set, or a private temp folder, never the home.
        let home = nfua_common_rs::paths::home_dir();
        for (k, _) in FENCED_XDG {
            let v = std::env::var_os(k).map(PathBuf::from).unwrap_or_default();
            assert!(v.starts_with("/tmp") || v.starts_with(std::env::temp_dir()), "{k}={}", v.display());
            assert!(!v.starts_with(&home) || home.starts_with("/tmp"), "{k} must never be the home folder");
        }
        let cfg = crate::power::config_file();
        assert!(!cfg.starts_with(home.join(".config")), "config.json must never be the real one: {}", cfg.display());
        assert!(std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_none_or(|a| !a.to_string_lossy().contains("/run/dbus")));
    }

    #[test]
    fn the_real_system_bus_and_gpu_helper_are_refused() {
        // Without a private address the real bus is refused; another test may set a private stand-in
        // address for a moment, which then simply has no bus behind it.
        assert!(crate::power::safe_system_bus().is_err(), "unit tests never reach the real system bus");
        assert!(crate::gpu_tune::Gate::current().refusal().is_some());
    }
}
