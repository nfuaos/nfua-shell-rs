use super::*;
use crate::testing::{current_dir, ok, temp_root, MockRunner, TempRoot};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};

/// A tiny HTTP/1.0 file server on 127.0.0.1 that sends each body in slices with a pause between them,
/// so the progress loop sees files grow. `/pool/<file>` only.
struct Server {
    port: u16,
}

impl Server {
    fn start(files: BTreeMap<String, Vec<u8>>, slice: usize, pause: Duration) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let files = Arc::new(files);
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let files = files.clone();
                std::thread::spawn(move || {
                    let mut c = c;
                    let mut req = [0u8; 2048];
                    let n = c.read(&mut req).unwrap_or(0);
                    let line = String::from_utf8_lossy(&req[..n]).lines().next().unwrap_or("").to_string();
                    let path = line.split(' ').nth(1).unwrap_or("");
                    match path.strip_prefix("/pool/").and_then(|f| files.get(f)) {
                        Some(body) => {
                            let _ = write!(c, "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                            for part in body.chunks(slice) {
                                let _ = c.write_all(part);
                                std::thread::sleep(pause);
                            }
                        }
                        None => {
                            let _ = write!(c, "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                        }
                    }
                });
            }
        });
        Server { port }
    }

    fn uri(&self, file: &str) -> String {
        format!("http://127.0.0.1:{}/pool/{file}", self.port)
    }
}

/// GET a file into `dir/<file>` the way a download worker would (body written as it arrives).
fn http_get(port: u16, file: &str, dir: &Path) -> bool {
    let Ok(mut c) = TcpStream::connect(("127.0.0.1", port)) else { return false };
    let _ = write!(c, "GET /pool/{file} HTTP/1.0\r\n\r\n");
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if c.read(&mut b).unwrap_or(0) == 0 {
            return false;
        }
        head.push(b[0]);
    }
    if !head.starts_with(b"HTTP/1.0 200") {
        return false;
    }
    let mut out = fs::File::create(dir.join(file)).unwrap();
    let mut buf = [0u8; 4096];
    loop {
        match c.read(&mut buf) {
            Ok(0) | Err(_) => return true,
            Ok(n) => out.write_all(&buf[..n]).unwrap(),
        }
    }
}

fn deb(name: &str, version: &str, size: usize) -> (String, Vec<u8>) {
    let file = format!("{name}_{}_amd64.deb", version.replace(':', "%3a"));
    let body: Vec<u8> = (0..size).map(|i| (i * 31 + name.len()) as u8).collect();
    (file, body)
}

fn item(server: &Server, host: &str, name: &str, version: &str, body: &[u8], file: &str) -> Item {
    Item {
        uri: server.uri(file).replace("127.0.0.1", host),
        host: host.into(),
        file: file.into(),
        size: body.len() as u64,
        sha256: hash::sha256_hex(body),
        sha512: Some(hash::sha512_hex(body)),
        name: name.into(),
        version: version.into(),
        arch: "amd64".into(),
    }
}

/// `apt-get download name:arch=version ...` fetches from the local server into its folder;
/// `dpkg-deb -f` answers from the file name (or `lie` for one file).
fn runner(port: u16, lie: Option<&'static str>) -> Arc<MockRunner> {
    MockRunner::new(move |t, a| match (t, a.first().copied()) {
        (Tool::AptGet, Some("download")) => {
            let dir = current_dir().unwrap();
            for w in a.iter().filter(|w| w.contains('=') && !w.contains("::")) {
                let (na, v) = w.split_once('=').unwrap();
                let name = na.split(':').next().unwrap();
                let file = format!("{name}_{}_amd64.deb", v.replace(':', "%3a"));
                if !http_get(port, &file, &dir) {
                    return Ok(crate::runner::Output { ok: false, code: Some(100), ..Default::default() });
                }
            }
            ok("")
        }
        (Tool::DpkgDeb, _) => {
            let f = Path::new(a[1]).file_name().unwrap().to_str().unwrap().to_string();
            let (n, v) = pk::cache_name(&f).unwrap();
            let v = if lie == Some(n.as_str()) { "9.9".to_string() } else { v };
            ok(&format!("Package: {n}\nVersion: {v}\nArchitecture: amd64\n"))
        }
        _ => ok(""),
    })
}

