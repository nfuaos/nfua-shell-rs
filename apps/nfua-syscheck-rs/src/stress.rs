//! Stress & Stability Lab: CPU burn with per-core golden checksums, RAM pattern verifier,
//! offscreen GPU shader burn, and a combined CPU + GPU power burn.
//!
//! Pure Rust + `libc` only. Every test runs on worker threads owned by one supervisor
//! thread; the supervisor samples sensors twice a second, enforces the thermal cutoffs and
//! the duration, and joins every worker before it reports `finished`. Dropping a
//! [`StressHandle`] stops and joins everything, so no burn thread can outlive its owner.

use crate::{privacy, safety, sysroot};
use serde::Serialize;
use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::hint::black_box;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_CPU_CUTOFF_C: f32 = 95.0;
pub const DEFAULT_GPU_CUTOFF_C: f32 = 92.0;
/// RAM always left free for the OS on top of the chosen slice (never trigger the OOM killer).
pub const RAM_HEADROOM_BYTES: u64 = 1536 * MIB;
/// Smallest RAM slice worth testing.
pub const MIN_RAM_BYTES: u64 = MIB;
/// Caps applied when started from an agent session, a test harness, or read-only mode.
pub const SANDBOX_MAX_SECS: u64 = 5;
pub const SANDBOX_MAX_THREADS: usize = 2;
pub const SANDBOX_MAX_RAM_BYTES: u64 = 128 * MIB;
pub const HISTORY_LEN: usize = 240;
const MIB: u64 = 1024 * 1024;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const SAMPLE_MS: u64 = 500;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StressKind {
    Cpu,
    Ram,
    Gpu,
    Power,
}

impl StressKind {
    pub const ALL: [StressKind; 4] = [Self::Cpu, Self::Ram, Self::Gpu, Self::Power];

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cpu" => Some(Self::Cpu),
            "ram" | "mem" | "memory" => Some(Self::Ram),
            "gpu" => Some(Self::Gpu),
            "power" | "combined" | "system" => Some(Self::Power),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU Burn",
            Self::Ram => "RAM Test",
            Self::Gpu => "GPU Burn",
            Self::Power => "Power (CPU+GPU)",
        }
    }

    pub fn uses_cpu_burn(self) -> bool {
        matches!(self, Self::Cpu | Self::Power)
    }

    pub fn uses_gpu(self) -> bool {
        matches!(self, Self::Gpu | Self::Power)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CoreSel {
    All,
    Half,
    Single,
}

impl CoreSel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "half" => Some(Self::Half),
            "single" | "one" | "1" => Some(Self::Single),
            _ => None,
        }
    }

    /// Logical CPUs to burn, picked from the CPUs this process may run on.
    pub fn pick(self, allowed: &[usize]) -> Vec<usize> {
        match self {
            Self::All => allowed.to_vec(),
            Self::Half => allowed[..allowed.len().div_ceil(2)].to_vec(),
            Self::Single => allowed.iter().take(1).copied().collect(),
        }
    }
}

/// Deliberate faults so unit tests can prove the detectors fire.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Corrupt one checksum on this worker slot (index into the picked CPUs).
    CpuSlot(usize),
    /// Flip one bit of one 64-bit word after the first fill of the first pass.
    #[cfg_attr(not(test), allow(dead_code))]
    RamBit { word: usize, bit: u32 },
}

#[derive(Debug, Clone)]
pub struct StressConfig {
    pub kind: StressKind,
    /// `None` = manual: runs until stopped.
    pub duration: Option<Duration>,
    pub cores: CoreSel,
    /// Share of `MemAvailable` to test (25 / 50 / 75).
    pub ram_pct: u8,
    /// Exact RAM slice (still capped by the safe budget); unit tests use tiny ones.
    pub ram_bytes: Option<u64>,
    pub cpu_cutoff_c: f32,
    pub gpu_cutoff_c: f32,
    pub sandbox: bool,
    pub sample_every: Duration,
    #[doc(hidden)]
    pub fault: Option<Fault>,
}

impl StressConfig {
    pub fn new(kind: StressKind) -> Self {
        Self {
            kind,
            duration: Some(Duration::from_secs(60)),
            cores: CoreSel::All,
            ram_pct: 25,
            ram_bytes: None,
            cpu_cutoff_c: DEFAULT_CPU_CUTOFF_C,
            gpu_cutoff_c: DEFAULT_GPU_CUTOFF_C,
            sandbox: safety::gate(false).is_some(),
            sample_every: Duration::from_millis(SAMPLE_MS),
            fault: None,
        }
    }

    /// Clamp every user value into its safe range and apply the sandbox caps.
    pub fn normalized(mut self) -> Self {
        self.cpu_cutoff_c = clamp_cutoff(self.cpu_cutoff_c, DEFAULT_CPU_CUTOFF_C);
        self.gpu_cutoff_c = clamp_cutoff(self.gpu_cutoff_c, DEFAULT_GPU_CUTOFF_C);
        self.ram_pct = self.ram_pct.clamp(1, 75);
        if self.sandbox {
            let cap = Duration::from_secs(SANDBOX_MAX_SECS);
            self.duration = Some(self.duration.map_or(cap, |d| d.min(cap)));
            let ram_cap = self.ram_bytes.unwrap_or(SANDBOX_MAX_RAM_BYTES);
            self.ram_bytes = Some(ram_cap.min(SANDBOX_MAX_RAM_BYTES));
        }
        self
    }
}

fn clamp_cutoff(v: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(40.0, 105.0)
    } else {
        default
    }
}

// ---------------------------------------------------------------------------
// CPU workload: FMA float chain + integer mix + SHA-256 blocks, checked per batch
// ---------------------------------------------------------------------------

pub const GOLDEN_SEEDS: usize = 16;
const FMA_ROUNDS: usize = 3072;
const INT_ROUNDS: usize = 2048;
const SHA_BLOCKS: usize = 24;

const SHA_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];
const SHA_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// One SHA-256 compression round over a 64-byte block.
pub fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *s = s.wrapping_add(v);
    }
}

/// Plain SHA-256 of a byte string (used to self-check the compression function).
#[cfg(test)]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut st = SHA_H0;
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        sha256_compress(&mut st, chunk);
    }
    let mut out = [0u8; 32];
    for (i, v) in st.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

pub fn seed_for(index: usize) -> u64 {
    0xA076_1D64_78BD_642F ^ (index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// One deterministic batch of mixed float / integer / hash work. The same seed always gives
/// the same checksum on a stable CPU; a marginal core flips a bit somewhere along the way.
pub fn cpu_batch(seed: u64) -> u64 {
    let mut sm = seed;
    // 1. Eight independent FMA chains (a contracting map, so values stay finite).
    let mut x = [0f64; 8];
    for v in x.iter_mut() {
        *v = (splitmix(&mut sm) >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
    }
    let k: [f64; 8] = [
        0.013, -0.021, 0.034, -0.055, 0.089, -0.144, 0.233, -0.377,
    ];
    for _ in 0..FMA_ROUNDS {
        let y = x;
        for l in 0..8 {
            x[l] = y[l].mul_add(0.75, y[(l + 1) & 7].mul_add(0.2, k[l]));
        }
    }
    let mut fold = 0u64;
    for v in x {
        fold = fold.rotate_left(9) ^ v.to_bits();
    }

    // 2. Integer mix: multiply, rotate, divide, 128-bit multiply-high.
    let mut h = splitmix(&mut sm) | 1;
    for i in 0..INT_ROUNDS as u64 {
        h = h.rotate_left(13) ^ h.wrapping_mul(0xD6E8_FEB8_6659_FD93);
        h = h.wrapping_add(i ^ (h / ((i | 1) + 7)));
        h ^= ((h as u128 * 0x9FB2_1C65_1E98_DF25u128) >> 64) as u64;
    }

    // 3. SHA-256 over blocks built from the running state.
    let mut st = SHA_H0;
    let mut blk = [0u8; 64];
    for b in 0..SHA_BLOCKS as u64 {
        for (j, c) in blk.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let w = splitmix(&mut sm) ^ fold.rotate_left(j as u32) ^ h.wrapping_add(b);
            c.copy_from_slice(&w.to_le_bytes());
        }
        sha256_compress(&mut st, &blk);
    }
    let digest = ((st[0] as u64) << 32 | st[1] as u64) ^ ((st[6] as u64) << 32 | st[7] as u64);
    fold ^ h.rotate_left(29) ^ digest
}

/// Golden checksums, computed twice (and a third time to break a tie) so one glitch while
/// computing them cannot poison the reference.
pub fn compute_goldens() -> Vec<u64> {
    (0..GOLDEN_SEEDS)
        .map(|i| {
            let s = seed_for(i);
            let a = cpu_batch(s);
            let b = cpu_batch(s);
            if a == b {
                a
            } else {
                let c = cpu_batch(s);
                if c == a {
                    a
                } else {
                    c
                }
            }
        })
        .collect()
}

pub fn allowed_cpus() -> Vec<usize> {
    // SAFETY: zeroed cpu_set_t is a valid empty set; the size passed matches the struct.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            let n = std::thread::available_parallelism().map_or(1, |n| n.get());
            return (0..n).collect();
        }
        (0..libc::CPU_SETSIZE as usize)
            .filter(|&c| libc::CPU_ISSET(c, &set))
            .collect()
    }
}

/// Pin the calling thread to one logical CPU.
pub fn pin_current_thread(cpu: usize) -> bool {
    if cpu >= libc::CPU_SETSIZE as usize {
        return false;
    }
    // SAFETY: as above; pid 0 = the calling thread.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0
    }
}

// ---------------------------------------------------------------------------
// RAM patterns
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RamPattern {
    ZerosOnes,
    Checkerboard,
    StrideInversion,
    Random,
}

