//! Sets `NFUA_HUD_BUILD=<crate version>-<git short sha>` (no paths, no user names).
//! The Vulkan layer publishes it in its heartbeat; `nfua-hud-settings` compares it with its own
//! so a stale installed layer is reported instead of silently ignoring new config keys.
//!
//! Also links the layer `-z nodelete`: the loader `dlclose`s layers in `vkDestroyInstance`, and
//! the background thread's code must stay mapped even if it is still finishing a syscall.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &str, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn watch(p: &Path) {
    if p.exists() {
        println!("cargo:rerun-if-changed={}", p.display());
    }
}

fn main() {
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    println!("cargo:rerun-if-env-changed=NFUA_HUD_BUILD_ID");
    println!("cargo:rustc-cdylib-link-arg=-Wl,-z,nodelete");
    let sha = std::env::var("NFUA_HUD_BUILD_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '.').take(40).collect())
        .or_else(|| git(&dir, &["rev-parse", "--short=7", "HEAD"]))
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=NFUA_HUD_BUILD={ver}-{sha}");

    // Re-run only when HEAD moves. In a linked worktree HEAD lives in the per-worktree git dir
    // while branch refs and packed-refs live in the common dir: watch the real files, resolved
    // by git itself, never a guessed path.
    let git_dir = git(&dir, &["rev-parse", "--absolute-git-dir"]).map(PathBuf::from);
    let common = git(&dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).map(PathBuf::from);
    if let Some(gd) = &git_dir {
        watch(&gd.join("HEAD"));
    }
    if let Some(r) = git(&dir, &["symbolic-ref", "-q", "HEAD"]) {
        for base in [git_dir.as_ref(), common.as_ref()].into_iter().flatten() {
            watch(&base.join(&r));
        }
    }
    if let Some(c) = common.as_ref().or(git_dir.as_ref()) {
        watch(&c.join("packed-refs"));
    }
}