struct Seen {
    transfers: Mutex<Vec<(Instant, Value)>>,
    output: Mutex<Vec<String>>,
}

fn run(r: &TempRoot, run: Arc<MockRunner>, m: &Manifest, s: &Settings, cancel_after: Option<usize>) -> (Result<Report>, Arc<Seen>) {
    let seen = Arc::new(Seen { transfers: Mutex::default(), output: Mutex::default() });
    let (a, b) = (seen.clone(), seen.clone());
    let ticks = AtomicU64::new(0);
    let transfer = move |t: &str| a.transfers.lock().unwrap().push((Instant::now(), serde_json::from_str(t).unwrap()));
    let output = move |l: &str| b.output.lock().unwrap().push(l.to_string());
    let cancelled = move || cancel_after.is_some_and(|n| ticks.fetch_add(1, Ordering::Relaxed) >= n as u64);
    let runner: Arc<dyn Runner> = run;
    let hooks = Hooks { transfer: &transfer, output: &output, cancelled: &cancelled };
    (prefetch(&r.config(), &runner, "tok1", m, s, &hooks), seen)
}

fn fast() -> Settings {
    Settings { tick: Duration::from_millis(20), ..Settings::default() }
}

#[test]
fn print_uris_uses_the_real_words_and_forces_sha256() {
    for op in ["install", "update", "update-all", "full-upgrade", "change", "reinstall", "remove", "purge", "autoremove"] {
        let mut c = Change::new(op, if ["update-all", "full-upgrade", "autoremove"].contains(&op) { vec![] } else { vec!["a1".into()] }, Default::default());
        if op == "change" {
            c.drop = vec!["b1".into()];
        }
        let w = pk::print_uris_command(&c).unwrap();
        let real = pk::command(&c, false, None).unwrap();
        assert_eq!(&w[..4], ["--print-uris", "-qq", "-o", "Acquire::ForceHash=SHA256"], "{op}");
        // The operation words and packages are those of the real run; no dpkg options, no --yes.
        let tail: Vec<&String> = real.iter().filter(|x| !x.starts_with("Dpkg::") && !["--yes", "-o", "Dpkg::Use-Pty=0", "APT::Color=0"].contains(&x.as_str())).collect();
        for x in tail {
            assert!(w.contains(x), "{op}: {x} missing in {w:?}");
        }
        let all = w.join(" ").to_lowercase();
        for never in ["allow-unauthenticated", "allowinsecure", "forcehash=md5", "--yes", "dpkg::options"] {
            assert!(!all.contains(never), "{op}: {never}");
        }
    }
    let mut c = Change::new("install", vec!["a1".into()], Default::default());
    c.no_download = true;
    assert!(pk::command(&c, false, None).unwrap().contains(&"--no-download".to_string()));
    assert!(!pk::command(&c, true, None).unwrap().contains(&"--no-download".to_string()));
}

#[test]
fn only_sha256_http_lines_are_trusted() {
    let h = "a".repeat(64);
    let good = format!("'http://archive.ubuntu.com/ubuntu/pool/main/b/bash/bash_5.2-1_amd64.deb' bash_5.2-1_amd64.deb 123 SHA256:{h}");
    let i = parse_line(&good).unwrap().unwrap();
    assert_eq!((i.host.as_str(), i.name.as_str(), i.version.as_str(), i.arch.as_str(), i.size), ("archive.ubuntu.com", "bash", "5.2-1", "amd64", 123));
    let epoch = format!("'https://x.org/p/a1_1%3a2.0_all.deb' a1_1%3a2.0_all.deb 9 SHA256:{h}");
    assert_eq!(parse_line(&epoch).unwrap().unwrap().version, "1:2.0");
    // MD5 and non-HTTP sources: apt's business.
    for keep in [
        "'http://x.org/a1_1_amd64.deb' a1_1_amd64.deb 9 MD5Sum:0123456789abcdef0123456789abcdef".to_string(),
        format!("'file:/srv/a1_1_amd64.deb' a1_1_amd64.deb 9 SHA256:{h}"),
        format!("'mirror+http://x/a1_1_amd64.deb' a1_1_amd64.deb 9 SHA256:{h}"),
        format!("'tor+https://x/a1_1_amd64.deb' a1_1_amd64.deb 9 SHA256:{h}"),
        format!("'copy:/x/a1_1_amd64.deb' a1_1_amd64.deb 9 SHA256:{h}"),
    ] {
        assert_eq!(parse_line(&keep), Ok(None), "{keep}");
    }
    // Anything not understood stops the whole parallel download.
    for bad in [
        "garbage".to_string(),
        format!("'http://x/a' ../a1_1_amd64.deb 9 SHA256:{h}"),
        format!("'http://x/a' a1_1_amd64.deb nine SHA256:{h}"),
        format!("'http://x/a' a1_1_amd64.deb 9 SHA256:{}", "A".repeat(64)),
        format!("'http://x/a' a1_1_amd64.deb 9 SHA256:{}", "a".repeat(63)),
        format!("'http://x/a b' a1_1_amd64.deb 9 SHA256:{h}"),
        format!("'http://x/a' a1_1_amd64.deb 0 SHA256:{h}"),
        format!("'http:///a' a1_1_amd64.deb 9 SHA256:{h}"),
    ] {
        assert!(parse_line(&bad).is_err(), "{bad}");
    }
}

