//! Generation history (`/var/lib/nfua-firewall/appguard/gen-<N>.json`, the last 32) for undo,
//! and the pending confirm-or-revert record.

use super::Settings;
use crate::store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const KEEP: usize = 32;

/// Everything needed to go back to one generation: its program rules and its settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub generation: u64,
    pub time: u64,
    /// What the change was (method name).
    pub what: String,
    pub settings: Settings,
    /// The program rules of the firewall record, by id, as stored there.
    pub rules: BTreeMap<String, Value>,
    pub order: Vec<String>,
    /// Hooks attached and apps enforced, for the window.
    pub hooks: Vec<String>,
    pub apps: usize,
}

/// A risky change waiting for `ConfirmGeneration`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pending {
    pub generation: u64,
    /// The generation to go back to.
    pub previous: u64,
    /// Unix time after which the revert job runs.
    pub deadline: u64,
}

pub struct History {
    dir: PathBuf,
}

impl History {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, generation: u64) -> PathBuf {
        self.dir.join(format!("gen-{generation}.json"))
    }

    /// Generation numbers on disk, oldest first.
    pub fn generations(&self) -> Vec<u64> {
        let mut out: Vec<u64> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.strip_prefix("gen-")?.strip_suffix(".json")?.parse().ok()
            })
            .collect();
        out.sort_unstable();
        out
    }

    pub fn latest(&self) -> u64 {
        self.generations().last().copied().unwrap_or(0)
    }

    pub fn load(&self, generation: u64) -> Option<Record> {
        let text = std::fs::read_to_string(self.file(generation)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Write one generation and drop the oldest beyond `KEEP`.
    pub fn save(&self, rec: &Record) -> std::io::Result<()> {
        store::ensure_dir(&self.dir, 0o700)?;
        let text = serde_json::to_string_pretty(rec).map_err(std::io::Error::other)? + "\n";
        store::write_atomic(&self.file(rec.generation), text.as_bytes(), 0o600)?;
        let all = self.generations();
        if all.len() > KEEP {
            for g in &all[..all.len() - KEEP] {
                let _ = std::fs::remove_file(self.file(*g));
            }
        }
        Ok(())
    }

    /// The generation before `generation` that is still on disk.
    pub fn before(&self, generation: u64) -> Option<u64> {
        self.generations().into_iter().rfind(|g| *g < generation)
    }

    pub fn list(&self) -> Vec<Value> {
        self.generations()
            .into_iter()
            .rev()
            .filter_map(|g| self.load(g))
            .map(|r| {
                serde_json::json!({
                    "generation": r.generation, "time": r.time, "what": r.what,
                    "rules": r.rules.len(), "apps": r.apps, "hooks": r.hooks, "mode": r.settings.mode,
                })
            })
            .collect()
    }

    fn pending_file(&self) -> PathBuf {
        self.dir.join("pending.json")
    }

    pub fn pending(&self) -> Option<Pending> {
        serde_json::from_str(&std::fs::read_to_string(self.pending_file()).ok()?).ok()
    }

    pub fn set_pending(&self, p: Option<&Pending>) -> std::io::Result<()> {
        match p {
            Some(p) => {
                store::ensure_dir(&self.dir, 0o700)?;
                let text = serde_json::to_string(p).map_err(std::io::Error::other)? + "\n";
                store::write_atomic(&self.pending_file(), text.as_bytes(), 0o600)
            }
            None => match std::fs::remove_file(self.pending_file()) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-ag-hist-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn keeps_the_last_32() {
        let d = tmp("ring");
        let h = History::new(d.clone());
        for g in 1..=40 {
            h.save(&Record { generation: g, what: format!("c{g}"), ..Record::default() }).unwrap();
        }
        let gens = h.generations();
        assert_eq!(gens.len(), KEEP);
        assert_eq!(gens.first(), Some(&9));
        assert_eq!(h.latest(), 40);
        assert_eq!(h.before(40), Some(39));
        assert_eq!(h.before(9), None);
        assert_eq!(h.load(40).unwrap().what, "c40");
        assert_eq!(h.list().len(), KEEP);
        assert_eq!(h.list()[0]["generation"], 40);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn pending_round_trip() {
        let d = tmp("pending");
        let h = History::new(d.clone());
        assert!(h.pending().is_none());
        let p = Pending { generation: 5, previous: 4, deadline: 99 };
        h.set_pending(Some(&p)).unwrap();
        assert_eq!(h.pending(), Some(p));
        h.set_pending(None).unwrap();
        h.set_pending(None).unwrap();
        assert!(h.pending().is_none());
        let _ = std::fs::remove_dir_all(d);
    }
}
