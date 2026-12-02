//! Live Linux Performance summary sampler (`/proc/stat`, `/proc/meminfo`, `/proc/uptime`, `/proc`,
//! `/proc/diskstats`, `/proc/net/dev`, and root `statvfs`).

use std::ffi::CString;
use std::fs;
use std::time::Instant;

use serde_json::{json, Map, Value};

const MAX_HISTORY: usize = 36;

#[derive(Debug, Clone, Default)]
pub struct PerfSampler {
    prev_cpu: Option<(u64, u64)>,
    prev_disk: Option<(u64, u64, Instant)>,
    prev_net: Option<(u64, u64, Instant)>,
    pub cpu_pct: Option<f64>,
    pub mem_pct: Option<f64>,
    pub avail_mb: Option<u64>,
    pub total_mb: Option<u64>,
    pub swap_pct: Option<f64>,
    pub uptime_s: Option<f64>,
    pub procs: Option<usize>,
    pub disk_used_gb: Option<f64>,
    pub disk_total_gb: Option<f64>,
    pub disk_pct: Option<f64>,
    pub disk_read_kbs: Option<f64>,
    pub disk_write_kbs: Option<f64>,
    pub net_rx_kbs: Option<f64>,
    pub net_tx_kbs: Option<f64>,
    pub cpu_history: Vec<f64>,
    pub mem_history: Vec<f64>,
}

fn read_cpu_times() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let first = text.lines().next()?;
    let vals: Vec<u64> = first
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();
    Some((total, idle))
}

fn read_meminfo() -> (u64, u64, u64, u64) {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return (1, 0, 0, 0);
    };
    let mut mem_total = 1u64;
    let mut mem_avail = 0u64;
    let mut swap_total = 0u64;
    let mut swap_free = 0u64;
    for line in text.lines() {
        let Some((k, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(num) = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        let bytes = num.saturating_mul(1024);
        match k {
            "MemTotal" => mem_total = bytes.max(1),
            "MemAvailable" => mem_avail = bytes,
            "SwapTotal" => swap_total = bytes,
            "SwapFree" => swap_free = bytes,
            _ => {}
        }
    }
    (mem_total, mem_avail, swap_total, swap_free)
}

fn read_uptime() -> Option<f64> {
    let text = fs::read_to_string("/proc/uptime").ok()?;
    text.split_whitespace().next()?.parse::<f64>().ok()
}

fn count_procs() -> usize {
    let Ok(rd) = fs::read_dir("/proc") else {
        return 0;
    };
    rd.flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .map(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or(false)
        })
        .count()
}

fn read_root_fs_usage() -> Option<(f64, f64, f64)> {
    let path = CString::new("/").ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a valid NUL-terminated string and `st` is valid writable memory.
    let rc = unsafe { libc::statvfs(path.as_ptr(), &mut st) };
    if rc != 0 || st.f_blocks == 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 {
        st.f_frsize as f64
    } else {
        st.f_bsize as f64
    };
    let total_b = (st.f_blocks as f64) * frsize;
    let avail_b = (st.f_bavail as f64) * frsize;
    let used_b = (total_b - avail_b).max(0.0);
    let gib = 1024.0 * 1024.0 * 1024.0;
    let pct = if total_b > 0.0 {
        (used_b / total_b * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    Some((used_b / gib, total_b / gib, pct))
}

fn is_whole_block_dev(name: &str) -> bool {
    if name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") {
        return false;
    }
    if name.starts_with("nvme") {
        // nvme0n1 is whole disk; nvme0n1p1 is partition
        return name.contains('n') && !name.contains('p');
    }
    if name.starts_with("sd") || name.starts_with("vd") || name.starts_with("hd") {
        return !name
            .bytes()
            .last()
            .map(|b| b.is_ascii_digit())
            .unwrap_or(false);
    }
    false
}

fn read_disk_sectors() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/diskstats").ok()?;
    let mut read_sec = 0u64;
    let mut write_sec = 0u64;
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        if !is_whole_block_dev(cols[2]) {
            continue;
        }
        if let (Ok(rs), Ok(ws)) = (cols[5].parse::<u64>(), cols[9].parse::<u64>()) {
            read_sec = read_sec.saturating_add(rs);
            write_sec = write_sec.saturating_add(ws);
        }
    }
    Some((read_sec, write_sec))
}

fn read_net_bytes() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/net/dev").ok()?;
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in text.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() < 9 {
            continue;
        }
        if let (Ok(r), Ok(t)) = (cols[0].parse::<u64>(), cols[8].parse::<u64>()) {
            rx = rx.saturating_add(r);
            tx = tx.saturating_add(t);
        }
    }
    Some((rx, tx))
}

pub fn fmt_uptime(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let d = total / 86_400;
    let rem = total % 86_400;
    let h = rem / 3_600;
    let rem = rem % 3_600;
    let m = rem / 60;
    let s = rem % 60;
    format!("{d}:{h:02}:{m:02}:{s:02}")
}