fn plan_of(items: &[(&str, &str)]) -> Plan {
    let text: String = items.iter().map(|(n, v)| format!("Inst {n} [0.1] ({v} x [amd64])\n")).collect();
    Plan::parse(&text, Some(0))
}

#[test]
fn the_manifest_must_equal_the_plan_and_the_index_must_agree_with_itself() {
    let r = temp_root("f-man");
    let h = |c: char| c.to_string().repeat(64);
    let uris = format!(
        "'http://a.org/p/a1_2.0_amd64.deb' a1_2.0_amd64.deb 10 SHA256:{}\n'http://b.org/p/b1_3.0_amd64.deb' b1_3.0_amd64.deb 20 SHA256:{}\n",
        h('a'),
        h('b')
    );
    let show = format!(
        "Package: a1\nVersion: 2.0\nArchitecture: amd64\nFilename: p/a1_2.0_amd64.deb\nSize: 10\nSHA256: {}\nSHA512: {}\n\n\
         Package: b1\nVersion: 3.0\nArchitecture: amd64\nFilename: p/b1_3.0_amd64.deb\nSize: 20\nSHA256: {}\n\n\
         Package: c1\nVersion: 1\nArchitecture: amd64\nFilename: p/c1_1_amd64.deb\nSize: 1\nSHA256: {}\n",
        h('a'),
        "c".repeat(128),
        h('b'),
        h('e')
    );
    let mk = |uris: String, show: String| -> Arc<dyn Runner> {
        MockRunner::new(move |t, _| match t {
            Tool::AptGet => ok(&uris),
            Tool::AptCache => ok(&show),
            _ => ok(""),
        })
    };
    let c = Change::new("update-all", vec![], Default::default());
    let m = manifest(&r.config(), &mk(uris.clone(), show.clone()), &c, &plan_of(&[("a1", "2.0"), ("b1", "3.0")])).unwrap();
    assert_eq!(m.items.len(), 2);
    assert_eq!(m.items[0].sha512.as_deref(), Some("c".repeat(128).as_str()));
    assert_eq!(m.items[1].sha512, None, "the index has no SHA-512 for it: SHA-256 and size only");
    // A file the plan does not have, or a plan file neither listed nor cached: nothing is fetched here.
    assert!(manifest(&r.config(), &mk(uris.clone(), show.clone()), &c, &plan_of(&[("a1", "2.0")])).is_err());
    assert!(manifest(&r.config(), &mk(uris.clone(), show.clone()), &c, &plan_of(&[("a1", "2.0"), ("b1", "3.0"), ("c1", "1")])).is_err());
    // ... unless that file is in the cache already: then the index's size and digests come along, so
    // the cached file is checked like a downloaded one before --no-download is used.
    r.write("/var/cache/apt/archives/c1_1_amd64.deb", "x");
    let with_cached = manifest(&r.config(), &mk(uris.clone(), show.clone()), &c, &plan_of(&[("a1", "2.0"), ("b1", "3.0"), ("c1", "1")])).unwrap();
    assert_eq!(with_cached.cached.len(), 1);
    assert_eq!((with_cached.cached[0].size, with_cached.cached[0].sha256.as_str()), (1, h('e').as_str()));
    assert_eq!(with_cached.without_sha512(), ["b1_3.0_amd64.deb", "c1_1_amd64.deb"], "reported, never silently assumed");
    // A cached file the index says nothing about can never unlock --no-download.
    let no_c1 = show.split("\n\nPackage: c1").next().unwrap().to_string();
    let m2 = manifest(&r.config(), &mk(uris.clone(), no_c1), &c, &plan_of(&[("a1", "2.0"), ("b1", "3.0"), ("c1", "1")])).unwrap();
    assert_eq!(m2.unverifiable, ["c1_1_amd64.deb"]);
    // Two views of the index disagree: abort.
    let lie = show.replacen(&h('a'), &h('d'), 1);
    assert!(manifest(&r.config(), &mk(uris.clone(), lie), &c, &plan_of(&[("a1", "2.0"), ("b1", "3.0")])).unwrap_err().contains("disagrees"));
    // The architecture is part of the binding: an i386 file for an amd64 plan line is refused.
    let i386 = uris.replace("a1_2.0_amd64.deb", "a1_2.0_i386.deb");
    assert!(manifest(&r.config(), &mk(i386, show.clone()), &c, &plan_of(&[("a1", "2.0"), ("b1", "3.0")])).is_err());
    // So is a size the index does not agree with.
    let size = show.replacen("Size: 10", "Size: 11", 1);
    assert!(manifest(&r.config(), &mk(uris, size), &c, &plan_of(&[("a1", "2.0"), ("b1", "3.0")])).unwrap_err().contains("disagrees"));
}