impl RamPattern {
    pub const ALL: [RamPattern; 4] = [
        Self::ZerosOnes,
        Self::Checkerboard,
        Self::StrideInversion,
        Self::Random,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::ZerosOnes => "All-Zeros & All-Ones",
            Self::Checkerboard => "Alternating Checkerboard",
            Self::StrideInversion => "64-Byte Cache-Line Stride & Inversion",
            Self::Random => "Xoshiro256++ Random Fill + Verify",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RamError {
    /// Byte offset inside the tested slice.
    pub byte_offset: u64,
    pub expected: u64,
    pub actual: u64,
    pub pattern: &'static str,
}

impl RamError {
    pub fn describe(&self) -> String {
        format!(
            "{}: offset 0x{:x} expected 0x{:016x} got 0x{:016x} (flipped bits 0x{:016x})",
            self.pattern,
            self.byte_offset,
            self.expected,
            self.actual,
            self.expected ^ self.actual
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChunkResult {
    pub bit_errors: u64,
    pub first: Option<RamError>,
    pub bytes_moved: u64,
    pub completed: bool,
}

/// Xoshiro256++ (public-domain algorithm), seeded through splitmix64.
#[derive(Clone)]
pub struct Xoshiro256pp {
    s: [u64; 4],
}

impl Xoshiro256pp {
    pub fn new(seed: u64) -> Self {
        let mut sm = seed;
        Self {
            s: [
                splitmix(&mut sm),
                splitmix(&mut sm),
                splitmix(&mut sm),
                splitmix(&mut sm),
            ],
        }
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let s = &mut self.s;
        let result = s[0].wrapping_add(s[3]).rotate_left(23).wrapping_add(s[0]);
        let t = s[1] << 17;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = s[3].rotate_left(45);
        result
    }
}

#[inline]
fn addr_pattern(global_idx: usize) -> u64 {
    (global_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x5A5A_0F0F_3C3C_C3C3
}

const STOP_EVERY: usize = 1 << 16;

fn fill_with(chunk: &mut [u64], stop: &AtomicBool, mut f: impl FnMut(usize) -> u64) -> bool {
    for (bi, blk) in chunk.chunks_mut(STOP_EVERY).enumerate() {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let base = bi * STOP_EVERY;
        for (i, w) in blk.iter_mut().enumerate() {
            *w = f(base + i);
        }
    }
    true
}

/// Compare every word with its expected value. A bad word is counted, then rewritten with
/// the expected value so one transient flip is not counted again by the next phase (a
/// stuck cell still fails again).
fn verify_with(
    chunk: &mut [u64],
    base_idx: usize,
    pattern: RamPattern,
    stop: &AtomicBool,
    res: &mut ChunkResult,
    mut f: impl FnMut(usize) -> u64,
) -> bool {
    for (bi, blk) in chunk.chunks_mut(STOP_EVERY).enumerate() {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let base = bi * STOP_EVERY;
        for (i, slot) in blk.iter_mut().enumerate() {
            let exp = f(base + i);
            let w = *slot;
            if w != exp {
                *slot = exp;
                res.bit_errors += u64::from((w ^ exp).count_ones());
                if res.first.is_none() {
                    res.first = Some(RamError {
                        byte_offset: ((base_idx + base + i) * 8) as u64,
                        expected: exp,
                        actual: w,
                        pattern: pattern.label(),
                    });
                }
            }
        }
    }
    true
}

/// Run every phase of one pattern over one chunk. `base_idx` is the chunk's first word in
/// the whole slice (for offsets and address-derived values); `fault` flips one bit right
/// after the first fill (test hook).
pub fn run_pattern_on_chunk(
    chunk: &mut [u64],
    base_idx: usize,
    pattern: RamPattern,
    pass_seed: u64,
    stop: &AtomicBool,
    fault: Option<(usize, u32)>,
) -> ChunkResult {
    let mut res = ChunkResult::default();
    let len = chunk.len();
    let bytes = (len * 8) as u64;
    let mut fault = fault.filter(|(w, _)| *w >= base_idx && *w < base_idx + len);
    let mut inject = |chunk: &mut [u64]| {
        if let Some((w, bit)) = fault.take() {
            chunk[w - base_idx] ^= 1u64 << (bit & 63);
        }
    };

    macro_rules! phase {
        ($fill:expr, $expect:expr) => {{
            if !fill_with(chunk, stop, $fill) {
                return res;
            }
            inject(chunk);
            black_box(&mut *chunk);
            if !verify_with(chunk, base_idx, pattern, stop, &mut res, $expect) {
                return res;
            }
            res.bytes_moved += bytes * 2;
        }};
    }

    match pattern {
        RamPattern::ZerosOnes => {
            phase!(|_| 0u64, |_| 0u64);
            phase!(|_| u64::MAX, |_| u64::MAX);
        }
        RamPattern::Checkerboard => {
            const A: u64 = 0xAAAA_AAAA_AAAA_AAAA;
            const F: u64 = 0x5555_5555_5555_5555;
            let ab = |i: usize| if (base_idx + i) & 1 == 0 { A } else { F };
            let ba = |i: usize| if (base_idx + i) & 1 == 0 { F } else { A };
            phase!(ab, ab);
            phase!(ba, ba);
        }
        RamPattern::StrideInversion => {
            // One word per 64-byte line per sweep: every access lands on a new cache line.
            for lane in 0..8 {
                let mut i = lane;
                let mut n = 0usize;
                while i < len {
                    chunk[i] = addr_pattern(base_idx + i);
                    i += 8;
                    n += 1;
                    if n.is_multiple_of(STOP_EVERY) && stop.load(Ordering::Relaxed) {
                        return res;
                    }
                }
            }
            inject(chunk);
            black_box(&mut *chunk);
            if !verify_with(chunk, base_idx, pattern, stop, &mut res, |i| {
                addr_pattern(base_idx + i)
            }) {
                return res;
            }
            for lane in (0..8).rev() {
                let mut i = lane;
                let mut n = 0usize;
                while i < len {
                    chunk[i] = !chunk[i];
                    i += 8;
                    n += 1;
                    if n.is_multiple_of(STOP_EVERY) && stop.load(Ordering::Relaxed) {
                        return res;
                    }
                }
            }
            black_box(&mut *chunk);
            if !verify_with(chunk, base_idx, pattern, stop, &mut res, |i| {
                !addr_pattern(base_idx + i)
            }) {
                return res;
            }
            res.bytes_moved += bytes * 4;
        }
        RamPattern::Random => {
            let seed = pass_seed ^ (base_idx as u64).wrapping_mul(0xA24B_AED4_963E_E407);
            let mut rng = Xoshiro256pp::new(seed);
            if !fill_with(chunk, stop, |_| rng.next_u64()) {
                return res;
            }
            inject(chunk);
            black_box(&mut *chunk);
            let mut rng = Xoshiro256pp::new(seed);
            if !verify_with(chunk, base_idx, pattern, stop, &mut res, |_| rng.next_u64()) {
                return res;
            }
            res.bytes_moved += bytes * 2;
        }
    }
    res.completed = true;
    res
}

/// Safe RAM slice: `pct` of `MemAvailable`, never closer than [`RAM_HEADROOM_BYTES`] to
/// running out, rounded down to whole MiB. `0` = not enough free memory to test safely.
pub fn ram_budget(avail_bytes: u64, pct: u8) -> u64 {
    let pct = u64::from(pct.clamp(1, 75));
    let want = (u128::from(avail_bytes) * u128::from(pct) / 100) as u64;
    let cap = avail_bytes.saturating_sub(RAM_HEADROOM_BYTES);
    let b = want.min(cap) / MIB * MIB;
    if b < MIN_RAM_BYTES {
        0
    } else {
        b
    }
}

pub fn mem_available_bytes() -> Option<u64> {
    let txt = sysroot::read_text("/proc/meminfo")?;
    txt.lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .map(|kb| kb * 1024)
}

// ---------------------------------------------------------------------------
// Sensors (read-only sysfs / procfs, `$NFUA_SYSROOT` aware)
// ---------------------------------------------------------------------------

const CPU_HWMON_NAMES: &[&str] = &["k10temp", "zenpower", "coretemp", "cpu_thermal"];

fn read_num(path: &str) -> Option<f64> {
    sysroot::read_text(path)?.trim().parse::<f64>().ok()
}

/// CPU package temperature: the package / control sensor of the CPU hwmon driver.
pub fn read_cpu_temp() -> Option<f32> {
    for dev in sysroot::listdir("/sys/class/hwmon") {
        let base = format!("/sys/class/hwmon/{dev}");
        let name = sysroot::read_text(&format!("{base}/name")).unwrap_or_default();
        if !CPU_HWMON_NAMES.contains(&name.as_str()) {
            continue;
        }
        let mut best: Option<(u8, f64)> = None;
        for f in sysroot::listdir(&base) {
            let Some(idx) = f.strip_prefix("temp").and_then(|r| r.strip_suffix("_input")) else {
                continue;
            };
            let Some(milli) = read_num(&format!("{base}/{f}")) else {
                continue;
            };
            let label = sysroot::read_text(&format!("{base}/temp{idx}_label")).unwrap_or_default();
            let rank = match label.as_str() {
                "Tdie" => 4,
                "Tctl" => 3,
                l if l.starts_with("Package") => 4,
                _ if idx == "1" => 2,
                _ => 1,
            };
            if best.is_none_or(|(r, _)| rank > r) {
                best = Some((rank, milli));
            }
        }
        if let Some((_, m)) = best {
            return Some((m / 1000.0) as f32);
        }
    }
    None
}

/// Average current clock across the online CPUs.
pub fn read_cpu_mhz() -> Option<f32> {
    let mut sum = 0f64;
    let mut n = 0u32;
    for d in sysroot::listdir("/sys/devices/system/cpu") {
        let Some(rest) = d.strip_prefix("cpu") else {
            continue;
        };
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Some(khz) = read_num(&format!("/sys/devices/system/cpu/{d}/cpufreq/scaling_cur_freq")) {
            sum += khz / 1000.0;
            n += 1;
        }
    }
    if n > 0 {
        return Some((sum / f64::from(n)) as f32);
    }
    // No cpufreq driver (clock fixed in firmware): the kernel's per-CPU estimate.
    let txt = sysroot::read_text("/proc/cpuinfo")?;
    let v: Vec<f64> = txt
        .lines()
        .filter(|l| l.starts_with("cpu MHz"))
        .filter_map(|l| l.split(':').nth(1)?.trim().parse().ok())
        .collect();
    (!v.is_empty()).then(|| (v.iter().sum::<f64>() / v.len() as f64) as f32)
}

/// Package power from the RAPL energy counter (often root-only: then `None`).
#[derive(Default)]
pub struct RaplReader {
    last: Option<(u64, Instant)>,
}

impl RaplReader {
    const BASE: &'static str = "/sys/class/powercap/intel-rapl/intel-rapl:0";

    pub fn sample(&mut self) -> Option<f32> {
        self.sample_at(Instant::now())
    }

    pub fn sample_at(&mut self, now: Instant) -> Option<f32> {
        let uj = read_num(&format!("{}/energy_uj", Self::BASE))? as u64;
        let prev = self.last.replace((uj, now));
        let (p_uj, p_t) = prev?;
        let dt = now.checked_duration_since(p_t)?.as_secs_f64();
        if dt <= 0.0 {
            return None;
        }
        let delta = if uj >= p_uj {
            uj - p_uj
        } else {
            let range = read_num(&format!("{}/max_energy_range_uj", Self::BASE))? as u64;
            range.saturating_sub(p_uj) + uj
        };
        Some((delta as f64 / 1e6 / dt) as f32)
    }
}

/// Machine-check interrupts (`MCE:` row of `/proc/interrupts`) plus EDAC corrected /
/// uncorrected memory errors. A rise during a burn means the hardware reported a fault.
pub fn read_hw_error_count() -> Option<u64> {
    let mut total = None;
    if let Some(txt) = sysroot::read_text("/proc/interrupts") {
        for line in txt.lines() {
            let t = line.trim_start();
            if let Some(rest) = t.strip_prefix("MCE:") {
                let s: u64 = rest
                    .split_whitespace()
                    .map_while(|v| v.parse::<u64>().ok())
                    .sum();
                total = Some(total.unwrap_or(0) + s);
            }
        }
    }
    for mc in sysroot::listdir("/sys/devices/system/edac/mc") {
        for f in ["ce_count", "ue_count"] {
            if let Some(v) = read_num(&format!("/sys/devices/system/edac/mc/{mc}/{f}")) {
                total = Some(total.unwrap_or(0) + v as u64);
            }
        }
    }
    total
}

/// Whole-system CPU busy percentage between two `/proc/stat` reads.
#[derive(Default)]
pub struct CpuLoadReader {
    last: Option<(u64, u64)>,
}

impl CpuLoadReader {
    pub fn sample(&mut self) -> Option<f32> {
        let txt = sysroot::read_text("/proc/stat")?;
        let line = txt.lines().find(|l| l.starts_with("cpu "))?;
        let v: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|x| x.parse().ok())
            .collect();
        if v.len() < 4 {
            return None;
        }
        let idle = v[3] + v.get(4).copied().unwrap_or(0);
        let total: u64 = v.iter().take(8).sum();
        let (pi, pt) = self.last.replace((idle, total))?;
        let dt = total.saturating_sub(pt);
        if dt == 0 {
            return None;
        }
        let di = idle.saturating_sub(pi);
        Some(((dt - di.min(dt)) as f64 * 100.0 / dt as f64) as f32)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct GpuSensors {
    pub temp_c: Option<f32>,
    pub load_pct: Option<f32>,
    pub watts: Option<f32>,
    pub core_mhz: Option<f32>,
    pub mem_mhz: Option<f32>,
    pub fan_pct: Option<f32>,
    /// `None` = unknown, `Some("")` = not throttling.
    pub throttle: Option<String>,
    pub source: String,
}

fn num_field(s: &str) -> Option<f32> {
    let t = s.trim();
    t.parse::<f32>().ok().filter(|v| v.is_finite())
}

/// Clock-limit reason bits of the vendor query tool (idle / app-clock bits are not limits).
pub fn decode_throttle_mask(mask: u64) -> String {
    const BITS: [(u64, &str); 6] = [
        (0x4, "power cap"),
        (0x8, "hardware slowdown"),
        (0x20, "thermal (software)"),
        (0x40, "thermal (hardware)"),
        (0x80, "power brake"),
        (0x100, "display clock"),
    ];
    BITS.iter()
        .filter(|(b, _)| mask & b != 0)
        .map(|(_, n)| *n)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parse one CSV line: temp, util, power, gr clock, mem clock, fan, throttle mask.
pub fn parse_vendor_smi_line(line: &str) -> Option<GpuSensors> {
    let f: Vec<&str> = line.split(',').map(str::trim).collect();
    if f.len() < 7 {
        return None;
    }
    let throttle = {
        let raw = f[6].trim_start_matches("0x");
        u64::from_str_radix(raw, 16).ok().map(decode_throttle_mask)
    };
    let s = GpuSensors {
        temp_c: num_field(f[0]),
        load_pct: num_field(f[1]),
        watts: num_field(f[2]),
        core_mhz: num_field(f[3]),
        mem_mhz: num_field(f[4]),
        fan_pct: num_field(f[5]),
        throttle,
        source: "driver query tool".into(),
    };
    (s.temp_c.is_some() || s.load_pct.is_some()).then_some(s)
}

fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t0.elapsed() < timeout => std::thread::sleep(Duration::from_millis(15)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn vendor_smi_path() -> Option<&'static str> {
    ["/usr/bin/nvidia-smi", "/bin/nvidia-smi", "/usr/local/bin/nvidia-smi"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
}

/// GPU sensors from the DRM hwmon nodes (open-source kernel GPU drivers).
pub fn read_drm_gpu_sensors() -> Option<GpuSensors> {
    for card in sysroot::listdir("/sys/class/drm") {
        if !card.starts_with("card") || card.contains('-') {
            continue;
        }
        let dev = format!("/sys/class/drm/{card}/device");
        let mut s = GpuSensors {
            source: "sysfs".into(),
            ..Default::default()
        };
        s.load_pct = read_num(&format!("{dev}/gpu_busy_percent")).map(|v| v as f32);
        if let Some(hw) = sysroot::listdir(&format!("{dev}/hwmon")).into_iter().next() {
            let b = format!("{dev}/hwmon/{hw}");
            s.temp_c = read_num(&format!("{b}/temp1_input")).map(|v| (v / 1000.0) as f32);
            s.watts = read_num(&format!("{b}/power1_average"))
                .or_else(|| read_num(&format!("{b}/power1_input")))
                .map(|v| (v / 1e6) as f32);
            s.core_mhz = read_num(&format!("{b}/freq1_input")).map(|v| (v / 1e6) as f32);
            s.mem_mhz = read_num(&format!("{b}/freq2_input")).map(|v| (v / 1e6) as f32);
            if let Some(pwm) = read_num(&format!("{b}/pwm1")) {
                let max = read_num(&format!("{b}/pwm1_max")).unwrap_or(255.0).max(1.0);
                s.fan_pct = Some((pwm * 100.0 / max) as f32);
            }
        }
        if s.temp_c.is_some() || s.load_pct.is_some() {
            return Some(s);
        }
    }
    None
}

pub fn read_gpu_sensors() -> Option<GpuSensors> {
    if !sysroot::is_mocked() {
        if let Some(tool) = vendor_smi_path() {
            let out = run_with_timeout(
                Command::new(tool).args([
                    "--query-gpu=temperature.gpu,utilization.gpu,power.draw,clocks.gr,clocks.mem,fan.speed,clocks_throttle_reasons.active",
                    "--format=csv,noheader,nounits",
                ]),
                Duration::from_secs(2),
            );
            if let Some(s) = out.as_deref().and_then(|o| o.lines().next()).and_then(parse_vendor_smi_line) {
                return Some(s);
            }
        }
    }
    read_drm_gpu_sensors()
}

// ---------------------------------------------------------------------------
// Safety limits
// ---------------------------------------------------------------------------

/// Why a running test must stop now, or `None` to keep going.
pub fn check_limits(
    kind: StressKind,
    cpu_temp: Option<f32>,
    gpu_temp: Option<f32>,
    cpu_cutoff: f32,
    gpu_cutoff: f32,
    elapsed: Duration,
    duration: Option<Duration>,
) -> Option<String> {
    if let Some(t) = cpu_temp {
        if t >= cpu_cutoff {
            return Some(format!(
                "Stopped safely: CPU hit {:.0} °C thermal limit",
                cpu_cutoff
            ));
        }
    }
    if kind.uses_gpu() {
        if let Some(t) = gpu_temp {
            if t >= gpu_cutoff {
                return Some(format!(
                    "Stopped safely: GPU hit {:.0} °C thermal limit",
                    gpu_cutoff
                ));
            }
        }
    }
    if let Some(d) = duration {
        if elapsed >= d {
            return Some(format!("Completed: {} duration reached", fmt_duration(d)));
        }
    }
    None
}

pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 && s.is_multiple_of(60) {
        format!("{} min", s / 60)
    } else if s >= 60 {
        format!("{}:{:02} min", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

// ---------------------------------------------------------------------------
// Shared live state and snapshots
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Sample {
    pub t: f32,
    pub temp_c: Option<f32>,
    pub load_pct: Option<f32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoreSnap {
    pub cpu: usize,
    pub iterations: u64,
    pub errors: u64,
    pub pinned: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RamSnap {
    pub tested_bytes: u64,
    pub tested_gib: f64,
    pub pattern: String,
    pub passes: u64,
    pub gbps: f64,
    pub bit_errors: u64,
    pub first_error: Option<String>,
    pub threads: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuSnap {
    pub renderer: String,
    pub software: bool,
    pub resolution: String,
    pub frames: u64,
    pub fps: f64,
    pub sensors: Option<GpuSensors>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StressSnapshot {
    pub kind: StressKind,
    pub running: bool,
    pub finished: bool,
    pub elapsed_s: f64,
    pub duration_s: Option<f64>,
    pub stop_reason: Option<String>,
    pub sandbox: bool,
    pub notes: Vec<String>,
    pub errors_total: u64,
    pub first_error: Option<String>,
    pub verdict: &'static str,
    pub cores: Vec<CoreSnap>,
    pub cpu_temp_c: Option<f32>,
    pub cpu_peak_temp_c: Option<f32>,
    pub cpu_mhz: Option<f32>,
    pub cpu_watts: Option<f32>,
    pub cpu_load_pct: Option<f32>,
    pub hw_errors_delta: Option<u64>,
    pub cpu_cutoff_c: f32,
    pub gpu_cutoff_c: f32,
    pub ram: Option<RamSnap>,
    pub gpu: Option<GpuSnap>,
    #[serde(skip)]
    pub history: Vec<Sample>,
}


#[derive(Default)]
struct Telemetry {
    cpu_temp: Option<f32>,
    cpu_peak: Option<f32>,
    cpu_mhz: Option<f32>,
    cpu_watts: Option<f32>,
    cpu_load: Option<f32>,
    hw_base: Option<u64>,
    hw_now: Option<u64>,
    gpu: Option<GpuSensors>,
    fps: f64,
    history: VecDeque<Sample>,
}

struct CoreStat {
    cpu: usize,
    iterations: AtomicU64,
    errors: AtomicU64,
    pinned: AtomicBool,
}

#[derive(Default)]
struct RamLive {
    tested_bytes: AtomicU64,
    pattern: AtomicUsize,
    passes: AtomicU64,
    bit_errors: AtomicU64,
    gbps_milli: AtomicU64,
    threads: AtomicUsize,
}

#[derive(Default)]
struct GpuLive {
    frames: AtomicU64,
    started: AtomicBool,
    failed: AtomicBool,
    info: Mutex<(String, bool, String)>,
    error: Mutex<Option<String>>,
}

struct Shared {
    cfg: StressConfig,
    started: Instant,
    stop: Arc<AtomicBool>,
    finished: AtomicBool,
    ended_at: Mutex<Option<Instant>>,
    stop_reason: Mutex<Option<String>>,
    first_error: Mutex<Option<String>>,
    notes: Mutex<Vec<String>>,
    cores: Vec<CoreStat>,
    ram: Option<RamLive>,
    gpu: Option<GpuLive>,
    tel: Mutex<Telemetry>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn set_reason_once(&self, why: String) {
        let mut r = lock(&self.stop_reason);
        if r.is_none() {
            *r = Some(why);
        }
    }

    fn record_error(&self, msg: String) {
        let mut f = lock(&self.first_error);
        if f.is_none() {
            *f = Some(msg);
        }
    }

    fn snapshot(&self) -> StressSnapshot {
        let finished = self.finished.load(Ordering::Acquire);
        let end = lock(&self.ended_at).unwrap_or_else(Instant::now);
        let elapsed = end.saturating_duration_since(self.started).as_secs_f64();
        let cores: Vec<CoreSnap> = self
            .cores
            .iter()
            .map(|c| CoreSnap {
                cpu: c.cpu,
                iterations: c.iterations.load(Ordering::Relaxed),
                errors: c.errors.load(Ordering::Relaxed),
                pinned: c.pinned.load(Ordering::Relaxed),
            })
            .collect();
        let tel = lock(&self.tel);
        let ram = self.ram.as_ref().map(|r| {
            let bytes = r.tested_bytes.load(Ordering::Relaxed);
            let pat = RamPattern::ALL[r.pattern.load(Ordering::Relaxed) % 4];
            RamSnap {
                tested_bytes: bytes,
                tested_gib: bytes as f64 / GIB,
                pattern: pat.label().into(),
                passes: r.passes.load(Ordering::Relaxed),
                gbps: r.gbps_milli.load(Ordering::Relaxed) as f64 / 1000.0,
                bit_errors: r.bit_errors.load(Ordering::Relaxed),
                first_error: None,
                threads: r.threads.load(Ordering::Relaxed),
            }
        });
        let gpu = self.gpu.as_ref().map(|g| {
            let (renderer, software, resolution) = lock(&g.info).clone();
            GpuSnap {
                renderer,
                software,
                resolution,
                frames: g.frames.load(Ordering::Relaxed),
                fps: tel.fps,
                sensors: tel.gpu.clone(),
                error: lock(&g.error).clone(),
            }
        });
        let core_errs: u64 = cores.iter().map(|c| c.errors).sum();
        let ram_errs = ram.as_ref().map_or(0, |r| r.bit_errors);
        let errors_total = core_errs + ram_errs;
        let first_error = lock(&self.first_error).clone();
        let ram = ram.map(|mut r| {
            if r.bit_errors > 0 {
                r.first_error = first_error.clone();
            }
            r
        });
        let stop_reason = lock(&self.stop_reason).clone();
        let hw_errors_delta = match (tel.hw_base, tel.hw_now) {
            (Some(b), Some(n)) => Some(n.saturating_sub(b)),
            _ => None,
        };
        let thermal = stop_reason
            .as_deref()
            .is_some_and(|r| r.contains("thermal limit"));
        let verdict = if errors_total > 0 || hw_errors_delta.unwrap_or(0) > 0 {
            "UNSTABLE"
        } else if thermal {
            "THERMAL STOP"
        } else if finished {
            "STABLE"
        } else {
            "RUNNING"
        };
        StressSnapshot {
            kind: self.cfg.kind,
            running: !finished,
            finished,
            elapsed_s: elapsed,
            duration_s: self.cfg.duration.map(|d| d.as_secs_f64()),
            stop_reason,
            sandbox: self.cfg.sandbox,
            notes: lock(&self.notes).clone(),
            errors_total,
            first_error,
            verdict,
            cores,
            cpu_temp_c: tel.cpu_temp,
            cpu_peak_temp_c: tel.cpu_peak,
            cpu_mhz: tel.cpu_mhz,
            cpu_watts: tel.cpu_watts,
            cpu_load_pct: tel.cpu_load,
            hw_errors_delta,
            cpu_cutoff_c: self.cfg.cpu_cutoff_c,
            gpu_cutoff_c: self.cfg.gpu_cutoff_c,
            ram,
            gpu,
            history: tel.history.iter().copied().collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

pub type Notify = Box<dyn Fn() + Send + 'static>;

/// Owner of one running test. Dropping it stops the test and joins every thread.
pub struct StressHandle {
    shared: Arc<Shared>,
    supervisor: Option<JoinHandle<()>>,
}

impl StressHandle {
    /// Start a test. `notify` is called from the supervisor after every sample and once at
    /// the end (the GUI uses it to wake its event loop; zero polling while idle).
    pub fn start(cfg: StressConfig, notify: Option<Notify>) -> Result<Self, String> {
        let cfg = cfg.normalized();
        let mut notes = Vec::new();
        if cfg.sandbox {
            notes.push(format!(
                "Sandbox caps: at most {SANDBOX_MAX_SECS} s, {SANDBOX_MAX_THREADS} CPU threads, {} MiB RAM, no GPU load.",
                SANDBOX_MAX_RAM_BYTES / MIB
            ));
        }
        if cfg.kind == StressKind::Gpu && cfg.sandbox {
            return Err(
                "GPU burn is disabled in this session (agent session, test harness, or read-only mode)."
                    .into(),
            );
        }

        let mut cpus = Vec::new();
        if cfg.kind.uses_cpu_burn() {
            cpus = cfg.cores.pick(&allowed_cpus());
            if cfg.sandbox {
                cpus.truncate(SANDBOX_MAX_THREADS);
            }
            if cpus.is_empty() {
                return Err("No CPU is available to this process.".into());
            }
        }

        let mut ram_bytes = 0u64;
        if cfg.kind == StressKind::Ram {
            let avail = mem_available_bytes().ok_or("Cannot read MemAvailable from /proc/meminfo.")?;
            let budget = ram_budget(avail, cfg.ram_pct);
            ram_bytes = cfg.ram_bytes.map_or(budget, |b| b.min(budget)) / 8 * 8;
            if budget == 0 || ram_bytes < 8 {
                return Err(format!(
                    "Not enough free memory to test safely ({:.1} GiB available, {:.1} GiB is kept free for the system).",
                    avail as f64 / GIB,
                    RAM_HEADROOM_BYTES as f64 / GIB
                ));
            }
        }

        let gpu_wanted = cfg.kind.uses_gpu() && !cfg.sandbox;
        if cfg.kind == StressKind::Power && cfg.sandbox {
            notes.push("GPU half of the power burn skipped in this session.".into());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            started: Instant::now(),
            stop: stop.clone(),
            finished: AtomicBool::new(false),
            ended_at: Mutex::new(None),
            stop_reason: Mutex::new(None),
            first_error: Mutex::new(None),
            notes: Mutex::new(notes),
            cores: cpus
                .iter()
                .map(|&cpu| CoreStat {
                    cpu,
                    iterations: AtomicU64::new(0),
                    errors: AtomicU64::new(0),
                    pinned: AtomicBool::new(false),
                })
                .collect(),
            ram: (cfg.kind == StressKind::Ram).then(RamLive::default),
            gpu: gpu_wanted.then(GpuLive::default),
            tel: Mutex::new(Telemetry::default()),
            cfg,
        });
        {
            let mut t = lock(&shared.tel);
            t.hw_base = read_hw_error_count();
            t.hw_now = t.hw_base;
            t.cpu_temp = read_cpu_temp();
            t.cpu_peak = t.cpu_temp;
        }

        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        let spawn_err = |e: std::io::Error| format!("Could not start a worker thread: {e}");

        if !cpus.is_empty() {
            let goldens = Arc::new(compute_goldens());
            for slot in 0..cpus.len() {
                let sh = shared.clone();
                let g = goldens.clone();
                let h = std::thread::Builder::new()
                    .name(format!("stress-cpu{slot}"))
                    .spawn(move || cpu_worker(slot, &sh, &g));
                match h {
                    Ok(h) => workers.push(h),
                    Err(e) => {
                        stop.store(true, Ordering::Release);
                        for w in workers {
                            let _ = w.join();
                        }
                        return Err(spawn_err(e));
                    }
                }
            }
        }
        if shared.ram.is_some() {
            let sh = shared.clone();
            match std::thread::Builder::new()
                .name("stress-ram".into())
                .spawn(move || ram_master(&sh, ram_bytes))
            {
                Ok(h) => workers.push(h),
                Err(e) => return Err(spawn_err(e)),
            }
        }
        if shared.gpu.is_some() {
            let sh = shared.clone();
            match std::thread::Builder::new()
                .name("stress-gpu".into())
                .spawn(move || gpu_worker(&sh))
            {
                Ok(h) => workers.push(h),
                Err(e) => {
                    stop.store(true, Ordering::Release);
                    for w in workers {
                        let _ = w.join();
                    }
                    return Err(spawn_err(e));
                }
            }
        }

        let sh = shared.clone();
        let supervisor = std::thread::Builder::new()
            .name("stress-supervisor".into())
            .spawn(move || supervise(&sh, workers, notify))
            .map_err(spawn_err)?;
        Ok(Self {
            shared,
            supervisor: Some(supervisor),
        })
    }

    pub fn snapshot(&self) -> StressSnapshot {
        self.shared.snapshot()
    }

    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }

    /// Ask every worker to stop (returns at once; see [`StressHandle::join`]).
    pub fn request_stop(&self, why: &str) {
        self.shared.set_reason_once(why.to_string());
        self.shared.stop.store(true, Ordering::Release);
    }

    /// Stop (if still running), wait for every thread, and return the final snapshot.
    pub fn join(mut self, why: &str) -> StressSnapshot {
        self.request_stop(why);
        if let Some(h) = self.supervisor.take() {
            let _ = h.join();
        }
        self.shared.snapshot()
    }

    /// Run to the end (duration, cutoff, or `external_stop`), then return the final snapshot.
    pub fn wait(self, external_stop: &AtomicBool) -> StressSnapshot {
        while !self.is_finished() {
            if external_stop.load(Ordering::Relaxed) {
                return self.join("Stopped by user");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.join("Stopped by user")
    }
}

impl Drop for StressHandle {
    fn drop(&mut self) {
        if let Some(h) = self.supervisor.take() {
            self.shared.set_reason_once("Stopped: window closed".into());
            self.shared.stop.store(true, Ordering::Release);
            let _ = h.join();
        }
    }
}

fn supervise(sh: &Arc<Shared>, workers: Vec<JoinHandle<()>>, notify: Option<Notify>) {
    let cfg = &sh.cfg;
    let mut rapl = RaplReader::default();
    let mut load = CpuLoadReader::default();
    let _ = rapl.sample();
    let _ = load.sample();
    let mut last_frames = 0u64;
    let mut last_t = Instant::now();
    let mut ticks = 0u64;
    loop {
        // Sleep in short steps so a stop request is honoured within ~25 ms.
        let wake = Instant::now() + cfg.sample_every;
        while Instant::now() < wake && !sh.stop.load(Ordering::Acquire) {
            if workers.iter().all(|w| w.is_finished()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25).min(cfg.sample_every));
        }
        ticks += 1;
        let elapsed = sh.started.elapsed();
        let cpu_temp = read_cpu_temp();
        let gpu = if cfg.kind.uses_gpu() && sh.gpu.is_some() && (ticks % 2 == 1 || cfg.sample_every >= Duration::from_secs(1)) {
            read_gpu_sensors()
        } else {
            None
        };
        let reason = {
            let mut t = lock(&sh.tel);
            t.cpu_temp = cpu_temp;
            if let Some(c) = cpu_temp {
                t.cpu_peak = Some(t.cpu_peak.map_or(c, |p| p.max(c)));
            }
            t.cpu_mhz = read_cpu_mhz();
            t.cpu_watts = rapl.sample();
            t.cpu_load = load.sample();
            t.hw_now = read_hw_error_count().or(t.hw_now);
            if gpu.is_some() {
                t.gpu = gpu;
            }
            if let Some(g) = sh.gpu.as_ref() {
                let f = g.frames.load(Ordering::Relaxed);
                let dt = last_t.elapsed().as_secs_f64().max(1e-3);
                t.fps = (f - last_frames) as f64 / dt;
                last_frames = f;
                last_t = Instant::now();
            }
            let gpu_temp = t.gpu.as_ref().and_then(|g| g.temp_c);
            let (temp, ld) = if cfg.kind == StressKind::Gpu {
                (gpu_temp, t.gpu.as_ref().and_then(|g| g.load_pct))
            } else {
                (cpu_temp, t.cpu_load)
            };
            t.history.push_back(Sample {
                t: elapsed.as_secs_f32(),
                temp_c: temp,
                load_pct: ld,
            });
            while t.history.len() > HISTORY_LEN {
                t.history.pop_front();
            }
            check_limits(
                cfg.kind,
                cpu_temp,
                gpu_temp,
                cfg.cpu_cutoff_c,
                cfg.gpu_cutoff_c,
                elapsed,
                cfg.duration,
            )
        };
        if let Some(why) = reason {
            sh.set_reason_once(why);
            sh.stop.store(true, Ordering::Release);
        }
        if let Some(g) = sh.gpu.as_ref() {
            if g.failed.load(Ordering::Acquire) && cfg.kind == StressKind::Gpu {
                let e = lock(&g.error).clone().unwrap_or_default();
                sh.set_reason_once(format!("GPU burn could not run: {e}"));
                sh.stop.store(true, Ordering::Release);
            }
        }
        if workers.iter().all(|w| w.is_finished()) && !sh.stop.load(Ordering::Acquire) {
            sh.set_reason_once("Stopped: all workers ended".into());
            sh.stop.store(true, Ordering::Release);
        }
        if let Some(n) = notify.as_ref() {
            n();
        }
        if sh.stop.load(Ordering::Acquire) {
            break;
        }
    }
    for w in workers {
        if w.join().is_err() {
            sh.record_error("A stress worker thread crashed.".into());
        }
    }
    *lock(&sh.ended_at) = Some(Instant::now());
    sh.finished.store(true, Ordering::Release);
    if let Some(n) = notify.as_ref() {
        n();
    }
}

fn cpu_worker(slot: usize, sh: &Shared, goldens: &[u64]) {
    let stat = &sh.cores[slot];
    stat.pinned.store(pin_current_thread(stat.cpu), Ordering::Relaxed);
    let inject = sh.cfg.fault == Some(Fault::CpuSlot(slot));
    let mut k = slot % goldens.len();
    let mut n = 0u64;
    while !sh.stop.load(Ordering::Relaxed) {
        let mut r = cpu_batch(seed_for(k));
        if inject && n == 2 {
            r ^= 1 << 17;
        }
        if r != goldens[k] {
            stat.errors.fetch_add(1, Ordering::Relaxed);
            sh.record_error(format!(
                "Core #{}: checksum mismatch in batch {k} (expected 0x{:016x}, got 0x{r:016x})",
                stat.cpu, goldens[k]
            ));
        }
        n += 1;
        stat.iterations.store(n, Ordering::Relaxed);
        k = (k + 1) % goldens.len();
    }
}

fn ram_master(sh: &Shared, bytes: u64) {
    let Some(live) = sh.ram.as_ref() else {
        return;
    };
    let words = (bytes / 8) as usize;
    let mut buf: Vec<u64> = Vec::new();
    if buf.try_reserve_exact(words).is_err() {
        sh.set_reason_once("Stopped: could not reserve the RAM slice".into());
        sh.stop.store(true, Ordering::Release);
        return;
    }
    // Commit pages in steps so a stop during a large allocation is honoured.
    let step = (64 * MIB / 8) as usize;
    while buf.len() < words {
        if sh.stop.load(Ordering::Relaxed) {
            return;
        }
        let n = step.min(words - buf.len());
        buf.resize(buf.len() + n, 0);
    }
    live.tested_bytes.store(bytes, Ordering::Relaxed);
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 8)
        .min(if sh.cfg.sandbox { SANDBOX_MAX_THREADS } else { 8 })
        .min(words.max(1));
    live.threads.store(threads, Ordering::Relaxed);
    let chunk_words = words.div_ceil(threads).div_ceil(8) * 8;
    let mut fault = match sh.cfg.fault {
        Some(Fault::RamBit { word, bit }) => Some((word.min(words.saturating_sub(1)), bit)),
        _ => None,
    };
    let mut pass = 0u64;
    while !sh.stop.load(Ordering::Relaxed) {
        let pat_idx = (pass % 4) as usize;
        let pat = RamPattern::ALL[pat_idx];
        live.pattern.store(pat_idx, Ordering::Relaxed);
        let seed = seed_for(pass as usize + 101);
        let t0 = Instant::now();
        let f = fault.take();
        let results: Vec<ChunkResult> = std::thread::scope(|s| {
            let hs: Vec<_> = buf
                .chunks_mut(chunk_words.max(1))
                .enumerate()
                .map(|(ci, chunk)| {
                    let stop = &*sh.stop;
                    s.spawn(move || run_pattern_on_chunk(chunk, ci * chunk_words, pat, seed, stop, f))
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        let moved: u64 = results.iter().map(|r| r.bytes_moved).sum();
        let errs: u64 = results.iter().map(|r| r.bit_errors).sum();
        if errs > 0 {
            live.bit_errors.fetch_add(errs, Ordering::Relaxed);
            if let Some(e) = results.iter().find_map(|r| r.first.as_ref()) {
                sh.record_error(format!("RAM bit flip — {}", e.describe()));
            }
        }
        let secs = t0.elapsed().as_secs_f64();
        if moved > 0 && secs > 0.0 {
            live.gbps_milli
                .store((moved as f64 / secs / 1e9 * 1000.0) as u64, Ordering::Relaxed);
        }
        if results.iter().all(|r| r.completed) {
            live.passes.fetch_add(1, Ordering::Relaxed);
        }
        pass += 1;
    }
}

// ---------------------------------------------------------------------------
// GPU burn: offscreen EGL context, raymarched torus + fractal fragment shader
// ---------------------------------------------------------------------------

const SOFTWARE_TOKENS: &[&str] = &[
    "llvmpipe",
    "softpipe",
    "swrast",
    "swiftshader",
    "lavapipe",
    "software",
];

pub fn is_software_renderer(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    SOFTWARE_TOKENS.iter().any(|t| low.contains(t))
}

const GPU_VERT: &str = "#version 120
attribute vec2 a_pos;
varying vec2 v_uv;
void main() { v_uv = a_pos * 0.5 + 0.5; gl_Position = vec4(a_pos, 0.0, 1.0); }
";

const GPU_FRAG: &str = "#version 120
varying vec2 v_uv;
uniform float u_time;
mat2 rot(float a) { float c = cos(a); float s = sin(a); return mat2(c, -s, s, c); }
float torus(vec3 p, vec2 t) { vec2 q = vec2(length(p.xz) - t.x, p.y); return length(q) - t.y; }
float scene(vec3 p, float t) {
    p.xy = rot(t * 0.31) * p.xy;
    p.yz = rot(t * 0.23) * p.yz;
    float d = torus(p, vec2(1.0, 0.34));
    vec3 q = p;
    float s = 1.0;
    for (int i = 0; i < 7; i++) {
        q = abs(q) - vec3(0.52, 0.31, 0.44);
        q.xz = rot(0.67 + 0.05 * float(i)) * q.xz;
        q = q * 1.57;
        s *= 1.57;
        d = max(d, -(length(q) - 1.05) / s);
    }
    return d;
}
void main() {
    vec2 uv = v_uv * 2.0 - 1.0;
    uv.x *= 1.7777778;
    float t = u_time;
    vec3 ro = vec3(2.6 * sin(t * 0.2), 0.8 * cos(t * 0.27), 2.6 * cos(t * 0.2));
    vec3 ww = normalize(-ro);
    vec3 uu = normalize(cross(ww, vec3(0.0, 1.0, 0.0)));
    vec3 vv = cross(uu, ww);
    vec3 rd = normalize(uv.x * uu + uv.y * vv + 1.6 * ww);
    float dist = 0.0;
    float glow = 0.0;
    for (int i = 0; i < 140; i++) {
        float d = scene(ro + rd * dist, t);
        glow += exp(-4.0 * abs(d)) * 0.02;
        dist += max(0.008, abs(d) * 0.6);
    }
    vec3 p = ro + rd * min(dist, 6.0);
    vec2 e = vec2(0.002, -0.002);
    vec3 n = normalize(e.xyy * scene(p + e.xyy, t) + e.yyx * scene(p + e.yyx, t)
                     + e.yxy * scene(p + e.yxy, t) + e.xxx * scene(p + e.xxx, t));
    float ao = 0.0;
    for (int k = 1; k < 6; k++) {
        float h = 0.05 * float(k);
        ao += (h - scene(p + n * h, t)) / float(k);
    }
    vec3 l = normalize(vec3(0.6, 0.8, 0.4));
    float diff = max(dot(n, l), 0.0);
    vec3 col = vec3(0.10, 0.45, 0.90) * diff * clamp(1.0 - ao * 2.0, 0.0, 1.0)
             + vec3(0.20, 0.95, 0.70) * glow;
    gl_FragColor = vec4(col / (1.0 + col), 1.0);
}
";

type GlEnum = u32;
type GlUint = u32;
type GlInt = i32;
type GlSizei = i32;
type GlChar = libc::c_char;
type VoidP = *mut libc::c_void;

struct Gl {
    get_string: unsafe extern "C" fn(GlEnum) -> *const u8,
    viewport: unsafe extern "C" fn(GlInt, GlInt, GlSizei, GlSizei),
    finish: unsafe extern "C" fn(),
    draw_arrays: unsafe extern "C" fn(GlEnum, GlInt, GlSizei),
    create_shader: unsafe extern "C" fn(GlEnum) -> GlUint,
    shader_source: unsafe extern "C" fn(GlUint, GlSizei, *const *const GlChar, *const GlInt),
    compile_shader: unsafe extern "C" fn(GlUint),
    get_shaderiv: unsafe extern "C" fn(GlUint, GlEnum, *mut GlInt),
    delete_shader: unsafe extern "C" fn(GlUint),
    create_program: unsafe extern "C" fn() -> GlUint,
    attach_shader: unsafe extern "C" fn(GlUint, GlUint),
    link_program: unsafe extern "C" fn(GlUint),
    get_programiv: unsafe extern "C" fn(GlUint, GlEnum, *mut GlInt),
    use_program: unsafe extern "C" fn(GlUint),
    delete_program: unsafe extern "C" fn(GlUint),
    get_attrib_location: unsafe extern "C" fn(GlUint, *const GlChar) -> GlInt,
    get_uniform_location: unsafe extern "C" fn(GlUint, *const GlChar) -> GlInt,
    uniform1f: unsafe extern "C" fn(GlInt, f32),
    enable_vertex_attrib_array: unsafe extern "C" fn(GlUint),
    vertex_attrib_pointer: unsafe extern "C" fn(GlUint, GlInt, GlEnum, u8, GlSizei, *const libc::c_void),
    gen_buffers: unsafe extern "C" fn(GlSizei, *mut GlUint),
    bind_buffer: unsafe extern "C" fn(GlEnum, GlUint),
    buffer_data: unsafe extern "C" fn(GlEnum, isize, *const libc::c_void, GlEnum),
    delete_buffers: unsafe extern "C" fn(GlSizei, *const GlUint),
    gen_framebuffers: unsafe extern "C" fn(GlSizei, *mut GlUint),
    bind_framebuffer: unsafe extern "C" fn(GlEnum, GlUint),
    delete_framebuffers: unsafe extern "C" fn(GlSizei, *const GlUint),
    gen_renderbuffers: unsafe extern "C" fn(GlSizei, *mut GlUint),
    bind_renderbuffer: unsafe extern "C" fn(GlEnum, GlUint),
    renderbuffer_storage: unsafe extern "C" fn(GlEnum, GlEnum, GlSizei, GlSizei),
    framebuffer_renderbuffer: unsafe extern "C" fn(GlEnum, GlEnum, GlEnum, GlUint),
    check_framebuffer_status: unsafe extern "C" fn(GlEnum) -> GlEnum,
    delete_renderbuffers: unsafe extern "C" fn(GlSizei, *const GlUint),
}

impl Gl {
    /// # Safety
    /// `get_proc` must return valid GL entry points (or null) for a current context.
    unsafe fn load(mut get_proc: impl FnMut(&CStr) -> *const libc::c_void) -> Option<Self> {
        macro_rules! p {
            ($n:literal, $ty:ty) => {{
                let f = get_proc($n);
                if f.is_null() {
                    return None;
                }
                std::mem::transmute::<*const libc::c_void, $ty>(f)
            }};
        }
        Some(Self {
            get_string: p!(c"glGetString", unsafe extern "C" fn(GlEnum) -> *const u8),
            viewport: p!(c"glViewport", unsafe extern "C" fn(GlInt, GlInt, GlSizei, GlSizei)),
            finish: p!(c"glFinish", unsafe extern "C" fn()),
            draw_arrays: p!(c"glDrawArrays", unsafe extern "C" fn(GlEnum, GlInt, GlSizei)),
            create_shader: p!(c"glCreateShader", unsafe extern "C" fn(GlEnum) -> GlUint),
            shader_source: p!(c"glShaderSource", unsafe extern "C" fn(GlUint, GlSizei, *const *const GlChar, *const GlInt)),
            compile_shader: p!(c"glCompileShader", unsafe extern "C" fn(GlUint)),
            get_shaderiv: p!(c"glGetShaderiv", unsafe extern "C" fn(GlUint, GlEnum, *mut GlInt)),
            delete_shader: p!(c"glDeleteShader", unsafe extern "C" fn(GlUint)),
            create_program: p!(c"glCreateProgram", unsafe extern "C" fn() -> GlUint),
            attach_shader: p!(c"glAttachShader", unsafe extern "C" fn(GlUint, GlUint)),
            link_program: p!(c"glLinkProgram", unsafe extern "C" fn(GlUint)),
            get_programiv: p!(c"glGetProgramiv", unsafe extern "C" fn(GlUint, GlEnum, *mut GlInt)),
            use_program: p!(c"glUseProgram", unsafe extern "C" fn(GlUint)),
            delete_program: p!(c"glDeleteProgram", unsafe extern "C" fn(GlUint)),
            get_attrib_location: p!(c"glGetAttribLocation", unsafe extern "C" fn(GlUint, *const GlChar) -> GlInt),
            get_uniform_location: p!(c"glGetUniformLocation", unsafe extern "C" fn(GlUint, *const GlChar) -> GlInt),
            uniform1f: p!(c"glUniform1f", unsafe extern "C" fn(GlInt, f32)),
            enable_vertex_attrib_array: p!(c"glEnableVertexAttribArray", unsafe extern "C" fn(GlUint)),
            vertex_attrib_pointer: p!(c"glVertexAttribPointer", unsafe extern "C" fn(GlUint, GlInt, GlEnum, u8, GlSizei, *const libc::c_void)),
            gen_buffers: p!(c"glGenBuffers", unsafe extern "C" fn(GlSizei, *mut GlUint)),
            bind_buffer: p!(c"glBindBuffer", unsafe extern "C" fn(GlEnum, GlUint)),
            buffer_data: p!(c"glBufferData", unsafe extern "C" fn(GlEnum, isize, *const libc::c_void, GlEnum)),
            delete_buffers: p!(c"glDeleteBuffers", unsafe extern "C" fn(GlSizei, *const GlUint)),
            gen_framebuffers: p!(c"glGenFramebuffers", unsafe extern "C" fn(GlSizei, *mut GlUint)),
            bind_framebuffer: p!(c"glBindFramebuffer", unsafe extern "C" fn(GlEnum, GlUint)),
            delete_framebuffers: p!(c"glDeleteFramebuffers", unsafe extern "C" fn(GlSizei, *const GlUint)),
            gen_renderbuffers: p!(c"glGenRenderbuffers", unsafe extern "C" fn(GlSizei, *mut GlUint)),
            bind_renderbuffer: p!(c"glBindRenderbuffer", unsafe extern "C" fn(GlEnum, GlUint)),
            renderbuffer_storage: p!(c"glRenderbufferStorage", unsafe extern "C" fn(GlEnum, GlEnum, GlSizei, GlSizei)),
            framebuffer_renderbuffer: p!(c"glFramebufferRenderbuffer", unsafe extern "C" fn(GlEnum, GlEnum, GlEnum, GlUint)),
            check_framebuffer_status: p!(c"glCheckFramebufferStatus", unsafe extern "C" fn(GlEnum) -> GlEnum),
            delete_renderbuffers: p!(c"glDeleteRenderbuffers", unsafe extern "C" fn(GlSizei, *const GlUint)),
        })
    }
}

/// Loaded EGL library + context; everything is released in `Drop`, on the same thread.
struct EglCtx {
    egl: VoidP,
    gl_lib: VoidP,
    dpy: VoidP,
    surf: VoidP,
    ctx: VoidP,
    make_cur: unsafe extern "C" fn(VoidP, VoidP, VoidP, VoidP) -> u32,
    destroy_ctx: unsafe extern "C" fn(VoidP, VoidP) -> u32,
    destroy_surf: unsafe extern "C" fn(VoidP, VoidP) -> u32,
    terminate: unsafe extern "C" fn(VoidP) -> u32,
    get_proc: unsafe extern "C" fn(*const libc::c_char) -> *const libc::c_void,
}

impl EglCtx {
    fn open() -> Result<Self, String> {
        // SAFETY: plain dlopen/dlsym of the system EGL; every handle is checked and the
        // partially built state is torn down on each error path.
        unsafe {
            let egl = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            let gl_lib = libc::dlopen(c"libGL.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            let close = || {
                if !egl.is_null() {
                    libc::dlclose(egl);
                }
                if !gl_lib.is_null() {
                    libc::dlclose(gl_lib);
                }
            };
            if egl.is_null() || gl_lib.is_null() {
                close();
                return Err("libEGL.so.1 / libGL.so.1 not available".into());
            }
            macro_rules! sym {
                ($n:literal) => {{
                    let p = libc::dlsym(egl, $n.as_ptr());
                    if p.is_null() {
                        close();
                        return Err(format!("missing EGL symbol {}", $n.to_string_lossy()));
                    }
                    std::mem::transmute::<VoidP, _>(p)
                }};
            }
            let get_dpy: unsafe extern "C" fn(VoidP) -> VoidP = sym!(c"eglGetDisplay");
            let init: unsafe extern "C" fn(VoidP, *mut i32, *mut i32) -> u32 = sym!(c"eglInitialize");
            let terminate: unsafe extern "C" fn(VoidP) -> u32 = sym!(c"eglTerminate");
            let bind_api: unsafe extern "C" fn(u32) -> u32 = sym!(c"eglBindAPI");
            let choose: unsafe extern "C" fn(VoidP, *const i32, *mut VoidP, i32, *mut i32) -> u32 =
                sym!(c"eglChooseConfig");
            let create_pbuf: unsafe extern "C" fn(VoidP, VoidP, *const i32) -> VoidP =
                sym!(c"eglCreatePbufferSurface");
            let destroy_surf: unsafe extern "C" fn(VoidP, VoidP) -> u32 = sym!(c"eglDestroySurface");
            let create_ctx: unsafe extern "C" fn(VoidP, VoidP, VoidP, *const i32) -> VoidP =
                sym!(c"eglCreateContext");
            let destroy_ctx: unsafe extern "C" fn(VoidP, VoidP) -> u32 = sym!(c"eglDestroyContext");
            let make_cur: unsafe extern "C" fn(VoidP, VoidP, VoidP, VoidP) -> u32 = sym!(c"eglMakeCurrent");
            let get_proc: unsafe extern "C" fn(*const libc::c_char) -> *const libc::c_void =
                sym!(c"eglGetProcAddress");

            let dpy = get_dpy(std::ptr::null_mut());
            if dpy.is_null() || init(dpy, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
                close();
                return Err("eglInitialize failed".into());
            }
            // EGL_OPENGL_API
            if bind_api(0x30A2) == 0 {
                terminate(dpy);
                close();
                return Err("eglBindAPI(OpenGL) failed".into());
            }
            // EGL_SURFACE_TYPE = PBUFFER, EGL_RENDERABLE_TYPE = OPENGL, EGL_NONE
            let cfg_attrs: [i32; 5] = [0x3033, 0x0001, 0x3040, 0x0008, 0x3038];
            let mut cfg: VoidP = std::ptr::null_mut();
            let mut n = 0i32;
            if choose(dpy, cfg_attrs.as_ptr(), &mut cfg, 1, &mut n) == 0 || n <= 0 {
                terminate(dpy);
                close();
                return Err("no EGL OpenGL pbuffer config".into());
            }
            // Tiny pbuffer; all rendering goes into an FBO.
            let pb_attrs: [i32; 5] = [0x3057, 16, 0x3056, 16, 0x3038];
            let surf = create_pbuf(dpy, cfg, pb_attrs.as_ptr());
            let ctx_attrs: [i32; 1] = [0x3038];
            let ctx = create_ctx(dpy, cfg, std::ptr::null_mut(), ctx_attrs.as_ptr());
            if surf.is_null() || ctx.is_null() || make_cur(dpy, surf, surf, ctx) == 0 {
                if !ctx.is_null() {
                    destroy_ctx(dpy, ctx);
                }
                if !surf.is_null() {
                    destroy_surf(dpy, surf);
                }
                terminate(dpy);
                close();
                return Err("EGL context activation failed".into());
            }
            Ok(Self {
                egl,
                gl_lib,
                dpy,
                surf,
                ctx,
                make_cur,
                destroy_ctx,
                destroy_surf,
                terminate,
                get_proc,
            })
        }
    }

    fn gl(&self) -> Option<Gl> {
        // SAFETY: the context is current on this thread.
        unsafe {
            Gl::load(|name| {
                let p = (self.get_proc)(name.as_ptr());
                if p.is_null() {
                    libc::dlsym(self.gl_lib, name.as_ptr()).cast_const()
                } else {
                    p
                }
            })
        }
    }
}

impl Drop for EglCtx {
    fn drop(&mut self) {
        // SAFETY: handles were created by `open` on this thread and are released once.
        unsafe {
            (self.make_cur)(self.dpy, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
            (self.destroy_ctx)(self.dpy, self.ctx);
            (self.destroy_surf)(self.dpy, self.surf);
            (self.terminate)(self.dpy);
            libc::dlclose(self.gl_lib);
            libc::dlclose(self.egl);
        }
    }
}

fn gpu_fail(g: &GpuLive, msg: String) {
    *lock(&g.error) = Some(msg);
    g.failed.store(true, Ordering::Release);
}

fn gpu_worker(sh: &Shared) {
    let Some(g) = sh.gpu.as_ref() else {
        return;
    };
    let ctx = match EglCtx::open() {
        Ok(c) => c,
        Err(e) => return gpu_fail(g, e),
    };
    let Some(gl) = ctx.gl() else {
        return gpu_fail(g, "OpenGL 2.0 entry points unavailable".into());
    };
    // SAFETY: all GL calls run on this thread with `ctx` current; objects are deleted below.
    unsafe {
        const GL_RENDERER: u32 = 0x1F01;
        const GL_VENDOR: u32 = 0x1F00;
        let gs = |e: u32| {
            let p = (gl.get_string)(e);
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p.cast()).to_string_lossy().into_owned()
            }
        };
        let renderer = gs(GL_RENDERER);
        let vendor = gs(GL_VENDOR);
        let software = is_software_renderer(&renderer) || is_software_renderer(&vendor);
        let (w, h) = if software { (256, 144) } else { (1920, 1080) };
        let clean = privacy::scrub(&renderer, &[]);
        *lock(&g.info) = (
            if clean.is_empty() { "OpenGL".into() } else { clean },
            software,
            format!("{w}x{h}"),
        );

        let mut fbo = 0;
        let mut rbo = 0;
        (gl.gen_framebuffers)(1, &mut fbo);
        (gl.bind_framebuffer)(0x8D40, fbo);
        (gl.gen_renderbuffers)(1, &mut rbo);
        (gl.bind_renderbuffer)(0x8D41, rbo);
        (gl.renderbuffer_storage)(0x8D41, 0x8058, w, h);
        (gl.framebuffer_renderbuffer)(0x8D40, 0x8CE0, 0x8D41, rbo);
        let cleanup_fb = || {
            (gl.bind_framebuffer)(0x8D40, 0);
            (gl.delete_renderbuffers)(1, &rbo);
            (gl.delete_framebuffers)(1, &fbo);
        };
        if (gl.check_framebuffer_status)(0x8D40) != 0x8CD5 {
            cleanup_fb();
            return gpu_fail(g, "offscreen framebuffer incomplete".into());
        }
        let compile = |kind: u32, src: &str| -> Option<GlUint> {
            let sh = (gl.create_shader)(kind);
            let c = CString::new(src).ok()?;
            let p = c.as_ptr();
            (gl.shader_source)(sh, 1, &p, std::ptr::null());
            (gl.compile_shader)(sh);
            let mut ok = 0;
            (gl.get_shaderiv)(sh, 0x8B81, &mut ok);
            if ok == 0 {
                (gl.delete_shader)(sh);
                return None;
            }
            Some(sh)
        };
        let (Some(vs), Some(fs)) = (compile(0x8B31, GPU_VERT), compile(0x8B30, GPU_FRAG)) else {
            cleanup_fb();
            return gpu_fail(g, "stress shader failed to compile".into());
        };
        let prog = (gl.create_program)();
        (gl.attach_shader)(prog, vs);
        (gl.attach_shader)(prog, fs);
        (gl.link_program)(prog);
        (gl.delete_shader)(vs);
        (gl.delete_shader)(fs);
        let mut linked = 0;
        (gl.get_programiv)(prog, 0x8B82, &mut linked);
        if linked == 0 {
            (gl.delete_program)(prog);
            cleanup_fb();
            return gpu_fail(g, "stress shader failed to link".into());
        }
        let verts: [f32; 12] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, -1.0, 1.0, 1.0, -1.0, 1.0, 1.0];
        let mut vbo = 0;
        (gl.gen_buffers)(1, &mut vbo);
        (gl.bind_buffer)(0x8892, vbo);
        (gl.buffer_data)(0x8892, std::mem::size_of_val(&verts) as isize, verts.as_ptr().cast(), 0x88E4);
        let pos = (gl.get_attrib_location)(prog, c"a_pos".as_ptr());
        let tloc = (gl.get_uniform_location)(prog, c"u_time".as_ptr());
        (gl.viewport)(0, 0, w, h);
        (gl.use_program)(prog);
        if pos >= 0 {
            (gl.enable_vertex_attrib_array)(pos as GlUint);
            (gl.vertex_attrib_pointer)(pos as GlUint, 2, 0x1406, 0, 0, std::ptr::null());
        }
        g.started.store(true, Ordering::Release);
        let t0 = Instant::now();
        while !sh.stop.load(Ordering::Relaxed) {
            (gl.uniform1f)(tloc, t0.elapsed().as_secs_f32());
            (gl.draw_arrays)(0x0004, 0, 6);
            (gl.finish)();
            g.frames.fetch_add(1, Ordering::Relaxed);
        }
        (gl.use_program)(0);
        (gl.bind_buffer)(0x8892, 0);
        (gl.delete_buffers)(1, &vbo);
        (gl.delete_program)(prog);
        cleanup_fb();
    }
    drop(ctx);
}

// ---------------------------------------------------------------------------
// Text summary for the CLI
// ---------------------------------------------------------------------------

pub fn fmt_opt(v: Option<f32>, unit: &str, prec: usize) -> String {
    v.map_or_else(|| "—".to_string(), |x| format!("{x:.prec$}{unit}"))
}

pub fn text_lines(s: &StressSnapshot) -> Vec<String> {
    let mut out = vec![
        format!("{} — {}", s.kind.label(), s.verdict),
        format!(
            "Elapsed {:.1} s{}",
            s.elapsed_s,
            s.stop_reason.as_deref().map(|r| format!(" — {r}")).unwrap_or_default()
        ),
        format!("Errors: {}", s.errors_total),
    ];
    if let Some(e) = &s.first_error {
        out.push(format!("First error: {e}"));
    }
    if !s.cores.is_empty() {
        let it: u64 = s.cores.iter().map(|c| c.iterations).sum();
        out.push(format!("CPU threads: {} ({} checked batches)", s.cores.len(), it));
        for c in s.cores.iter().filter(|c| c.errors > 0) {
            out.push(format!("  Core #{}: {} error(s)", c.cpu, c.errors));
        }
    }
    out.push(format!(
        "CPU temp {} (peak {}) · {} · {} · HW errors Δ {}",
        fmt_opt(s.cpu_temp_c, " °C", 0),
        fmt_opt(s.cpu_peak_temp_c, " °C", 0),
        fmt_opt(s.cpu_mhz, " MHz", 0),
        fmt_opt(s.cpu_watts, " W", 0),
        s.hw_errors_delta.map_or("—".into(), |v| v.to_string())
    ));
    if let Some(r) = &s.ram {
        out.push(format!(
            "RAM {:.2} GiB · {} passes · {:.1} GB/s · {} bit flip(s) · {}",
            r.tested_gib, r.passes, r.gbps, r.bit_errors, r.pattern
        ));
    }
    if let Some(g) = &s.gpu {
        out.push(format!(
            "GPU {}{} · {} frames · {:.1} FPS{}",
            g.renderer,
            if g.software { " (software renderer)" } else { "" },
            g.frames,
            g.fps,
            g.error.as_deref().map(|e| format!(" · {e}")).unwrap_or_default()
        ));
    }
    out.extend(s.notes.iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick(kind: StressKind) -> StressConfig {
        StressConfig {
            sample_every: Duration::from_millis(40),
            sandbox: true,
            cores: CoreSel::Single,
            ..StressConfig::new(kind)
        }
    }

    #[test]
    fn sha256_matches_known_vectors() {
        let hex = |d: [u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn cpu_golden_checksum_is_deterministic_and_catches_a_flip() {
        let g = compute_goldens();
        assert_eq!(g.len(), GOLDEN_SEEDS);
        for (i, &v) in g.iter().enumerate().take(4) {
            assert_eq!(cpu_batch(seed_for(i)), v, "batch {i} must match its golden");
        }
        // Every seed gives a different checksum, and one flipped bit never matches.
        let mut uniq = g.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), GOLDEN_SEEDS);
        assert_ne!(cpu_batch(seed_for(0)) ^ (1 << 40), g[0]);
    }

    #[test]
    fn cpu_burn_counts_iterations_and_pins_the_failing_core() {
        let _g = crate::tests_env_lock();
        let cfg = StressConfig {
            duration: Some(Duration::from_millis(300)),
            cores: CoreSel::All,
            fault: Some(Fault::CpuSlot(0)),
            ..quick(StressKind::Cpu)
        };
        let h = StressHandle::start(cfg, None).expect("start");
        let snap = h.wait(&AtomicBool::new(false));
        assert!(snap.finished && !snap.running);
        assert!(!snap.cores.is_empty() && snap.cores.len() <= SANDBOX_MAX_THREADS);
        assert!(snap.cores.iter().all(|c| c.iterations > 2), "{:?}", snap.cores);
        assert_eq!(snap.cores[0].errors, 1, "{:?}", snap.cores);
        assert!(snap.cores.iter().skip(1).all(|c| c.errors == 0));
        let first = snap.first_error.as_deref().unwrap();
        assert!(first.contains(&format!("Core #{}", snap.cores[0].cpu)), "{first}");
        assert_eq!(snap.verdict, "UNSTABLE");
        assert!(snap.stop_reason.as_deref().unwrap().starts_with("Completed"));
    }

    #[test]
    fn ram_patterns_pass_on_clean_memory_and_catch_injected_flips() {
        let stop = AtomicBool::new(false);
        let mut buf = vec![0u64; 4096 + 13];
        for (pi, &pat) in RamPattern::ALL.iter().enumerate() {
            let ok = run_pattern_on_chunk(&mut buf, 1000, pat, 7, &stop, None);
            assert!(ok.completed, "{pat:?}");
            assert_eq!(ok.bit_errors, 0, "{pat:?}");
            assert!(ok.bytes_moved >= (buf.len() * 16) as u64);

            let word = 1000 + 37 + pi * 11;
            let bad = run_pattern_on_chunk(&mut buf, 1000, pat, 7, &stop, Some((word, 5 + pi as u32)));
            assert_eq!(bad.bit_errors, 1, "{pat:?}");
            let e = bad.first.expect("first error");
            assert_eq!(e.byte_offset, (word * 8) as u64);
            assert_eq!((e.expected ^ e.actual).count_ones(), 1);
            assert_eq!(e.pattern, pat.label());
            // A fault outside this chunk is ignored.
            let other = run_pattern_on_chunk(&mut buf, 1000, pat, 7, &stop, Some((5, 1)));
            assert_eq!(other.bit_errors, 0);
        }
        // Checkerboard really writes alternating words, stride ends inverted.
        run_pattern_on_chunk(&mut buf, 0, RamPattern::Checkerboard, 0, &stop, None);
        assert_eq!(buf[0], 0x5555_5555_5555_5555);
        assert_eq!(buf[1], 0xAAAA_AAAA_AAAA_AAAA);
        run_pattern_on_chunk(&mut buf, 0, RamPattern::StrideInversion, 0, &stop, None);
        assert_eq!(buf[3], !addr_pattern(3));
    }

    #[test]
    fn xoshiro_is_deterministic_and_stop_aborts_a_pattern() {
        let mut a = Xoshiro256pp::new(42);
        let mut b = Xoshiro256pp::new(42);
        let va: Vec<u64> = (0..8).map(|_| a.next_u64()).collect();
        assert!(va.iter().zip((0..8).map(|_| b.next_u64())).all(|(x, y)| *x == y));
        assert_ne!(va[0], va[1]);
        let stop = AtomicBool::new(true);
        let mut buf = vec![0u64; 1024];
        let r = run_pattern_on_chunk(&mut buf, 0, RamPattern::Random, 1, &stop, None);
        assert!(!r.completed && r.bit_errors == 0);
    }

    #[test]
    fn ram_budget_keeps_headroom_and_rounds_down() {
        let gib = 1024 * MIB;
        assert_eq!(ram_budget(16 * gib, 25), 4 * gib);
        assert_eq!(ram_budget(16 * gib, 50), 8 * gib);
        assert_eq!(ram_budget(16 * gib, 75), 12 * gib);
        // Never closer than 1.5 GiB to empty.
        assert_eq!(ram_budget(2 * gib, 75), 512 * MIB);
        assert_eq!(ram_budget(1536 * MIB, 50), 0);
        assert_eq!(ram_budget(0, 25), 0);
        // Out-of-range percentages are clamped to 75 %.
        assert_eq!(ram_budget(16 * gib, 100), 12 * gib);
        assert_eq!(ram_budget(16 * gib + 12345, 25) % MIB, 0);
    }

    #[test]
    fn ram_run_reports_passes_bandwidth_and_exact_flip() {
        let _g = crate::tests_env_lock();
        let cfg = StressConfig {
            ram_bytes: Some(2 * MIB),
            duration: Some(Duration::from_millis(400)),
            fault: Some(Fault::RamBit { word: 777, bit: 3 }),
            ..quick(StressKind::Ram)
        };
        let snap = StressHandle::start(cfg, None).unwrap().wait(&AtomicBool::new(false));
        let r = snap.ram.as_ref().unwrap();
        assert_eq!(r.tested_bytes, 2 * MIB);
        assert!(r.passes >= 1, "{r:?}");
        assert!(r.gbps > 0.0);
        assert_eq!(r.bit_errors, 1);
        assert!(r.first_error.as_deref().unwrap().contains("offset 0x1848"), "{r:?}");
        assert_eq!(snap.verdict, "UNSTABLE");
    }

    #[test]
    fn thermal_cutoff_and_duration_logic() {
        let d = Some(Duration::from_secs(60));
        let el = Duration::from_secs(5);
        assert_eq!(
            check_limits(StressKind::Cpu, Some(95.0), None, 95.0, 92.0, el, d).as_deref(),
            Some("Stopped safely: CPU hit 95 °C thermal limit")
        );
        assert!(check_limits(StressKind::Cpu, Some(94.9), Some(99.0), 95.0, 92.0, el, d).is_none());
        assert_eq!(
            check_limits(StressKind::Gpu, Some(60.0), Some(92.0), 95.0, 92.0, el, d).as_deref(),
            Some("Stopped safely: GPU hit 92 °C thermal limit")
        );
        assert!(check_limits(StressKind::Power, None, Some(93.0), 95.0, 92.0, el, d)
            .unwrap()
            .contains("GPU"));
        assert!(check_limits(StressKind::Cpu, None, None, 95.0, 92.0, Duration::from_secs(60), d)
            .unwrap()
            .starts_with("Completed: 1 min"));
        assert!(check_limits(StressKind::Cpu, None, None, 95.0, 92.0, Duration::from_secs(9999), None).is_none());
    }

    #[test]
    fn live_cutoff_stops_a_running_burn_from_a_mocked_sensor() {
        let _g = crate::tests_env_lock();
        let root = std::env::temp_dir().join(format!("nfua-stress-hot-{}", std::process::id()));
        let hw = root.join("sys/class/hwmon/hwmon3");
        std::fs::create_dir_all(&hw).unwrap();
        std::fs::write(hw.join("name"), "k10temp\n").unwrap();
        std::fs::write(hw.join("temp1_input"), "97250\n").unwrap();
        std::fs::write(hw.join("temp1_label"), "Tctl\n").unwrap();
        std::env::set_var("NFUA_SYSCHECK_ROOT", &root);
        assert_eq!(read_cpu_temp(), Some(97.25));
        let cfg = StressConfig {
            duration: None,
            ..quick(StressKind::Cpu)
        };
        let t0 = Instant::now();
        let snap = StressHandle::start(cfg, None).unwrap().wait(&AtomicBool::new(false));
        std::env::remove_var("NFUA_SYSCHECK_ROOT");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            snap.stop_reason.as_deref(),
            Some("Stopped safely: CPU hit 95 °C thermal limit")
        );
        assert_eq!(snap.verdict, "THERMAL STOP");
        assert!(t0.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn stop_and_drop_join_every_thread() {
        let count_threads = || {
            std::fs::read_dir("/proc/self/task")
                .map(|d| {
                    d.filter_map(|e| e.ok())
                        .filter(|e| {
                            std::fs::read_to_string(e.path().join("comm"))
                                .is_ok_and(|c| c.starts_with("stress-"))
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        let _g = crate::tests_env_lock();
        let cfg = StressConfig {
            duration: None,
            ..quick(StressKind::Cpu)
        };
        let n_notify = Arc::new(AtomicU64::new(0));
        let nn = n_notify.clone();
        let h = StressHandle::start(cfg.clone(), Some(Box::new(move || {
            nn.fetch_add(1, Ordering::Relaxed);
        })))
        .unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(!h.is_finished());
        let t0 = Instant::now();
        let snap = h.join("Stopped by user");
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(snap.stop_reason.as_deref(), Some("Stopped by user"));
        assert!(snap.finished);
        assert!(n_notify.load(Ordering::Relaxed) >= 2);
        assert_eq!(count_threads(), 0);

        // Dropping a running handle (window closed) also stops and joins.
        let h = StressHandle::start(cfg, None).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        drop(h);
        assert_eq!(count_threads(), 0);
    }

    #[test]
    fn sandbox_caps_and_gpu_refusal() {
        let c = StressConfig {
            duration: None,
            cpu_cutoff_c: 300.0,
            ram_pct: 99,
            ..quick(StressKind::Ram)
        }
        .normalized();
        assert_eq!(c.duration, Some(Duration::from_secs(SANDBOX_MAX_SECS)));
        assert_eq!(c.ram_bytes, Some(SANDBOX_MAX_RAM_BYTES));
        assert_eq!(c.cpu_cutoff_c, 105.0);
        assert_eq!(c.ram_pct, 75);
        let err = StressHandle::start(quick(StressKind::Gpu), None).err().unwrap();
        assert!(err.contains("disabled"));
        assert_eq!(CoreSel::Half.pick(&[0, 1, 2, 3, 4]), vec![0, 1, 2]);
        assert_eq!(CoreSel::Single.pick(&[4, 5]), vec![4]);
        assert_eq!(StressKind::parse("Memory"), Some(StressKind::Ram));
        assert_eq!(StressKind::parse("burn"), None);
    }

    #[test]
    fn sensor_parsers() {
        let s = parse_vendor_smi_line("71, 99, 254.31, 2805, 10501, 62, 0x0000000000000004").unwrap();
        assert_eq!(s.temp_c, Some(71.0));
        assert_eq!(s.load_pct, Some(99.0));
        assert_eq!(s.fan_pct, Some(62.0));
        assert_eq!(s.throttle.as_deref(), Some("power cap"));
        let idle = parse_vendor_smi_line("44, 3, 13.1, 210, 405, 0, 0x0000000000000001").unwrap();
        assert_eq!(idle.throttle.as_deref(), Some(""));
        let na = parse_vendor_smi_line("50, 10, [N/A], 300, 400, [N/A], [N/A]").unwrap();
        assert_eq!(na.watts, None);
        assert_eq!(na.throttle, None);
        assert!(parse_vendor_smi_line("garbage").is_none());
        assert!(is_software_renderer("llvmpipe (LLVM 19.1.1, 256 bits)"));
        assert!(!is_software_renderer("Discrete GPU/PCIe/SSE2"));
        assert_eq!(fmt_duration(Duration::from_secs(300)), "5 min");
        assert_eq!(fmt_duration(Duration::from_secs(5)), "5 s");
    }

    #[test]
    fn mocked_sysfs_sensors_and_hw_error_counter() {
        let _g = crate::tests_env_lock();
        let root = std::env::temp_dir().join(format!("nfua-stress-sens-{}", std::process::id()));
        let w = |rel: &str, data: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        };
        w("proc/meminfo", "MemTotal: 32000000 kB\nMemAvailable:   8388608 kB\n");
        w("proc/interrupts", "           CPU0       CPU1\n MCE:          2          1   Machine check exceptions\n");
        w("sys/devices/system/edac/mc/mc0/ce_count", "4\n");
        w("sys/devices/system/edac/mc/mc0/ue_count", "0\n");
        w("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq", "4000000\n");
        w("sys/devices/system/cpu/cpu1/cpufreq/scaling_cur_freq", "3000000\n");
        w("sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq", "1\n");
        w("sys/class/drm/card0/device/gpu_busy_percent", "97\n");
        w("sys/class/drm/card0/device/hwmon/hwmon5/temp1_input", "81000\n");
        w("sys/class/drm/card0/device/hwmon/hwmon5/power1_average", "215000000\n");
        w("sys/class/drm/card0/device/hwmon/hwmon5/pwm1", "128\n");
        w("sys/class/powercap/intel-rapl/intel-rapl:0/energy_uj", "1000000\n");
        std::env::set_var("NFUA_SYSCHECK_ROOT", &root);
        let avail = mem_available_bytes();
        let hw = read_hw_error_count();
        let mhz = read_cpu_mhz();
        let gpu = read_gpu_sensors();
        let _ = std::fs::remove_dir_all(root.join("sys/devices/system/cpu"));
        w("proc/cpuinfo", "processor\t: 0\ncpu MHz\t\t: 3999.5\nprocessor\t: 1\ncpu MHz\t\t: 4000.5\n");
        let mhz_fallback = read_cpu_mhz();
        let mut rapl = RaplReader::default();
        let t0 = Instant::now();
        let first = rapl.sample_at(t0);
        w("sys/class/powercap/intel-rapl/intel-rapl:0/energy_uj", "51000000\n");
        let watts = rapl.sample_at(t0 + Duration::from_millis(500));
        std::env::remove_var("NFUA_SYSCHECK_ROOT");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(avail, Some(8 * 1024 * MIB));
        assert_eq!(hw, Some(7));
        assert_eq!(mhz, Some(3500.0));
        assert_eq!(mhz_fallback, Some(4000.0));
        let g = gpu.unwrap();
        assert_eq!((g.temp_c, g.load_pct), (Some(81.0), Some(97.0)));
        assert_eq!(g.watts, Some(215.0));
        assert!((g.fan_pct.unwrap() - 50.2).abs() < 0.1);
        assert_eq!(first, None);
        assert_eq!(watts, Some(100.0));
    }
}
