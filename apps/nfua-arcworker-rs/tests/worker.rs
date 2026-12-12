//! The real worker binary driven through the client: publishing, listing, refusals, and
//! pause / cancel of a running 7-Zip.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use nfua_archive_core::client::{self, Extract};
use nfua_archive_core::job::{self, CompressJob};
use nfua_archive_core::sink::Conflict;
use nfua_archive_core::{ArchiveFormat, JobControl, Level};
use serde_json::{json, Value};

fn exe() -> &'static client::Worker {
    static W: std::sync::OnceLock<client::Worker> = std::sync::OnceLock::new();
    W.get_or_init(|| client::Worker::program(env!("CARGO_BIN_EXE_nfua-arcworker-rs")))
}

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("nfua-arcworker-it-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pack(src: &Path, out: &Path, format: ArchiveFormat) -> PathBuf {
    let j = CompressJob {
        sources: vec![src.to_path_buf()],
        output: out.to_path_buf(),
        format,
        level: Level::Fast,
        threads: 2,
        password: None,
        encrypt_names: false,
        store_symlinks: true,
        one_file_system: true,
    };
    job::compress(&j, &JobControl::new()).unwrap()
}

fn sample(root: &Path) -> PathBuf {
    let src = root.join("Звіт");
    fs::create_dir_all(src.join("sub")).unwrap();
    for i in 0..700 {
        fs::write(src.join(format!("sub/f{i}.txt")), format!("file {i}")).unwrap();
    }
    fs::write(src.join("їжак.txt"), "привіт").unwrap();
    src
}

#[test]
fn extract_is_published_by_the_caller_inside_landlock() {
    let t = Tmp::new("extract");
    let src = sample(&t.0);
    let arc = pack(&src, &t.0.join("a.tar.zst"), ArchiveFormat::TarZst);
    let dest = t.0.join("dest");
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join("Звіт"), "a file in the way").unwrap();
    let ctl = JobControl::new();
    let mut landlock = None;
    let r = Extract { exe: exe(), archive: &arc, dest: &dest, password: None, threads: 2 }
        .run(&ctl, &mut |_| false, Conflict::KeepBoth, &mut |ev| {
            if ev["ev"] == "sandbox" {
                landlock = ev["landlock"].as_u64();
            }
        })
        .unwrap();
    assert_eq!(r.names, ["Звіт (2)"]);
    assert_eq!(r.done["files"], 701);
    assert!(landlock.is_some_and(|a| a > 0), "confined: {landlock:?}");
    assert_eq!(fs::read_to_string(dest.join("Звіт (2)/їжак.txt")).unwrap(), "привіт");
    assert_eq!(fs::read_to_string(dest.join("Звіт")).unwrap(), "a file in the way");
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 2, "no stage left");
}

#[test]
fn compress_and_test_through_the_worker() {
    let t = Tmp::new("compress");
    let src = sample(&t.0);
    let ctl = JobControl::new();
    let j = CompressJob {
        sources: vec![src.clone()],
        output: t.0.join("out.zip"),
        format: ArchiveFormat::Zip,
        level: Level::Normal,
        threads: 2,
        password: Some(zeroize::Zeroizing::new(b"pw".to_vec())),
        encrypt_names: false,
        store_symlinks: true,
        one_file_system: true,
    };
    let out = client::compress(exe(), &j, &ctl, &mut |_| {}).unwrap();
    assert_eq!(out, t.0.join("out.zip"));
    assert!(client::test(exe(), &out, Some(b"pw"), &ctl, &mut |_| {}).unwrap() > 0);
    assert_eq!(client::test(exe(), &out, Some(b"nope"), &ctl, &mut |_| {}), Err(client::ListError::WrongPassword));
    assert!(client::test(exe(), &out, Some(b"nope"), &ctl, &mut |_| {}).is_err());
    let names: Vec<String> = fs::read_dir(&t.0).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().all(|n| !n.starts_with(job::WORK_PREFIX)), "work folder removed: {names:?}");
}

#[test]
fn listing_arrives_in_chunks_and_matches() {
    let t = Tmp::new("list");
    let src = sample(&t.0);
    let arc = pack(&src, &t.0.join("l.tar.gz"), ArchiveFormat::TarGz);
    let ctl = JobControl::new();
    let l = client::list(exe(), &arc, None, &ctl).unwrap();
    let local = job::list(&arc, None).unwrap();
    assert!(l.entries.len() > client::LIST_CHUNK);
    assert_eq!(l.entries, local.entries);
    assert_eq!(l.declared, local.declared);
    assert_eq!(l.format, ArchiveFormat::TarGz);
}