#[test]
fn uri_passwords_and_queries_never_reach_a_message() {
    let h = "a".repeat(64);
    let line = format!("'https://user:s3cret@mirror.test/p/a1_1_amd64.deb?token=abc#x' a1_1_amd64.deb nine SHA256:{h}");
    let e = parse_line(&line).unwrap_err();
    assert!(!e.contains("s3cret") && !e.contains("token=abc") && !e.contains("user:"), "{e}");
    assert!(e.contains("https://***@mirror.test/p/a1_1_amd64.deb'"), "{e}");
    let m = parse_print_uris("'tor+https://u:pw@x.test/a1_1_amd64.deb?k=v' a1_1_amd64.deb 9 MD5Sum:0123456789abcdef0123456789abcdef\n").unwrap();
    assert_eq!(m.left_to_apt, ["'tor+https://***@x.test/a1_1_amd64.deb' a1_1_amd64.deb 9 MD5Sum:0123456789abcdef0123456789abcdef"]);
    assert_eq!(redact("plain words only"), "plain words only");
}

#[test]
fn the_apt_user_is_read_thread_safely() {
    // Whatever this machine has: the call never crashes, also from many threads at once.
    let a = apt_user();
    let all: Vec<Option<u32>> = std::thread::scope(|s| (0..8).map(|_| s.spawn(apt_user)).collect::<Vec<_>>().into_iter().map(|h| h.join().unwrap()).collect());
    assert!(all.iter().all(|x| *x == a));
}

#[test]
fn workers_shard_by_host_largest_first() {
    let srv = Server { port: 1 };
    let mut items = Vec::new();
    for (k, size) in [900u64, 100, 100, 100, 100, 100, 100, 100, 100].iter().enumerate() {
        let host = if k % 2 == 0 { "a.org" } else { "b.org" };
        let mut it = item(&srv, host, &format!("p{k}"), "1", b"x", &format!("p{k}_1_amd64.deb"));
        it.size = *size;
        items.push(it);
    }
    let s = Settings { workers: 8, per_host: 4, ..Settings::default() };
    let shards = shard(&items, &s);
    assert_eq!(shards.len(), 8);
    for w in &shards {
        let hosts: BTreeSet<&str> = w.iter().map(|i| items[*i].host.as_str()).collect();
        assert_eq!(hosts.len(), 1, "one host per worker");
    }
    // The 900-byte file has a worker of its own on its host.
    let big = shards.iter().find(|w| w.contains(&0)).unwrap();
    assert_eq!(big.len(), 1);
    // The cap holds across hosts (each host keeps one).
    assert_eq!(shard(&items, &Settings { workers: 3, per_host: 4, ..Settings::default() }).len(), 3);
    assert_eq!(shard(&items, &Settings { workers: 1, per_host: 4, ..Settings::default() }).len(), 2);
}

