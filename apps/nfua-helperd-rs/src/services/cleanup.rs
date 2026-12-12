//! `io.github.nfuaos.Cleanup1`: "Clean up system files".
//!
//! A request names a category and choices from the list that category offers, never a path and never
//! a package. Files are only removed below the fixed folders of `Folder`; everything else is left to
//! the package manager and the journal, which are told exactly what was checked here.

use super::{args, brief, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::dirfd::{self, Dir};
use crate::error::{HelperError, Result};
use crate::runner::{Output, Runner, Tool};
use crate::Config;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use zbus::message::Body;

const CLEAN: &str = "io.github.nfuaos.cleanup.clean";
const CLEAN_KERNELS: &str = "io.github.nfuaos.cleanup.kernels";
const CLEAN_JOURNAL: &str = "io.github.nfuaos.cleanup.journal";
const SERVICE_VERSION: &str = "1.0";

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("Authorize", &[], &[("ok", "b")]),
    method("Clean", &[("category", "s"), ("options", "s")], &[("result", "s")]),
];

pub static INFO: Info = Info {
    key: "cleanup",
    iface: "io.github.nfuaos.Cleanup1",
    path: "/io/github/nfuaos/Cleanup1",
    state_dir: "nfua-cleanup",
    methods: METHODS,
    signals: &[],
    properties: &[],
};

/// The categories, in the order the window lists them, and the options each one takes.
const CATEGORIES: &[(&str, &[&str])] = &[
    ("apt", &[]),
    ("journal", &["vacuum_size", "vacuum_time"]),
    ("crash-system", &[]),
    ("coredumps", &[]),
    ("snaps", &["revisions"]),
    ("flatpak", &[]),
    ("kernels", &["versions"]),
];

const JOURNAL_SIZES: &[&str] = &["50M", "100M", "200M", "500M", "1G", "2G"];
const JOURNAL_AGES: &[&str] = &["2weeks", "1month", "3months", "6months"];
const MAX_OPTIONS: usize = 32768;

/// The only folders this service ever removes files from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Folder {
    Crash,
    Coredumps,
}

impl Folder {
    fn path(self) -> &'static str {
        match self {
            Folder::Crash => "/var/crash",
            Folder::Coredumps => "/var/lib/systemd/coredump",
        }
    }
}

/// Where the package manager keeps downloads: only measured here.
const APT_ARCHIVES: &str = "/var/cache/apt/archives";

#[derive(Debug, Default)]
struct Cleaned {
    freed: u64,
    files: u64,
    problems: Vec<String>,
    skipped: Vec<String>,
    detail: String,
}

impl Cleaned {
    fn json(mut self) -> Value {
        self.problems.truncate(50);
        self.skipped.truncate(50);
        json!({
            "freed": self.freed, "files": self.files, "problems": self.problems,
            "skipped": self.skipped, "detail": self.detail,
        })
    }
}

/// A validated choice.
#[derive(Debug)]
enum Job {
    Apt,
    /// The one argument for `journalctl`.
    Journal(String),
    Files(Folder),
    /// `name=revision`; `None` = every disabled revision.
    Snaps(Option<Vec<String>>),
    Flatpak,
    Kernels(Vec<String>),
}

fn invalid<T>(m: impl Into<String>) -> Result<T> {
    Err(HelperError::invalid(m))
}

fn is_missing_binary_err(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("no such file or directory")
        || low.contains("os error 2")
        || low.contains("not found")
        || low.contains("not there")
}

