//! Persistent usage & query-prefix click boosting (`usage.json`) with 30-day
//! exponential decay, mirroring `nfua-search/query.py` `Usage`.

use crate::textutil::fold;
use nfua_common_rs::config;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const HALF_LIFE_S: f64 = 30.0 * 86_400.0;
const MAX_SEARCHES: usize = 200;
const MAX_KEY_BYTES: usize = 4096;
const MAX_NAME_CHARS: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UseEntry {
    pub n: f64,
    pub last: f64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PickEntry {
    pub n: f64,
    pub last: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchEntry {
    pub last: f64,
    pub n: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UsageData {
    use_map: HashMap<String, UseEntry>,
    picks: HashMap<String, HashMap<String, PickEntry>>,
    searches: HashMap<String, SearchEntry>,
}

pub struct UsageStore {
    path: PathBuf,
    data: UsageData,
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn decayed(n: f64, last: f64, now: f64) -> f64 {
    n * 0.5f64.powf((now - last).max(0.0) / HALF_LIFE_S)
}

impl UsageStore {
    pub fn load(path: PathBuf) -> Self {
        let data = match fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<UsageData>(&raw) {
                Ok(parsed) => parsed,
                Err(_) => {
                    // Preserve corrupt usage file aside and recover cleanly.
                    let mut broken = path.as_os_str().to_os_string();
                    broken.push(".broken");
                    let _ = fs::rename(&path, PathBuf::from(broken));
                    UsageData::default()
                }
            },
            Err(_) => UsageData::default(),
        };
        let mut store = Self { path, data };
        store.prune();
        store
    }

    fn save(&self) {
        if let Ok(text) = serde_json::to_string(&self.data) {
            let _ = config::atomic_write_private(&self.path, &text);
        }
    }

    pub fn opened(&mut self, key: &str, name: &str, query: &str) {
        // IPC input bounds: absurd keys are dropped, display names trimmed, so a misbehaving
        // client cannot bloat `usage.json` (rewritten in full on every click).
        if key.is_empty() || key.len() > MAX_KEY_BYTES {
            return;
        }
        let name: String = name.chars().take(MAX_NAME_CHARS).collect();
        let name = name.as_str();
        let now = now_secs();
        let entry = self.data.use_map.entry(key.to_string()).or_insert(UseEntry {
            n: 0.0,
            last: now,
            name: String::new(),
        });
        entry.n = decayed(entry.n, entry.last, now) + 1.0;
        entry.last = now;
        entry.name = name.to_string();

        let q_trim = query.trim();
        let qf = fold(q_trim);
        if !qf.is_empty() {
            let chars: Vec<char> = qf.chars().collect();
            for i in 1..=chars.len().min(16) {
                let prefix: String = chars[..i].iter().collect();
                let by_key = self.data.picks.entry(prefix).or_default();
                let pe = by_key.entry(key.to_string()).or_insert(PickEntry {
                    n: 0.0,
                    last: now,
                });
                pe.n = decayed(pe.n, pe.last, now) + 1.0;
                pe.last = now;
            }
            let se = self
                .data
                .searches
                .entry(q_trim.to_string())
                .or_insert(SearchEntry { last: now, n: 0 });
            se.last = now;
            se.n += 1;
        }
        // Keep the recent-search list bounded while the daemon stays resident (not only at load).
        if self.data.searches.len() > MAX_SEARCHES * 2 {
            self.prune();
        }
        self.save();
    }

    pub fn boost(&self, key: &str, now: f64) -> f64 {
        let Some(u) = self.data.use_map.get(key) else {
            return 0.0;
        };
        (7.0 * (1.0 + decayed(u.n, u.last, now)).log2()).min(22.0)
    }

    pub fn pick_boost(&self, qfold: &str, key: &str, now: f64) -> f64 {
        let pref: String = qfold.chars().take(16).collect();
        let Some(by_key) = self.data.picks.get(&pref) else {
            return 0.0;
        };
        let Some(p) = by_key.get(key) else {
            return 0.0;
        };
        (28.0 + 12.0 * (1.0 + decayed(p.n, p.last, now)).log2()).min(60.0)
    }

    pub fn top(&self, prefix: &str, limit: usize) -> Vec<String> {
        let now = now_secs();
        let mut rows: Vec<(f64, &String)> = self
            .data
            .use_map
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, u)| (decayed(u.n, u.last, now), k))
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        rows.into_iter().take(limit).map(|(_, k)| k.clone()).collect()
    }

    pub fn recent(&self, prefix: &str, limit: usize) -> Vec<(String, f64)> {
        let mut rows: Vec<(f64, &String)> = self
            .data
            .use_map
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, u)| (u.last, k))
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        rows.into_iter()
            .take(limit)
            .map(|(t, k)| (k.clone(), t))
            .collect()
    }

    pub fn recent_searches(&self, limit: usize) -> Vec<String> {
        let mut rows: Vec<(f64, &String)> = self
            .data
            .searches
            .iter()
            .map(|(q, se)| (se.last, q))
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        rows.into_iter().take(limit).map(|(_, q)| q.clone()).collect()
    }

    pub fn forget(&mut self, key: Option<&str>, query: Option<&str>) {
        if let Some(q) = query {
            self.data.searches.remove(q);
        }
        if let Some(k) = key {
            self.data.use_map.remove(k);
            for m in self.data.picks.values_mut() {
                m.remove(k);
            }
        }
        self.save();
    }

    pub fn clear(&mut self) {
        self.data = UsageData::default();
        self.save();
    }

    pub fn prune(&mut self) {
        let cutoff = now_secs() - 400.0 * 86_400.0;
        for m in self.data.picks.values_mut() {
            m.retain(|_, p| p.last >= cutoff);
        }
        self.data.picks.retain(|_, m| !m.is_empty());
        if self.data.searches.len() > MAX_SEARCHES {
            let mut rows: Vec<(f64, String)> = self
                .data
                .searches
                .iter()
                .map(|(q, s)| (s.last, q.clone()))
                .collect();
            rows.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, old_q) in rows.into_iter().skip(MAX_SEARCHES) {
                self.data.searches.remove(&old_q);
            }
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_usage_boost_and_picks() {
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-usage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");

        let mut u = UsageStore::load(path.clone());
        u.opened("file:/tmp/report.txt", "report.txt", "rep");
        let now = now_secs();
        assert!(u.boost("file:/tmp/report.txt", now) > 5.0);
        assert!(u.pick_boost("re", "file:/tmp/report.txt", now) > 35.0);
        assert_eq!(u.recent_searches(5), vec!["rep".to_string()]);

        // Persists across reload
        let u2 = UsageStore::load(path);
        assert!(u2.boost("file:/tmp/report.txt", now) > 5.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_usage_corrupt_file_and_hostile_ipc_inputs() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-usage-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");

        // Truncated / wrong-typed JSON is moved aside and the store starts empty.
        for bad in ["{\"use_map\": {\"a\": ", "[]", "{\"use_map\": 5}", "\u{0}"] {
            fs::write(&path, bad).unwrap();
            let u = UsageStore::load(path.clone());
            assert_eq!(u.boost("a", now_secs()), 0.0);
            assert!(dir.join("usage.json.broken").is_file());
        }

        let mut u = UsageStore::load(path.clone());
        u.opened("", "empty", "q");
        u.opened(&"k".repeat(MAX_KEY_BYTES + 1), "huge", "q");
        assert!(u.top("", 10).is_empty());
        u.opened("app:x", &"n".repeat(10_000), "q");
        assert_eq!(u.data.use_map["app:x"].name.chars().count(), MAX_NAME_CHARS);

        // The search list stays bounded while resident.
        for i in 0..(MAX_SEARCHES * 2 + 5) {
            u.opened("app:x", "x", &format!("query {i}"));
        }
        assert!(u.data.searches.len() <= MAX_SEARCHES * 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