#[test]
fn settings_and_game_mode() {
    let auto = json!({"parallel_downloads": true, "download_workers": 6, "download_per_host": 3, "download_limit_kbps": 800});
    let s = Settings::from(&auto, None, false).unwrap();
    assert_eq!((s.workers, s.per_host, s.limit_kbps), (6, 3, 800));
    assert_eq!(Settings::from(&auto, None, true).unwrap().workers, 1, "a game runs: one worker");
    assert!(Settings::from(&json!({"download_game_mode": "pause"}), None, true).is_none());
    assert_eq!(Settings::from(&json!({"download_game_mode": "full"}), None, true).unwrap().workers, 4);
    assert!(Settings::from(&json!({"parallel_downloads": false}), None, false).is_none());
    assert!(Settings::from(&json!({}), Some(&json!({"parallel": false})), false).is_none());
    assert_eq!(Settings::from(&json!({}), Some(&json!({"workers": 2})), false).unwrap().workers, 2);
}

fn setup(tag: &str, sizes: &[(&str, usize)], lie: Option<&'static str>) -> (TempRoot, Arc<MockRunner>, Manifest, BTreeMap<String, Vec<u8>>) {
    let r = temp_root(tag);
    let mut files = BTreeMap::new();
    let mut meta = Vec::new();
    for (name, size) in sizes {
        let (file, body) = deb(name, "1.0", *size);
        files.insert(file.clone(), body.clone());
        meta.push((name.to_string(), file, body));
    }
    let srv = Server::start(files.clone(), 4096, Duration::from_millis(3));
    let m = Manifest {
        items: meta.iter().enumerate().map(|(k, (n, f, b))| item(&srv, if k % 2 == 0 { "a.test" } else { "b.test" }, n, "1.0", b, f)).collect(),
        ..Manifest::default()
    };
    (r, runner(srv.port, lie), m, files)
}

#[test]
fn verified_files_land_in_the_cache_atomically_with_honest_progress() {
    let (r, run, m, files) = setup("f-ok", &[("big1", 300_000), ("mid1", 120_000), ("small1", 20_000), ("small2", 9_000)], None);
    let (rep, seen) = run_fetch(&r, run.clone(), &m, &fast(), None);
    let rep = rep.unwrap();
    assert!(rep.complete, "{rep:?}");
    assert_eq!(rep.verified.len(), 4);
    assert_eq!(rep.bytes, files.values().map(|b| b.len() as u64).sum::<u64>());
    for (f, body) in &files {
        let p = r.path(&format!("{ARCHIVES}/{f}"));
        assert_eq!(&fs::read(&p).unwrap(), body);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o644);
    }
    assert!(safety::list(&r.path(STAGE)).is_empty(), "the stage is gone");
    // Progress: never backwards, ends at the total, not more than about ten a second.
    let t = seen.transfers.lock().unwrap();
    assert!(t.len() >= 2);
    let done: Vec<u64> = t.iter().map(|(_, v)| v["done"].as_u64().unwrap()).collect();
    assert!(done.windows(2).all(|w| w[0] <= w[1]), "{done:?}");
    assert_eq!(*done.last().unwrap(), rep.bytes);
    assert_eq!(t.last().unwrap().1["files_done"], 4);
    let span = t.last().unwrap().0.duration_since(t[0].0).as_secs_f64().max(0.001);
    assert!(t.len() as f64 <= span * 50.0 + 2.0, "bounded by the tick ({} in {span:.2}s)", t.len());
    // Two files on each of two hosts: one worker per file, each asked for its own file only.
    let downloads: Vec<String> = run.lines().into_iter().filter(|l| l.starts_with("AptGet download")).collect();
    assert_eq!(downloads.len(), 4);
    assert!(downloads.iter().all(|l| l.matches("=1.0").count() == 1));
    assert!(downloads.iter().all(|l| l.contains("Acquire::Retries=3")));
}

