//! Install1 and the parallel download: hand-off to apt, settings, rejection, cancel, locks.

use super::*;
use crate::testing::{current_dir, ok, temp_root, Bench, MockBus, MockRunner, TempRoot};

const T: &str = "0123456789abcdef";
const ME: &str = ":1.7";
const FILE: &str = "up1_2.0_amd64.deb";

fn body() -> Vec<u8> {
    (0..50_000u32).map(|i| (i % 251) as u8).collect()
}

fn system(tag: &str) -> TempRoot {
    let r = temp_root(tag);
    r.write("/var/lib/apt/lists/x_Packages", "");
    r.write("/proc/sys/kernel/osrelease", "7.3.8-nfua2\n");
    r
}

/// `served` = what a download worker writes; `release` = when a held worker may finish.
fn runner(served: Vec<u8>, hold: Option<Arc<AtomicBool>>) -> Arc<MockRunner> {
    runner_with(served, hold, false, false)
}

/// `moved`: the index changes after the download (print-uris lists the file again); `refuse_cached`:
/// a run with `--no-download` stops before dpkg (apt wants a file it does not have).
fn runner_with(served: Vec<u8>, hold: Option<Arc<AtomicBool>>, moved: bool, refuse_cached: bool) -> Arc<MockRunner> {
    let good = body();
    let (sha256, sha512) = (crate::hash::sha256_hex(&good), crate::hash::sha512_hex(&good));
    let uris = format!("'http://archive.test/pool/u/{FILE}' {FILE} {} SHA256:{sha256}\n", good.len());
    let show = format!("Package: up1\nVersion: 2.0\nArchitecture: amd64\nFilename: pool/u/{FILE}\nSize: {}\nSHA256: {sha256}\nSHA512: {sha512}\n", good.len());
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    MockRunner::new(move |t, a| match (t, a) {
        (Tool::AptGet, ["-s", ..]) => ok("Inst up1 [1.0] (2.0 x [amd64])\n"),
        // The first listing is for the download; afterwards the file is in the cache and apt lists
        // nothing, unless the index moved.
        (Tool::AptGet, ["--print-uris", ..]) if asked.fetch_add(1, Ordering::Relaxed) == 0 || moved => ok(&uris),
        (Tool::AptGet, ["--print-uris", ..]) => ok(""),
        (Tool::AptGet, w) if refuse_cached && w.contains(&"--no-download") => {
            Ok(crate::runner::Output { ok: false, code: Some(100), stdout: "E: Unable to fetch some archives\n".into(), ..Default::default() })
        }
        (Tool::AptGet, ["download", rest @ ..]) if rest.contains(&"Acquire::Retries=3") => {
            if let Some(h) = &hold {
                while !h.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            fs::write(current_dir().unwrap().join(FILE), &served).unwrap();
            ok("")
        }
        (Tool::AptGet, ["download", ..]) => crate::testing::fail("no old copy here"),
        (Tool::AptGet, _) => ok("Setting up up1\n"),
        (Tool::AptCache, ["show", ..]) => ok(&show),
        (Tool::AptCache, _) => ok(""),
        (Tool::DpkgDeb, [_, f, ..]) => {
            let name = Path::new(f).file_name().unwrap().to_str().unwrap();
            let (p, v) = pk::cache_name(name).unwrap();
            ok(&format!("Package: {p}\nVersion: {v}\nArchitecture: amd64\n"))
        }
        (Tool::DpkgQuery, _) => ok("up1\tamd64\t1.0\tinstalled\t10\n"),
        _ => ok(""),
    })
}

use std::fs;
use std::time::Duration;

struct Rig {
    b: Bench,
    svc: Arc<Install>,
    bus: Arc<MockBus>,
    run: Arc<MockRunner>,
}

fn rig(r: &TempRoot, run: Arc<MockRunner>) -> Rig {
    let svc = Arc::new(Install::new(r.config(), run.clone()));
    let bus = MockBus::new(true);
    svc.connect(bus.clone());
    Rig { b: Bench::new(&r.config(), svc.clone()), svc, bus, run }
}

impl Rig {
    fn go(&self, mut v: Value) -> std::result::Result<Value, String> {
        v["token"] = json!(T);
        match self.b.call_as(ME, "Run", &(v.to_string(),)) {
            Ok(d) => match d.reply {
                Reply::Text(t) => Ok(serde_json::from_str(&t).unwrap()),
                other => panic!("{other:?}"),
            },
            Err(e) => Err(e.name().rsplit('.').next().unwrap().to_string()),
        }
    }
    fn real(&self) -> Vec<String> {
        self.run.lines().into_iter().filter(|l| l.contains("APT::Status-Fd=")).collect()
    }
}

#[test]
fn a_complete_verified_download_hands_over_with_no_download() {
    let r = system("if-ok");
    let g = rig(&r, runner(body(), None));
    let v = g.go(json!({"op": "update", "packages": ["up1"]})).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!((&v["prefetch"]["complete"], &v["prefetch"]["verified"]), (&json!(true), &json!(1)), "{v}");
    assert_eq!(fs::read(r.path(&format!("/var/cache/apt/archives/{FILE}"))).unwrap(), body());
    let real = g.real();
    assert_eq!(real.len(), 1);
    assert!(real[0].contains("--no-download"), "{}", real[0]);
    // Transfer signals reached the bus, and the old Progress too.
    let seen = g.bus.seen.lock().unwrap().join("\n");
    assert!(seen.contains(&format!("{T} transfer ")), "{seen}");
    assert!(seen.contains(&format!("{T} download ")));
    assert!(seen.contains(&format!("{T} verify 100")));
}

#[test]
fn switched_off_it_is_the_old_path() {
    let r = system("if-off");
    r.write(AUTO_CONF, r#"{"parallel_downloads": false}"#);
    let g = rig(&r, runner(body(), None));
    g.go(json!({"op": "update", "packages": ["up1"]})).unwrap();
    assert!(!g.run.lines().iter().any(|l| l.contains("--print-uris") || l.contains("Acquire::Retries=3")));
    assert!(!g.real()[0].contains("--no-download"));
    // Per request too.
    let r = system("if-off2");
    let g = rig(&r, runner(body(), None));
    g.go(json!({"op": "update", "packages": ["up1"], "download": {"parallel": false}})).unwrap();
    assert!(!g.run.lines().iter().any(|l| l.contains("--print-uris")));
    assert_eq!(g.go(json!({"op": "update", "packages": ["up1"], "download": {"workers": 9}})).unwrap_err(), "Invalid");
}

#[test]
fn a_refresh_never_prefetches() {
    let r = system("if-refresh");
    let g = rig(&r, runner(body(), None));
    g.go(json!({"op": "refresh"})).unwrap();
    assert!(!g.run.lines().iter().any(|l| l.contains("--print-uris")));
}

#[test]
fn a_tampered_file_is_rejected_and_apt_fetches_it_itself() {
    let r = system("if-bad");
    let mut evil = body();
    evil[100] ^= 0xff;
    let g = rig(&r, runner(evil, None));
    let v = g.go(json!({"op": "update", "packages": ["up1"]})).unwrap();
    assert_eq!(v["prefetch"]["complete"], false);
    assert_eq!(v["prefetch"]["rejected"], json!([FILE]));
    assert!(!r.path(&format!("/var/cache/apt/archives/{FILE}")).exists());
    assert!(!g.real()[0].contains("--no-download"), "apt fetches and checks it");
    let seen = g.bus.seen.lock().unwrap().join("\n");
    assert!(seen.contains(&format!("rejected {FILE}: checksum does not match the signed index")));
    assert!(r.read("/var/lib/nfua-install/changes.log").contains("fetch.rejected"));
}

#[test]
fn cancel_while_downloading_changes_nothing() {
    let r = system("if-cancel");
    let hold = Arc::new(AtomicBool::new(false));
    let g = rig(&r, runner(body(), Some(hold.clone())));
    let svc = g.svc.clone();
    let canceller = std::thread::spawn(move || {
        for _ in 0..400 {
            std::thread::sleep(Duration::from_millis(5));
            let phase = svc.jobs().running.as_ref().map(|j| j.phase.clone());
            if phase.as_deref() == Some("download") || phase.as_deref() == Some("prefetch") {
                assert!(svc.cancel(T, 1000) || svc.cancel(T, 0));
                break;
            }
        }
        hold.store(true, Ordering::Relaxed);
    });
    let v = g.go(json!({"op": "update", "packages": ["up1"]})).unwrap();
    canceller.join().unwrap();
    assert_eq!((&v["cancelled"], &v["phase"], &v["ok"]), (&json!(true), &json!("download"), &json!(false)), "{v}");
    assert!(g.real().is_empty(), "nothing was installed");
    assert!(crate::safety::list(&r.path(crate::fetch::STAGE)).is_empty());
    assert!(crate::safety::list(&r.path("/var/lib/nfua-install/rollback")).is_empty(), "the update set is gone");
}

#[test]
fn a_busy_archives_lock_ends_the_job_before_dpkg() {
    let r = system("if-lock");
    r.write("/var/cache/apt/archives/lock", "");
    let f = fs::OpenOptions::new().read(true).write(true).open(r.path("/var/cache/apt/archives/lock")).unwrap();
    // SAFETY: an all-zero value is valid for this plain C struct.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    use std::os::fd::AsRawFd;
    // SAFETY: a valid descriptor and lock description for the call.
    assert_eq!(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_SETLK, &mut fl) }, 0);
    let g = rig(&r, runner(body(), None));
    assert_eq!(g.go(json!({"op": "update", "packages": ["up1"]})).unwrap_err(), "Busy");
    assert!(g.real().is_empty());
}

#[test]
fn a_moved_index_or_a_refused_cache_falls_back_to_apts_own_download() {
    // The package lists were refreshed between the download and the real run.
    let r = system("if-moved");
    let g = rig(&r, runner_with(body(), None, true, false));
    let v = g.go(json!({"op": "update", "packages": ["up1"]})).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    let real = g.real();
    assert_eq!(real.len(), 1);
    assert!(!real[0].contains("--no-download"), "{}", real[0]);
    // apt refuses the --no-download run before dpkg starts: one more run, with apt's download.
    let r = system("if-refused");
    let g = rig(&r, runner_with(body(), None, false, true));
    let v = g.go(json!({"op": "update", "packages": ["up1"]})).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    let real = g.real();
    assert_eq!(real.len(), 2, "{real:?}");
    assert!(real[0].contains("--no-download") && !real[1].contains("--no-download"));
    let seen = g.bus.seen.lock().unwrap().join("\n");
    assert!(seen.contains("trying again with apt's own download"), "{seen}");
}