#[test]
fn the_worker_never_writes_by_name() {
    // No stage descriptor: refused before anything is read.
    let t = Tmp::new("noname");
    let src = sample(&t.0);
    let arc = pack(&src, &t.0.join("n.tar"), ArchiveFormat::Tar);
    let ctl = JobControl::new();
    let spec = json!({"op": "extract", "archive": arc.to_str().unwrap(), "dest": t.0.to_str().unwrap()});
    let r = client::run(exe(), &spec, None, None, &ctl, &mut |_| None);
    let e = r.unwrap_err();
    assert!(e.contains("stage_fd"), "the worker's own reason comes through: {e}");
}

/// Processes of a group and their states (`/proc/<pid>/stat` field 3).
fn group_members(pgid: i32) -> Vec<(i32, String, char)> {
    let mut out = Vec::new();
    for e in fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some(close) = stat.rfind(')') else { continue };
        let comm = stat[stat.find('(').unwrap_or(0) + 1..close].to_string();
        let f: Vec<&str> = stat[close + 2..].split(' ').collect();
        if f.get(2).and_then(|g| g.parse::<i32>().ok()) == Some(pgid) {
            out.push((pid, comm, f[0].chars().next().unwrap_or('?')));
        }
    }
    out
}

#[test]
fn pause_stops_7zip_too_and_cancel_while_paused_cleans_up() {
    if nfua_archive_core::sevenz::exe().is_none() {
        return;
    }
    let t = Tmp::new("pause7z");
    let big = t.0.join("big.bin");
    fs::File::create(&big).unwrap().set_len(1 << 30).unwrap();
    let st = std::process::Command::new(nfua_archive_core::sevenz::exe().unwrap())
        .args(["a", "-t7z", "-mx=0", "-bd", "-y", "--"])
        .arg(t.0.join("big.7z"))
        .arg(&big)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    fs::remove_file(&big).unwrap();
    let dest = t.0.join("dest");
    fs::create_dir(&dest).unwrap();
    let ctl = JobControl::new();
    let pgid = AtomicI32::new(0);
    let arc = t.0.join("big.7z");
    let (result, saw_stopped_7z, elapsed) = std::thread::scope(|s| {
        let watcher = s.spawn(|| {
            // Wait for 7-Zip in the worker's group, pause, check it froze, then cancel.
            let t0 = Instant::now();
            let mut stopped = None;
            while t0.elapsed() < Duration::from_secs(20) {
                let g = pgid.load(Ordering::SeqCst);
                if g != 0 && group_members(g).iter().any(|(_, c, _)| c.starts_with("7z")) {
                    ctl.set_paused(true);
                    let t1 = Instant::now();
                    while t1.elapsed() < Duration::from_secs(3) {
                        let m = group_members(g);
                        if m.iter().filter(|(_, c, _)| c.starts_with("7z")).all(|(_, _, st)| *st == 'T') && m.iter().all(|(_, _, st)| *st == 'T') {
                            stopped = Some(true);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    stopped.get_or_insert(false);
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            // Stay paused a moment: nothing moves while stopped.
            std::thread::sleep(Duration::from_millis(300));
            let at = Instant::now();
            ctl.cancel();
            (stopped, at)
        });
        let r = Extract { exe: exe(), archive: &arc, dest: &dest, password: None, threads: 2 }.run(&ctl, &mut |_| false, Conflict::KeepBoth, &mut |ev: &Value| {
            if ev["ev"] == "spawned" {
                pgid.store(ev["pid"].as_i64().unwrap() as i32, Ordering::SeqCst);
            }
        });
        let (stopped, at) = watcher.join().unwrap();
        (r, stopped, at.elapsed())
    });
    let g = pgid.load(Ordering::SeqCst);
    eprintln!("result {result:?}, 7z stopped {saw_stopped_7z:?}, cancel took {elapsed:?}");
    match saw_stopped_7z {
        Some(true) => assert!(result.is_err(), "cancelled while paused"),
        Some(false) => panic!("7-Zip kept running while the worker was paused"),
        None => eprintln!("7-Zip finished before it could be caught; pause not checked"),
    }
    assert!(elapsed < Duration::from_secs(8), "cancel took {elapsed:?}");
    // Nothing of the group is left (7-Zip may need a moment to be reaped by init).
    let t0 = Instant::now();
    while !group_members(g).is_empty() && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(group_members(g).is_empty(), "left over: {:?}", group_members(g));
    if result.is_err() {
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "no stage or partial file left");
    }
}