fn run_fetch(r: &TempRoot, run: Arc<MockRunner>, m: &Manifest, s: &Settings, cancel_after: Option<usize>) -> (Result<Report>, Arc<Seen>) {
    self::run(r, run, m, s, cancel_after)
}

#[test]
fn a_file_with_a_bad_hash_is_deleted_and_left_to_apt() {
    let (r, run, mut m, _) = setup("f-bad", &[("good1", 30_000), ("evil1", 30_000)], None);
    m.items[1].sha256 = "0".repeat(64);
    let (rep, seen) = run_fetch(&r, run, &m, &fast(), None);
    let rep = rep.unwrap();
    assert!(!rep.complete);
    assert_eq!(rep.rejected, ["evil1_1.0_amd64.deb"]);
    assert!(rep.left_to_apt.contains(&"evil1_1.0_amd64.deb".to_string()));
    assert!(!r.path(&format!("{ARCHIVES}/evil1_1.0_amd64.deb")).exists());
    assert!(r.path(&format!("{ARCHIVES}/good1_1.0_amd64.deb")).exists());
    let out = seen.output.lock().unwrap().join("\n");
    assert!(out.contains("rejected evil1_1.0_amd64.deb: checksum does not match the signed index"), "{out}");
    assert!(out.contains("apt fetches the other 1"), "{out}");
}

#[test]
fn size_sha512_and_package_fields_must_all_match() {
    let (r, run, mut m, _) = setup("f-size", &[("a1", 10_000), ("b1", 10_000), ("c1", 10_000)], Some("c1"));
    m.items[0].size += 1;
    m.items[1].sha512 = Some("f".repeat(128));
    let (rep, _) = run_fetch(&r, run, &m, &fast(), None);
    let rep = rep.unwrap();
    assert_eq!(rep.verified.len(), 0, "{rep:?}");
    assert_eq!(rep.left_to_apt.len(), 3);
    assert!(safety::list(&r.path(ARCHIVES)).iter().all(|p| p.file_name().unwrap() == "lock"));
}

#[test]
fn links_and_hard_links_are_refused() {
    let r = temp_root("f-links");
    let body = vec![7u8; 100];
    let dir = r.path("/w");
    fs::create_dir_all(&dir).unwrap();
    let srv = Server { port: 1 };
    let it = item(&srv, "a.test", "l1", "1.0", &body, "l1_1.0_amd64.deb");
    r.write("/elsewhere", "");
    fs::write(r.path("/target.deb"), &body).unwrap();
    std::os::unix::fs::symlink(r.path("/target.deb"), dir.join(&it.file)).unwrap();
    let runner: Arc<dyn Runner> = runner(1, None);
    assert!(verify(&runner, &dir.join(&it.file), &it).unwrap_err().contains("plain file"));
    fs::remove_file(dir.join(&it.file)).unwrap();
    fs::hard_link(r.path("/target.deb"), dir.join(&it.file)).unwrap();
    assert!(verify(&runner, &dir.join(&it.file), &it).unwrap_err().contains("plain file"));
    fs::remove_file(r.path("/target.deb")).unwrap();
    assert!(verify(&runner, &dir.join(&it.file), &it).is_ok(), "a lone file passes");
}

#[test]
fn a_busy_archives_lock_stops_before_anything_moves() {
    let (r, run, m, _) = setup("f-lock", &[("a1", 5_000)], None);
    let held = archives_lock(&r.config()).unwrap();
    let (rep, _) = run_fetch(&r, run, &m, &fast(), None);
    assert_eq!(rep.unwrap_err().kind, Kind::Busy);
    assert!(!r.path(&format!("{ARCHIVES}/a1_1.0_amd64.deb")).exists());
    assert!(safety::list(&r.path(STAGE)).is_empty());
    drop(held);
}

#[test]
fn cancel_stops_the_workers_and_cleans_the_stage() {
    let (r, run, m, _) = setup("f-cancel", &[("a1", 400_000), ("b1", 400_000)], None);
    let t0 = Instant::now();
    let (rep, _) = run_fetch(&r, run, &m, &fast(), Some(1));
    let rep = rep.unwrap();
    assert!(rep.cancelled && !rep.complete);
    assert!(rep.verified.is_empty());
    assert!(safety::list(&r.path(STAGE)).is_empty());
    assert!(!r.path(&format!("{ARCHIVES}/a1_1.0_amd64.deb")).exists());
    assert!(t0.elapsed() < Duration::from_secs(30));
}

