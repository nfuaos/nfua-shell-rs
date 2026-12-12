//! `nfua-helperd`: one root helper binary that serves several `io.github.nfuaos.*` system
//! D-Bus interfaces, wire-compatible with the existing desktop clients.
//!
//! Every request goes through the same pipeline (`services::registry`):
//! signature check, static validation, caller identity, automation gate, polkit, audit log,
//! and only then the change itself. Any doubt on the way refuses the request.
//!
//! All file access is resolved below `Config::root`, and every program runs through the
//! `runner::Runner` trait, so the tests never touch the real system.

pub mod asuser;
pub mod bootmenu;
pub mod cli;
pub mod debconf;
pub mod debver;
pub mod dirfd;
pub mod error;
pub mod fetch;
pub mod hash;
pub mod kernels;
pub mod ntfs;
pub mod packages;
pub mod points;
pub mod polkit;
pub mod restore_modes;
pub mod runner;
pub mod safety;
pub mod services;
pub mod snapshot_modes;
pub mod store;
pub mod trial;
#[cfg(test)]
mod testing;

use std::path::{Path, PathBuf};

/// Where the helper reads and writes.
#[derive(Debug, Clone)]
pub struct Config {
    /// Prefix for every system path (`/` in production, a temporary folder in tests).
    pub root: PathBuf,
    /// Parent of the per-service state folders (`nfua-firewall`, ...), already below `root`.
    pub state_base: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self::with_root("/")
    }
}

impl Config {
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let state_base = root.join("var/lib");
        Self { root, state_base }
    }

    /// A system path (`/etc/hosts`) below the configured root.
    pub fn path(&self, abs: &str) -> PathBuf {
        self.root.join(abs.trim_start_matches('/'))
    }

    pub fn state_dir(&self, service_dir: &str) -> PathBuf {
        self.state_base.join(service_dir)
    }
}

/// Read a text file, treating "absent" as `None` and every other problem as an error.
pub fn read_optional(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read(path) {
        Ok(b) => String::from_utf8(b)
            .map(Some)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "not UTF-8 text")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
