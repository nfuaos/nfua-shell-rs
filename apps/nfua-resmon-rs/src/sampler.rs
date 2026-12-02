//! Live 1-second `/proc` + `/sys` + `sock_diag` telemetry sampler matching
//! `nfua_resmon/sampler.py` with zero-blocking reads and 60-second rolling averages.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};

use crate::procfs::{self, DiskStatRaw};
use crate::sockets::{self, InodeMap, SockDiag, SocketRow};

pub const AVG_SPAN: f64 = 60.0;
pub const ENDED_KEEP: f64 = 3.0;
pub const HISTORY: usize = 120;
pub const SECTOR: f64 = 512.0;
pub const FD_BATCH: usize = 256;
pub const FD_ACTIVE_CAP: usize = 128;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Want {
    pub procs: bool,
    pub io: bool,
    pub net: bool,
    pub listen: bool,
    pub files: bool,
    pub freq: bool,
}

impl Want {
    pub const NONE: Self = Self {
        procs: false,
        io: false,
        net: false,
        listen: false,
        files: false,
        freq: false,
    };

    pub fn for_tab(tab: &str) -> Self {
        match tab {
            "overview" => Self {
                procs: true,
                io: true,
                net: true,
                listen: false,
                files: false,
                freq: true,
            },
            "cpu" => Self {
                procs: true,
                io: false,
                net: false,
                listen: false,
                files: false,
                freq: true,
            },
            "memory" => Self {
                procs: true,
                io: false,
                net: false,
                listen: false,
                files: false,
                freq: false,
            },
            "disk" => Self {
                procs: true,
                io: true,
                net: false,
                listen: false,
                files: true,
                freq: false,
            },
            "network" => Self {
                procs: true,
                io: false,
                net: true,
                listen: true,
                files: false,
                freq: false,
            },
            _ => Self {
                procs: true,
                ..Self::NONE
            },
        }
    }

    pub fn union(self, o: Self) -> Self {
        Self {
            procs: self.procs || o.procs,
            io: self.io || o.io,
            net: self.net || o.net,
            listen: self.listen || o.listen,
            files: self.files || o.files,
            freq: self.freq || o.freq,
        }
    }

    pub fn has_missing_from(self, have: Self) -> bool {
        (self.procs && !have.procs)
            || (self.io && !have.io)
            || (self.net && !have.net)
            || (self.listen && !have.listen)
            || (self.files && !have.files)
            || (self.freq && !have.freq)
    }
}

fn push_hist(dq: &mut VecDeque<f64>, val: f64) {
    if dq.len() >= HISTORY {
        dq.pop_front();
    }
    dq.push_back(val);
}

fn avg_rate1(hist: &mut VecDeque<(f64, f64)>, now: f64, val: f64) -> f64 {
    if let Some(&(last_t, _)) = hist.back() {
        if now - last_t > 5.0 {
            hist.clear();
        }
    }
    hist.push_back((now, val));
    while hist.len() > 2 && now - hist[1].0 >= AVG_SPAN {
        hist.pop_front();
    }
    let Some(&(t0, v0)) = hist.front() else {
        return 0.0;
    };
    let dt = now - t0;
    if dt <= 0.0 {
        0.0
    } else {
        ((val - v0) / dt).max(0.0)
    }
}

fn avg_rate2(hist: &mut VecDeque<(f64, f64, f64)>, now: f64, a: f64, b: f64) -> (f64, f64) {
    if let Some(&(last_t, _, _)) = hist.back() {
        if now - last_t > 5.0 {
            hist.clear();
        }
    }
    hist.push_back((now, a, b));
    while hist.len() > 2 && now - hist[1].0 >= AVG_SPAN {
        hist.pop_front();
    }
    let Some(&(t0, a0, b0)) = hist.front() else {
        return (0.0, 0.0);
    };
    let dt = now - t0;
    if dt <= 0.0 {
        (0.0, 0.0)
    } else {
        (((a - a0) / dt).max(0.0), ((b - b0) / dt).max(0.0))
    }
}

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: u32,
    pub start: u64,
    pub comm: String,
    pub image: String,
    pub cmdline: Vec<String>,
    pub exe: String,
    pub desc: String,
    pub uid: Option<u32>,
    pub user: String,
    pub unit: Option<String>,
    pub state: char,
    pub ppid: u32,
    pub threads: u32,
    pub nice: i32,
    pub ticks: u64,
    pub cpu: f64,
    pub cpu_hist: VecDeque<(f64, f64)>,
    pub cpu_avg: f64,
    pub majflt: u64,
    pub faults: f64,
    pub commit: u64,
    pub ws: u64,
    pub share: u64,
    pub priv_bytes: u64,
    pub io_ok: Option<bool>,
    pub io_r: u64,
    pub io_w: u64,
    pub io_hist: VecDeque<(f64, f64, f64)>,
    pub rd: f64,
    pub wr: f64,
    pub net_s: f64,
    pub net_r: f64,
    pub ended: Option<f64>,
    pub seen: u64,
    pub statm_due: u64,
    pub io_moved: bool,
    pub idle: u32,
    pub t_read: Option<f64>,
    pub version: u64,
}

impl Proc {
    fn new(pid: u32, start: u64) -> Self {
        Self {
            pid,
            start,
            comm: String::new(),
            image: String::new(),
            cmdline: Vec::new(),
            exe: String::new(),
            desc: String::new(),
            uid: None,
            user: String::new(),
            unit: None,
            state: 'R',
            ppid: 0,
            threads: 0,
            nice: 0,
            ticks: 0,
            cpu: 0.0,
            cpu_hist: VecDeque::new(),
            cpu_avg: 0.0,
            majflt: 0,
            faults: 0.0,
            commit: 0,
            ws: 0,
            share: 0,
            priv_bytes: 0,
            io_ok: None,
            io_r: 0,
            io_w: 0,
            io_hist: VecDeque::new(),
            rd: 0.0,
            wr: 0.0,
            net_s: 0.0,
            net_r: 0.0,
            ended: None,
            seen: 0,
            statm_due: 0,
            io_moved: false,
            idle: 0,
            t_read: None,
            version: 0,
        }
    }

