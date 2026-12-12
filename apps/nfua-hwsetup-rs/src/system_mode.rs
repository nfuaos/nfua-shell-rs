//! Root system installer mode (`--system`, `--plan`, `--system --destdir`).
//! 1:1 with `nfua_hwsetup/system.py` and `install.py::system_stage`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::automation::{self, realpath, EnvMap, MAX_DEPTH};
use crate::detect::{self, HybridReport, NicReport};
use crate::plan::{self, GrubState, PartPlan};
use crate::{distro_mode, regdom, sha256};

pub const APP: &str = "nfua-hwsetup";
pub const BACKUP_DIR: &str = "/var/backups/nfua-hwsetup";
pub const COMMAND_LOG: &str = "/var/log/nfua-hwsetup/commands.log";

pub fn fake_root(env: &EnvMap) -> String {
    env.get("NFUA_HWSETUP_ROOT").cloned().unwrap_or_default()
}

pub fn data_home(env: &EnvMap) -> PathBuf {
    if let Some(v) = env.get("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(v);
    }
    let home = env
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(nfua_common_rs::paths::home_dir);
    home.join(".local").join("share")
}

pub fn record_path(env: &EnvMap) -> PathBuf {
    data_home(env).join(APP).join("system-record.json")
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FileRec {
    pub sha: String,
    pub part: String,
    pub mode: u32,
    pub backup: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SystemRecord {
    #[serde(default)]
    pub files: BTreeMap<String, FileRec>,
    #[serde(default)]
    pub sysctl_before: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub attrs_before: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub skip: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
}

pub fn read_record(env: &EnvMap) -> Option<SystemRecord> {
    let text = fs::read_to_string(record_path(env)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_record(env: &EnvMap, rec: &SystemRecord) -> std::io::Result<()> {
    let p = record_path(env);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", p.display()));
    let json = serde_json::to_string_pretty(rec)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let res = (|| -> std::io::Result<()> {
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &p)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn has_tty() -> bool {
    // SAFETY: opening `/dev/tty` with O_RDWR | O_NOCTTY is safe; we close immediately if >= 0.
    unsafe {
        let fd = libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        if fd >= 0 {
            libc::close(fd);
            true
        } else {
            false
        }
    }
}

pub fn sudo_ready() -> bool {
    Command::new("sudo")
        .args(["-n", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn prompt_problem_with<T, S>(env: &EnvMap, tty_fn: T, sudo_fn: S) -> Option<String>
where
    T: FnOnce() -> bool,
    S: FnOnce() -> bool,
{
    let askpass = env
        .get("SUDO_ASKPASS")
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if !tty_fn() && !askpass && !sudo_fn() {
        return Some(
            "install.py --system: sudo cannot ask for your password here (no terminal): run it in a terminal \
             (it asks sudo itself for each step). Nothing was changed."
                .to_string(),
        );
    }
    None
}

pub fn refusal(fake: &str, dry: bool, env: &EnvMap, euid: Option<u32>) -> Option<String> {
    if !fake.is_empty() {
        if !Path::new(fake).is_absolute() || realpath(Path::new(fake)) == Path::new("/") {
            return Some(
                "install.py: $NFUA_HWSETUP_ROOT must be an absolute test folder, not /".to_string(),
            );
        }
        return None;
    }
    if dry {
        return None;
    }
    let euid = euid.unwrap_or_else(nfua_common_rs::paths::effective_uid);
    if euid == 0 {
        return Some(
            "install.py --system: run it as your own user, not with sudo: it asks sudo itself for each file \
             and keeps its record in your home folder"
                .to_string(),
        );
    }
    if automation::in_environ(env) {
        let lab = automation::label();
        return Some(format!(
            "install.py --system: started from an {lab}: run it yourself in a terminal \
             (an {lab} may only use --dry-run, --status and --plan)"
        ));
    }
    if let Some(why) = automation::session_problem(env, Some(euid), Path::new("/proc"), None) {
        return Some(format!("install.py --system: {why}"));
    }
    if automation::in_harness(env) {
        return Some(
            "install.py --system: inside a test harness or with a HOME that is not your own the real system \
             is never changed (use $NFUA_HWSETUP_ROOT)"
                .to_string(),
        );
    }
    if let Some(why) = automation::agent_ancestor_problem(Path::new("/proc"), None, MAX_DEPTH) {
        let lab = automation::label();
        return Some(format!(
            "install.py --system: started from an {lab} ({why}): run it yourself in a terminal \
             (an {lab} may only use --dry-run, --status and --plan)"
        ));
    }
    prompt_problem_with(env, has_tty, sudo_ready)
}

pub struct Root<'a> {
    pub fake: String,
    pub dry: bool,
    pub env: &'a EnvMap,
}

impl<'a> Root<'a> {
    pub fn new(fake: String, dry: bool, env: &'a EnvMap) -> Self {
        Self { fake, dry, env }
    }

    pub fn r(&self, path: &str) -> PathBuf {
        if self.fake.is_empty() {
            PathBuf::from(path)
        } else {
            PathBuf::from(format!("{}{path}", self.fake))
        }
    }

    fn guard(&self) -> Result<(), String> {
        if let Some(why) = refusal(&self.fake, false, self.env, None) {
            return Err(why);
        }
        Ok(())
    }

    fn say(&self, text: &str, out: &mut dyn FnMut(&str)) {
        if self.dry {
            out(&format!("  would {text}"));
        } else {
            out(&format!("  {text}"));
        }
    }

    fn runner(&self, args: &[&str]) -> Option<i32> {
        if self.fake.is_empty() {
            return None;
        }
        let runner = self.env.get("NFUA_HWSETUP_ROOT_RUNNER")?;
        if runner.is_empty() {
            return None;
        }
        match Command::new(runner).args(args).status() {
            Ok(s) => Some(s.code().unwrap_or(1)),
            Err(_) => Some(127),
        }
    }

    fn fake_step(&self, args: &[&str]) -> bool {
        match self.runner(args) {
            None | Some(0) => true,
            Some(_) => false,
        }
    }

    pub fn run(&self, argv: &[String], out: &mut dyn FnMut(&str)) -> Result<i32, String> {
        self.say(&format!("run: {}", argv.join(" ")), out);
        if self.dry {
            return Ok(0);
        }
        self.guard()?;
        if !self.fake.is_empty() {
            let log = self.r(COMMAND_LOG);
            if let Some(parent) = log.parent() {
                if fs::create_dir_all(parent).is_err() {
                    return Ok(1);
                }
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log) {
                if writeln!(f, "{}", argv.join(" ")).is_err() {
                    return Ok(1);
                }
            } else {
                return Ok(1);
            }
            let mut rargs: Vec<&str> = Vec::with_capacity(argv.len() + 1);
            rargs.push("run");
            for a in argv {
                rargs.push(a.as_str());
            }
            return Ok(self.runner(&rargs).unwrap_or(0));
        }
        match Command::new("sudo").args(argv).status() {
            Ok(s) => Ok(s.code().unwrap_or(1)),
            Err(_) => Ok(127),
        }
    }

    /// True / False / None (cannot tell).
    pub fn root_exists(&self, path: &str) -> Result<Option<bool>, String> {
        if !self.fake.is_empty() {
            let full = self.r(path);
            let full_s = full.to_string_lossy().into_owned();
            return match self.runner(&["exists", &full_s]) {
                None => Ok(Some(fs::symlink_metadata(&full).is_ok())),
                Some(0) => Ok(Some(true)),
                Some(1) => Ok(Some(false)),
                Some(_) => Ok(None),
            };
        }
        match fs::symlink_metadata(path) {
            Ok(_) => return Ok(Some(true)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Some(false)),
            Err(_) => {}
        }
        if self.dry {
            return Ok(None);
        }
        self.guard()?;
        match Command::new("sudo").args(["test", "-e", path]).status() {
            Ok(s) => match s.code() {
                Some(0) => Ok(Some(true)),
                Some(1) => Ok(Some(false)),
                _ => Ok(None),
            },
            Err(_) => Ok(None),
        }
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        match fs::read(self.r(path)) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => Some(Vec::new()),
        }
    }

    pub fn write(&self, dest: &str, data: &[u8], mode: u32, out: &mut dyn FnMut(&str)) -> Result<bool, String> {
        self.say(&format!("write {dest} ({mode:o})"), out);
        if self.dry {
            return Ok(true);
        }
        self.guard()?;
        if !self.fake.is_empty() {
            if !self.fake_step(&["write", dest]) {
                return Ok(false);
            }
            return Ok(distro_mode::atomic_write(&self.fake, dest, data, mode).is_ok());
        }
        // Atomic root write: stage temp file in the destination's own directory, fsync, then rename.
        let stage = format!(
            "{dest}.nfua-tmp-{}-{}",
            std::process::id(),
            sha256::now_stamp()
        );
        let mode_s = format!("{mode:04o}");
        const ATOMIC_ROOT_WRITE_SH: &str = "\
dest=$1; stage=$2; mode=$3\n\
dir=$(dirname -- \"$dest\")\n\
install -d -o root -g root -m 755 -- \"$dir\"\n\
trap 'rm -f -- \"$stage\"' EXIT\n\
umask 077\n\
cat > \"$stage\"\n\
chown 0:0 -- \"$stage\"\n\
chmod \"$mode\" -- \"$stage\"\n\
sync -- \"$stage\"\n\
mv -f -- \"$stage\" \"$dest\"\n\
sync -- \"$dir\" 2>/dev/null || true\n\
trap - EXIT\n";
        let mut child = match Command::new("sudo")
            .args(["sh", "-eu", "-c", ATOMIC_ROOT_WRITE_SH, "_", dest, &stage, &mode_s])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return Ok(false),
        };
        let write_ok = if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(data).is_ok()
        } else {
            false
        };
        let status_ok = child.wait().map(|s| s.success()).unwrap_or(false);
        Ok(write_ok && status_ok)
    }

    pub fn copy(
        &self,
        src: &str,
        dest: &str,
        backup: bool,
        out: &mut dyn FnMut(&str),
    ) -> Result<bool, String> {
        self.say(&format!("copy {src} to {dest}"), out);
        if self.dry {
            return Ok(true);
        }
        self.guard()?;
        if backup && !dest.starts_with(&format!("{BACKUP_DIR}/")) {
            return Err(format!(
                "install.py --system: a backup goes below {BACKUP_DIR} only: {dest}"
            ));
        }
        if !self.fake.is_empty() {
            if !self.fake_step(&["copy", src, dest]) {
                return Ok(false);
            }
            if backup {
                let bk_root = self.r(BACKUP_DIR);
                if fs::create_dir_all(&bk_root).is_err() {
                    return Ok(false);
                }
                let _ = fs::set_permissions(&bk_root, fs::Permissions::from_mode(0o700));
            }
            let d = self.r(dest);
            if let Some(parent) = d.parent() {
                if fs::create_dir_all(parent).is_err() {
                    return Ok(false);
                }
            }
            return Ok(fs::copy(self.r(src), &d).is_ok());
        }
        if backup {
            let parent = Path::new(dest)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| BACKUP_DIR.to_string());
            let ok = Command::new("sudo")
                .args(["install", "-d", "-m", "700", BACKUP_DIR, &parent])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                return Ok(false);
            }
        }
        Ok(Command::new("sudo")
            .args(["cp", "-a", src, dest])
            .status()
            .map(|s| s.success())
            .unwrap_or(false))
    }

    pub fn listdir(&self, path: &str) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(self.r(path))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    pub fn exists(&self, path: &str) -> bool {
        self.r(path).exists()
    }

    pub fn remove(&self, dest: &str, out: &mut dyn FnMut(&str)) -> Result<bool, String> {
        self.say(&format!("remove {dest}"), out);
        if self.dry {
            return Ok(true);
        }
        self.guard()?;
        if !self.fake.is_empty() {
            if !self.fake_step(&["remove", dest]) {
                return Ok(false);
            }
            return match fs::remove_file(self.r(dest)) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
                Err(_) => Ok(false),
            };
        }
        Ok(Command::new("sudo")
            .args(["rm", "-f", dest])
            .status()
            .map(|s| s.success())
            .unwrap_or(false))
    }

    pub fn set_attr(
        &self,
        path: &str,
        value: &str,
        out: &mut dyn FnMut(&str),
    ) -> Result<bool, String> {
        self.say(&format!("set {path} = {value}"), out);
        if self.dry {
            return Ok(true);
        }
        self.guard()?;
        if !self.fake.is_empty() {
            if !self.fake_step(&["set", path, value]) {
                return Ok(false);
            }
            let p = self.r(path);
            if let Some(parent) = p.parent() {
                if fs::create_dir_all(parent).is_err() {
                    return Ok(false);
                }
            }
            return Ok(fs::write(&p, format!("{value}\n")).is_ok());
        }
        let mut child = match Command::new("sudo")
            .args(["tee", path])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return Ok(false),
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = writeln!(stdin, "{value}");
        }
        Ok(child.wait().map(|s| s.success()).unwrap_or(false))
    }
}

pub fn detected(h: &HybridReport, n: &NicReport) -> Vec<String> {
    let mut lines = vec![format!("Graphics: {}", h.reason)];
    for c in &h.cards {
        let drv = if c.driver.is_empty() {
            "no driver"
        } else {
            c.driver.as_str()
        };
        let slot = c.slot.as_deref().unwrap_or("no PCI slot");
        let kind = if c.real_gpu { "real GPU" } else { "not a GPU" };
        let bv = if c.boot_vga { ", boot display" } else { "" };
        let st = if c.state.is_empty() {
            String::new()
        } else {
            format!(", {}", c.state)
        };
        lines.push(format!("  {}: {drv}, {slot}, {kind}{bv}{st}", c.card));
    }
    let lap = &h.laptop;
    let ch = lap
        .chassis
        .map(|v| v.to_string())
        .unwrap_or_else(|| "None".to_string());
    let ch_name = lap
        .chassis_name
        .as_deref()
        .map(|s| format!(", {s}"))
        .unwrap_or_default();
    let bats = if lap.batteries.is_empty() {
        "none".to_string()
    } else {
        lap.batteries.join(", ")
    };
    lines.push(format!(
        "Laptop: {} (chassis type {ch}{ch_name}; batteries: {bats})",
        if lap.laptop { "yes" } else { "no" }
    ));
    let phys = if n.physical.is_empty() {
        "none".to_string()
    } else {
        n.physical
            .iter()
            .map(|x| format!("{} ({}, {})", x.name, x.kind, x.operstate))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let virt = if n.virtual_nics.is_empty() {
        String::new()
    } else {
        format!("; virtual: {}", n.virtual_nics.join(", "))
    };
    lines.push(format!(
        "Network: {} physical interface(s): {phys}{virt}",
        n.count
    ));
    if let Some(ref brief) = n.ip_brief {
        if !brief.is_empty() {
            lines.push("  ip -br link:".to_string());
            for l in brief.lines() {
                lines.push(format!("    {l}"));
            }
        }
    }
    lines
}

pub fn show_part(p: &PartPlan, out: &mut dyn FnMut(&str)) {
    out(&format!(
        "[{}] {}",
        if p.install { "install" } else { "skip" },
        p.title
    ));
    out(&format!("    why: {}", p.why));
    for t in &p.notes {
        out(&format!("    note: {t}"));
    }
    for t in &p.warnings {
        out(&format!("    WARNING: {t}"));
    }
}

pub fn show_user_part(p: &plan::UserPlan, out: &mut dyn FnMut(&str)) {
    out(&format!(
        "[{}] {}",
        if p.install { "install" } else { "skip" },
        p.title
    ));
    out(&format!("    why: {}", p.why));
    for t in &p.notes {
        out(&format!("    note: {t}"));
    }
    for t in &p.warnings {
        out(&format!("    WARNING: {t}"));
    }
}

pub fn skipped(env: &EnvMap) -> Vec<String> {
    read_record(env)
        .map(|r| {
            r.skip
                .into_iter()
                .filter(|x| plan::PART_IDS.contains(&x.as_str()))
                .collect()
        })
        .unwrap_or_default()
}

pub fn grub_state(root: &Root<'_>) -> GrubState {
    let default = root.read(plan::GRUB_DEFAULT);
    let mut dropins = BTreeMap::new();
    for name in root.listdir(plan::GRUB_D) {
        if name.ends_with(".cfg") {
            let text = root
                .read(&format!("{}/{name}", plan::GRUB_D))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            dropins.insert(name, text);
        }
    }
    let text = default
        .as_ref()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let has_grub = default.is_some() || plan::GRUB_PROGRAMS.iter().any(|p| root.exists(p));
    let name_now = plan::grub_name_now(&text, &dropins);
    GrubState {
        has_grub,
        dropins,
        name_now,
    }
}

pub fn gather(env: &EnvMap, skip_override: Option<&[String]>) -> (HybridReport, NicReport, Vec<PartPlan>) {
    let h = detect::hybrid(env);
    let n = detect::nics(env, true);
    let root = Root::new(fake_root(env), true, env);
    let rule = root
        .read(plan::BRIDGE_RULE)
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let sk = match skip_override {
        Some(s) => s.to_vec(),
        None => skipped(env),
    };
    let grub = grub_state(&root);
    let packaged = root.exists(plan::PACKAGED_HELPER);
    let parts = plan::system_plan(&h, &n, rule.as_deref(), &sk, Some(&grub), packaged);
    (h, n, parts)
}

pub fn parse_skip(value: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> = value
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if names.len() == 1 && names[0] == "none" {
        return Ok(Vec::new());
    }
    let bad: Vec<&str> = names
        .iter()
        .filter(|x| !plan::PART_IDS.contains(&x.as_str()))
        .map(String::as_str)
        .collect();
    if names.is_empty() || !bad.is_empty() {
        return Err(format!(
            "install.py --system --skip: a part id ({}) or none, not {}",
            plan::PART_IDS.join(", "),
            if bad.is_empty() {
                "nothing".to_string()
            } else {
                bad.join(", ")
            }
        ));
    }
    let uniq: BTreeSet<String> = names.into_iter().collect();
    Ok(uniq.into_iter().collect())
}

pub fn set_skip(
    skip: &[String],
    dry: bool,
    env: &EnvMap,
    out: &mut dyn FnMut(&str),
) -> bool {
    let mut rec = read_record(env).unwrap_or_default();
    let mut cur = rec.skip.clone();
    cur.sort();
    let label_list = if skip.is_empty() {
        "none".to_string()
    } else {
        skip.join(", ")
    };
    if cur == skip {
        out(&format!("Opt-out unchanged: {label_list}"));
        return true;
    }
    if dry {
        out(&format!(
            "would keep the opt-out in {}: {label_list}",
            record_path(env).display()
        ));
        return true;
    }
    if automation::has_harness_key(env) && automation::real_home(env) {
        out("install.py --system --skip: inside a test harness the real home's record is never changed");
        return false;
    }
    rec.skip = skip.to_vec();
    rec.time = Some(sha256::now_ymd_hms());
    let _ = write_record(env, &rec);
    out(&format!(
        "Opt-out kept in {}: {label_list}",
        record_path(env).display()
    ));
    true
}

pub fn install(
    dry: bool,
    env: &EnvMap,
    skip: Option<&[String]>,
    out: &mut dyn FnMut(&str),
) -> i32 {
    let fake = fake_root(env);
    if let Some(sk) = skip {
        if !set_skip(sk, dry, env, out) {
            return 2;
        }
    }
    let (h, n, parts) = gather(env, skip);
    for line in detected(&h, &n) {
        out(&line);
    }
    out("");
    for p in &parts {
        show_part(p, out);
    }
    let todo: Vec<&PartPlan> = parts.iter().filter(|p| p.install).collect();
    if todo.is_empty() {
        out("\nNothing to do on this computer: no part matches its hardware. Nothing was changed.");
        return 0;
    }
    if let Some(why) = refusal(&fake, dry, env, None) {
        out(&why);
        return 2;
    }
    let root = Root::new(fake.clone(), dry, env);
    let mut rec = read_record(env).unwrap_or_default();
    let mut pending = rec.pending.clone();
    let stamp = sha256::now_stamp();
    out(&format!(
        "\nInstalling{}{}:",
        if dry { " (dry run: nothing changes)" } else { "" },
        if fake.is_empty() {
            " (sudo)".to_string()
        } else {
            format!(" into {fake}")
        }
    ));

    let mut exit_code = 0;
    'parts: for p in todo {
        out(&format!("{}:", p.id));
        let mut wrote = false;
        for f in &p.files {
            let cur = root.read(&f.dest);
            let entry = rec.files.get(&f.dest).cloned();
            if let Some(now) = cur.as_deref().filter(|c| plan::same_as_planned(c, &f.data)) {
                out(&format!("  {} is current", f.dest));
                rec.files.insert(
                    f.dest.clone(),
                    FileRec {
                        // The bytes on disk: --undo and --status compare against them.
                        sha: sha256::sha256_hex(now),
                        part: p.id.clone(),
                        mode: f.mode,
                        backup: entry.and_then(|e| e.backup),
                    },
                );
                continue;
            }
            let mut backup = entry.as_ref().and_then(|e| e.backup.clone());
            let cur_differs = match (&cur, &entry) {
                (Some(bytes), Some(e)) => sha256::sha256_hex(bytes) != e.sha,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if cur_differs {
                let bk = format!("{BACKUP_DIR}/{stamp}/{}", f.dest.trim_start_matches('/'));
                match root.copy(&f.dest, &bk, true, out) {
                    Ok(true) => backup = Some(bk),
                    Ok(false) => {
                        out(&format!(
                            "install.py --system: could not back up {}; stopped",
                            f.dest
                        ));
                        exit_code = 1;
                        break 'parts;
                    }
                    Err(e) => {
                        out(&e);
                        exit_code = 2;
                        break 'parts;
                    }
                }
            }
            match root.write(&f.dest, &f.data, f.mode, out) {
                Ok(true) => {
                    wrote = true;
                    rec.files.insert(
                        f.dest.clone(),
                        FileRec {
                            sha: sha256::sha256_hex(&f.data),
                            part: p.id.clone(),
                            mode: f.mode,
                            backup,
                        },
                    );
                }
                Ok(false) => {
                    out(&format!(
                        "install.py --system: could not write {}; stopped",
                        f.dest
                    ));
                    exit_code = 1;
                    break 'parts;
                }
                Err(e) => {
                    out(&e);
                    exit_code = 2;
                    break 'parts;
                }
            }
        }
        for key in p.sysctl.keys() {
            rec.sysctl_before.entry(key.clone()).or_insert_with(|| {
                let rel = format!("proc/sys/{}", key.replace('.', "/"));
                detect::read_trimmed(&detect::sp(env, &rel))
            });
        }
        for argv in &p.after {
            if wrote || !p.after_if_written || pending.contains(argv) {
                if !pending.contains(argv) {
                    pending.push(argv.clone());
                }
                match root.run(argv, out) {
                    Ok(0) => {
                        pending.retain(|x| x != argv);
                    }
                    Ok(rc) => {
                        out(&format!(
                            "install.py --system: `{}` failed (exit {rc}); stopped. It runs again at the next \
                             install.py --system",
                            argv.join(" ")
                        ));
                        exit_code = 1;
                        break 'parts;
                    }
                    Err(e) => {
                        out(&e);
                        exit_code = 2;
                        break 'parts;
                    }
                }
            }
        }
        for (attr, value) in &p.attrs {
            let before = detect::read_trimmed(&detect::sp(env, attr));
            match root.set_attr(attr, value, out) {
                Ok(true) => {
                    rec.attrs_before.entry(attr.clone()).or_insert(before);
                }
                Ok(false) => {
                    out(&format!(
                        "install.py --system: could not set {attr} = {value}; stopped"
                    ));
                    exit_code = 1;
                    break 'parts;
                }
                Err(e) => {
                    out(&e);
                    exit_code = 2;
                    break 'parts;
                }
            }
        }
    }

    rec.pending = pending;
    if !dry
        && (!rec.files.is_empty()
            || !rec.pending.is_empty()
            || !rec.skip.is_empty()
            || record_path(env).exists())
    {
        rec.time = Some(sha256::now_ymd_hms());
        let _ = write_record(env, &rec);
    }

    if exit_code == 0 {
        out(&format!(
            "Done{}. Undo: python3 install.py --system --undo",
            if dry { " (dry run: nothing changed)" } else { "" }
        ));
    }
    exit_code
}

pub fn undo(dry: bool, env: &EnvMap, out: &mut dyn FnMut(&str)) -> i32 {
    let fake = fake_root(env);
    let rec = read_record(env);
    let Some(rec) = rec else {
        out(&format!(
            "install.py --system --undo: nothing was installed by this account's install.py --system \
             (no record in {}); nothing changed",
            record_path(env).display()
        ));
        return 0;
    };
    if rec.files.is_empty()
        && rec.pending.is_empty()
        && rec.sysctl_before.is_empty()
        && rec.attrs_before.is_empty()
    {
        if !rec.skip.is_empty() {
            out(&format!(
                "install.py --system --undo: no files to remove; the opt-out ({}) stays (back: --skip none)",
                rec.skip.join(", ")
            ));
            return 0;
        }
        out(&format!(
            "install.py --system --undo: nothing was installed by this account's install.py --system \
             (no record in {}); nothing changed",
            record_path(env).display()
        ));
        return 0;
    }
    if let Some(why) = refusal(&fake, dry, env, None) {
        out(&why);
        return 2;
    }

    let root = Root::new(fake.clone(), dry, env);
    let mut pending = rec.pending.clone();
    let mut left: BTreeMap<String, FileRec> = BTreeMap::new();
    let mut sysctl_left: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut attrs_left: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut failed: Vec<String> = Vec::new();

    out(&format!(
        "Removing the system part{}{}:",
        if dry { " (dry run: nothing changes)" } else { "" },
        if fake.is_empty() {
            " (sudo)".to_string()
        } else {
            format!(" from {fake}")
        }
    ));

    for (dest, e) in &rec.files {
        let cur = root.read(dest);
        if let Some(ref bytes) = cur {
            if sha256::sha256_hex(bytes) != e.sha {
                out(&format!("  {dest} was changed since it was installed: left alone"));
                left.insert(dest.clone(), e.clone());
                continue;
            }
        }
        if let Some(ref bk) = e.backup {
            let there = match root.root_exists(bk) {
                Ok(v) => v,
                Err(err) => {
                    out(&err);
                    return 2;
                }
            };
            if there == Some(false) {
                out(&format!(
                    "  the backup of {dest} ({bk}) is missing: the file is left in place"
                ));
                left.insert(dest.clone(), e.clone());
                failed.push(dest.clone());
                continue;
            }
            if there.is_none() && !dry {
                out(&format!(
                    "  could not tell whether the backup {bk} is there: {dest} is left in place"
                ));
                left.insert(dest.clone(), e.clone());
                failed.push(dest.clone());
                continue;
            }
            match root.copy(bk, dest, false, out) {
                Ok(true) => {}
                Ok(false) => {
                    out(&format!(
                        "  could not put back {dest} from {bk}: left in place"
                    ));
                    left.insert(dest.clone(), e.clone());
                    failed.push(dest.clone());
                    continue;
                }
                Err(err) => {
                    out(&err);
                    return 2;
                }
            }
        } else if cur.is_some() {
            match root.remove(dest, out) {
                Ok(true) => {}
                Ok(false) => {
                    out(&format!("  could not remove {dest}"));
                    left.insert(dest.clone(), e.clone());
                    failed.push(dest.clone());
                    continue;
                }
                Err(err) => {
                    out(&err);
                    return 2;
                }
            }
        }
        if dest.starts_with("/etc/udev/") {
            pending.push(vec![
                "udevadm".to_string(),
                "control".to_string(),
                "--reload".to_string(),
            ]);
        }
        if dest.starts_with("/etc/dbus-1/") {
            pending.push(plan::DBUS_RELOAD.iter().map(|s| (*s).to_string()).collect());
        }
        if dest == plan::DISTRIBUTOR_FILE || dest == plan::COLORS_SCRIPT {
            pending.push(plan::UPDATE_GRUB.iter().map(|s| (*s).to_string()).collect());
        }
    }

    for (key, before) in &rec.sysctl_before {
        let Some(val) = before else {
            continue;
        };
        if left.contains_key(plan::SYSCTL) {
            sysctl_left.insert(key.clone(), Some(val.clone()));
            continue;
        }
        let cmd = vec![
            "sysctl".to_string(),
            "-q".to_string(),
            "-w".to_string(),
            format!("{key}={val}"),
        ];
        match root.run(&cmd, out) {
            Ok(0) => {}
            Ok(_) => {
                out(&format!("  could not set {key} back to {val}"));
                sysctl_left.insert(key.clone(), Some(val.clone()));
                failed.push(key.clone());
            }
            Err(err) => {
                out(&err);
                return 2;
            }
        }
    }

    let mut dedup: Vec<Vec<String>> = Vec::new();
    for a in pending {
        if !dedup.contains(&a) {
            dedup.push(a);
        }
    }
    let mut pending_left: Vec<Vec<String>> = Vec::new();
    for argv in dedup {
        match root.run(&argv, out) {
            Ok(0) => {}
            Ok(_) => {
                let s = argv.join(" ");
                out(&format!(
                    "  `{s}` failed: it runs again at the next install.py --system --undo"
                ));
                pending_left.push(argv);
                failed.push(s);
            }
            Err(err) => {
                out(&err);
                return 2;
            }
        }
    }

    for (attr, before) in &rec.attrs_before {
        if let Some(val) = before {
            if !val.is_empty() {
                match root.set_attr(attr, val, out) {
                    Ok(true) => {}
                    Ok(false) => {
                        out(&format!("  could not set {attr} back to {val}"));
                        attrs_left.insert(attr.clone(), Some(val.clone()));
                        failed.push(attr.clone());
                    }
                    Err(err) => {
                        out(&err);
                        return 2;
                    }
                }
            }
        }
    }

    if !dry {
        if !left.is_empty()
            || !pending_left.is_empty()
            || !sysctl_left.is_empty()
            || !attrs_left.is_empty()
            || !rec.skip.is_empty()
        {
            let new_rec = SystemRecord {
                files: left,
                sysctl_before: sysctl_left,
                attrs_before: attrs_left,
                skip: rec.skip.clone(),
                pending: pending_left,
                time: Some(sha256::now_ymd_hms()),
            };
            let _ = write_record(env, &new_rec);
        } else {
            let _ = fs::remove_file(record_path(env));
        }
    }

    if !failed.is_empty() {
        out(&format!(
            "install.py --system --undo: {} step(s) failed ({}); what is left stays in {}: run --undo again",
            failed.len(),
            failed.join(", "),
            record_path(env).display()
        ));
        return 1;
    }

    let x_note = if rec.files.contains_key(plan::XCONF) {
        " The X server setting goes at the next sign-in."
    } else {
        ""
    };
    let wifi_note = if rec.files.contains_key(plan::HELPER) && root.read(regdom::MODPROBE).is_some() {
        format!(
            " The Wi-Fi country you chose stays in {} (remove it for the world rules).",
            regdom::MODPROBE
        )
    } else {
        String::new()
    };
    out(&format!(
        "Done{}.{x_note}{wifi_note}",
        if dry { " (dry run: nothing changed)" } else { "" }
    ));
    0
}

pub fn status(env: &EnvMap) -> Value {
    let fake = fake_root(env);
    let (h, n, parts) = gather(env, None);
    let rec_opt = read_record(env);
    let rec = rec_opt.clone().unwrap_or_default();
    let root = Root::new(fake, true, env);

    let mut dests: BTreeSet<String> = [
        plan::XCONF,
        plan::BRIDGE_RULE,
        plan::SYSCTL,
        plan::DISPATCHER,
        plan::HELPER,
        plan::HELPER_CONF,
        plan::HELPER_SERVICE,
        plan::HELPER_POLICY,
        plan::DISTRIBUTOR_FILE,
        plan::COLORS_SCRIPT,
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    for p in &parts {
        for f in &p.files {
            dests.insert(f.dest.clone());
        }
    }
    for k in rec.files.keys() {
        dests.insert(k.clone());
    }

    let mut files_map = serde_json::Map::new();
    for dest in dests {
        let cur = root.read(&dest);
        let mine = rec.files.get(&dest);
        let want = parts
            .iter()
            .flat_map(|p| p.files.iter())
            .find(|f| f.dest == dest)
            .map(|f| f.data.as_slice());
        let st = match (cur, mine) {
            (None, _) => "not installed".to_string(),
            (Some(bytes), Some(m)) if sha256::sha256_hex(&bytes) != m.sha => {
                "changed since install".to_string()
            }
            (Some(_), Some(m)) => {
                let older = match want {
                    Some(w) => {
                        sha256::sha256_hex(w) != m.sha
                            && plan::legacy_text(w)
                                .is_none_or(|old| sha256::sha256_hex(&old) != m.sha)
                    }
                    None => false,
                };
                if older {
                    "installed, older than this version: run install.py --system".to_string()
                } else {
                    "installed".to_string()
                }
            }
            (Some(_), None) => "present, not installed by this account's install.py".to_string(),
        };
        files_map.insert(dest, Value::String(st));
    }

    let mut parts_map = serde_json::Map::new();
    for p in &parts {
        parts_map.insert(
            p.id.clone(),
            serde_json::json!({
                "plan": if p.install { "install" } else { "nothing to do" },
                "why": p.why,
            }),
        );
    }

    serde_json::json!({
        "graphics": h.reason,
        "network": format!("{} physical interface(s)", n.count),
        "parts": parts_map,
        "files": files_map,
        "skip": skipped(env),
        "pending": rec.pending,
        "record": rec_opt.map(|_| record_path(env).to_string_lossy().into_owned()),
    })
}

/// Package stage (`--system --destdir DIR`, contract K1).
pub fn stage_destdir(destdir: &str, out: &mut dyn FnMut(&str)) -> i32 {
    if destdir.is_empty() || !Path::new(destdir).is_absolute() || realpath(Path::new(destdir)) == Path::new("/") {
        out(&format!("install.py --system --destdir: invalid destdir {destdir:?}"));
        return 2;
    }
    let root = Path::new(destdir);
    let mut staged = 0usize;
    let mut write_staged = |rel: &str, data: &[u8], mode: u32| -> std::io::Result<()> {
        let dest = root.join(rel.trim_start_matches('/'));
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, data)?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(mode))?;
        staged += 1;
        Ok(())
    };

    let helper_service = format!(
        "[D-BUS Service]\nName={}\nExec={}\nUser=root\n",
        plan::HELPER_BUS,
        plan::PACKAGED_HELPER
    );
    let unit = distro_mode::firstboot_unit_text(
        plan::PACKAGED_FIRSTBOOT,
        Some("# Packaged by nfua-hwsetup (enabled in target by install.py --distro)."),
        None,
    );
    let autostart = "\
[Desktop Entry]
Type=Application
NoDisplay=true
StartupNotify=false
OnlyShowIn=NFUA;XFCE;
Name=Hardware setup (video and hybrid GPU defaults)
Comment=Applies VA-API video decoding and hybrid GPU defaults at sign-in (nfua-hwsetup)
Exec=/usr/bin/nfua-hwsetup --user --auto
";

    let steps: Vec<(&str, &[u8], u32)> = vec![
        (plan::PACKAGED_HELPER, plan::HELPER_WRAPPER_BYTES, 0o755),
        (plan::PACKAGED_FIRSTBOOT, plan::FIRSTBOOT_WRAPPER_BYTES, 0o755),
        ("/usr/bin/prime-run", plan::PRIME_RUN_BYTES, 0o755),
        (
            "/usr/share/dbus-1/system-services/io.github.nfuaos.HwSetup1.service",
            helper_service.as_bytes(),
            0o644,
        ),
        (
            "/usr/share/dbus-1/system.d/io.github.nfuaos.HwSetup1.conf",
            plan::DBUS_CONF_BYTES,
            0o644,
        ),
        (plan::HELPER_POLICY, plan::POLKIT_POLICY_BYTES, 0o644),
        ("/usr/lib/systemd/system/nfua-gpu-firstboot.service", &unit, 0o644),
        (
            "/etc/xdg/xdg-nfua/autostart/nfua-hwsetup-user.desktop",
            autostart.as_bytes(),
            0o644,
        ),
    ];

    for (rel, data, mode) in steps {
        if let Err(e) = write_staged(rel, data, mode) {
            out(&format!("install.py --system --destdir: failed to stage {rel}: {e}"));
            return 1;
        }
    }
    out(&format!(
        "staged {staged} files under {destdir} (helper {}, first-boot script + unit, autostart, prime-run, D-Bus + polkit)",
        plan::PACKAGED_HELPER
    ));
    0
}