fn names(opts: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>> {
    let Some(v) = opts.get(key) else { return Ok(None) };
    let list: Option<Vec<String>> = v.as_array().filter(|a| a.len() <= 100).and_then(|a| {
        a.iter().map(|x| x.as_str().filter(|s| s.len() < 100).map(str::to_string)).collect()
    });
    match list {
        Some(l) => Ok(Some(l)),
        None => invalid(format!("{key} must be a short list of names")),
    }
}

/// Only known categories, only that category's options, only offered values.
fn check_request(category: &str, options: &str) -> Result<Job> {
    let Some((id, allowed)) = CATEGORIES.iter().find(|c| c.0 == category) else {
        return invalid(format!("unknown category {:?}", brief(category)));
    };
    if options.len() > MAX_OPTIONS {
        return invalid("options are too large");
    }
    let opts: Map<String, Value> = match if options.is_empty() { "{}" } else { options }.parse() {
        Ok(Value::Object(m)) => m,
        Ok(_) => return invalid("options must be an object"),
        Err(_) => return invalid("options are not JSON"),
    };
    if let Some(k) = opts.keys().find(|k| !allowed.contains(&k.as_str())) {
        return invalid(format!("{id} takes no option {:?}", brief(k)));
    }
    Ok(match *id {
        "apt" => Job::Apt,
        "journal" => {
            if opts.len() > 1 {
                return invalid("choose one of vacuum_size / vacuum_time");
            }
            let pick = |key: &str, offered: &[&str], arg: &str| match opts.get(key).map(Value::as_str) {
                None => Ok(None),
                Some(Some(v)) if offered.contains(&v) => Ok(Some(format!("{arg}={v}"))),
                Some(_) => invalid(format!("this {key} is not offered")),
            };
            let size = pick("vacuum_size", JOURNAL_SIZES, "--vacuum-size")?;
            let age = pick("vacuum_time", JOURNAL_AGES, "--vacuum-time")?;
            Job::Journal(size.or(age).unwrap_or_else(|| "--vacuum-size=500M".into()))
        }
        "crash-system" => Job::Files(Folder::Crash),
        "coredumps" => Job::Files(Folder::Coredumps),
        "snaps" => Job::Snaps(names(&opts, "revisions")?),
        "flatpak" => Job::Flatpak,
        "kernels" => Job::Kernels(names(&opts, "versions")?.unwrap_or_default()),
        _ => return Err(not_supported("this category")),
    })
}

/// The first `1.8G` / `120.5M` / `512K` in a text, in bytes.
fn parse_size(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
            i += 1;
        }
        let number = text[start..i].trim_end_matches('.').parse::<f64>().ok();
        let unit = text[i..].trim_start().bytes().next();
        let power = unit.and_then(|u| b"BKMGT".iter().position(|x| *x == u));
        if let (Some(n), Some(p)) = (number, power) {
            return Some((n * 1024f64.powi(p as i32)) as u64);
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Kernel packages
// ---------------------------------------------------------------------------------------------

/// `6.8.0-45`: two or three numbers, a hyphen, a number. Gives the length of the longest one that
/// starts `s`.
fn version_len(s: &str) -> Option<usize> {
    let digits = |t: &str| t.bytes().take_while(u8::is_ascii_digit).count();
    let mut at = 0;
    for part in 0..3 {
        let n = digits(&s[at..]);
        if n == 0 {
            return None;
        }
        at += n;
        match s.as_bytes().get(at) {
            Some(b'.') if part < 2 => at += 1,
            Some(b'-') if part > 0 => {
                let n = digits(&s[at + 1..]);
                return (n > 0).then_some(at + 1 + n);
            }
            _ => return None,
        }
    }
    None
}

fn is_version(s: &str) -> bool {
    version_len(s) == Some(s.len())
}

/// First word after `Purg`, `Remv` or `Inst` in the package manager's simulation.
fn simulated<'a>(text: &'a str, verbs: &'a [&str]) -> BTreeSet<&'a str> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            w.next().filter(|v| verbs.contains(v) && l.starts_with(v)).and(w.next())
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------

pub struct Cleanup {
    cfg: Config,
    runner: Arc<dyn Runner>,
}

/// True when a link at `rel` (below the folder) points to something inside the same folder.
fn link_stays(folder: &Path, rel: &Path, target: &Path) -> bool {
    let mut full = folder.join(rel.parent().unwrap_or(Path::new("")));
    for c in target.components() {
        match c {
            Component::RootDir => full = PathBuf::from("/"),
            Component::ParentDir => {
                full.pop();
            }
            Component::Normal(n) => full.push(n),
            _ => {}
        }
    }
    full != folder && full.starts_with(folder)
}

impl Cleanup {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner }
    }

    fn tool(&self, tool: Tool, args: &[&str]) -> Result<Output> {
        self.runner.run(tool, args).map_err(HelperError::failed)
    }

    /// Remove the files below one allowed folder. Folders stay. Links leading out, sockets and
    /// devices are left alone, links on the way to the folder refuse the whole category.
    fn clean_folder(&self, folder: Folder) -> Result<Cleaned> {
        let mut out = Cleaned::default();
        let top = match Dir::open_below(&self.cfg.root, folder.path()) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                out.detail = "nothing to clean".into();
                return Ok(out);
            }
            Err(e) => return Err(HelperError::failed(format!("{} is not a plain folder: {e}", folder.path()))),
        };
        if top.exists(OsStr::new(".git")).unwrap_or(true) {
            return Err(HelperError::failed(format!("{} holds a source repository", folder.path())));
        }
        let at = self.cfg.path(folder.path());
        let dev = top.stat().map_err(|e| HelperError::failed(e.to_string()))?.st_dev;
        let mnt = top.mount_id().map_err(|e| HelperError::failed(e.to_string()))?;
        let walked = top.walk(&mut |dir, name, rel, st| {
            match dirfd::kind(st) {
                libc::S_IFREG => {}
                libc::S_IFLNK if dir.readlink(name).is_ok_and(|t| link_stays(&at, rel, &t)) => {}
                _ => return Ok(()),
            }
            if !dir.same_mount_at(name, dev, mnt, st) {
                return Ok(());
            }
            match dir.unlink(name) {
                Ok(()) => {
                    out.freed += dirfd::allocated(st);
                    out.files += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => out.problems.push(format!("{}: {e}", rel.display())),
            }
            Ok(())
        });
        if let Err(e) = walked {
            out.problems.push(e.to_string());
        }
        Ok(out)
    }

    /// Bytes of downloaded package files.
    fn apt_size(&self) -> u64 {
        let mut n = 0;
        if let Ok(d) = Dir::open_below(&self.cfg.root, APT_ARCHIVES) {
            let _ = d.walk(&mut |_, name, _, st| {
                if dirfd::kind(st) == libc::S_IFREG && Path::new(name).extension().is_some_and(|e| e == "deb") {
                    n += dirfd::allocated(st);
                }
                Ok(())
            });
        }
        n
    }

    fn clean_apt(&self) -> Result<Cleaned> {
        let before = self.apt_size();
        let out = self.tool(Tool::AptGet, &["clean"])?;
        let mut res = Cleaned { freed: before.saturating_sub(self.apt_size()), ..Cleaned::default() };
        if out.ok {
            res.detail = "apt-get clean".into();
        } else {
            res.problems.push(format!("apt-get clean: {}", out.why()));
        }
        Ok(res)
    }

    fn clean_journal(&self, arg: &str) -> Result<Cleaned> {
        let usage = || {
            self.tool(Tool::Journalctl, &["--disk-usage"]).ok().filter(|o| o.ok).and_then(|o| parse_size(&o.stdout))
        };
        let before = usage().unwrap_or(0);
        let out = self.tool(Tool::Journalctl, &[arg])?;
        let mut res = Cleaned {
            freed: before.saturating_sub(usage().unwrap_or(before)),
            detail: format!("journalctl {arg}"),
            ..Cleaned::default()
        };
        if !out.ok {
            res.problems.push(format!("journalctl: {}", out.why()));
        }
        Ok(res)
    }

    /// Only revisions the snap service itself lists as disabled.
    fn clean_snaps(&self, want: Option<&[String]>) -> Result<Cleaned> {
        let mut res = Cleaned::default();
        let list = match self.runner.run(Tool::Snap, &["list", "--all"]) {
            Ok(out) => out,
            Err(e) if is_missing_binary_err(&e) => {
                res.detail = "snap is not installed".into();
                res.skipped = want.unwrap_or_default().to_vec();
                return Ok(res);
            }
            Err(e) => return Err(HelperError::failed(e)),
        };
        if !list.ok {
            res.problems.push(format!("snap list: {}", list.why()));
            res.skipped = want.unwrap_or_default().to_vec();
            return Ok(res);
        }
        let mut known = BTreeSet::new();
        for l in list.stdout.lines().skip(1) {
            let f: Vec<&str> = l.split_whitespace().collect();
            let [name, _, rev, .., notes] = f.as_slice() else { continue };
            let good = f.len() >= 6
                && notes.split(',').any(|n| n == "disabled")
                && name.len() <= 64
                && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !rev.is_empty()
                && rev.bytes().all(|b| b.is_ascii_digit());
            if !good {
                continue;
            }
            let key = format!("{name}={rev}");
            if want.is_none_or(|w| w.contains(&key)) {
                let file = self.cfg.path(&format!("/var/lib/snapd/snaps/{name}_{rev}.snap"));
                let size = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
                let out = self.tool(Tool::Snap, &["remove", name, &format!("--revision={rev}")])?;
                if out.ok {
                    res.freed += size;
                    res.files += 1;
                } else {
                    res.problems.push(format!("snap remove {key}: {}", out.why()));
                }
            }
            known.insert(key);
        }
        res.skipped = want.unwrap_or_default().iter().filter(|k| !known.contains(*k)).cloned().collect();
        Ok(res)
    }

    /// Flatpak itself decides what is unused; the sizes before and after are the only thing read.
    fn clean_flatpak(&self) -> Result<Cleaned> {
        let list = || {
            let out = self.runner.run(Tool::Flatpak, &["list", "--system", "--runtime", "--columns=ref,size"]).ok()?;
            Some(out.stdout.lines().filter_map(|l| parse_size(l.split_once('\t')?.1)).sum::<u64>())
        };
        let Some(before) = list() else {
            return Ok(Cleaned { detail: "Flatpak is not installed".into(), ..Cleaned::default() });
        };
        let out = self.tool(Tool::Flatpak, &["uninstall", "--unused", "--system", "--noninteractive", "-y"])?;
        let mut res = Cleaned {
            freed: before.saturating_sub(list().unwrap_or(before)),
            detail: "flatpak uninstall --unused".into(),
            ..Cleaned::default()
        };
        if !out.ok {
            res.problems.push(format!("flatpak: {}", out.why()));
        }
        Ok(res)
    }

    /// Old kernels, chosen by version (`7.0.0-42` or `7.0.0-42-generic`). The choice is made by the shared
    /// kernel planner (the same one App Installer uses), under App Installer's job lock, so the two never
    /// run the package manager at once and never disagree about what may go.
    fn clean_kernels(&self, want: &[String]) -> Result<Cleaned> {
        use crate::kernels::{self, Kernels, Policy};
        let mut res = Cleaned::default();
        let state = self.cfg.state_dir("nfua-install");
        crate::store::ensure_dir(&state, 0o755).map_err(|e| HelperError::failed(e.to_string()))?;
        let lock = crate::store::lock(&state.join("job.lock"), std::time::Duration::ZERO).map_err(|e| HelperError::failed(e.to_string()))?;
        let Some(_lock) = lock else {
            res.problems.push("another package job is running".into());
            res.detail = "nothing removed".into();
            return Ok(res);
        };
        let settings: Value = std::fs::read(self.cfg.path("/etc/nfua-install/auto.json"))
            .ok()
            .and_then(|t| serde_json::from_slice(&t).ok())
            .unwrap_or(Value::Null);
        let kp = Kernels::new(&self.cfg, self.runner.clone()).plan(Policy::from_settings(&settings));
        if kp.refused {
            let why = kp.value["refuse"]["text"].as_str().unwrap_or("old kernels cannot be removed now");
            return Err(HelperError::failed(why.to_string()));
        }
        let rows: Vec<Value> = kp.value["kernels"].as_array().cloned().unwrap_or_default();
        let mut chosen: BTreeSet<String> = BTreeSet::new();
        let mut numbers: BTreeSet<String> = BTreeSet::new();
        for v in want {
            let hit = rows.iter().find(|r| {
                let abi = r["abi"].as_str().unwrap_or("");
                is_version(v) && (abi == v.as_str() || abi.strip_prefix(v.as_str()).is_some_and(|rest| rest.starts_with('-')))
                    || abi == v.as_str()
            });
            let why = match hit {
                None => "not installed".to_string(),
                Some(r) if r["keep"] == true => {
                    let reasons: Vec<&str> = r["why"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    if reasons.contains(&"running") {
                        "This is the kernel running now.".into()
                    } else {
                        format!("Kept as a way back ({})", reasons.join(", "))
                    }
                }
                Some(r) => {
                    let abi = r["abi"].as_str().unwrap_or("").to_string();
                    numbers.insert(abi.rsplit_once('-').filter(|_| !abi.contains("-nfua")).map_or(abi.clone(), |(n, _)| n.to_string()));
                    chosen.insert(abi);
                    continue;
                }
            };
            res.skipped.push(format!("{}: {why}", brief(v)));
        }
        let packages: BTreeSet<&str> = kp
            .packages
            .iter()
            .filter(|p| chosen.iter().any(|a| kernels::of_abi(p, a)) || numbers.iter().any(|n| kernels::of_number(p, n)))
            .map(String::as_str)
            .collect();
        let size: u64 = rows
            .iter()
            .filter(|r| chosen.contains(r["abi"].as_str().unwrap_or("")))
            .filter_map(|r| r["bytes"].as_u64())
            .sum();
        if packages.is_empty() {
            res.detail = "no kernel chosen".into();
            return Ok(res);
        }
        // What the package manager would really do: remove exactly these, install nothing.
        let list: Vec<&str> = packages.iter().copied().collect();
        let dry: Vec<&str> = ["-s", "--no-install-recommends", "purge"].into_iter().chain(list.clone()).collect();
        let sim = self.tool(Tool::AptGet, &dry)?;
        let extra: Vec<&str> = simulated(&sim.stdout, &["Purg", "Remv"]).difference(&packages).copied().collect();
        let new: Vec<&str> = simulated(&sim.stdout, &["Inst"]).into_iter().collect();
        if !extra.is_empty() {
            res.problems.push(format!("apt would also remove: {}", extra.join(", ")));
        }
        if !new.is_empty() {
            res.problems.push(format!("apt would install or upgrade: {}", new.join(", ")));
        }
        if !sim.ok && res.problems.is_empty() {
            res.problems.push(format!("apt-get -s purge: {}", sim.why()));
        }
        if !res.problems.is_empty() {
            res.detail = "nothing removed".into();
            return Ok(res);
        }
        let real: Vec<&str> =
            ["purge", "-y", "-q", "--no-install-recommends"].into_iter().chain(list.clone()).collect();
        let out = self.tool(Tool::AptGet, &real)?;
        if out.ok {
            res.freed = size;
            res.files = list.len() as u64;
            res.detail = format!("removed: {}", list.join(" "));
        } else {
            res.problems.push(format!("apt-get purge: {}", out.why()));
        }
        Ok(res)
    }

    fn clean(&self, job: &Job) -> Result<Cleaned> {
        match job {
            Job::Apt => self.clean_apt(),
            Job::Journal(arg) => self.clean_journal(arg),
            Job::Files(folder) => self.clean_folder(*folder),
            Job::Snaps(want) => self.clean_snaps(want.as_deref()),
            Job::Flatpak => self.clean_flatpak(),
            Job::Kernels(want) => self.clean_kernels(want),
        }
    }
}

