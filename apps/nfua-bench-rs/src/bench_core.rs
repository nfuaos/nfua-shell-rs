//! Deterministic offline hardware microbenchmarks (NFUA-IDX v3.0).
//!
//! 100% 1:1 native Rust port of `native/bench_core.c`:
//!   1. `cpu_single` — Deterministic mixed integer/FP/bitmix loop on 1 thread.
//!   2. `cpu_multi`  — Same kernel scaled across `sched_getaffinity` CPUs with post-warmup start barrier + throttle check.
//!   3. `memory`     — Multi-thread (up to 16T) synchronized 64B streaming triad bandwidth (GB/s)
//!                     + time-bounded Sattolo pointer chase (256 MB full / 32 MB quick, 2MB-aligned + MADV_HUGEPAGE).
//!   4. `storage`    — Safe temp file (`O_CREAT|O_EXCL|O_NOFOLLOW`, mode `0600`, `O_DIRECT` w/ `fsync` fallback,
//!                     immediately unlinked while open so even SIGKILL leaves zero orphans),
//!                     QD8 striped sequential R/W, QD1 & QD32 4K random R/W IOPS.

use serde_json::{json, Map, Value};
use std::ffi::CString;
use std::hint::black_box;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Calibrated branchless mixed integer + FP + bit-rotation compute kernel (16 logical ops/round).
#[inline(never)]
fn cpu_kernel(seed: u64, rounds: u64) -> u64 {
    let mut a: u64 = 0x243f_6a88_85a3_08d3 ^ seed;
    let mut b: u64 = 0x1319_8a2e_0370_7344u64.wrapping_add(seed.wrapping_mul(3));
    let mut c: u64 = 0xa409_3822_299f_31d0 ^ (seed << 7);
    let mut x: f64 = 1.000001 + ((seed & 255) as f64) * 1e-5;
    let mut y: f64 = 0.999997;

    for i in 0..rounds {
        a = (a ^ (a << 13)).wrapping_add(b);
        b = b.rotate_left(19) ^ c;
        c = c.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ a;
        a ^= c >> 17;
        b = b.wrapping_add((a & 0xffff).wrapping_mul(0x45d9_f3b));
        x = x * 1.0000001192092896 + y * 1e-7;
        y = y * 0.9999999403953552 + ((a & 15) as f64) * 1e-9;
        if (i & 4095) == 4095 {
            if x > 1.5 {
                x -= 0.5;
            }
            if y < 0.85 {
                y += 0.15;
            }
        }
    }
    let fp_bits = (x + y).to_bits();
    black_box(a ^ b ^ c ^ fp_bits)
}

pub fn allowed_cpu_count() -> usize {
    // SAFETY: `sched_getaffinity` on pid 0 queries the calling thread's affinity mask.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) == 0 {
            let cnt = libc::CPU_COUNT(&set);
            if cnt > 0 {
                return cnt as usize;
            }
        }
        let n = libc::sysconf(libc::_SC_NPROCESSORS_ONLN);
        if n > 0 { n as usize } else { 1 }
    }
}

struct CpuWorkerOut {
    first_mops: f64,
    second_mops: f64,
    total_mops: f64,
    checksum: u64,
}

fn run_cpu_worker(
    tid: usize,
    target_sec: f64,
    batch_rounds: u64,
    barrier: Option<&Barrier>,
    cancel: &AtomicBool,
) -> CpuWorkerOut {
    let mut acc = ((tid as u64) + 1).wrapping_mul(0x517c_c1b7_2722_0a95);
    acc ^= cpu_kernel(acc, batch_rounds / 2);

    if let Some(bar) = barrier {
        bar.wait();
    }

    let t0 = Instant::now();
    let half_s = target_sec * 0.5;
    let mut ops1: u64 = 0;
    let mut ops2: u64 = 0;
    let mut t_now = 0.0f64;

    while t_now < half_s && !cancel.load(Ordering::Relaxed) {
        acc ^= cpu_kernel(acc.wrapping_add(ops1), batch_rounds);
        ops1 = ops1.wrapping_add(batch_rounds * 16);
        t_now = t0.elapsed().as_secs_f64();
    }
    let t_mid = t_now;
    while t_now < target_sec && !cancel.load(Ordering::Relaxed) {
        acc ^= cpu_kernel(acc.wrapping_add(ops2), batch_rounds);
        ops2 = ops2.wrapping_add(batch_rounds * 16);
        t_now = t0.elapsed().as_secs_f64();
    }
    let dt1 = t_mid.max(1e-6);
    let dt2 = (t_now - t_mid).max(1e-6);
    let dt = t_now.max(1e-6);

    CpuWorkerOut {
        first_mops: (ops1 as f64) / (dt1 * 1e6),
        second_mops: (ops2 as f64) / (dt2 * 1e6),
        total_mops: ((ops1 + ops2) as f64) / (dt * 1e6),
        checksum: acc,
    }
}

