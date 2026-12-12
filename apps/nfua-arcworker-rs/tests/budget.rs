//! Zip-bomb questions across the process boundary. One test only: it points the worker at its
//! own `archive.conf` through `XDG_CONFIG_HOME`.

use std::fs;
use std::path::{Path, PathBuf};

use nfua_archive_core::client::{self, Extract};
use nfua_archive_core::job::{self, protocol, CompressJob};
use nfua_archive_core::sink::Conflict;
use nfua_archive_core::{ArchiveFormat, JobControl, Level};
use serde_json::{json, Value};

fn exe() -> &'static client::Worker {
    static W: std::sync::OnceLock<client::Worker> = std::sync::OnceLock::new();
    W.get_or_init(|| client::Worker::program(env!("CARGO_BIN_EXE_nfua-arcworker-rs")))
}

fn pack(src: &Path, out: &Path, format: ArchiveFormat) -> Option<PathBuf> {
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
    job::compress(&j, &JobControl::new()).ok()
}

#[test]
fn budget_and_ratio_answers_are_bound_and_abort_leaves_nothing() {
    let root = std::env::temp_dir().join(format!("nfua-arcworker-budget-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("cfg/nfua")).unwrap();
    fs::write(root.join("cfg/nfua/archive.conf"), "max_total = 1M\nratio_floor = 0\n").unwrap();
    // SAFETY: the only test in this binary; nothing else reads the environment meanwhile.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", root.join("cfg")) };
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/big.bin"), vec![1u8; 3 << 20]).unwrap();
    let arc = pack(&root.join("src"), &root.join("b.tar.gz"), ArchiveFormat::TarGz).unwrap();
    let dest = root.join("dest");
    fs::create_dir(&dest).unwrap();
    let ctl = JobControl::new();
    let run = |ask: &mut dyn FnMut(&Value) -> bool| Extract { exe: exe(), archive: &arc, dest: &dest, password: None, threads: 1 }.run(&ctl, ask, Conflict::KeepBoth, &mut |_| {});
    // Asked with the numbers; "no" writes nothing.
    let mut seen = None;
    let r = run(&mut |ev| {
        seen = Some(ev.clone());
        false
    });
    assert!(r.is_err());
    let ev = seen.expect("asked");
    assert_eq!((ev["kind"].as_str(), ev["bytes"].as_u64()), (Some("budget"), Some(3 << 20)));
    assert!(ev["text"].as_str().unwrap().contains("expands to"));
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    // "Yes" for exactly that file and amount.
    let r = run(&mut |_| true).unwrap();
    assert_eq!(r.names, ["src"]);
    // A "continue" naming another amount is not an approval.
    let dest2 = root.join("dest2");
    fs::create_dir(&dest2).unwrap();
    let dfd = nfua_archive_core::sink::open_root(&dest2).unwrap();
    let (_stage, sfd) = nfua_archive_core::sink::create_stage(std::os::fd::AsRawFd::as_raw_fd(&dfd)).unwrap();
    let spec = json!({"op": "extract", "archive": arc.to_str().unwrap(), "stage_fd": client::CHILD_FD});
    let r = client::run(exe(), &spec, None, Some(&sfd), &ctl, &mut |ev| {
        (ev["ev"] == "ask").then(|| {
            let mut a = protocol::answer_line(ev, "continue");
            a["bytes"] = json!(1);
            a
        })
    });
    assert!(r.is_err(), "{r:?}");
    // Single files: the ratio question, with the same binding.
    fs::write(root.join("zeros"), vec![0u8; 70 << 20]).unwrap();
    if let Some(z) = pack(&root.join("zeros"), &root.join("zeros.zst"), ArchiveFormat::Zst) {
        let d3 = root.join("dest3");
        fs::create_dir(&d3).unwrap();
        let mut kinds = Vec::new();
        let r = Extract { exe: exe(), archive: &z, dest: &d3, password: None, threads: 1 }.run(&ctl, &mut |ev| {
            kinds.push(ev["kind"].as_str().unwrap_or("").to_string());
            false
        }, Conflict::KeepBoth, &mut |_| {});
        assert!(r.is_err());
        assert_eq!(kinds, ["ratio"]);
        assert_eq!(fs::read_dir(&d3).unwrap().count(), 0, "nothing left");
    }
    let _ = fs::remove_dir_all(&root);
}