impl Service for Cleanup {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        match method {
            "GetInfo" => Ok(Prepared::new(Access::Probe(None), json!({}), |_| {
                let ids: Vec<&str> = CATEGORIES.iter().map(|c| c.0).collect();
                Ok(Reply::Text(json!({"version": SERVICE_VERSION, "categories": ids}).to_string()))
            })),
            // The pipeline answers with polkit's decision; there is nothing to run.
            "Authorize" => Ok(Prepared::new(Access::Ask(CLEAN), json!({}), |_| Ok(Reply::Bool(false)))),
            "Clean" => {
                let (category, options): (String, String) = args(body)?;
                let job = check_request(&category, &options)?;
                let action = match job {
                    Job::Kernels(_) => CLEAN_KERNELS,
                    Job::Journal(_) => CLEAN_JOURNAL,
                    _ => CLEAN,
                };
                let shown: String = options.chars().take(400).collect();
                Ok(Prepared::new(Access::Change(action), json!({"category": category, "options": shown}), move |_| {
                    self.clean(&job).map(|c| Reply::Text(c.json().to_string()))
                }))
            }
            _ => Err(not_supported(method)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polkit::Verdict;
    use crate::testing::{fail, ok, temp_root, Bench, ClosedGate, MockRunner, OpenGate, TempRoot};

    fn bench(r: &TempRoot, run: Arc<MockRunner>) -> Bench {
        Bench::new(&r.config(), Arc::new(Cleanup::new(r.config(), run)))
    }

    fn quiet() -> Arc<MockRunner> {
        MockRunner::new(|_, _| ok(""))
    }

    /// Crash reports and memory dumps, and things next to them that must stay.
    fn files(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write("/var/crash/a.crash", "xx");
        r.write("/var/crash/sub/b.crash", "xx");
        r.write("/var/lib/systemd/coredump/core.x", "xx");
        r.write("/var/lib/systemd/keep", "keep");
        r.write("/victim/file", "keep");
        r
    }

    #[test]
    fn only_the_allowed_folders_are_emptied() {
        let r = files("cl-files");
        let run = quiet();
        let b = bench(&r, run.clone());
        let v = b.json("Clean", &("crash-system", "{}"));
        assert_eq!((&v["files"], &v["problems"]), (&json!(2), &json!([])));
        // Folders stay, other categories are untouched.
        assert!(r.path("/var/crash/sub").is_dir());
        assert!(r.path("/var/lib/systemd/coredump/core.x").exists());
        assert_eq!(b.json("Clean", &("coredumps", ""))["files"], 1);
        assert_eq!((r.read("/var/lib/systemd/keep"), r.read("/victim/file")), ("keep".into(), "keep".into()));
        assert!(run.lines().is_empty());
        assert_eq!(b.json("Clean", &("crash-system", "{}"))["files"], 0);
    }

    #[test]
    fn links_never_lead_out_of_the_folder() {
        let r = files("cl-links");
        let b = bench(&r, quiet());
        let out = r.path("/victim");
        r.link("/var/crash/dir", out.to_str().unwrap());
        r.link("/var/crash/abs", out.join("file").to_str().unwrap());
        r.link("/var/crash/up", "../../victim/file");
        r.link("/var/crash/sub/in", "../a.crash");
        let v = b.json("Clean", &("crash-system", "{}"));
        assert_eq!(v["files"], 3);
        assert_eq!(r.read("/victim/file"), "keep");
        assert!(r.path("/var/crash/abs").symlink_metadata().is_ok());
        assert!(r.path("/var/crash/sub/in").symlink_metadata().is_err());
        // The folder itself, or one above it, swapped for a link: refused as a whole.
        std::fs::remove_dir_all(r.path("/var/crash")).unwrap();
        r.link("/var/crash", out.to_str().unwrap());
        assert_eq!(b.error("Clean", &("crash-system", "{}")), "Failed");
        std::fs::rename(r.path("/var/lib/systemd"), r.path("/victim/systemd")).unwrap();
        r.link("/var/lib/systemd", r.path("/victim/systemd").to_str().unwrap());
        assert_eq!(b.error("Clean", &("coredumps", "{}")), "Failed");
        assert!(r.path("/victim/systemd/coredump/core.x").exists());
        assert_eq!(r.read("/victim/file"), "keep");
    }

    #[test]
    fn requests_are_choices_never_paths() {
        let r = files("cl-bad");
        let run = quiet();
        let b = bench(&r, run.clone());
        for (c, o) in [
            ("/etc", "{}"), ("../crash", "{}"), ("", "{}"), ("crash-system", "{\"path\": \"/etc\"}"),
            ("crash-system", "[]"), ("crash-system", "x"), ("apt", "{\"versions\": []}"),
            ("journal", "{\"vacuum_size\": \"0\"}"), ("journal", "{\"vacuum_size\": 5}"),
            ("journal", "{\"vacuum_size\": \"1G\", \"vacuum_time\": \"1month\"}"),
            ("journal", "{\"vacuum_time\": \"1s --rotate\"}"), ("kernels", "{\"versions\": \"6.8.0-1\"}"),
            ("kernels", "{\"versions\": [1]}"), ("snaps", &format!("{{\"revisions\": {:?}}}", vec!["a"; 101])),
        ] {
            assert_eq!(b.error("Clean", &(c, o)), "Invalid", "{c} {o}");
        }
        assert_eq!(b.error("Clean", &("apt", " ".repeat(MAX_OPTIONS + 1))), "Invalid");
        assert!(b.auth.asked.lock().unwrap().is_empty() && run.lines().is_empty());
    }

    #[test]
    fn info_and_authorize() {
        let r = temp_root("cl-info");
        let b = bench(&r, quiet());
        assert_eq!(b.json("GetInfo", &())["categories"].as_array().unwrap().len(), 7);
        assert!(b.auth.asked.lock().unwrap().is_empty());
        let ask = |v, gate: Arc<dyn crate::polkit::Gate>| {
            let svc = Arc::new(Cleanup::new(r.config(), quiet()));
            Bench::with(&r.config(), svc, v, gate)
                .call("Authorize", &())
                .map(|d| d.reply)
                .map_err(|e| e.name().rsplit('.').next().unwrap().to_string())
        };
        assert_eq!(ask(Ok(Verdict::Authorized), Arc::new(OpenGate)), Ok(Reply::Bool(true)));
        assert_eq!(ask(Ok(Verdict::Denied), Arc::new(OpenGate)), Ok(Reply::Bool(false)));
        assert_eq!(ask(Err("gone".into()), Arc::new(OpenGate)), Ok(Reply::Bool(false)));
        assert_eq!(ask(Ok(Verdict::Dismissed), Arc::new(OpenGate)), Err("Dismissed".into()));
        assert_eq!(ask(Ok(Verdict::Authorized), Arc::new(ClosedGate)), Err("AutomationSession".into()));
    }

    #[test]
    fn package_downloads_and_journal() {
        let r = temp_root("cl-apt");
        r.write("/var/cache/apt/archives/a_1.deb", &"x".repeat(9000));
        let deb = r.path("/var/cache/apt/archives/a_1.deb");
        let run = MockRunner::new(move |t, a| match (t, a) {
            (Tool::AptGet, ["clean"]) => {
                std::fs::remove_file(&deb).unwrap();
                ok("")
            }
            (Tool::Journalctl, ["--disk-usage"]) => ok("Archived and active journals take up 1.5G in the file system."),
            _ => fail("no"),
        });
        let b = bench(&r, run.clone());
        assert!(b.json("Clean", &("apt", "{}"))["freed"].as_u64().unwrap() >= 9000);
        let v = b.json("Clean", &("journal", "{\"vacuum_time\": \"2weeks\"}"));
        assert_eq!(v["problems"], json!(["journalctl: no"]));
        b.json("Clean", &("journal", "{}"));
        assert!(run.lines().contains(&"Journalctl --vacuum-time=2weeks".to_string()));
        assert!(run.lines().contains(&"Journalctl --vacuum-size=500M".to_string()));
        let asked: Vec<String> = b.auth.asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        assert_eq!(asked, [CLEAN, CLEAN_JOURNAL, CLEAN_JOURNAL]);
        assert_eq!(parse_size("take up 1.5G in"), Some(3 << 29));
        assert_eq!((parse_size("12 x 7K"), parse_size("none")), (Some(7168), None));
    }

    #[test]
    fn only_disabled_snap_revisions_go() {
        let r = temp_root("cl-snap");
        let run = MockRunner::new(|_, a| {
            if a[0] == "list" {
                ok("Name Version Rev Tracking Publisher Notes\ncore 1 10 x y disabled\ncore 2 11 x y -\nbad;n 1 3 x y disabled\napp 1 5 x y classic,disabled\n")
            } else {
                ok("")
            }
        });
        let b = bench(&r, run.clone());
        let v = b.json("Clean", &("snaps", "{\"revisions\": [\"core=10\", \"core=11\", \"x=1\"]}"));
        assert_eq!((&v["files"], &v["skipped"]), (&json!(1), &json!(["core=11", "x=1"])));
        assert_eq!(run.lines(), ["Snap list --all", "Snap remove core --revision=10"]);
        assert_eq!(b.json("Clean", &("snaps", "{}"))["files"], 2);
        let b = bench(&r, MockRunner::new(|_, _| Err("not there".into())));
        assert_eq!(b.json("Clean", &("snaps", "{}"))["detail"], "snap is not installed");
        assert_eq!(b.json("Clean", &("flatpak", "{}"))["detail"], "Flatpak is not installed");
        // Command timeout / execution error must fail instead of claiming snap is not installed.
        let b_to = bench(&r, MockRunner::new(|_, _| Err("/usr/bin/snap did not finish in time".into())));
        assert_eq!(b_to.error("Clean", &("snaps", "{}")), "Failed");
        // Non-zero exit from `snap list --all` must be reported in problems.
        let b_err = bench(&r, MockRunner::new(|_, _| fail("cannot communicate with server")));
        let v = b_err.json("Clean", &("snaps", "{\"revisions\": [\"core=10\"]}"));
        assert_eq!(v["problems"], json!(["snap list: cannot communicate with server"]));
        assert_eq!(v["skipped"], json!(["core=10"]));
    }

    #[test]
    fn kernel_versions() {
        assert!(is_version("6.8.0-45") && !is_version("6.8.0-45x") && !is_version("6-1") && !is_version("1.2.3.4-5"));
    }

    /// nfua2 running, nfua1, generic 6.8.0-45 (signed), 6.8.0-41, 6.8.0-40 (+ modules), an rc leftover.
    const KERNELS: &str = "linux-image-7.3.8-nfua2\t7.3.8-nfua2-1\tamd64\tlinux-nfua\tii \t100\n\
linux-image-7.3.8-nfua1\t7.3.8-nfua1-1\tamd64\tlinux-nfua\tii \t100\n\
linux-image-6.8.0-45-generic\t6.8.0-45.45\tamd64\tlinux-signed\tii \t100\n\
linux-image-6.8.0-41-generic\t6.8.0-41.41\tamd64\tlinux-signed\tii \t100\n\
linux-image-6.8.0-40-generic\t6.8.0-40.40\tamd64\tlinux-signed\tii \t100\n\
linux-modules-6.8.0-40-generic\t6.8.0-40.40\tamd64\tlinux\tii \t100\n\
linux-image-6.8.0-39-generic\t6.8.0-39.39\tamd64\tlinux-signed\trc \t100\n\
linux-image-generic\t6.8.0-45.45\tamd64\tlinux-meta\tii \t1\n";

    fn kernel_run(sim: &'static str) -> Arc<MockRunner> {
        MockRunner::new(move |t, a| match (t, a[0]) {
            (Tool::DpkgQuery, _) => ok(KERNELS),
            (Tool::Dpkg, "--audit") => ok(""),
            (Tool::AptGet, "-s") => {
                if sim.is_empty() {
                    let at = a.iter().position(|w| *w == "purge").unwrap();
                    return ok(&a[at + 1..].iter().map(|n| format!("Purg {n} [1]")).collect::<Vec<_>>().join("\n"));
                }
                ok(sim)
            }
            _ => ok(""),
        })
    }

    fn kernel_root(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write("/proc/1/mountinfo", "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n");
        for abi in ["7.3.8-nfua2", "7.3.8-nfua1", "6.8.0-45-generic", "6.8.0-41-generic", "6.8.0-40-generic"] {
            r.write(&format!("/boot/vmlinuz-{abi}"), "k");
            r.write(&format!("/boot/initrd.img-{abi}"), "i");
            r.write(&format!("/usr/lib/modules/{abi}/modules.dep"), "");
        }
        r
    }

    #[test]
    fn the_shared_planner_decides_which_kernels_may_go() {
        let r = kernel_root("cl-kern");
        let ask = "{\"versions\": [\"7.3.8-nfua2\", \"6.8.0-45\", \"6.8.0-41\", \"6.8.0-39\", \"6.8.0-40\", \"--x\"]}";
        let run = kernel_run("");
        let b = bench(&r, run.clone());
        // Without knowing the running kernel nothing is removed.
        assert_eq!(b.error("Clean", &("kernels", ask)), "Failed");
        r.write("/proc/sys/kernel/osrelease", "7.3.8-nfua2\n");
        let v = b.json("Clean", &("kernels", ask));
        assert_eq!((&v["files"], &v["freed"]), (&json!(3), &json!(300 * 1024)), "{v}");
        let skipped = v["skipped"].as_array().unwrap();
        assert!(skipped.iter().any(|s| s.as_str().unwrap().starts_with("7.3.8-nfua2: This is the kernel running now.")));
        assert!(skipped.iter().any(|s| s.as_str().unwrap().contains("secure-boot-fallback")), "{skipped:?}");
        let last = run.lines().pop().unwrap();
        assert_eq!(
            last,
            "AptGet purge -y -q --no-install-recommends linux-image-6.8.0-40-generic linux-image-6.8.0-41-generic linux-modules-6.8.0-40-generic"
        );
        let asked: Vec<String> = b.auth.asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        assert!(asked.iter().all(|a| a == CLEAN_KERNELS), "{asked:?}");
        // App Installer's job holds the lock: nothing runs.
        let lock = crate::store::lock(&r.path("/var/lib/nfua-install/job.lock"), std::time::Duration::ZERO).unwrap().unwrap();
        let before = run.lines().len();
        let v = b.json("Clean", &("kernels", "{\"versions\": [\"6.8.0-40\"]}"));
        assert_eq!(v["detail"], "nothing removed");
        assert_eq!(run.lines().len(), before);
        drop(lock);
    }

    #[test]
    fn surprises_of_the_package_manager_stop_the_removal() {
        for sim in [
            "Purg linux-image-6.8.0-40-generic [1]\nRemv desktop [1]\n",
            "Purg linux-image-6.8.0-40-generic [1]\nInst linux-image-6.8.0-50-generic (1)\n",
        ] {
            let r = kernel_root("cl-sim");
            r.write("/proc/sys/kernel/osrelease", "7.3.8-nfua2\n");
            let run = kernel_run(sim);
            let b = bench(&r, run.clone());
            // The planner's own simulation already refuses: nothing is removed.
            assert_eq!(b.error("Clean", &("kernels", "{\"versions\": [\"6.8.0-40\"]}")), "Failed");
            assert!(!run.lines().iter().any(|l| l.starts_with("AptGet purge")));
        }
    }

    #[test]
    fn refused_callers_clean_nothing() {
        let r = files("cl-deny");
        for (answer, want) in [
            (Ok(Verdict::Denied), "NotAuthorized"),
            (Ok(Verdict::Dismissed), "Dismissed"),
            (Err("gone".to_string()), "NotAuthorized"),
        ] {
            let run = quiet();
            let b = Bench::with(&r.config(), Arc::new(Cleanup::new(r.config(), run.clone())), answer, Arc::new(OpenGate));
            for c in ["crash-system", "coredumps", "apt", "journal"] {
                assert_eq!(b.error("Clean", &(c, "{}")), want);
            }
            assert!(run.lines().is_empty());
        }
        assert!(r.path("/var/crash/a.crash").exists() && r.path("/var/lib/systemd/coredump/core.x").exists());
    }
}