fn round_dec(x: f64, p: i32) -> f64 {
    let f = 10f64.powi(p);
    (x * f).round() / f
}

pub fn run_cpu_single(quick: bool, cancel: &Arc<AtomicBool>) -> Map<String, Value> {
    let target_sec = if quick { 0.18 } else { 2.0 };
    let batch_rounds = if quick { 40_000 } else { 120_000 };
    let t0 = Instant::now();
    let w = run_cpu_worker(0, target_sec, batch_rounds, None, cancel);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut m = Map::new();
    m.insert("mops".into(), json!(round_dec(w.total_mops, 3)));
    m.insert("elapsed_ms".into(), json!(round_dec(elapsed_ms, 2)));
    m.insert("checksum".into(), json!(w.checksum.to_string()));
    m
}

pub fn run_cpu_multi(
    quick: bool,
    single_mops: f64,
    cancel: &Arc<AtomicBool>,
) -> Map<String, Value> {
    let allowed = allowed_cpu_count();
    let threads = allowed.clamp(1, 256);
    let target_sec = if quick { 0.18 } else { 2.0 };
    let batch_rounds = if quick { 40_000 } else { 120_000 };
    let barrier = Arc::new(Barrier::new(threads));

    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let bar = Arc::clone(&barrier);
        let cflag = Arc::clone(cancel);
        handles.push(thread::spawn(move || {
            run_cpu_worker(tid, target_sec, batch_rounds, Some(&bar), &cflag)
        }));
    }

    let mut sum_mops = 0.0;
    let mut sum_first = 0.0;
    let mut sum_second = 0.0;
    let mut chk: u64 = 0;
    let mut active = 0usize;
    for h in handles {
        if let Ok(w) = h.join() {
            sum_mops += w.total_mops;
            sum_first += w.first_mops;
            sum_second += w.second_mops;
            chk ^= w.checksum;
            active += 1;
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let scaling = if single_mops > 1e-6 {
        sum_mops / single_mops
    } else {
        1.0
    };
    let throttle_pct = if sum_first > 1e-6 {
        ((sum_first - sum_second) / sum_first) * 100.0
    } else {
        0.0
    };

    let mut m = Map::new();
    m.insert("threads".into(), json!(active.max(1)));
    m.insert("allowed_cpus".into(), json!(allowed));
    m.insert("mops".into(), json!(round_dec(sum_mops, 3)));
    m.insert("scaling".into(), json!(round_dec(scaling, 3)));
    m.insert("first_half_mops".into(), json!(round_dec(sum_first, 3)));
    m.insert("second_half_mops".into(), json!(round_dec(sum_second, 3)));
    m.insert("throttle_pct".into(), json!(round_dec(throttle_pct, 2)));
    m.insert("elapsed_ms".into(), json!(round_dec(elapsed_ms, 2)));
    m.insert("checksum".into(), json!(chk.to_string()));
    m
}

/// Page/hugepage-aligned buffer backed by `posix_memalign` + `free`.
struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: Exclusive ownership of heap allocation; only shared via read-only slices or disjoint ranges.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    fn alloc(align: usize, len: usize) -> Option<Self> {
        let mut ptr: *mut libc::c_void = std::ptr::null_mut();
        // SAFETY: `align` is power of 2 multiple of sizeof(void*).
        let rc = unsafe { libc::posix_memalign(&mut ptr, align, len) };
        if rc != 0 || ptr.is_null() {
            return None;
        }
        Some(Self {
            ptr: ptr.cast::<u8>(),
            len,
        })
    }

    fn as_u64_slice(&self) -> &[u64] {
        // SAFETY: `ptr` is aligned to >= 4096 bytes and owns `len` bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u64>(), self.len / 8) }
    }

    fn as_u64_slice_mut(&mut self) -> &mut [u64] {
        // SAFETY: `ptr` is aligned to >= 4096 bytes and owns `len` bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.cast::<u64>(), self.len / 8) }
    }

    fn as_usize_slice_mut(&mut self) -> &mut [usize] {
        // SAFETY: `ptr` is aligned to >= 4096 bytes and owns `len` bytes.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.ptr.cast::<usize>(),
                self.len / std::mem::size_of::<usize>(),
            )
        }
    }

    fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` owns `len` bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Allocated by `posix_memalign`.
            unsafe { libc::free(self.ptr.cast()) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

pub fn run_memory(quick: bool, cancel: &Arc<AtomicBool>) -> Map<String, Value> {
    let bw_mb: usize = if quick { 16 } else { 64 };
    let bw_bytes = bw_mb * 1024 * 1024;
    let bw_n = bw_bytes / 8;

    let (Some(mut buf_a), Some(mut buf_b), Some(mut buf_c)) = (
        AlignedBuf::alloc(4096, bw_bytes),
        AlignedBuf::alloc(4096, bw_bytes),
        AlignedBuf::alloc(4096, bw_bytes),
    ) else {
        return json!({
            "bandwidth_gb_s": 0.0, "latency_ns": 0.0, "buffer_mb": 0,
            "lat_mb": 0, "bw_threads": 1, "elapsed_ms": 0.0, "checksum": "0"
        })
        .as_object()
        .unwrap()
        .clone();
    };

    {
        let a = buf_a.as_u64_slice_mut();
        let b = buf_b.as_u64_slice_mut();
        let c = buf_c.as_u64_slice_mut();
        for i in 0..bw_n {
            a[i] = (i as u64) ^ 0x5555_5555_5555_5555;
            b[i] = (i as u64).wrapping_mul(3).wrapping_add(1);
            c[i] = 0;
        }
    }

    let ncpu = allowed_cpu_count();
    let bw_threads = ncpu.clamp(1, 16);
    let passes: usize = if quick { 4 } else { 16 };
    let t_start = Instant::now();

    let barrier = Barrier::new(bw_threads + 1);
    let a_slice = buf_a.as_u64_slice();
    let b_slice = buf_b.as_u64_slice();
    let c_slice = buf_c.as_u64_slice_mut();
    let chunk = bw_n / bw_threads;

    let mut sink: u64 = 0;
    let bw_dt: f64;

    {
        let mut c_chunks: Vec<&mut [u64]> = Vec::with_capacity(bw_threads);
        let mut rest = c_slice;
        for t in 0..bw_threads {
            if t == bw_threads - 1 {
                c_chunks.push(rest);
                rest = &mut [];
            } else {
                let (head, tail) = rest.split_at_mut(chunk);
                c_chunks.push(head);
                rest = tail;
            }
        }

        let (dt, combined_sink) = thread::scope(|s| {
            let mut handles = Vec::with_capacity(bw_threads);
            for (t, c_part) in c_chunks.into_iter().enumerate() {
                let start = t * chunk;
                let end = start + c_part.len();
                let a_part = &a_slice[start..end];
                let b_part = &b_slice[start..end];
                let bar = &barrier;
                let cflag = cancel.as_ref();
                handles.push(s.spawn(move || -> u64 {
                    let span = c_part.len().max(1);
                    for i in 0..c_part.len() {
                        c_part[i] = a_part[i].wrapping_add(b_part[i].wrapping_mul(3));
                    }
                    let mut loc = c_part[0];
                    bar.wait();
                    for p in 0..passes {
                        if cflag.load(Ordering::Relaxed) {
                            break;
                        }
                        let pv = p as u64;
                        for i in 0..c_part.len() {
                            c_part[i] = a_part[i]
                                .wrapping_add(b_part[i].wrapping_mul(3))
                                .wrapping_add(pv);
                        }
                        black_box(c_part.as_ptr());
                        loc ^= black_box(c_part[(p * 97) % span]);
                    }
                    loc
                }));
            }
            barrier.wait();
            let bw_t0 = Instant::now();
            let mut acc = 0u64;
            for h in handles {
                if let Ok(v) = h.join() {
                    acc ^= v;
                }
            }
            (bw_t0.elapsed().as_secs_f64(), acc)
        });
        bw_dt = dt;
        sink ^= combined_sink;
    }
    let gb_s = if bw_dt > 1e-6 {
        ((bw_bytes as f64) * 3.0 * (passes as f64)) / (bw_dt * 1e9)
    } else {
        0.0
    };

    drop(buf_a);
    drop(buf_b);
    drop(buf_c);

    // Sattolo pointer-chase latency: Full 256 -> 160 -> 64 MB; Quick 32 -> 16 MB
    let cands: &[usize] = if quick { &[32, 16] } else { &[256, 160, 64] };
    let stride = 64 / std::mem::size_of::<usize>();
    let mut actual_lat_mb: usize = 0;
    let mut lat_ns: f64 = 0.0;

    for &mb in cands {
        let bytes = mb * 1024 * 1024;
        let nodes = bytes / 64;
        if nodes <= 16 {
            continue;
        }
        if let Some(mut ring_buf) = AlignedBuf::alloc(2 * 1024 * 1024, bytes) {
            // SAFETY: Valid allocation of `bytes`.
            unsafe {
                libc::madvise(ring_buf.ptr.cast(), bytes, libc::MADV_HUGEPAGE);
            }
            let mut perm: Vec<usize> = (0..nodes).collect();
            let mut rng: u64 = 0x1234_5678_9abc_def0;
            for i in (1..nodes).rev() {
                rng = splitmix64(rng.wrapping_add(i as u64));
                let j = (rng as usize) % i;
                perm.swap(i, j);
            }
            let ring = ring_buf.as_usize_slice_mut();
            for i in 0..nodes {
                let nxt = perm[(i + 1) % nodes];
                ring[perm[i] * stride] = nxt * stride;
            }
            drop(perm);

            // Warmup chase
            let mut idx: usize = 0;
            for _ in 0..65536 {
                // SAFETY: `idx` always stays in-bounds within `ring` (`node * stride`).
                idx = unsafe { *ring.get_unchecked(idx) };
            }

            let max_lat_sec = if quick { 0.14 } else { 1.0 };
            let l0 = Instant::now();
            let mut steps: u64 = 0;
            while l0.elapsed().as_secs_f64() < max_lat_sec && !cancel.load(Ordering::Relaxed) {
                for _ in 0..65536 {
                    // SAFETY: `idx` always stays in-bounds within `ring`.
                    idx = unsafe { *ring.get_unchecked(idx) };
                }
                steps += 65536;
                if quick && steps >= 1_500_000 {
                    break;
                }
            }
            let ldt = l0.elapsed().as_secs_f64();
            sink ^= black_box(idx as u64);
            if ldt > 1e-6 && steps > 0 {
                lat_ns = (ldt * 1e9) / (steps as f64);
            }
            actual_lat_mb = mb;
            break;
        }
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let mut m = Map::new();
    m.insert("bandwidth_gb_s".into(), json!(round_dec(gb_s, 3)));
    m.insert("latency_ns".into(), json!(round_dec(lat_ns, 2)));
    m.insert("buffer_mb".into(), json!(bw_mb + actual_lat_mb));
    m.insert("lat_mb".into(), json!(actual_lat_mb));
    m.insert("bw_threads".into(), json!(bw_threads));
    m.insert("elapsed_ms".into(), json!(round_dec(elapsed_ms, 2)));
    m.insert("checksum".into(), json!(sink.to_string()));
    m
}

fn fill_incompressible(buf: &mut [u8], seed: u64) {
    let mut rng = seed;
    let chunks = buf.len() / 8;
    for i in 0..chunks {
        rng = splitmix64(rng.wrapping_add(i as u64));
        buf[i * 8..(i + 1) * 8].copy_from_slice(&rng.to_ne_bytes());
    }
    for byte in &mut buf[chunks * 8..] {
        rng = splitmix64(rng);
        *byte = (rng & 0xff) as u8;
    }
}

fn disable_fs_compression(fd: libc::c_int) {
    // Linux FS_IOC_GETFLAGS = _IOR('f', 1, long), FS_IOC_SETFLAGS = _IOW('f', 2, long)
    const FS_IOC_GETFLAGS: libc::c_ulong = 0x8008_6601;
    const FS_IOC_SETFLAGS: libc::c_ulong = 0x4008_6602;
    const FS_COMPR_FL: libc::c_int = 0x0000_0004;
    const FS_NOCOMP_FL: libc::c_int = 0x0000_0400;
    const FS_NOCOW_FL: libc::c_int = 0x0080_0000;

    let mut flags: libc::c_int = 0;
    // SAFETY: `fd` is an open file descriptor, `flags` matches kernel int argument.
    if unsafe { libc::ioctl(fd, FS_IOC_GETFLAGS, &mut flags) } != 0 {
        return;
    }
    flags &= !FS_COMPR_FL;
    let mut want = flags | FS_NOCOMP_FL | FS_NOCOW_FL;
    if unsafe { libc::ioctl(fd, FS_IOC_SETFLAGS, &mut want) } == 0 {
        return;
    }
    let mut nocomp = flags | FS_NOCOMP_FL;
    let _ = unsafe { libc::ioctl(fd, FS_IOC_SETFLAGS, &mut nocomp) };
}

fn pwrite_full(fd: libc::c_int, buf: &[u8], off: libc::off_t) -> Result<usize, i32> {
    let mut done = 0usize;
    while done < buf.len() {
        // SAFETY: `fd` is open and slice range is valid.
        let n = unsafe {
            libc::pwrite(
                fd,
                buf.as_ptr().add(done).cast(),
                buf.len() - done,
                off + done as libc::off_t,
            )
        };
        if n < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if e == libc::EINTR {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            break;
        }
        done += n as usize;
    }
    Ok(done)
}

fn pread_full(fd: libc::c_int, buf: &mut [u8], off: libc::off_t) -> Result<usize, i32> {
    let mut done = 0usize;
    while done < buf.len() {
        // SAFETY: `fd` is open and mutable slice range is valid.
        let n = unsafe {
            libc::pread(
                fd,
                buf.as_mut_ptr().add(done).cast(),
                buf.len() - done,
                off + done as libc::off_t,
            )
        };
        if n < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if e == libc::EINTR {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            break;
        }
        done += n as usize;
    }
    Ok(done)
}

fn pick_storage_file_mb(quick: bool, dir: &Path) -> usize {
    if quick {
        return 4;
    }
    let mut file_mb = 256usize;
    if let Ok(c) = CString::new(dir.to_string_lossy().as_bytes()) {
        // SAFETY: `statvfs` on NUL-terminated path.
        unsafe {
            let mut sv: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c.as_ptr(), &mut sv) == 0 {
                let bsz = if sv.f_frsize > 0 {
                    sv.f_frsize as u64
                } else {
                    sv.f_bsize as u64
                };
                let avail_mb = (bsz.saturating_mul(sv.f_bavail as u64)) / (1024 * 1024);
                if avail_mb < 128 {
                    file_mb = 16;
                } else if avail_mb < 512 {
                    file_mb = 64;
                }
            }
        }
    }
    file_mb
}

fn open_unique_tmp_file(dir: &Path, direct: bool) -> Result<(libc::c_int, CString), (i32, String)> {
    let flags = libc::O_CREAT
        | libc::O_EXCL
        | libc::O_NOFOLLOW
        | libc::O_RDWR
        | if direct { libc::O_DIRECT } else { 0 };
    let pid = std::process::id();

    for _ in 0..16 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let mut rnd: u64 = 0;
        // SAFETY: `getrandom` into 8-byte `rnd`.
        unsafe {
            let r = libc::getrandom(
                (&mut rnd as *mut u64).cast(),
                std::mem::size_of::<u64>(),
                libc::GRND_NONBLOCK,
            );
            if r != std::mem::size_of::<u64>() as isize {
                rnd = 0;
            }
        }
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        let tag = splitmix64(
            rnd ^ ((pid as u64) << 32)
                ^ (ts.tv_nsec as u64)
                ^ ((ts.tv_sec as u64) << 16)
                ^ seq,
        );
        let full_path = format!("{}/.nfua-bench-{}-{:016x}.tmp", dir.display(), pid, tag);
        let c_path = CString::new(full_path).map_err(|_| {
            (
                libc::ENAMETOOLONG,
                "target path contains NUL".to_string(),
            )
        })?;
        // SAFETY: `O_CREAT | O_EXCL | O_NOFOLLOW | O_RDWR` with mode `0600`.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags, 0o600) };
        if fd >= 0 {
            return Ok((fd, c_path));
        }
        let err = std::io::Error::last_os_error();
        let code = err.raw_os_error().unwrap_or(0);
        if code == libc::EEXIST {
            continue;
        }
        return Err((code, format!("open failed: {err}")));
    }
    Err((
        libc::EEXIST,
        "open failed: could not allocate unique temp file".to_string(),
    ))
}

fn run_qd_seq_phase(
    fd: libc::c_int,
    is_write: bool,
    n_threads: usize,
    num_chunks: usize,
    chunk_sz: usize,
    direct: bool,
    cancel: &AtomicBool,
) -> (f64, usize, u64, String) {
    let nt = n_threads.max(1).min(num_chunks.max(1));
    let barrier = Barrier::new(nt + 1);

    let (dt, total_done, chk, err_msg) = thread::scope(|s| {
        let mut handles = Vec::with_capacity(nt);
        for tid in 0..nt {
            let bar = &barrier;
            handles.push(s.spawn(move || -> (usize, u64, String) {
                let Some(mut buf) = AlignedBuf::alloc(4096, chunk_sz) else {
                    bar.wait();
                    return (0, 0, "seq buffer alloc failed".to_string());
                };
                if is_write {
                    fill_incompressible(
                        buf.as_bytes_mut(),
                        0x9e37_79b9_7f4a_7c15u64.wrapping_add((tid as u64).wrapping_mul(131)),
                    );
                }
                bar.wait();
                let mut done = 0usize;
                let mut lchk = 0u64;
                let mut err = String::new();
                let mut m = tid;
                while m < num_chunks && !cancel.load(Ordering::Relaxed) {
                    let off = (m * chunk_sz) as libc::off_t;
                    if is_write {
                        match pwrite_full(fd, buf.as_bytes_mut(), off) {
                            Ok(n) => {
                                done += n;
                                if n < chunk_sz {
                                    err = format!("seq write short ({n}/{chunk_sz})");
                                    break;
                                }
                                let words = buf.as_u64_slice();
                                lchk ^= words[0] ^ words[words.len() - 1];
                            }
                            Err(e) => {
                                err = format!("seq write failed (errno={e})");
                                break;
                            }
                        }
                    } else {
                        match pread_full(fd, buf.as_bytes_mut(), off) {
                            Ok(n) => {
                                done += n;
                                if n == 0 {
                                    break;
                                }
                                let nw = n / 8;
                                if nw > 0 {
                                    let words = buf.as_u64_slice();
                                    lchk ^= words[0] ^ words[nw - 1];
                                }
                                if n < chunk_sz {
                                    break;
                                }
                            }
                            Err(e) => {
                                err = format!("seq read failed (errno={e})");
                                break;
                            }
                        }
                    }
                    m += nt;
                }
                (done, lchk, err)
            }));
        }
        barrier.wait();
        let t0 = Instant::now();
        let mut tot = 0usize;
        let mut acc = 0u64;
        let mut first_err = String::new();
        for h in handles {
            if let Ok((d, c, e)) = h.join() {
                tot += d;
                acc ^= c;
                if first_err.is_empty() && !e.is_empty() {
                    first_err = e;
                }
            }
        }
        if is_write && !direct && first_err.is_empty() {
            // SAFETY: `fd` is open.
            if unsafe { libc::fsync(fd) } != 0 {
                first_err = format!("fsync failed: {}", std::io::Error::last_os_error());
            }
        }
        (t0.elapsed().as_secs_f64(), tot, acc, first_err)
    });

    let mb_s = if dt > 1e-6 && total_done > 0 {
        (total_done as f64) / (dt * 1024.0 * 1024.0)
    } else {
        0.0
    };
    (mb_s, total_done, chk, err_msg)
}

#[allow(clippy::too_many_arguments)]
fn run_qd32_phase(
    fd: libc::c_int,
    is_write: bool,
    n_threads: usize,
    total_blocks: usize,
    blk_sz: usize,
    max_ops_per_thread: usize,
    cap_sec: f64,
    direct: bool,
    cancel: &AtomicBool,
) -> (f64, u64, String) {
    let nt = n_threads.max(1);
    let barrier = Barrier::new(nt + 1);

    let (dt, ops_done, chk, err_msg) = thread::scope(|s| {
        let mut handles = Vec::with_capacity(nt);
        for tid in 0..nt {
            let bar = &barrier;
            handles.push(s.spawn(move || -> (usize, u64, String) {
                let Some(mut buf) = AlignedBuf::alloc(4096, blk_sz) else {
                    bar.wait();
                    return (0, 0, "qd32 buffer alloc failed".to_string());
                };
                fill_incompressible(
                    buf.as_bytes_mut(),
                    0xd1b5_4a32_d192_ed03u64.wrapping_add((tid as u64).wrapping_mul(37)),
                );
                let mut rng = (if is_write {
                    0xa5a5_5a5a_f00d_cafeu64
                } else {
                    0xfeed_face_cafe_beefu64
                }) ^ ((tid as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));

                bar.wait();
                let t0 = Instant::now();
                let mut done = 0usize;
                let mut lchk = 0u64;
                let mut err = String::new();
                for i in 0..max_ops_per_thread {
                    if (i & 15) == 15
                        && (t0.elapsed().as_secs_f64() >= cap_sec || cancel.load(Ordering::Relaxed))
                    {
                        break;
                    }
                    rng = splitmix64(rng.wrapping_add(i as u64));
                    let off = (((rng as usize) % total_blocks) * blk_sz) as libc::off_t;
                    if is_write {
                        let pw = unsafe {
                            libc::pwrite(fd, buf.ptr.cast(), blk_sz, off)
                        };
                        if pw == blk_sz as isize {
                            done += 1;
                            lchk ^= buf.as_u64_slice()[0] ^ (off as u64);
                        } else {
                            err = if pw < 0 {
                                format!(
                                    "qd32 rand write failed (errno={})",
                                    std::io::Error::last_os_error()
                                        .raw_os_error()
                                        .unwrap_or(0)
                                )
                            } else {
                                "qd32 rand write short".to_string()
                            };
                            break;
                        }
                    } else {
                        let pr = unsafe {
                            libc::pread(fd, buf.ptr.cast(), blk_sz, off)
                        };
                        if pr == blk_sz as isize {
                            done += 1;
                            let words = buf.as_u64_slice();
                            lchk ^= words[0] ^ words[words.len() - 1];
                        } else if pr < 0 {
                            err = format!(
                                "qd32 rand read failed (errno={})",
                                std::io::Error::last_os_error()
                                    .raw_os_error()
                                    .unwrap_or(0)
                            );
                            break;
                        } else {
                            break;
                        }
                    }
                }
                (done, lchk, err)
            }));
        }
        barrier.wait();
        let t0 = Instant::now();
        let mut tot = 0usize;
        let mut acc = 0u64;
        let mut first_err = String::new();
        for h in handles {
            if let Ok((d, c, e)) = h.join() {
                tot += d;
                acc ^= c;
                if first_err.is_empty() && !e.is_empty() {
                    first_err = e;
                }
            }
        }
        if is_write && !direct && first_err.is_empty() {
            if unsafe { libc::fdatasync(fd) } != 0 {
                first_err = format!("qd32 fdatasync failed: {}", std::io::Error::last_os_error());
            }
        }
        (t0.elapsed().as_secs_f64(), tot, acc, first_err)
    });

    let iops = if dt > 1e-6 && ops_done > 0 {
        (ops_done as f64) / dt
    } else {
        0.0
    };
    (iops, chk, err_msg)
}

pub fn run_storage(
    quick: bool,
    dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<Map<String, Value>, String> {
    let file_mb = pick_storage_file_mb(quick, dir);
    let chunk_sz: usize = 1024 * 1024;
    let blk_sz: usize = 4096;
    let qd32_threads: usize = if quick { 4 } else { 16 };

    let mut blk_buf =
        AlignedBuf::alloc(4096, blk_sz).ok_or_else(|| "memory allocation failed".to_string())?;
    fill_incompressible(blk_buf.as_bytes_mut(), 0xd1b5_4a32_d192_ed03);

    let mut direct = true;
    let (mut fd, mut tmp_cpath) = match open_unique_tmp_file(dir, true) {
        Ok(pair) => pair,
        Err((code, msg)) => {
            if code == libc::EINVAL || code == libc::EOPNOTSUPP || code == libc::ENOTSUP {
                direct = false;
                open_unique_tmp_file(dir, false).map_err(|(_, m)| m)?
            } else {
                return Err(msg);
            }
        }
    };
    disable_fs_compression(fd);

    if direct {
        let pw = unsafe { libc::pwrite(fd, blk_buf.ptr.cast(), blk_sz, 0) };
        if pw < 0 {
            let e = std::io::Error::last_os_error();
            let code = e.raw_os_error().unwrap_or(0);
            unsafe {
                libc::close(fd);
                libc::unlink(tmp_cpath.as_ptr());
            }
            if code == libc::EINVAL || code == libc::EOPNOTSUPP || code == libc::ENOTSUP {
                direct = false;
                let pair = open_unique_tmp_file(dir, false).map_err(|(_, m)| m)?;
                fd = pair.0;
                tmp_cpath = pair.1;
                disable_fs_compression(fd);
            } else {
                return Err(format!("write probe failed: {e}"));
            }
        } else if pw != blk_sz as isize {
            unsafe {
                libc::close(fd);
                libc::unlink(tmp_cpath.as_ptr());
            }
            return Err("short write probe".to_string());
        }
    }

    // Unlink immediately while fd stays open: even SIGKILL leaves zero orphan temp files.
    unsafe {
        libc::unlink(tmp_cpath.as_ptr());
        let _ = libc::posix_fallocate(fd, 0, (file_mb * chunk_sz) as libc::off_t);
    }

    let t_all = Instant::now();
    let seq_threads = if quick { 1 } else { 8 };
    let (seq_w, written, mut chk, mut err) =
        run_qd_seq_phase(fd, true, seq_threads, file_mb, chunk_sz, direct, cancel);

    if !err.is_empty() || written < blk_sz {
        unsafe { libc::close(fd) };
        return Err(if err.is_empty() {
            "short sequential write".to_string()
        } else {
            err
        });
    }

    let total_bytes = written;
    let total_blocks = total_bytes / blk_sz;
    let written_chunks = written / chunk_sz;

    unsafe {
        libc::posix_fadvise(fd, 0, total_bytes as libc::off_t, libc::POSIX_FADV_DONTNEED);
    }
    let (seq_r, _rd_tot, r_chk, r_err) = if written_chunks > 0 {
        run_qd_seq_phase(fd, false, seq_threads, written_chunks, chunk_sz, direct, cancel)
    } else {
        (0.0, 0, 0, String::new())
    };
    chk ^= r_chk;
    if err.is_empty() && !r_err.is_empty() {
        err = r_err;
    }

    let mut qd1_r_iops = 0.0;
    let mut qd1_w_iops = 0.0;
    let mut qd32_r_iops = 0.0;
    let mut qd32_w_iops = 0.0;

    if err.is_empty() && total_blocks > 0 {
        unsafe {
            libc::posix_fadvise(fd, 0, total_bytes as libc::off_t, libc::POSIX_FADV_DONTNEED);
            if !direct {
                libc::posix_fadvise(fd, 0, total_bytes as libc::off_t, libc::POSIX_FADV_RANDOM);
            }
        }

        // QD1 4K Random Read
        let r_ops: usize = if quick { 512 } else { 4096 };
        let qd1_cap = if quick { 0.25 } else { 1.5 };
        let mut rng: u64 = 0xfeed_face_cafe_beef;
        let trr0 = Instant::now();
        let mut r_done = 0usize;
        for i in 0..r_ops {
            if i >= 16
                && (i & 15) == 0
                && (trr0.elapsed().as_secs_f64() >= qd1_cap || cancel.load(Ordering::Relaxed))
            {
                break;
            }
            rng = splitmix64(rng.wrapping_add(i as u64));
            let off = (((rng as usize) % total_blocks) * blk_sz) as libc::off_t;
            let pr = unsafe { libc::pread(fd, blk_buf.ptr.cast(), blk_sz, off) };
            if pr == blk_sz as isize {
                r_done += 1;
                chk ^= blk_buf.as_u64_slice()[0];
            } else if pr < 0 {
                err = format!("rand read failed: {}", std::io::Error::last_os_error());
                break;
            }
        }
        let trr_dt = trr0.elapsed().as_secs_f64();
        qd1_r_iops = if trr_dt > 1e-6 && r_done > 0 {
            (r_done as f64) / trr_dt
        } else {
            0.0
        };

        // QD1 4K Random Write
        if err.is_empty() {
            let w_ops: usize = if quick { 128 } else { 512 };
            let trw0 = Instant::now();
            let mut w_done = 0usize;
            for i in 0..w_ops {
                if i >= 16
                    && (i & 15) == 0
                    && (trw0.elapsed().as_secs_f64() >= qd1_cap || cancel.load(Ordering::Relaxed))
                {
                    break;
                }
                rng = splitmix64(rng.wrapping_add(i as u64).wrapping_add(77));
                let off = (((rng as usize) % total_blocks) * blk_sz) as libc::off_t;
                let pw = unsafe { libc::pwrite(fd, blk_buf.ptr.cast(), blk_sz, off) };
                if pw == blk_sz as isize {
                    w_done += 1;
                    chk ^= off as u64;
                } else {
                    err = if pw < 0 {
                        format!("rand write failed: {}", std::io::Error::last_os_error())
                    } else {
                        "rand write short".to_string()
                    };
                    break;
                }
            }
            if !direct && err.is_empty() && unsafe { libc::fdatasync(fd) } != 0 {
                err = format!("fdatasync failed: {}", std::io::Error::last_os_error());
            }
            let trw_dt = trw0.elapsed().as_secs_f64();
            qd1_w_iops = if trw_dt > 1e-6 && w_done > 0 {
                (w_done as f64) / trw_dt
            } else {
                0.0
            };
        }

        // QD32 4K Random Read & Write
        let qd32_cap = if quick { 0.15 } else { 1.2 };
        if err.is_empty() {
            unsafe {
                libc::posix_fadvise(fd, 0, total_bytes as libc::off_t, libc::POSIX_FADV_DONTNEED);
            }
            let (riops, rchk, rerr) = run_qd32_phase(
                fd,
                false,
                qd32_threads,
                total_blocks,
                blk_sz,
                if quick { 1024 } else { 8192 },
                qd32_cap,
                direct,
                cancel,
            );
            qd32_r_iops = riops;
            chk ^= rchk;
            if !rerr.is_empty() {
                err = rerr;
            }
        }
        if err.is_empty() {
            let (wiops, wchk, werr) = run_qd32_phase(
                fd,
                true,
                qd32_threads,
                total_blocks,
                blk_sz,
                if quick { 256 } else { 2048 },
                qd32_cap,
                direct,
                cancel,
            );
            qd32_w_iops = wiops;
            chk ^= wchk;
            if !werr.is_empty() {
                err = werr;
            }
        }
    }

    unsafe { libc::close(fd) };

    if !err.is_empty() {
        return Err(err);
    }

    let elapsed_ms = t_all.elapsed().as_secs_f64() * 1000.0;
    let mut m = Map::new();
    m.insert("seq_write_mb_s".into(), json!(round_dec(seq_w, 2)));
    m.insert("seq_read_mb_s".into(), json!(round_dec(seq_r, 2)));
    m.insert("qd1_rand_read_iops".into(), json!(round_dec(qd1_r_iops, 1)));
    m.insert("qd1_rand_write_iops".into(), json!(round_dec(qd1_w_iops, 1)));
    m.insert("qd32_rand_read_iops".into(), json!(round_dec(qd32_r_iops, 1)));
    m.insert("qd32_rand_write_iops".into(), json!(round_dec(qd32_w_iops, 1)));
    m.insert("qd32_threads".into(), json!(qd32_threads));
    m.insert("rand_read_iops".into(), json!(round_dec(qd1_r_iops, 1)));
    m.insert("rand_write_iops".into(), json!(round_dec(qd1_w_iops, 1)));
    m.insert("direct_io".into(), json!(direct));
    m.insert("file_mb".into(), json!(written / chunk_sz));
    m.insert("elapsed_ms".into(), json!(round_dec(elapsed_ms, 2)));
    m.insert("checksum".into(), json!(chk.to_string()));
    m.insert("error".into(), json!(""));
    Ok(m)
}