#[test]
fn a_stalled_or_failing_worker_leaves_its_files_to_apt() {
    let r = temp_root("f-stall");
    let srv = Server { port: 1 };
    let m = Manifest { items: vec![item(&srv, "a.test", "s1", "1.0", &[1u8; 10], "s1_1.0_amd64.deb")], ..Manifest::default() };
    // The worker writes nothing for longer than the (shortened) stall time.
    let run = MockRunner::new(|t, _| match t {
        Tool::AptGet => {
            std::thread::sleep(Duration::from_millis(150));
            Ok(crate::runner::Output { ok: false, code: Some(100), ..Default::default() })
        }
        _ => ok(""),
    });
    let s = Settings { stall: Duration::from_millis(40), tick: Duration::from_millis(10), ..Settings::default() };
    let (rep, _) = run_fetch(&r, run, &m, &s, None);
    let rep = rep.unwrap();
    assert!(!rep.complete);
    assert_eq!(rep.left_to_apt, ["s1_1.0_amd64.deb"]);
}

#[test]
fn nothing_to_fetch_is_complete_only_without_apt_leftovers() {
    let r = temp_root("f-empty");
    let run: Arc<dyn Runner> = MockRunner::new(|_, _| ok(""));
    let hooks = Hooks { transfer: &|_| {}, output: &|_| {}, cancelled: &|| false };
    let m = Manifest::default();
    assert!(prefetch(&r.config(), &run, "t", &m, &Settings::default(), &hooks).unwrap().complete);
    let m = Manifest { left_to_apt: vec!["'file:/x' x_1_all.deb 1 SHA256:..".into()], ..Manifest::default() };
    assert!(!prefetch(&r.config(), &run, "t", &m, &Settings::default(), &hooks).unwrap().complete);
}

/// The download worker's folder belongs to `_apt`. Anything `_apt` does there after the copy (replace
/// the file, swap in a link to a root file) changes nothing: the archive that lands in the cache is the
/// checked copy, and root never changes a file by name.
#[test]
fn a_swap_in_the_apt_folder_after_the_check_changes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let (r, _, m, files) = setup("f-swap", &[("good1", 20_000)], None);
    let victim = r.path("/etc/shadow");
    r.write("/etc/shadow", "root:secret");
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();
    let srv_port = {
        // The same server the manifest points at.
        let uri = &m.items[0].uri;
        uri.split(':').nth(2).unwrap().split('/').next().unwrap().parse::<u16>().unwrap()
    };
    let v = victim.clone();
    let stage = r.path(STAGE);
    let swapping = MockRunner::new(move |t, a| match (t, a.first().copied()) {
        (Tool::AptGet, Some("download")) => {
            let dir = current_dir().unwrap();
            for w in a.iter().filter(|w| w.contains('=') && !w.contains("::")) {
                let (na, ver) = w.split_once('=').unwrap();
                let file = format!("{}_{ver}_amd64.deb", na.split(':').next().unwrap());
                assert!(http_get(srv_port, &file, &dir));
            }
            ok("")
        }
        (Tool::DpkgDeb, _) => {
            // `_apt` strikes while root checks: the worker's file becomes a link to a root file and
            // another one gets the evil bytes.
            for w in safety::list(&stage).iter().flat_map(|d| safety::list(d)) {
                if w.file_name().unwrap().to_string_lossy().starts_with('w') {
                    for f in safety::list(&w) {
                        let _ = fs::remove_file(&f);
                        std::os::unix::fs::symlink(&v, &f).unwrap();
                    }
                }
            }
            let f = Path::new(a[1]);
            assert!(f.to_string_lossy().contains("/verified/"), "dpkg-deb reads root's private copy: {}", f.display());
            let (n, ver) = pk::cache_name(f.file_name().unwrap().to_str().unwrap()).unwrap();
            ok(&format!("Package: {n}\nVersion: {ver}\nArchitecture: amd64\n"))
        }
        _ => ok(""),
    });
    let (rep, _) = run_fetch(&r, swapping, &m, &fast(), None);
    let rep = rep.unwrap();
    assert!(rep.complete, "{rep:?}");
    let (f, body) = files.iter().next().unwrap();
    let published = r.path(&format!("{ARCHIVES}/{f}"));
    assert_eq!(&fs::read(&published).unwrap(), body, "the checked bytes, not the swapped ones");
    assert!(fs::symlink_metadata(&published).unwrap().is_file());
    assert_eq!(fs::metadata(&published).unwrap().permissions().mode() & 0o777, 0o644);
    assert_eq!(fs::metadata(&victim).unwrap().permissions().mode() & 0o777, 0o600, "root never chmods by name");
    assert_eq!(r.read("/etc/shadow"), "root:secret");
}

