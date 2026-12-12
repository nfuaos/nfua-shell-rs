//! `nfua-capture-d`: the NFUA capture daemon.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use nfua_capture::selftest;
use nfua_capture::vk::encoder::VideoCodec;

fn usage() -> ! {
    eprintln!("usage: nfua-capture-d [--probe | --selftest OUT.mp4 [--codec h264|hevc] [--size WxH] [--frames N]]");
    std::process::exit(2);
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Background class: nice 10, and pinned to the last L3 group when the CPU has more than one,
/// before any worker thread exists (they inherit it), so capture never shares the game's cache
/// or lands on its cores, with or without the NFUA scheduler. The scheduler also tags the
/// daemon interactive (ahead of compiles on that CCD) and fences it there during games.
fn tune_process() {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for c in 0..1024 {
        let Ok(l) = std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{c}/cache/index3/shared_cpu_list")) else { break };
        let g = parse_cpu_list(l.trim());
        if !g.is_empty() && !groups.contains(&g) {
            groups.push(g);
        }
    }
    if groups.len() < 2 {
        return;
    }
    let last = groups.last().unwrap();
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for &c in last {
            libc::CPU_SET(c, &mut set);
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

fn parse_cpu_list(s: &str) -> Vec<usize> {
    let mut v = Vec::new();
    for part in s.split(',') {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) {
                    v.extend(a..=b);
                }
            }
            None => v.extend(part.parse::<usize>().ok()),
        }
    }
    v
}

fn run_daemon() {
    tune_process();
    let name = nfua_capture_proto::sock::abstract_name(unsafe { libc::geteuid() });
    let mut d = match nfua_capture::server::Daemon::new(&name) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("nfua-capture-d: already running or cannot listen ({e})");
            std::process::exit(1);
        }
    };
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    d.announce();
    while !STOP.load(Ordering::SeqCst) {
        d.run_once();
    }
    d.shutdown();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--probe") => match nfua_capture::vk::Gpu::open(None) {
            Ok(g) => {
                println!("gpu: {}", g.name);
                println!("encode: h264={} hevc={} av1={}", g.encode.h264, g.encode.h265, g.encode.av1);
                for c in [VideoCodec::H264, VideoCodec::H265] {
                    if let Ok(caps) = nfua_capture::vk::encoder::query_caps(&g, c) {
                        println!("{}: {caps:?}", c.name());
                    }
                }
            }
            Err(e) => {
                eprintln!("probe: {e}");
                std::process::exit(1);
            }
        },
        Some("--selftest") => {
            let out = PathBuf::from(args.get(1).cloned().unwrap_or_else(|| usage()));
            let mut codec = VideoCodec::H264;
            let (mut w, mut h, mut frames) = (1280, 720, 120);
            let mut i = 2;
            while i < args.len() {
                match (args[i].as_str(), args.get(i + 1)) {
                    ("--codec", Some(c)) => codec = if c == "hevc" || c == "h265" { VideoCodec::H265 } else { VideoCodec::H264 },
                    ("--size", Some(s)) => {
                        let (a, b) = s.split_once('x').unwrap_or_else(|| usage());
                        w = a.parse().unwrap_or_else(|_| usage());
                        h = b.parse().unwrap_or_else(|_| usage());
                    }
                    ("--frames", Some(n)) => frames = n.parse().unwrap_or_else(|_| usage()),
                    _ => usage(),
                }
                i += 2;
            }
            match selftest::run(&out, codec, w, h, frames, 60) {
                Ok(r) => println!("{} {}: {} frames, {} bytes, encode avg {} us, max {} us", r.gpu, r.codec.name(), r.frames, r.bytes, r.avg_encode_us, r.max_encode_us),
                Err(e) => {
                    eprintln!("selftest: {e}");
                    std::process::exit(1);
                }
            }
        }
        None => run_daemon(),
        _ => usage(),
    }
}