    pub fn status(&self) -> &'static str {
        if self.ended.is_some() || matches!(self.state, 'Z' | 'X' | 'x') {
            "Terminated"
        } else if matches!(self.state, 'T' | 't') {
            "Suspended"
        } else {
            "Running"
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "image": self.image,
            "description": self.desc,
            "user": self.user,
            "status": self.status(),
            "threads": self.threads,
            "cpu": (self.cpu * 100.0).round() / 100.0,
            "cpu_avg": (self.cpu_avg * 100.0).round() / 100.0,
            "hard_faults": (self.faults * 100.0).round() / 100.0,
            "commit": self.commit,
            "working_set": self.ws,
            "shareable": self.share,
            "private": self.priv_bytes,
            "read_bps": (self.rd * 10.0).round() / 10.0,
            "write_bps": (self.wr * 10.0).round() / 10.0,
            "send_bps": (self.net_s * 10.0).round() / 10.0,
            "receive_bps": (self.net_r * 10.0).round() / 10.0,
            "service": self.unit,
            "ppid": self.ppid,
            "state": self.state.to_string(),
            "io_readable": self.io_ok != Some(false),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct MemStats {
    pub total: u64,
    pub installed: u64,
    pub installed_source: String, // "modules" | "estimate"
    pub reserved: u64,
    pub in_use: u64,
    pub modified: u64,
    pub standby: u64,
    pub free: u64,
    pub available: u64,
    pub cached: u64,
    pub commit: u64,
    pub commit_limit: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    pub used_pct: f64,
}

impl MemStats {
    pub fn to_json(&self) -> Value {
        json!({
            "total": self.total,
            "installed": self.installed,
            "installed_source": if self.installed_source.is_empty() { Value::Null } else { json!(self.installed_source) },
            "reserved": self.reserved,
            "in_use": self.in_use,
            "modified": self.modified,
            "standby": self.standby,
            "free": self.free,
            "available": self.available,
            "cached": self.cached,
            "commit": self.commit,
            "commit_limit": self.commit_limit,
            "swap_total": self.swap_total,
            "swap_free": self.swap_free,
            "used_pct": self.used_pct,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct DiskStats {
    pub read_bps: f64,
    pub write_bps: f64,
    pub active: f64,
    pub queue: f64,
    pub resp_ms: f64,
    pub in_flight: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AdapterStats {
    pub send_bps: f64,
    pub recv_bps: f64,
    pub speed_bps: u64,
    pub util: f64,
}

#[derive(Debug, Clone)]
pub struct TcpConnRow {
    pub pid: Option<u32>,
    pub image: String,
    pub local: String,
    pub lport: u16,
    pub remote: String,
    pub rport: u16,
    pub state: String,
    pub inode: u64,
    pub send_bps: f64,
    pub receive_bps: f64,
    pub loss: Option<f64>,
    pub latency_ms: Option<f64>,
    pub total_sent: Option<u64>,
    pub total_received: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ListenRow {
    pub pid: Option<u32>,
    pub image: String,
    pub address: String,
    pub port: u16,
    pub protocol: String,
    pub family: String,
    pub inode: u64,
}

#[derive(Debug, Clone)]
pub struct NetActRow {
    pub pid: u32,
    pub image: String,
    pub address: String,
    pub send_bps: f64,
    pub receive_bps: f64,
    pub total_bps: f64,
}

#[derive(Debug, Clone)]
pub struct FileActRow {
    pub pid: u32,
    pub image: String,
    pub file: String,
    pub read_bps: f64,
    pub write_bps: f64,
    pub total_bps: f64,
}

#[derive(Debug, Clone)]
pub struct StorageRow {
    pub device: String,
    pub disk: String,
    pub mount: String,
    pub fs: String,
    pub total: u64,
    pub free: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TickCosts {
    pub system_ms: f64,
    pub procs_ms: f64,
    pub net_ms: f64,
    pub files_ms: f64,
}

pub struct Sampler {
    pub root: PathBuf,
    pub sys: PathBuf,
    pub procs: HashMap<u32, Proc>,
    epoch: Instant,
    pub last_t: Option<f64>,
    pub tick_no: u64,
    cpu_prev: HashMap<String, (u64, u64, u64)>,
    pub cpu_total: f64,
    pub cpu_cores: Vec<f64>,
    pub cpu_kernel: f64,
    pub freq_available: bool,
    pub freq_pct: f64,
    pub ncpu: usize,
    pub mem: MemStats,
    vm_prev: Option<u64>,
    pub hard_faults: f64,
    disk_prev: HashMap<String, DiskStatRaw>,
    pub disks: BTreeMap<String, DiskStats>,
    pub disk_total: (f64, f64),
    pub disk_busiest: f64,
    net_prev: HashMap<String, (u64, u64)>,
    pub adapters: BTreeMap<String, AdapterStats>,
    pub net_total: (f64, f64),
    // Histories
    pub hist_cpu: VecDeque<f64>,
    pub hist_cpu_kernel: VecDeque<f64>,
    pub hist_freq: VecDeque<f64>,
    pub hist_service: VecDeque<f64>,
    pub hist_cores: Vec<VecDeque<f64>>,
    pub hist_mem: VecDeque<f64>,
    pub hist_commit: VecDeque<f64>,
    pub hist_faults: VecDeque<f64>,
    pub hist_disk_bps: VecDeque<f64>,
    pub hist_disk_active: VecDeque<f64>,
    pub hist_disk_queue: BTreeMap<String, VecDeque<f64>>,
    pub hist_net_bps: VecDeque<f64>,
    pub hist_tcp: VecDeque<f64>,
    pub hist_net_util: BTreeMap<String, VecDeque<f64>>,
    // Network & file activity tables
    pub conns: Vec<TcpConnRow>,
    pub listen: Vec<ListenRow>,
    pub net_activity: Vec<NetActRow>,
    pub file_activity: Vec<FileActRow>,
    inodes: InodeMap,
    diag: SockDiag,
    tables_at: f64,
    tables: Vec<SocketRow>,
    sock_hist: HashMap<u64, VecDeque<(f64, f64, f64)>>,
    file_pos: HashMap<(u32, u64, i32, String), (u64, u32)>,
    file_hist: HashMap<(u32, u64, i32, String), VecDeque<(f64, f64)>>,
    fd_cursor: HashMap<(u32, u64), usize>,
    desktop: Option<HashMap<String, String>>,
    user_cache: HashMap<u32, String>,
    mem_installed: Option<(u64, String)>,
    pub costs: TickCosts,
}

impl Sampler {
    pub fn new(root: Option<PathBuf>, sys_root: Option<PathBuf>) -> Self {
        let r = root.unwrap_or_else(procfs::proc_root);
        let s = sys_root.unwrap_or_else(procfs::sys_root);
        let ncpu = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        Self {
            inodes: InodeMap::new(r.clone()),
            root: r,
            sys: s,
            procs: HashMap::with_capacity(512),
            epoch: Instant::now(),
            last_t: None,
            tick_no: 0,
            cpu_prev: HashMap::new(),
            cpu_total: 0.0,
            cpu_cores: Vec::new(),
            cpu_kernel: 0.0,
            freq_available: false,
            freq_pct: 0.0,
            ncpu,
            mem: MemStats::default(),
            vm_prev: None,
            hard_faults: 0.0,
            disk_prev: HashMap::new(),
            disks: BTreeMap::new(),
            disk_total: (0.0, 0.0),
            disk_busiest: 0.0,
            net_prev: HashMap::new(),
            adapters: BTreeMap::new(),
            net_total: (0.0, 0.0),
            hist_cpu: VecDeque::with_capacity(HISTORY),
            hist_cpu_kernel: VecDeque::with_capacity(HISTORY),
            hist_freq: VecDeque::with_capacity(HISTORY),
            hist_service: VecDeque::with_capacity(HISTORY),
            hist_cores: Vec::new(),
            hist_mem: VecDeque::with_capacity(HISTORY),
            hist_commit: VecDeque::with_capacity(HISTORY),
            hist_faults: VecDeque::with_capacity(HISTORY),
            hist_disk_bps: VecDeque::with_capacity(HISTORY),
            hist_disk_active: VecDeque::with_capacity(HISTORY),
            hist_disk_queue: BTreeMap::new(),
            hist_net_bps: VecDeque::with_capacity(HISTORY),
            hist_tcp: VecDeque::with_capacity(HISTORY),
            hist_net_util: BTreeMap::new(),
            conns: Vec::new(),
            listen: Vec::new(),
            net_activity: Vec::new(),
            file_activity: Vec::new(),
            diag: SockDiag::new(),
            tables_at: -1e9,
            tables: Vec::new(),
            sock_hist: HashMap::new(),
            file_pos: HashMap::new(),
            file_hist: HashMap::new(),
            fd_cursor: HashMap::new(),
            desktop: None,
            user_cache: HashMap::new(),
            mem_installed: None,
            costs: TickCosts::default(),
        }
    }

    fn now_secs(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64()
    }

    fn ensure_desktop(&mut self) {
        if self.desktop.is_none() {
            self.desktop = Some(procfs::desktop_index());
        }
    }

    fn first_look(&mut self, pr: &mut Proc, pid: u32) {
        self.ensure_desktop();
        let base = self.root.join(pid.to_string());
        let cmd = procfs::read_small(&base.join("cmdline"), 32768)
            .map(|b| procfs::parse_cmdline(&b))
            .unwrap_or_default();
        let exe = fs::read_link(base.join("exe"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        pr.uid = procfs::owner(&base);
        pr.user = pr
            .uid
            .map(|u| procfs::user_name(u, &mut self.user_cache))
            .unwrap_or_default();
        pr.image = procfs::image_of(&pr.comm, &cmd, &exe);
        let dmap = self.desktop.as_ref();
        pr.desc = match dmap {
            Some(m) => procfs::description_of(&pr.image, &cmd, m),
            None => String::new(),
        };
        pr.cmdline = cmd;
        pr.exe = exe;
        pr.unit = procfs::read_small(&base.join("cgroup"), 8192)
            .and_then(|b| procfs::unit_of(&b));
    }

    pub fn tick(&mut self, want: Want) {
        let now = self.now_secs();
        self.tick_at(want, now);
    }

    pub fn tick_at(&mut self, want: Want, now: f64) {
        let dt = self.last_t.map(|t| (now - t).max(0.0)).unwrap_or(0.0);
        let t0 = Instant::now();
        self.sample_cpu(want.freq);
        self.sample_mem(dt);
        self.sample_disks(dt);
        self.sample_adapters(dt);
        let t1 = Instant::now();
        if want.procs || want.io || want.net || want.files {
            self.sample_procs(now, dt, want.io || want.files);
        }
        let t2 = Instant::now();
        if want.net || want.listen {
            self.sample_net(now, want.listen);
        }
        let t3 = Instant::now();
        if want.files {
            self.sample_files(now);
        }
        let t4 = Instant::now();

        push_hist(
            &mut self.hist_freq,
            if self.freq_available { self.freq_pct } else { 0.0 },
        );
        let svc_cpu: f64 = self
            .procs
            .values()
            .filter(|p| p.unit.is_some())
            .map(|p| p.cpu)
            .sum();
        push_hist(&mut self.hist_service, svc_cpu.clamp(0.0, 100.0));
        push_hist(&mut self.hist_tcp, self.conns.len() as f64);

        self.costs = TickCosts {
            system_ms: (t1 - t0).as_secs_f64() * 1000.0,
            procs_ms: (t2 - t1).as_secs_f64() * 1000.0,
            net_ms: (t3 - t2).as_secs_f64() * 1000.0,
            files_ms: (t4 - t3).as_secs_f64() * 1000.0,
        };
        self.last_t = Some(now);
        self.tick_no += 1;
    }

    pub fn live_procs(&self) -> Vec<&Proc> {
        self.procs.values().filter(|p| p.ended.is_none()).collect()
    }

    fn sample_cpu(&mut self, read_freq: bool) {
        let Some(raw) = procfs::read_small(&self.root.join("stat"), 65536) else {
            return;
        };
        let lines = procfs::parse_cpu_lines(&raw);
        let mut cores: Vec<(usize, f64)> = Vec::new();
        for (name, f) in lines {
            let (busy, total) = procfs::cpu_busy_total(&f);
            let kern = f.get(2).copied().unwrap_or(0)
                + f.get(5).copied().unwrap_or(0)
                + f.get(6).copied().unwrap_or(0);
            let prev = self.cpu_prev.insert(name.clone(), (busy, total, kern));
            let (mut pct, mut kpct) = (0.0, 0.0);
            if let Some((pb, pt, pk)) = prev {
                if total > pt {
                    let denom = (total - pt) as f64;
                    pct = 100.0 * (busy.saturating_sub(pb)) as f64 / denom;
                    kpct = 100.0 * (kern.saturating_sub(pk)) as f64 / denom;
                }
            }
            if name == "cpu" {
                self.cpu_total = pct.clamp(0.0, 100.0);
                self.cpu_kernel = kpct.clamp(0.0, 100.0);
            } else if let Some(idx_s) = name.strip_prefix("cpu") {
                if let Ok(idx) = idx_s.parse::<usize>() {
                    cores.push((idx, pct.clamp(0.0, 100.0)));
                }
            }
        }
        cores.sort_by_key(|&(i, _)| i);
        self.cpu_cores = cores.into_iter().map(|(_, v)| v).collect();
        if !self.cpu_cores.is_empty() {
            self.ncpu = self.cpu_cores.len();
        }

        if read_freq {
            let mut sum = 0.0;
            let mut count = 0usize;
            for i in 0..self.cpu_cores.len() {
                let base = self.sys.join(format!("devices/system/cpu/cpu{i}/cpufreq"));
                let cur = procfs::read_small(&base.join("scaling_cur_freq"), 64)
                    .and_then(|b| String::from_utf8_lossy(&b).trim().parse::<f64>().ok());
                let top = procfs::read_small(&base.join("cpuinfo_max_freq"), 64)
                    .and_then(|b| String::from_utf8_lossy(&b).trim().parse::<f64>().ok());
                if let (Some(c), Some(t)) = (cur, top) {
                    if t > 0.0 {
                        sum += 100.0 * c / t;
                        count += 1;
                    }
                }
            }
            if count > 0 {
                self.freq_available = true;
                self.freq_pct = sum / count as f64;
            } else {
                self.freq_available = false;
                self.freq_pct = 0.0;
            }
        }

        push_hist(&mut self.hist_cpu, self.cpu_total);
        push_hist(&mut self.hist_cpu_kernel, self.cpu_kernel);
        while self.hist_cores.len() < self.cpu_cores.len() {
            self.hist_cores.push(VecDeque::with_capacity(HISTORY));
        }
        for (i, &c) in self.cpu_cores.iter().enumerate() {
            push_hist(&mut self.hist_cores[i], c);
        }
    }

    fn block_memory(&self) -> u64 {
        let dir = self.sys.join("devices/system/memory");
        let Some(bs_raw) = procfs::read_small(&dir.join("block_size_bytes"), 64) else {
            return 0;
        };
        let Ok(bs) = u64::from_str_radix(String::from_utf8_lossy(&bs_raw).trim(), 16) else {
            return 0;
        };
        if bs == 0 {
            return 0;
        }
        let Ok(rd) = fs::read_dir(&dir) else { return 0 };
        let mut count = 0u64;
        for entry in rd.flatten() {
            let name = entry.file_name();
            if name.to_str().map(|s| s.starts_with("memory")).unwrap_or(false) {
                if let Some(st) = procfs::read_small(&entry.path().join("online"), 16) {
                    if String::from_utf8_lossy(&st).trim() == "1" {
                        count += 1;
                    }
                }
            }
        }
        bs.saturating_mul(count)
    }

    fn installed_memory(&mut self, mem_total: u64) -> (u64, String) {
        if let Some((sz, ref src)) = self.mem_installed {
            return (sz, src.clone());
        }
        if let Some(dmi_path) = env::var_os("NFUA_RESMON_DMI").filter(|v| !v.is_empty()) {
            if let Some(text) = procfs::read_text(Path::new(&dmi_path)) {
                let sz = procfs::dmi_module_bytes(&text);
                if sz > 0 {
                    self.mem_installed = Some((sz, "modules".to_string()));
                    return (sz, "modules".to_string());
                }
            }
        }
        if mem_total > 0 {
            let est = procfs::round_installed(mem_total, self.block_memory());
            self.mem_installed = Some((est, "estimate".to_string()));
            return (est, "estimate".to_string());
        }
        (0, String::new())
    }

    fn sample_mem(&mut self, dt: f64) {
        let m = procfs::read_small(&self.root.join("meminfo"), 65536)
            .map(|b| procfs::parse_kv(&b, ':'))
            .unwrap_or_default();
        let vm = procfs::read_small(&self.root.join("vmstat"), 65536)
            .map(|b| procfs::parse_kv(&b, ' '))
            .unwrap_or_default();

        let total = m.get("MemTotal").copied().unwrap_or(0);
        let free = m.get("MemFree").copied().unwrap_or(0);
        let dirty = m.get("Dirty").copied().unwrap_or(0) + m.get("Writeback").copied().unwrap_or(0);
        let cache = m.get("Cached").copied().unwrap_or(0)
            + m.get("Buffers").copied().unwrap_or(0)
            + m.get("SReclaimable").copied().unwrap_or(0);
        let shmem = m.get("Shmem").copied().unwrap_or(0);
        let standby = cache.saturating_sub(dirty).saturating_sub(shmem);
        let in_use = total
            .saturating_sub(free)
            .saturating_sub(standby)
            .saturating_sub(dirty);
        let (inst, inst_src) = self.installed_memory(total);
        let installed = if inst > 0 { inst } else { total };
        let reserved = installed.saturating_sub(total);
        let available = m.get("MemAvailable").copied().unwrap_or(free + standby);
        let commit = m.get("Committed_AS").copied().unwrap_or(0);
        let commit_limit = m.get("CommitLimit").copied().unwrap_or(0);
        let used_pct = if total > 0 {
            100.0 * total.saturating_sub(available) as f64 / total as f64
        } else {
            0.0
        };

        self.mem = MemStats {
            total,
            installed,
            installed_source: inst_src,
            reserved,
            in_use,
            modified: dirty,
            standby,
            free,
            available,
            cached: standby + dirty,
            commit,
            commit_limit,
            swap_total: m.get("SwapTotal").copied().unwrap_or(0),
            swap_free: m.get("SwapFree").copied().unwrap_or(0),
            used_pct,
        };

        let mf = vm.get("pgmajfault").copied();
        if let (Some(cur_mf), Some(prev_mf)) = (mf, self.vm_prev) {
            if dt > 0.0 {
                self.hard_faults = (cur_mf.saturating_sub(prev_mf) as f64) / dt;
            }
        }
        self.vm_prev = mf;

        push_hist(&mut self.hist_mem, used_pct);
        let commit_pct = if commit_limit > 0 {
            100.0 * commit as f64 / commit_limit as f64
        } else {
            0.0
        };
        push_hist(&mut self.hist_commit, commit_pct);
        push_hist(&mut self.hist_faults, self.hard_faults);
    }

    pub fn disk_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(self.sys.join("block")) else {
            return out;
        };
        for entry in rd.flatten() {
            if let Some(n) = entry.file_name().to_str() {
                if n.starts_with("loop")
                    || n.starts_with("ram")
                    || n.starts_with("fd")
                    || n.starts_with("sr")
                {
                    continue;
                }
                out.push(n.to_string());
            }
        }
        out.sort();
        out
    }

    fn sample_disks(&mut self, dt: f64) {
        let st = procfs::read_all(&self.root.join("diskstats"))
            .map(|b| procfs::parse_diskstats(&b))
            .unwrap_or_default();
        let names = self.disk_names();
        let mut res = BTreeMap::new();
        let mut tot_r = 0.0;
        let mut tot_w = 0.0;
        let mut busiest = 0.0f64;

        for n in names {
            let Some(&v) = st.get(&n) else { continue };
            let prev = self.disk_prev.insert(n.clone(), v);
            let mut d = DiskStats {
                in_flight: v.in_flight,
                ..DiskStats::default()
            };
            if let Some(p) = prev {
                if dt > 0.0 {
                    d.read_bps = (v.rd_sectors.saturating_sub(p.rd_sectors) as f64) * SECTOR / dt;
                    d.write_bps = (v.wr_sectors.saturating_sub(p.wr_sectors) as f64) * SECTOR / dt;
                    d.active = ((v.io_ticks_ms.saturating_sub(p.io_ticks_ms) as f64) / (dt * 10.0))
                        .min(100.0);
                    d.queue = (v.weighted_ms.saturating_sub(p.weighted_ms) as f64) / (dt * 1000.0);
                    let ios = v.reads.saturating_sub(p.reads) + v.writes.saturating_sub(p.writes);
                    d.resp_ms = if ios > 0 {
                        (v.weighted_ms.saturating_sub(p.weighted_ms) as f64) / ios as f64
                    } else {
                        0.0
                    };
                }
            }
            tot_r += d.read_bps;
            tot_w += d.write_bps;
            busiest = busiest.max(d.active);
            let dq = self
                .hist_disk_queue
                .entry(n.clone())
                .or_insert_with(|| VecDeque::with_capacity(HISTORY));
            push_hist(dq, d.queue);
            res.insert(n, d);
        }

        self.disks = res;
        self.disk_total = (tot_r, tot_w);
        self.disk_busiest = busiest;
        push_hist(&mut self.hist_disk_bps, tot_r + tot_w);
        push_hist(&mut self.hist_disk_active, busiest);
    }

    fn sample_adapters(&mut self, dt: f64) {
        let st = procfs::read_all(&self.root.join("net/dev"))
            .map(|b| procfs::parse_netdev(&b))
            .unwrap_or_default();
        let mut names: Vec<String> = st.keys().cloned().collect();
        names.sort();
        let mut res = BTreeMap::new();
        let mut tr = 0.0;
        let mut ts = 0.0;

        for n in names {
            if n == "lo" {
                continue;
            }
            let (rx, tx) = st[&n];
            let prev = self.net_prev.insert(n.clone(), (rx, tx));
            let (mut r, mut s) = (0.0, 0.0);
            if let Some((prx, ptx)) = prev {
                if dt > 0.0 {
                    r = (rx.saturating_sub(prx) as f64) / dt;
                    s = (tx.saturating_sub(ptx) as f64) / dt;
                }
            }
            let speed_bps = procfs::read_small(&self.sys.join("class/net").join(&n).join("speed"), 32)
                .and_then(|b| String::from_utf8_lossy(&b).trim().parse::<i64>().ok())
                .filter(|&mbps| mbps > 0)
                .map(|mbps| (mbps as u64) * 1_000_000 / 8)
                .unwrap_or(0);
            let util = if speed_bps > 0 {
                (100.0 * (r + s) / speed_bps as f64).min(100.0)
            } else {
                0.0
            };
            tr += r;
            ts += s;
            let dq = self
                .hist_net_util
                .entry(n.clone())
                .or_insert_with(|| VecDeque::with_capacity(HISTORY));
            push_hist(dq, util);
            res.insert(
                n,
                AdapterStats {
                    send_bps: s,
                    recv_bps: r,
                    speed_bps,
                    util,
                },
            );
        }

        self.adapters = res;
        self.net_total = (ts, tr);
        push_hist(&mut self.hist_net_bps, tr + ts);
    }

    fn sample_procs(&mut self, now: f64, dt: f64, read_io: bool) {
        let pid_list = procfs::pids(&self.root);
        let mut seen = HashSet::with_capacity(pid_list.len());
        let tick = self.tick_no;
        let clk = procfs::clk_tck();
        let ncpu = self.ncpu.max(1) as f64;

        for pid in pid_list {
            if let Some(old) = self.procs.get_mut(&pid) {
                if old.idle >= 3
                    && old.ended.is_none()
                    && ((pid as u64 + tick) & 1) == 1
                    && !matches!(old.state, 'Z' | 'X')
                    && old.rd == 0.0
                    && old.wr == 0.0
                    && !old.io_moved
                    && !(read_io && old.io_ok == Some(true) && old.io_hist.is_empty())
                {
                    seen.insert(pid);
                    old.io_moved = false;
                    continue;
                }
            }

            let base = self.root.join(pid.to_string());
            let Some(stat_raw) = procfs::read_small(&base.join("stat"), 4096) else {
                continue;
            };
            let Some(s) = procfs::parse_stat(&stat_raw) else {
                continue;
            };
            if (s.flags & procfs::PF_KTHREAD) != 0 {
                continue;
            }
            seen.insert(pid);

            let mut need_first_look = false;
            let is_new = match self.procs.get(&pid) {
                Some(p) if p.start == s.start => false,
                _ => true,
            };

            let mut pr = if is_new {
                need_first_look = true;
                let mut p = Proc::new(pid, s.start);
                p.comm = s.comm.clone();
                p
            } else {
                // Safe remove + re-insert avoids double borrow of `self` during `first_look`
                let mut p = self.procs.remove(&pid).unwrap_or_else(|| Proc::new(pid, s.start));
                if p.comm != s.comm {
                    p.comm = s.comm.clone();
                    need_first_look = true;
                }
                p
            };

            if need_first_look {
                self.first_look(&mut pr, pid);
            }

            pr.ended = None;
            pr.state = s.state;
            pr.ppid = s.ppid;
            pr.threads = s.threads;
            pr.nice = s.nice;

            let ticks = s.utime.saturating_add(s.stime);
            let dtp = pr.t_read.map(|tr| (now - tr).max(0.0)).unwrap_or(dt);
            if !is_new && dtp > 0.0 {
                pr.cpu = (100.0 * (ticks.saturating_sub(pr.ticks) as f64) / clk / dtp / ncpu)
                    .max(0.0);
                pr.faults = (s.majflt.saturating_sub(pr.majflt) as f64 / dtp).max(0.0);
            }
            pr.t_read = Some(now);
            pr.version = pr.version.wrapping_add(1);
            let changed = is_new || ticks != pr.ticks;
            pr.idle = if changed { 0 } else { pr.idle.saturating_add(1) };
            pr.ticks = ticks;
            pr.majflt = s.majflt;

            let avg = avg_rate1(&mut pr.cpu_hist, now, ticks as f64 / clk);
            pr.cpu_avg = (100.0 * avg / ncpu).min(100.0);

            if changed || tick >= pr.statm_due {
                if let Some(raw_m) = procfs::read_small(&base.join("statm"), 512) {
                    if let Some(m) = procfs::parse_statm(&raw_m) {
                        pr.commit = m.commit;
                        pr.ws = m.ws;
                        pr.share = m.share;
                        pr.priv_bytes = m.priv_bytes;
                    }
                }
                pr.statm_due = tick + 6;
            }

            if read_io && pr.io_ok != Some(false) {
                if let Some(io_raw) = procfs::read_small(&base.join("io"), 1024) {
                    if let Some(io) = procfs::parse_io(&io_raw) {
                        pr.io_ok = Some(true);
                        let r_new = io.read_bytes;
                        let w_new = io.write_bytes.saturating_sub(io.cancelled_write_bytes);
                        pr.io_moved = !is_new && (r_new != pr.io_r || w_new != pr.io_w);
                        pr.io_r = r_new;
                        pr.io_w = w_new;
                    } else {
                        pr.io_ok = Some(false);
                        pr.io_moved = false;
                    }
                } else {
                    pr.io_ok = Some(false);
                    pr.io_moved = false;
                }
            } else {
                pr.io_moved = false;
            }

            if read_io && pr.io_ok == Some(true) {
                let (rd, wr) = avg_rate2(&mut pr.io_hist, now, pr.io_r as f64, pr.io_w as f64);
                pr.rd = rd;
                pr.wr = wr;
            }
            pr.seen = tick;
            self.procs.insert(pid, pr);
        }

        // Mark vanished PIDs as Terminated for ENDED_KEEP seconds, then drop them.
        let mut to_remove = Vec::new();
        for (&pid, pr) in &mut self.procs {
            if !seen.contains(&pid) {
                match pr.ended {
                    None => {
                        pr.ended = Some(now);
                        pr.cpu = 0.0;
                    }
                    Some(t_end) if now - t_end > ENDED_KEEP => {
                        to_remove.push(pid);
                    }
                    _ => {}
                }
            }
        }
        for pid in to_remove {
            self.procs.remove(&pid);
        }
    }

    fn sample_net(&mut self, now: f64, include_listen: bool) {
        let has_udp = self.tables.iter().any(|r| r.proto == "UDP");
        if now - self.tables_at >= 5.0 || (include_listen && !has_udp) {
            self.tables = sockets::tables(&self.root, include_listen);
            self.tables_at = now;
            let live_map: HashMap<u32, (u64, u64)> = self
                .procs
                .values()
                .filter(|p| p.ended.is_none())
                .map(|p| (p.pid, (p.start, p.ticks)))
                .collect();
            self.inodes.update(&live_map, false);
        }

        let est: Vec<&SocketRow> = self
            .tables
            .iter()
            .filter(|r| r.proto == "TCP" && r.state == sockets::ESTABLISHED)
            .collect();
        let info = self.diag.query(&est);

        let mut conns = Vec::new();
        let mut per_pid: HashMap<u32, (f64, f64)> = HashMap::new();
        let mut per_addr: HashMap<(u32, String), (f64, f64)> = HashMap::new();
        let mut alive_inodes = HashSet::new();

        for r in &self.tables {
            if r.proto != "TCP" || r.state == sockets::LISTEN {
                continue;
            }
            let pid = self.inodes.inode_pid.get(&r.inode).copied();
            let image = pid
                .and_then(|p| self.procs.get(&p))
                .map(|pr| pr.image.clone())
                .unwrap_or_else(|| {
                    if r.inode != 0 {
                        "Access denied".to_string()
                    } else {
                        "System".to_string()
                    }
                });
            let (mut s, mut rv) = (0.0, 0.0);
            let mut loss = None;
            let mut lat = None;
            let mut tot_s = None;
            let mut tot_r = None;
            if let Some(ti) = info.get(&r.inode) {
                alive_inodes.insert(r.inode);
                let h = self.sock_hist.entry(r.inode).or_default();
                let (sr, rr) = avg_rate2(h, now, ti.sent as f64, ti.received as f64);
                s = sr;
                rv = rr;
                lat = Some(ti.rtt_us as f64 / 1000.0);
                loss = Some(if ti.segs_out > 0 {
                    100.0 * ti.retrans as f64 / ti.segs_out as f64
                } else {
                    0.0
                });
                tot_s = Some(ti.sent);
                tot_r = Some(ti.received);
            }
            conns.push(TcpConnRow {
                pid,
                image,
                local: r.local.clone(),
                lport: r.lport,
                remote: r.remote.clone(),
                rport: r.rport,
                state: sockets::tcp_state_name(r.state).to_string(),
                inode: r.inode,
                send_bps: s,
                receive_bps: rv,
                loss,
                latency_ms: lat,
                total_sent: tot_s,
                total_received: tot_r,
            });
            if let Some(p) = pid {
                let e = per_pid.entry(p).or_insert((0.0, 0.0));
                e.0 += s;
                e.1 += rv;
                let ae = per_addr.entry((p, r.remote.clone())).or_insert((0.0, 0.0));
                ae.0 += s;
                ae.1 += rv;
            }
        }

        self.sock_hist.retain(|ino, _| alive_inodes.contains(ino));
        self.conns = conns;

        for pr in self.procs.values_mut() {
            let (ns, nr) = per_pid.get(&pr.pid).copied().unwrap_or((0.0, 0.0));
            if (ns - pr.net_s).abs() > 1e-6 || (nr - pr.net_r).abs() > 1e-6 {
                pr.net_s = ns;
                pr.net_r = nr;
                pr.version = pr.version.wrapping_add(1);
            }
        }

        let mut acts = Vec::new();
        for ((pid, addr), (s, rv)) in per_addr {
            if s + rv > 0.0 {
                let image = self
                    .procs
                    .get(&pid)
                    .map(|p| p.image.clone())
                    .unwrap_or_default();
                acts.push(NetActRow {
                    pid,
                    image,
                    address: addr,
                    send_bps: s,
                    receive_bps: rv,
                    total_bps: s + rv,
                });
            }
        }
        self.net_activity = acts;

        if include_listen {
            let mut out = Vec::new();
            for r in &self.tables {
                let is_listen = (r.proto == "TCP" && r.state == sockets::LISTEN)
                    || (r.proto == "UDP" && r.rport == 0);
                if !is_listen {
                    continue;
                }
                let pid = self.inodes.inode_pid.get(&r.inode).copied();
                let image = pid
                    .and_then(|p| self.procs.get(&p))
                    .map(|pr| pr.image.clone())
                    .unwrap_or_else(|| {
                        if r.inode != 0 {
                            "Access denied".to_string()
                        } else {
                            "System".to_string()
                        }
                    });
                out.push(ListenRow {
                    pid,
                    image,
                    address: r.local.clone(),
                    port: r.lport,
                    protocol: r.proto.to_string(),
                    family: if r.family == sockets::AF_INET6 {
                        "IPv6".to_string()
                    } else {
                        "IPv4".to_string()
                    },
                    inode: r.inode,
                });
            }
            self.listen = out;
        }
    }

    fn sample_files(&mut self, now: f64) {
        let live_keys: HashSet<(u32, u64)> = self
            .procs
            .values()
            .filter(|p| p.ended.is_none())
            .map(|p| (p.pid, p.start))
            .collect();
        self.fd_cursor.retain(|k, _| live_keys.contains(k));

        let busy: Vec<(u32, u64, String, bool)> = self
            .procs
            .values()
            .filter(|p| p.ended.is_none() && (p.rd + p.wr) > 0.0 && p.io_ok == Some(true))
            .map(|p| (p.pid, p.start, p.image.clone(), p.io_moved))
            .collect();

        let mut by_proc: HashMap<(u32, u64), Vec<((u32, u64, i32, String), (u64, u32))>> =
            HashMap::new();
        for (k, v) in &self.file_pos {
            by_proc.entry((k.0, k.1)).or_default().push((k.clone(), *v));
        }

        let mut seen = HashSet::new();
        let mut now_pos = HashMap::new();
        let mut acts = Vec::new();

        for (pid, start, image, io_moved) in busy {
            let proc_key = (pid, start);
            let proc_last = by_proc.get(&proc_key).map(Vec::as_slice).unwrap_or(&[]);
            if !io_moved {
                for (key, (pos, acc)) in proc_last {
                    now_pos.insert(key.clone(), (*pos, *acc));
                    seen.insert(key.clone());
                    Self::push_file_row(&mut self.file_hist, &mut acts, pid, &image, key, *pos, *acc, now);
                }
                continue;
            }

            let fdd = self.root.join(pid.to_string()).join("fd");
            let fdi = self.root.join(pid.to_string()).join("fdinfo");
            let Ok(rd) = fs::read_dir(&fdd) else {
                continue;
            };
            let names: Vec<String> = rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            let n_total = names.len();

            let (batch, carry): (Vec<String>, Vec<((u32, u64, i32, String), (u64, u32))>) =
                if n_total <= FD_BATCH {
                    self.fd_cursor.remove(&proc_key);
                    (names, Vec::new())
                } else {
                    let names_set: HashSet<&str> = names.iter().map(String::as_str).collect();
                    let mut active_rates: Vec<(f64, String)> = Vec::new();
                    for (key, _) in proc_last {
                        let fd_s = key.2.to_string();
                        if !names_set.contains(fd_s.as_str()) {
                            continue;
                        }
                        if let Some(h) = self.file_hist.get(key) {
                            if h.len() >= 2 {
                                let first = h.front().copied().unwrap_or((0.0, 0.0));
                                let last = h.back().copied().unwrap_or((0.0, 0.0));
                                if last.0 > first.0 && last.1 > first.1 {
                                    active_rates.push(((last.1 - first.1) / (last.0 - first.0), fd_s));
                                }
                            }
                        }
                    }
                    if active_rates.len() > FD_ACTIVE_CAP {
                        active_rates.sort_by(|a, b| b.0.total_cmp(&a.0));
                    }
                    let mut active = Vec::new();
                    let mut active_set = HashSet::new();
                    for (_, fd_s) in active_rates {
                        if active_set.insert(fd_s.clone()) {
                            active.push(fd_s);
                            if active.len() >= FD_ACTIVE_CAP {
                                break;
                            }
                        }
                    }
                    let cur = self.fd_cursor.get(&proc_key).copied().unwrap_or(0) % n_total;
                    let end = cur + FD_BATCH;
                    let mut rolling = Vec::with_capacity(FD_BATCH);
                    if end <= n_total {
                        rolling.extend_from_slice(&names[cur..end]);
                    } else {
                        rolling.extend_from_slice(&names[cur..]);
                        rolling.extend_from_slice(&names[..end - n_total]);
                    }
                    self.fd_cursor.insert(proc_key, end % n_total);
                    let mut b = active;
                    for n in rolling {
                        if !active_set.contains(&n) {
                            b.push(n);
                        }
                    }
                    let probed: HashSet<&str> = b.iter().map(String::as_str).collect();
                    let c = proc_last
                        .iter()
                        .filter(|(k, _)| {
                            let fd_s = k.2.to_string();
                            names_set.contains(fd_s.as_str()) && !probed.contains(fd_s.as_str())
                        })
                        .cloned()
                        .collect();
                    (b, c)
                };

            for (key, (pos, acc)) in carry {
                now_pos.insert(key.clone(), (pos, acc));
                seen.insert(key.clone());
                Self::push_file_row(&mut self.file_hist, &mut acts, pid, &image, &key, pos, acc, now);
            }

            for n in batch {
                let Ok(fd_num) = n.parse::<i32>() else {
                    continue;
                };
                let Ok(target) = fs::read_link(fdd.join(&n)) else {
                    continue;
                };
                let path_s = target.to_string_lossy();
                if !path_s.starts_with('/')
                    || path_s.starts_with("/dev/")
                    || path_s.starts_with("/proc/")
                    || path_s.starts_with("/sys/")
                {
                    continue;
                }
                let Some(info) = procfs::read_small(&fdi.join(&n), 128) else {
                    continue;
                };
                let info_s = String::from_utf8_lossy(&info);
                let mut pos = 0u64;
                let mut flags = 0u32;
                let mut ok = false;
                for line in info_s.lines().take(3) {
                    if let Some((k, v)) = line.split_once(':') {
                        match k.trim() {
                            "pos" => {
                                if let Ok(p) = v.trim().parse::<u64>() {
                                    pos = p;
                                    ok = true;
                                }
                            }
                            "flags" => {
                                if let Ok(fl) = u32::from_str_radix(v.trim(), 8) {
                                    flags = fl;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if !ok {
                    continue;
                }
                let key = (pid, start, fd_num, path_s.into_owned());
                let acc = flags & 3;
                seen.insert(key.clone());
                now_pos.insert(key.clone(), (pos, acc));
                Self::push_file_row(&mut self.file_hist, &mut acts, pid, &image, &key, pos, acc, now);
            }
        }

        self.file_hist.retain(|k, _| seen.contains(k));
        self.file_pos = now_pos;
        self.file_activity = acts;
    }

    #[allow(clippy::too_many_arguments)]
    fn push_file_row(
        file_hist: &mut HashMap<(u32, u64, i32, String), VecDeque<(f64, f64)>>,
        acts: &mut Vec<FileActRow>,
        pid: u32,
        image: &str,
        key: &(u32, u64, i32, String),
        pos: u64,
        acc: u32,
        now: f64,
    ) {
        let h = file_hist.entry(key.clone()).or_default();
        if let Some(&(_, last_pos)) = h.back() {
            if (pos as f64) < last_pos {
                h.clear();
            }
        }
        let rate = avg_rate1(h, now, pos as f64);
        if rate <= 0.0 {
            return;
        }
        let (r, w) = match acc {
            0 => (rate, 0.0),
            1 => (0.0, rate),
            2 => (rate / 2.0, rate / 2.0),
            _ => (0.0, 0.0),
        };
        acts.push(FileActRow {
            pid,
            image: image.to_string(),
            file: key.3.clone(),
            read_bps: r,
            write_bps: w,
            total_bps: r + w,
        });
    }

    /// Mounted filesystems on real block devices.
    pub fn storage(&self) -> Vec<StorageRow> {
        let mut out = Vec::new();
        let raw = procfs::read_all(&self.root.join("self/mounts"))
            .or_else(|| procfs::read_all(&self.root.join("mounts")))
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&raw);
        let mut done = HashSet::new();
        for line in text.lines() {
            let p: Vec<&str> = line.split_whitespace().collect();
            if p.len() < 3 || !p[0].starts_with("/dev/") {
                continue;
            }
            let mnt = p[1].replace("\\040", " ");
            let dev_path = fs::canonicalize(p[0]).unwrap_or_else(|_| PathBuf::from(p[0]));
            if !done.insert(dev_path.clone()) {
                continue;
            }
            let Ok(c_mnt) = CString::new(mnt.as_bytes()) else {
                continue;
            };
            let mut st = unsafe { std::mem::zeroed::<libc::statvfs>() };
            if unsafe { libc::statvfs(c_mnt.as_ptr(), &mut st) } != 0 {
                continue;
            }
            let dev_name = dev_path
                .file_name()
                .map(|s| String::from_utf8_lossy(s.as_bytes()).into_owned())
                .unwrap_or_default();
            let disk = self.disk_of(&dev_name);
            out.push(StorageRow {
                device: dev_name,
                disk,
                mount: mnt,
                fs: p[2].to_string(),
                total: (st.f_blocks as u64).saturating_mul(st.f_frsize as u64),
                free: (st.f_bavail as u64).saturating_mul(st.f_frsize as u64),
            });
        }
        out
    }

    pub fn disk_of(&self, part: &str) -> String {
        let link = self.sys.join("class/block").join(part);
        let Ok(real) = fs::canonicalize(&link) else {
            return part.to_string();
        };
        let parent_dir = real.parent();
        let parent_name = parent_dir
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(part);
        if parent_dir.map(|d| d.join("partition").exists()).unwrap_or(false)
            || real.join("partition").exists()
        {
            parent_name.to_string()
        } else {
            part.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_live_sampler_two_ticks_no_panic() {
        let mut s = Sampler::new(None, None);
        s.tick(Want::for_tab("overview"));
        std::thread::sleep(std::time::Duration::from_millis(50));
        s.tick(Want::for_tab("overview"));
        assert!(!s.procs.is_empty());
        assert!(s.mem.total > 0);
        assert!(s.ncpu >= 1);
        assert_eq!(s.hist_cpu.len(), 2);
    }
}