pub fn fmt_uptime_human(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let d = total / 86_400;
    let h = (total % 86_400) / 3_600;
    let m = (total % 3_600) / 60;
    if d > 0 {
        format!("{d}d {h}h {m}m")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

pub fn fmt_rate_kbs(kbs: f64) -> String {
    if kbs >= 1024.0 {
        format!("{:.1} MB/s", kbs / 1024.0)
    } else if kbs >= 10.0 {
        format!("{kbs:.0} KB/s")
    } else {
        format!("{kbs:.1} KB/s")
    }
}

pub fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

impl PerfSampler {
    pub fn sample(&mut self) {
        let now = Instant::now();
        if let Some((total, idle)) = read_cpu_times() {
            if let Some((pt, pi)) = self.prev_cpu {
                let dt = total.saturating_sub(pt);
                let di = idle.saturating_sub(pi);
                let val = if dt > 0 {
                    100.0 * (dt.saturating_sub(di) as f64) / (dt as f64)
                } else {
                    0.0
                };
                self.cpu_pct = Some(val);
                self.cpu_history.push(val);
                if self.cpu_history.len() > MAX_HISTORY {
                    self.cpu_history.remove(0);
                }
            }
            self.prev_cpu = Some((total, idle));
        }

        let (tot, avail, st, sf) = read_meminfo();
        let mem_p = 100.0 * (tot.saturating_sub(avail) as f64) / (tot as f64);
        self.mem_pct = Some(mem_p);
        self.mem_history.push(mem_p);
        if self.mem_history.len() > MAX_HISTORY {
            self.mem_history.remove(0);
        }
        self.avail_mb = Some(avail / (1024 * 1024));
        self.total_mb = Some(tot / (1024 * 1024));
        self.swap_pct = Some(if st > 0 {
            100.0 * (st.saturating_sub(sf) as f64) / (st as f64)
        } else {
            0.0
        });
        if let Some(u) = read_uptime() {
            self.uptime_s = Some(u);
        }
        self.procs = Some(count_procs());

        if let Some((used_g, tot_g, pct)) = read_root_fs_usage() {
            self.disk_used_gb = Some(used_g);
            self.disk_total_gb = Some(tot_g);
            self.disk_pct = Some(pct);
        }

        if let Some((rs, ws)) = read_disk_sectors() {
            if let Some((prs, pws, pt)) = self.prev_disk {
                let dt = now.duration_since(pt).as_secs_f64();
                if dt > 0.05 {
                    let dr = rs.saturating_sub(prs) as f64 * 0.5 / dt; // 512B sectors -> KB/s
                    let dw = ws.saturating_sub(pws) as f64 * 0.5 / dt;
                    self.disk_read_kbs = Some(dr);
                    self.disk_write_kbs = Some(dw);
                }
            }
            self.prev_disk = Some((rs, ws, now));
        }

        if let Some((rx, tx)) = read_net_bytes() {
            if let Some((prx, ptx, pt)) = self.prev_net {
                let dt = now.duration_since(pt).as_secs_f64();
                if dt > 0.05 {
                    let drx = rx.saturating_sub(prx) as f64 / 1024.0 / dt;
                    let dtx = tx.saturating_sub(ptx) as f64 / 1024.0 / dt;
                    self.net_rx_kbs = Some(drx);
                    self.net_tx_kbs = Some(dtx);
                }
            }
            self.prev_net = Some((rx, tx, now));
        }
    }

    pub fn mem_used_gb(&self) -> Option<(f64, f64)> {
        let tot = self.total_mb?;
        let avail = self.avail_mb?;
        let used = tot.saturating_sub(avail);
        Some((used as f64 / 1024.0, tot as f64 / 1024.0))
    }

    pub fn rows(&self) -> Vec<(&'static str, String)> {
        vec![
            (
                "Processor: % Processor Time",
                self.cpu_pct
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_default(),
            ),
            (
                "Memory: % Committed Bytes In Use",
                self.mem_pct
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_default(),
            ),
            (
                "Memory: Available MBytes",
                self.avail_mb.map(fmt_thousands).unwrap_or_default(),
            ),
            (
                "Memory: Physical (MBytes)",
                self.total_mb.map(fmt_thousands).unwrap_or_default(),
            ),
            (
                "Paging File: % Usage",
                self.swap_pct
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_default(),
            ),
            (
                "System: Up Time (d:h:m:s)",
                self.uptime_s.map(fmt_uptime).unwrap_or_default(),
            ),
            (
                "System: Processes",
                self.procs
                    .map(|v| fmt_thousands(v as u64))
                    .unwrap_or_default(),
            ),
        ]
    }

    pub fn as_json(&self) -> Value {
        let mut m = Map::new();
        if let Some(v) = self.cpu_pct {
            m.insert("cpu".into(), json!(v));
        }
        if let Some(v) = self.mem_pct {
            m.insert("mem_pct".into(), json!(v));
        }
        if let Some(v) = self.avail_mb {
            m.insert("avail".into(), json!(v));
        }
        if let Some(v) = self.total_mb {
            m.insert("total".into(), json!(v));
        }
        if let Some(v) = self.swap_pct {
            m.insert("swap".into(), json!(v));
        }
        if let Some(v) = self.uptime_s {
            m.insert("up".into(), json!(v));
        }
        if let Some(v) = self.procs {
            m.insert("procs".into(), json!(v));
        }
        Value::Object(m)
    }
}