/// A worker that leaves a link (to a root file) instead of a download: refused before anything is
/// read through it, and the target keeps its mode.
#[test]
fn a_link_left_by_the_worker_is_never_followed() {
    use std::os::unix::fs::PermissionsExt;
    let (r, _, m, _) = setup("f-link-w", &[("l1", 1_000)], None);
    r.write("/etc/shadow", "root:secret");
    fs::set_permissions(r.path("/etc/shadow"), fs::Permissions::from_mode(0o600)).unwrap();
    let target = r.path("/etc/shadow");
    let linker = MockRunner::new(move |t, a| match (t, a.first().copied()) {
        (Tool::AptGet, Some("download")) => {
            let dir = current_dir().unwrap();
            std::os::unix::fs::symlink(&target, dir.join("l1_1.0_amd64.deb")).unwrap();
            ok("")
        }
        _ => ok("Package: l1\nVersion: 1.0\nArchitecture: amd64\n"),
    });
    let (rep, seen) = run_fetch(&r, linker, &m, &fast(), None);
    let rep = rep.unwrap();
    assert!(!rep.complete && rep.verified.is_empty());
    assert!(seen.output.lock().unwrap().join("\n").contains("not a plain file"));
    assert_eq!(fs::metadata(r.path("/etc/shadow")).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!r.path(&format!("{ARCHIVES}/l1_1.0_amd64.deb")).exists());
}

/// Archives that were in the cache before: checked against the index; a wrong one is deleted and
/// keeps `--no-download` off.
#[test]
fn cached_archives_are_checked_before_no_download() {
    let (r, run, mut m, _) = setup("f-cached", &[("n1", 5_000)], None);
    let good = b"good cached archive".to_vec();
    let evil = b"evil cached archive".to_vec();
    r.write("/var/cache/apt/archives/c1_1_amd64.deb", std::str::from_utf8(&good).unwrap());
    r.write("/var/cache/apt/archives/e1_1_amd64.deb", std::str::from_utf8(&evil).unwrap());
    let cached = |name: &str, body: &[u8]| Item {
        uri: String::new(),
        host: String::new(),
        file: format!("{name}_1_amd64.deb"),
        size: body.len() as u64,
        sha256: hash::sha256_hex(body),
        sha512: None,
        name: name.into(),
        version: "1".into(),
        arch: "amd64".into(),
    };
    m.cached = vec![cached("c1", &good)];
    let (rep, _) = run_fetch(&r, run.clone(), &m, &fast(), None);
    let rep = rep.unwrap();
    assert!(rep.complete, "{rep:?}");
    assert_eq!(rep.cached_ok, ["c1_1_amd64.deb"]);
    assert_eq!(rep.sha512_missing, ["c1_1_amd64.deb"], "reported explicitly");
    // Same size, other bytes: deleted, and the real run downloads it again.
    let mut wrong = cached("e1", &evil);
    wrong.sha256 = hash::sha256_hex(b"what the index says!");
    m.cached = vec![wrong];
    fs::remove_file(r.path("/var/cache/apt/archives/n1_1.0_amd64.deb")).unwrap();
    let (rep, _) = run_fetch(&r, run, &m, &fast(), None);
    let rep = rep.unwrap();
    assert!(!rep.complete);
    assert_eq!(rep.rejected, ["e1_1_amd64.deb"]);
    assert!(!r.path("/var/cache/apt/archives/e1_1_amd64.deb").exists());
}
