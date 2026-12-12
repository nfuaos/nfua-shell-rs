//! `--test` runner: slot locking (`flock`), first-come waiting tickets,
//! parallel `--jobs N`, `--list`, `--dry-run`, `--orphans`, `--wait`/`--no-wait`,
//! `--committed`/`--tree` git-archive snapshots, static pre-test gate,
//! `parse_counts`, `failing_lines`, `output_problems`, and report-only brand step.

use crate::brand::{brand_library_dir, brand_scan, load_brand_rules, run_brand_step, tree_sources};
use crate::doctor::sudo_change_findings;
use crate::env_paths::{
    format_local_time, now_epoch_f64, run_cmd, AppSpec, ShellContext, TestSpec,
};
use crate::licences;
use crate::proc_scan::{ancestors, pid_exists, proc_env, user_procs_map, user_x_servers};
use crate::regex_lite::Regex;
use crate::status::pretty_json_1;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

pub const SLOTS_DEFAULT: usize = 3;
pub const HEAVY_MAX: usize = 6;
pub const LIGHT_MAX: usize = 8;
pub const WAIT_DEFAULT: u64 = 90;
pub const SLOT_RETRY: u64 = 15;

/// Set by SIGINT / SIGTERM / SIGHUP during `--test`: running suites (each in its
/// own session, so a terminal Ctrl-C never reaches them) are stopped by process
/// group, no new suite starts, and the run ends with exit code 130 so the
/// temp-dir / ticket cleanup still happens.  A second signal exits at once.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop_signal(_sig: libc::c_int) {
    if INTERRUPTED.swap(true, Ordering::SeqCst) {
        // SAFETY: _exit is async-signal-safe.
        unsafe { libc::_exit(130) };
    }
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

fn install_stop_handlers() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: a zeroed sigaction with a plain handler that only touches an atomic.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_stop_signal as extern "C" fn(libc::c_int) as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// Sleep up to `d` in short steps; `false` as soon as a stop signal came.
fn pause(d: Duration) -> bool {
    let end = Instant::now() + d;
    loop {
        if interrupted() {
            return false;
        }
        let now = Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(100)));
    }
}

/// SIGTERM the suite's process group, give it up to 2 s, then SIGKILL what is
/// left of the group and reap the suite's own process.
fn stop_group(child: &mut std::process::Child, pgid: i32) {
    if pgid <= 1 {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    // SAFETY: pgid is the suite's own session / group (setsid in pre_exec).
    unsafe {
        libc::killpg(pgid, libc::SIGTERM);
    }
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Grandchildren (Xvfb, apps under test) may outlive the shell: kill the group.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    let _ = child.wait();
}
pub const SLOT_WAIT_LIMIT: u64 = 3 * 3600;
pub const WAIT_SAY_EVERY: u64 = 300;
pub const TICKET_FRESH: f64 = 120.0;
pub const REFUSED: &str = "another `nfua-shell --test` is running";
pub const COREDUMP_ID: &str = "fc2e22bc6ee647b6b90729ab34a250b1";

pub const PROFILES: &[&str] = &["vm", "laptop", "small", "intel", "amd"];
pub const SMALL_SCREENS: &[&str] = &["1366x768", "1280x800"];
const IGNORED_LIMIT: u64 = 20 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Hardware Profiles (`profiles.py` 1:1 parity)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileVariant {
    pub profile: String,
    pub screen: Option<String>,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct PreparedProfile {
    pub variant: ProfileVariant,
    pub env: BTreeMap<String, String>,
}

struct MachineSpec {
    vendor: &'static str,
    model: &'static str,
    cores: usize,
    threads: usize,
    battery: bool,
    backlight: Option<&'static str>,
    dmi_vendor: &'static str,
    dmi_product: &'static str,
    mem_kb: u64,
    virt: bool,
    missing_tools: &'static [&'static str],
}

fn machine_spec(profile: &str) -> Option<MachineSpec> {
    match profile {
        "vm" => Some(MachineSpec {
            vendor: "AuthenticAMD",
            model: "QEMU Virtual CPU version 2.5+",
            cores: 4,
            threads: 4,
            battery: false,
            backlight: None,
            dmi_vendor: "QEMU",
            dmi_product: "Standard PC (Q35 + ICH9, 2009)",
            mem_kb: 4 * 1024 * 1024,
            virt: true,
            missing_tools: &[
                "nvidia-smi",
                "nvidia-settings",
                "ddcutil",
                "smartctl",
                "sensors",
                "mangohud",
                "nvme",
                "hddtemp",
            ],
        }),
        "laptop" => Some(MachineSpec {
            vendor: "GenuineIntel",
            model: "12th Gen Intel(R) Core(TM) i7-1260P",
            cores: 12,
            threads: 16,
            battery: true,
            backlight: Some("intel_backlight"),
            dmi_vendor: "LENOVO",
            dmi_product: "ThinkPad T14 Gen 3",
            mem_kb: 16 * 1024 * 1024,
            virt: false,
            missing_tools: &["ddcutil", "mangohud", "nvidia-settings"],
        }),
        "small" => Some(MachineSpec {
            vendor: "GenuineIntel",
            model: "Intel(R) Celeron(R) N4020 CPU @ 1.10GHz",
            cores: 2,
            threads: 2,
            battery: true,
            backlight: Some("intel_backlight"),
            dmi_vendor: "HP",
            dmi_product: "HP Laptop 14s-dq0xxx",
            mem_kb: 4 * 1024 * 1024,
            virt: false,
            missing_tools: &["ddcutil", "mangohud", "nvidia-smi", "nvidia-settings"],
        }),
        "intel" => Some(MachineSpec {
            vendor: "GenuineIntel",
            model: "13th Gen Intel(R) Core(TM) i5-13600K",
            cores: 14,
            threads: 20,
            battery: false,
            backlight: None,
            dmi_vendor: "Micro-Star International Co., Ltd.",
            dmi_product: "MS-7D25",
            mem_kb: 32 * 1024 * 1024,
            virt: false,
            missing_tools: &["nvidia-smi", "nvidia-settings"],
        }),
        "amd" => Some(MachineSpec {
            vendor: "AuthenticAMD",
            model: "AMD Ryzen 7 7700X 8-Core Processor",
            cores: 8,
            threads: 16,
            battery: false,
            backlight: None,
            dmi_vendor: "ASUS",
            dmi_product: "System Product Name",
            mem_kb: 32 * 1024 * 1024,
            virt: false,
            missing_tools: &["nvidia-smi", "nvidia-settings"],
        }),
        _ => None,
    }
}

pub fn profile_variants(name: &str) -> Result<Vec<ProfileVariant>, String> {
    let names: Vec<&str> = if name == "all" {
        PROFILES.to_vec()
    } else if PROFILES.contains(&name) {
        vec![name]
    } else {
        return Err(format!(
            "--profile: one of {} or all (not '{}')",
            PROFILES.join("|"),
            name
        ));
    };
    let mut out = Vec::new();
    for p in names {
        if p == "small" {
            for &s in SMALL_SCREENS {
                out.push(ProfileVariant {
                    profile: p.to_string(),
                    screen: Some(s.to_string()),
                    label: format!("small@{s}"),
                });
            }
        } else {
            out.push(ProfileVariant {
                profile: p.to_string(),
                screen: None,
                label: p.to_string(),
            });
        }
    }
    Ok(out)
}

fn write_sysroot_file(root: &Path, rel: &str, text: &str) -> Result<(), String> {
    let path = root.join(rel.trim_start_matches('/'));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    fs::write(&path, text).map_err(|e| format!("write {}: {e}", path.display()))
}

/// Build the fake `/sys` + `/proc` tree for hardware profile `profile` under `root`.
pub fn build_profile_sysroot(root: &Path, profile: &str) -> Result<PathBuf, String> {
    let spec = machine_spec(profile)
        .ok_or_else(|| format!("unknown hardware profile '{profile}'"))?;
    fs::create_dir_all(root).map_err(|e| format!("mkdir {}: {e}", root.display()))?;

    let smt = if spec.threads % spec.cores == 0 {
        spec.threads / spec.cores
    } else {
        1
    };
    let p_cores = if spec.threads % spec.cores != 0 {
        spec.threads - spec.cores
    } else {
        0
    };
    let mut cpus: Vec<(usize, usize, &str)> = Vec::with_capacity(spec.threads);
    if p_cores > 0 {
        for c in 0..p_cores {
            cpus.push((c * 2, c, "P"));
            cpus.push((c * 2 + 1, c, "P"));
        }
        for c in 0..(spec.cores - p_cores) {
            cpus.push((p_cores * 2 + c, p_cores + c, "E"));
        }
    } else {
        for t in 0..smt {
            for c in 0..spec.cores {
                cpus.push((t * spec.cores + c, c, ""));
            }
        }
    }
    cpus.sort_unstable();

    let flags = format!(
        "fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge cmov sse sse2 ht syscall nx lm{}",
        if spec.virt { " hypervisor" } else { "" }
    );
    let mut cpuinfo = String::new();
    for &(n, c, kind) in &cpus {
        if !cpuinfo.is_empty() {
            cpuinfo.push('\n');
        }
        cpuinfo.push_str(&format!(
            "processor\t: {n}\nvendor_id\t: {}\nmodel name\t: {}\nphysical id\t: 0\nsiblings\t: {}\ncore id\t\t: {c}\ncpu cores\t: {}\ncpu MHz\t\t: 2400.000\nflags\t\t: {flags}\n",
            spec.vendor, spec.model, spec.threads, spec.cores
        ));
        let sib = cpus
            .iter()
            .filter(|&&(_, cc, _)| cc == c)
            .map(|&(m, _, _)| m.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let base = format!("sys/devices/system/cpu/cpu{n}");
        write_sysroot_file(root, &format!("{base}/topology/core_id"), &format!("{c}\n"))?;
        write_sysroot_file(root, &format!("{base}/topology/physical_package_id"), "0\n")?;
        write_sysroot_file(
            root,
            &format!("{base}/topology/thread_siblings_list"),
            &format!("{sib}\n"),
        )?;
        write_sysroot_file(
            root,
            &format!("{base}/topology/core_cpus_list"),
            &format!("{sib}\n"),
        )?;
        write_sysroot_file(root, &format!("{base}/online"), "1\n")?;
        write_sysroot_file(
            root,
            &format!("{base}/cache/index3/shared_cpu_list"),
            &format!("0-{}\n", spec.threads - 1),
        )?;
        if !kind.is_empty() {
            write_sysroot_file(
                root,
                &format!("{base}/cpu_capacity"),
                if kind == "P" { "1024\n" } else { "640\n" },
            )?;
        }
    }
    write_sysroot_file(root, "proc/cpuinfo", &cpuinfo)?;
    let rng = format!("0-{}\n", spec.threads - 1);
    for f in ["online", "present", "possible"] {
        write_sysroot_file(root, &format!("sys/devices/system/cpu/{f}"), &rng)?;
    }
    let has_smt = smt > 1 || p_cores > 0;
    write_sysroot_file(
        root,
        "sys/devices/system/cpu/smt/active",
        if has_smt { "1\n" } else { "0\n" },
    )?;
    write_sysroot_file(
        root,
        "sys/devices/system/cpu/smt/control",
        if has_smt { "on\n" } else { "notsupported\n" },
    )?;
    write_sysroot_file(
        root,
        "proc/meminfo",
        &format!(
            "MemTotal:       {} kB\nMemFree:        {} kB\nMemAvailable:   {} kB\nSwapTotal:      0 kB\nSwapFree:       0 kB\n",
            spec.mem_kb,
            spec.mem_kb / 2,
            spec.mem_kb * 3 / 4
        ),
    )?;
    write_sysroot_file(root, "sys/class/dmi/id/sys_vendor", &format!("{}\n", spec.dmi_vendor))?;
    write_sysroot_file(
        root,
        "sys/class/dmi/id/product_name",
        &format!("{}\n", spec.dmi_product),
    )?;
    let chassis = if spec.virt {
        "1\n"
    } else if spec.battery {
        "10\n"
    } else {
        "3\n"
    };
    write_sysroot_file(root, "sys/class/dmi/id/chassis_type", chassis)?;

    if spec.battery {
        write_sysroot_file(root, "sys/class/power_supply/AC/type", "Mains\n")?;
        write_sysroot_file(root, "sys/class/power_supply/AC/online", "1\n")?;
        for (k, v) in [
            ("type", "Battery"),
            ("status", "Discharging"),
            ("capacity", "57"),
            ("present", "1"),
            ("energy_full", "50000000"),
            ("energy_now", "28500000"),
            ("power_now", "7000000"),
        ] {
            write_sysroot_file(
                root,
                &format!("sys/class/power_supply/BAT0/{k}"),
                &format!("{v}\n"),
            )?;
        }
        write_sysroot_file(root, "proc/acpi/button/lid/LID0/state", "state:      open\n")?;
    } else {
        fs::create_dir_all(root.join("sys/class/power_supply"))
            .map_err(|e| format!("mkdir power_supply: {e}"))?;
    }

    if let Some(bl) = spec.backlight {
        write_sysroot_file(root, &format!("sys/class/backlight/{bl}/max_brightness"), "19200\n")?;
        write_sysroot_file(root, &format!("sys/class/backlight/{bl}/brightness"), "9600\n")?;
        write_sysroot_file(root, &format!("sys/class/backlight/{bl}/type"), "raw\n")?;
    } else {
        fs::create_dir_all(root.join("sys/class/backlight"))
            .map_err(|e| format!("mkdir backlight: {e}"))?;
    }

    if spec.virt {
        fs::create_dir_all(root.join("sys/class/hwmon"))
            .map_err(|e| format!("mkdir hwmon: {e}"))?;
        write_sysroot_file(root, "sys/hypervisor/type", "kvm\n")?;
    } else {
        let is_amd = spec.vendor == "AuthenticAMD";
        write_sysroot_file(
            root,
            "sys/class/hwmon/hwmon0/name",
            if is_amd { "k10temp\n" } else { "coretemp\n" },
        )?;
        write_sysroot_file(root, "sys/class/hwmon/hwmon0/temp1_input", "45000\n")?;
        write_sysroot_file(
            root,
            "sys/class/hwmon/hwmon0/temp1_label",
            if is_amd { "Tctl\n" } else { "Package id 0\n" },
        )?;
    }

    let meta = serde_json::json!({
        "profile": profile,
        "vendor": spec.vendor,
        "model": spec.model,
        "cores": spec.cores,
        "threads": spec.threads,
        "battery": spec.battery,
        "backlight": spec.backlight,
        "virtual": spec.virt,
    });
    write_sysroot_file(root, "PROFILE", &format!("{meta}\n"))?;
    Ok(root.to_path_buf())
}

/// Build the stand-in `PATH` tool folder for a profile: symlinks every executable from
/// `caller_path` (first wins) except `missing`; with `screen` writes an `Xvfb` wrapper script.
pub fn build_profile_tools(
    folder: &Path,
    caller_path: &str,
    missing: &[&str],
    screen: Option<&str>,
    skip_dirs: &[PathBuf],
) -> Result<PathBuf, String> {
    fs::create_dir_all(folder).map_err(|e| format!("mkdir {}: {e}", folder.display()))?;
    let mut seen: BTreeSet<String> = missing.iter().map(|s| (*s).to_string()).collect();
    let skip_set: BTreeSet<PathBuf> = skip_dirs.iter().cloned().collect();
    let mut real_xvfb: Option<PathBuf> = None;

    for raw_dir in caller_path.split(':') {
        if raw_dir.is_empty() {
            continue;
        }
        let d = Path::new(raw_dir);
        if skip_set.contains(d) || !d.is_dir() {
            continue;
        }
        let Ok(rd) = fs::read_dir(d) else { continue };
        for ent in rd.flatten() {
            let fname_os = ent.file_name();
            let Some(name) = fname_os.to_str() else {
                continue;
            };
            if seen.contains(name) || name.contains('/') {
                continue;
            }
            let p = ent.path();
            let Ok(meta) = fs::metadata(&p) else {
                continue;
            };
            if meta.is_dir() || (meta.permissions().mode() & 0o111) == 0 {
                continue;
            }
            seen.insert(name.to_string());
            if name == "Xvfb" && screen.is_some() {
                real_xvfb = Some(p);
                continue;
            }
            let _ = std::os::unix::fs::symlink(&p, folder.join(name));
        }
    }

    if let Some(sz) = screen {
        let xvfb_bin = real_xvfb
            .as_deref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/usr/bin/Xvfb".to_string());
        let wrapper = format!(
            "#!/bin/sh\n\
             # nfua-shell --profile stand-in: Xvfb at {sz}\n\
             size={sz}\n\
             n=$#; i=0; want=0\n\
             for a in \"$@\"; do\n\
               i=$((i+1))\n\
               if [ \"$want\" = 2 ]; then\n\
                 depth=${{a##*x}}; case \"$a\" in *x*x*) a=\"${{size}}x${{depth}}\";; *) a=\"$size\";; esac; want=0\n\
               elif [ \"$want\" = 1 ]; then want=2\n\
               elif [ \"$a\" = \"-screen\" ]; then want=1\n\
               fi\n\
               set -- \"$@\" \"$a\"\n\
             done\n\
             shift \"$n\"\n\
             exec {xvfb_bin} \"$@\"\n"
        );
        let wp = folder.join("Xvfb");
        fs::write(&wp, wrapper).map_err(|e| format!("write Xvfb wrapper: {e}"))?;
        let _ = fs::set_permissions(&wp, fs::Permissions::from_mode(0o755));
    }

    Ok(folder.to_path_buf())
}

pub fn prepare_profile(
    variant: &ProfileVariant,
    base: &Path,
    caller_path: &str,
    skip_dirs: &[PathBuf],
) -> Result<PreparedProfile, String> {
    let spec = machine_spec(&variant.profile)
        .ok_or_else(|| format!("unknown hardware profile '{}'", variant.profile))?;
    let root = base.join(&variant.label);
    let sysroot = build_profile_sysroot(&root.join("sysroot"), &variant.profile)?;
    let tools = build_profile_tools(
        &root.join("bin"),
        caller_path,
        spec.missing_tools,
        variant.screen.as_deref(),
        skip_dirs,
    )?;
    let mut env_add = BTreeMap::new();
    env_add.insert("NFUA_TEST_PROFILE".into(), variant.label.clone());
    env_add.insert(
        "NFUA_SYSROOT".into(),
        sysroot.to_string_lossy().into_owned(),
    );
    env_add.insert(
        "NFUA_TEST_TOOLS".into(),
        tools.to_string_lossy().into_owned(),
    );
    env_add.insert(
        "NFUA_TEST_NO_TOOLS".into(),
        spec.missing_tools.join(","),
    );
    env_add.insert("PATH".into(), tools.to_string_lossy().into_owned());
    if let Some(ref scr) = variant.screen {
        env_add.insert("NFUA_TEST_SCREEN".into(), scr.clone());
        env_add.insert("NFUA_TEST_SCALE".into(), "1".into());
        env_add.insert("QT_SCREEN_SCALE_FACTORS".into(), "1".into());
        env_add.insert("GDK_SCALE".into(), "1".into());
    }
    Ok(PreparedProfile {
        variant: variant.clone(),
        env: env_add,
    })
}

// ---------------------------------------------------------------------------
// Git-archive Snapshot Isolation (`snapshot.py` 1:1 parity)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SnapshotEntry {
    pub dir: String,
    pub commit: String,
    pub changed: usize,
    pub left: Vec<String>,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_git_ro(repo: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()
}

/// Number of uncommitted changes in `repo`, or `None` if not a git repo with a `HEAD` commit.
pub fn git_uncommitted_count(repo: &Path) -> Option<usize> {
    let head = run_git_ro(repo, &["rev-parse", "--verify", "-q", "HEAD"])?;
    if !head.status.success() {
        return None;
    }
    let st = run_git_ro(repo, &["status", "--porcelain"])?;
    if !st.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&st.stdout);
    Some(text.lines().filter(|l| !l.trim().is_empty()).count())
}

fn dir_or_file_size(p: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(p) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0u64;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for ent in rd.flatten() {
            let ep = ent.path();
            let Ok(m) = fs::symlink_metadata(&ep) else {
                continue;
            };
            if m.file_type().is_symlink() || m.is_file() {
                total = total.saturating_add(m.len());
            } else if m.is_dir() {
                stack.push(ep);
            }
        }
    }
    total
}

fn copy_ignored_tree(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| format!("lstat {}: {e}", src.display()))?;
    let ft = meta.file_type();
    if ft.is_socket() || ft.is_fifo() || ft.is_block_device() || ft.is_char_device() {
        return Ok(());
    }
    if ft.is_symlink() {
        if let Ok(target) = fs::read_link(src) {
            if let Some(p) = dst.parent() {
                let _ = fs::create_dir_all(p);
            }
            let _ = std::os::unix::fs::symlink(target, dst);
        }
        return Ok(());
    }
    if ft.is_file() {
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?;
        }
        fs::copy(src, dst).map_err(|e| format!("copy {}: {e}", src.display()))?;
        let _ = fs::set_permissions(dst, meta.permissions());
        return Ok(());
    }
    if ft.is_dir() {
        fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
        let Ok(rd) = fs::read_dir(src) else {
            return Ok(());
        };
        for ent in rd.flatten() {
            let fname = ent.file_name();
            if fname == "__pycache__" {
                continue;
            }
            copy_ignored_tree(&ent.path(), &dst.join(&fname))?;
        }
    }
    Ok(())
}

/// Export `HEAD` of `repo` into `dest` via `git archive --format=tar HEAD | tar -x -C dest`,
/// then carry over gitignored build outputs cleanly (up to `IGNORED_LIMIT`).
/// Returns `(short_commit, skipped_large_notes)`.
pub fn export_git_snapshot(repo: &Path, dest: &Path) -> Result<(String, Vec<String>), String> {
    fs::create_dir_all(dest).map_err(|e| format!("mkdir {}: {e}", dest.display()))?;
    let rev = run_git_ro(repo, &["rev-parse", "--short", "HEAD"])
        .filter(|o| o.status.success())
        .ok_or_else(|| format!("git rev-parse HEAD failed in {}", repo.display()))?;
    let commit = String::from_utf8_lossy(&rev.stdout).trim().to_string();

    let mut arch = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["archive", "--format=tar", "HEAD"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn git archive: {e}"))?;
    let arch_stdout = arch
        .stdout
        .take()
        .ok_or_else(|| "git archive stdout missing".to_string())?;
    let tar_status = Command::new("tar")
        .args(["-x", "-C"])
        .arg(dest)
        .stdin(Stdio::from(arch_stdout))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .map_err(|e| format!("run tar -x: {e}"))?;
    let arch_status = arch.wait().map_err(|e| format!("wait git archive: {e}"))?;
    if !arch_status.success() || !tar_status.success() {
        return Err(format!("git archive of {} failed", repo.display()));
    }

    let mut left = Vec::new();
    let mut used = 0u64;
    if let Some(ls) = run_git_ro(
        repo,
        &["ls-files", "-z", "-o", "-i", "--exclude-standard", "--directory"],
    ) {
        if ls.status.success() {
            for raw in ls.stdout.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                let Ok(rel) = std::str::from_utf8(raw) else {
                    continue;
                };
                let name = rel.trim_end_matches('/');
                if name.is_empty()
                    || Path::new(name).file_name().and_then(|n| n.to_str()) == Some("__pycache__")
                    || name.ends_with(".pyc")
                    || name.ends_with(".pyo")
                {
                    continue;
                }
                let src = repo.join(name);
                let dst = dest.join(name);
                if dst.symlink_metadata().is_ok() || src.symlink_metadata().is_err() {
                    continue;
                }
                let sz = dir_or_file_size(&src);
                if used.saturating_add(sz) > IGNORED_LIMIT {
                    left.push(format!("{name} ({} MB, ignored by git)", sz / 1_048_576));
                    continue;
                }
                used = used.saturating_add(sz);
                let _ = copy_ignored_tree(&src, &dst);
            }
        }
    }

    Ok((commit, left))
}

fn repoint_snapshot_start_files(real_root: &Path, dest: &Path, done: &[SnapshotEntry]) {
    let old = format!("{}/", real_root.to_string_lossy().trim_end_matches('/'));
    let new = format!("{}/", dest.to_string_lossy().trim_end_matches('/'));
    for entry in done {
        let top = dest.join(&entry.dir);
        if fs::symlink_metadata(&top)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true)
        {
            continue;
        }
        let mut stack = vec![top];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for ent in rd.flatten() {
                let p = ent.path();
                let Ok(m) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if m.file_type().is_symlink() {
                    continue;
                }
                if m.is_dir() {
                    stack.push(p);
                } else if m.is_file() {
                    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if fname.ends_with(".service") || fname.ends_with(".desktop") {
                        if let Ok(text) = fs::read_to_string(&p) {
                            if text.contains(&old) {
                                let mut perms = m.permissions();
                                perms.set_mode(perms.mode() | 0o200);
                                let _ = fs::set_permissions(&p, perms);
                                let _ = fs::write(&p, text.replace(&old, &new));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Build an isolated snapshot tree under `dest`: snapshotted projects get a clean `git archive HEAD`
/// export (plus gitignored build artifacts), while untouched sibling directories are symlinked.
pub fn build_snapshot_tree(
    ctx: &ShellContext,
    dest: &Path,
    chosen: &[&AppSpec],
    sources: &BTreeMap<String, PathBuf>,
    always_committed: bool,
    live_tree: bool,
) -> Result<Vec<SnapshotEntry>, String> {
    if live_tree {
        return Ok(Vec::new());
    }
    let mut target_dirs: BTreeSet<String> = chosen.iter().map(|a| a.dir.clone()).collect();
    for a in &ctx.apps {
        if a.kind == "library" {
            target_dirs.insert(a.dir.clone());
        }
    }
    for d in sources.keys() {
        target_dirs.insert(d.clone());
    }

    // Decide which directories actually need a snapshot
    let mut to_snap: BTreeMap<String, (PathBuf, usize)> = BTreeMap::new();
    for (dir, src) in sources {
        if let Some(n) = git_uncommitted_count(src) {
            to_snap.insert(dir.clone(), (src.clone(), n));
        }
    }
    for dir in &target_dirs {
        if to_snap.contains_key(dir) {
            continue;
        }
        let real = ctx.root.join(dir);
        if let Some(n) = git_uncommitted_count(&real) {
            if n > 0 || always_committed {
                to_snap.insert(dir.clone(), (real, n));
            }
        }
    }
    if to_snap.is_empty() {
        return Ok(Vec::new());
    }

    fs::create_dir_all(dest).map_err(|e| format!("mkdir {}: {e}", dest.display()))?;
    let mut done = Vec::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();

    if let Ok(rd) = fs::read_dir(&ctx.root) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names {
            seen_names.insert(name.clone());
            let dst = dest.join(&name);
            if let Some((src, n)) = to_snap.get(&name) {
                let (commit, left) = export_git_snapshot(src, &dst)?;
                done.push(SnapshotEntry {
                    dir: name,
                    commit,
                    changed: *n,
                    left,
                });
            } else {
                let _ = std::os::unix::fs::symlink(ctx.root.join(&name), &dst);
            }
        }
    }
    for (name, (src, n)) in &to_snap {
        if !seen_names.contains(name) {
            let dst = dest.join(name);
            let (commit, left) = export_git_snapshot(src, &dst)?;
            done.push(SnapshotEntry {
                dir: name.clone(),
                commit,
                changed: *n,
                left,
            });
        }
    }

    let mut manifest = String::new();
    for d in &done {
        manifest.push_str(&format!("{}\t{}\t{}\n", d.dir, d.commit, d.changed));
    }
    let _ = fs::write(dest.join(".snapshots"), manifest);
    repoint_snapshot_start_files(&ctx.root, dest, &done);
    Ok(done)
}

pub fn describe_snapshots(done: &[SnapshotEntry]) -> String {
    done.iter()
        .map(|d| {
            format!(
                "{} {} ({} uncommitted change{} left out)",
                d.dir,
                d.commit,
                d.changed,
                if d.changed == 1 { "" } else { "s" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone)]
pub struct CoreDump {
    pub pid: i32,
    pub signal: String,
    pub cmdline: String,
    pub cwd: String,
    pub time: f64,
}

#[derive(Debug, Clone)]
pub struct TestConfig {
    pub slots: usize,
    pub light: usize,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct SlotHolder {
    pub slot: i32,
    pub pid: String,
    pub keys: Vec<String>,
    pub exclusive: bool,
    pub started: f64,
    pub what: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SuiteResult {
    pub app: String,
    pub suite: String,
    pub ok: bool,
    pub rc: Option<i32>,
    pub timed_out: bool,
    pub passed: Option<usize>,
    pub failed: usize,
    pub seconds: u64,
    pub log: String,
    pub failing: Vec<String>,
    pub leftover_xvfb: Vec<i32>,
    pub broken: Vec<String>,
    pub note: String,
    pub snapshots: Vec<String>,
    pub isolation: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TestArgs {
    pub names: Vec<String>,
    pub slow: bool,
    pub force: bool,
    pub list: bool,
    pub dry_run: bool,
    pub committed: bool,
    pub live_tree: bool,
    pub orphans: bool,
    pub as_json: bool,
    pub no_static_gate: bool,
    pub trees: Vec<String>,
    pub jobs: Option<usize>,
    pub wait_min: u64,
    pub profile: Option<String>,
}

pub fn test_harness(ctx: &ShellContext) -> String {
    let req = [
        ctx.here.join("tools/test-sudo/sudo"),
        ctx.here.join("tools/test-sudo/allow.py"),
        ctx.here.join("profiles.py"),
    ];
    let missing: Vec<String> = req
        .iter()
        .filter(|p| !p.is_file())
        .map(|p| {
            p.strip_prefix(&ctx.here)
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    if missing.is_empty() {
        String::new()
    } else {
        format!(
            "the test harness is not installed (package nfua-shell-dev: {} missing)",
            missing.join(", ")
        )
    }
}

pub fn test_config(ctx: &ShellContext) -> TestConfig {
    let (mut slots, mut source) = match ctx.test_slots {
        Some(n) => (n, "apps.toml test_slots".to_string()),
        None => (
            SLOTS_DEFAULT,
            "built-in default (apps.toml has no test_slots)".to_string(),
        ),
    };
    let mut extra = match (ctx.test_slots, ctx.test_slots_light) {
        (Some(s), Some(l)) if l > s => l - s,
        _ => 0,
    };
    if let Some(env_v) = ctx.legacy_getenv("NFUA_SHELL_TEST_SLOTS") {
        if let Ok(n) = env_v.trim().parse::<usize>() {
            if n >= 1 {
                slots = n;
                source = "$NFUA_SHELL_TEST_SLOTS".to_string();
                extra = 0;
            }
        }
    }
    slots = slots.min(HEAVY_MAX);
    let light = (slots + extra).min(LIGHT_MAX).max(slots);
    TestConfig {
        slots,
        light,
        source,
    }
}

pub fn slot_dir(ctx: &ShellContext) -> PathBuf {
    ctx.cache.join("test-slots")
}

pub fn conflict_key(app: &AppSpec, suite: Option<&TestSpec>) -> String {
    if app.id == "explorer"
        || app.id == "desktop"
        || app.shares.as_deref() == Some("explorer")
        || suite.and_then(|s| s.shares.as_deref()) == Some("explorer")
    {
        "explorer+desktop".to_string()
    } else {
        app.id.clone()
    }
}

pub fn conflict_keys(app: &AppSpec, suite: Option<&TestSpec>) -> Vec<String> {
    let mut out = vec![conflict_key(app, suite)];
    if let Some(s) = suite {
        for k in &s.locks {
            out.push(k.clone());
        }
    }
    out
}

fn try_flock_ex_nb(file: &File) -> bool {
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

fn flock_ex(file: &File) {
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_EX);
    }
}

fn flock_un(file: &File) {
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

pub fn legacy_lock_held(ctx: &ShellContext) -> bool {
    let p = ctx.cache.join("test.lock");
    let Ok(f) = OpenOptions::new().create(true).append(true).open(&p) else {
        return false;
    };
    if try_flock_ex_nb(&f) {
        flock_un(&f);
        false
    } else {
        true
    }
}

pub fn slot_holders(ctx: &ShellContext) -> Vec<SlotHolder> {
    let d = slot_dir(ctx);
    let Ok(rd) = fs::read_dir(&d) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("slot-") && n.ends_with(".lock"))
        .collect();
    names.sort();

    let mut out = Vec::new();
    for n in names {
        let p = d.join(&n);
        let Ok(mut f) = OpenOptions::new().read(true).write(true).open(&p) else {
            continue;
        };
        if try_flock_ex_nb(&f) {
            flock_un(&f);
            continue;
        }
        let mut buf = String::new();
        let _ = f.seek(SeekFrom::Start(0));
        let _ = f.read_to_string(&mut buf);
        let info: JsonValue = serde_json::from_str(&buf).unwrap_or(JsonValue::Object(Default::default()));
        let num_str = &n[5..n.len() - 5];
        let slot = num_str.parse::<i32>().unwrap_or(-1);
        let pid = info
            .get("pid")
            .map(|v| match v {
                JsonValue::Number(n) => n.to_string(),
                JsonValue::String(s) => s.clone(),
                _ => "?".into(),
            })
            .unwrap_or_else(|| "?".into());
        let keys = info
            .get("keys")
            .and_then(JsonValue::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let exclusive = info
            .get("exclusive")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let started = info.get("started").and_then(JsonValue::as_f64).unwrap_or(0.0);
        let what = info
            .get("what")
            .and_then(JsonValue::as_str)
            .unwrap_or("?")
            .to_string();
        out.push(SlotHolder {
            slot,
            pid,
            keys,
            exclusive,
            started,
            what,
        });
    }
    out
}

pub fn test_running(ctx: &ShellContext) -> bool {
    !slot_holders(ctx).is_empty() || legacy_lock_held(ctx)
}

pub fn holders_text(holders: &[SlotHolder]) -> String {
    holders
        .iter()
        .map(|h| {
            let since = format_local_time(h.started as i64, "%H:%M:%S");
            format!(
                "{} (pid {}, since {}{})",
                h.what,
                h.pid,
                since,
                if h.exclusive { ", exclusive" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Debug, Clone)]
struct TicketInfo {
    first: f64,
    keys: Vec<String>,
    exclusive: bool,
    what: String,
}

fn waiting_tickets(d: &Path) -> BTreeMap<String, TicketInfo> {
    let mut out = BTreeMap::new();
    let Ok(rd) = fs::read_dir(d) else { return out };
    let now = now_epoch_f64();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("waiting-") || !name.ends_with(".json") {
            continue;
        }
        let p = e.path();
        let Ok(text) = fs::read_to_string(&p) else { continue };
        let Ok(w) = serde_json::from_str::<JsonValue>(&text) else {
            continue;
        };
        let mtime = fs::metadata(&p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let fresh = (now - mtime) < TICKET_FRESH;
        let owner = w
            .get("owner")
            .or_else(|| w.get("ppid"))
            .and_then(JsonValue::as_i64)
            .unwrap_or(0) as i32;
        if !fresh || !pid_exists(owner) {
            let _ = fs::remove_file(&p);
            continue;
        }
        let tid = w
            .get("id")
            .and_then(JsonValue::as_str)
            .map(String::from)
            .or_else(|| w.get("ppid").and_then(JsonValue::as_i64).map(|x| x.to_string()))
            .unwrap_or_default();
        let first = w
            .get("first")
            .or_else(|| w.get("since"))
            .and_then(JsonValue::as_f64)
            .unwrap_or(0.0);
        let keys = w
            .get("keys")
            .and_then(JsonValue::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let exclusive = w
            .get("exclusive")
            .and_then(JsonValue::as_bool)
            .unwrap_or(w.get("keys").is_none());
        let what = w
            .get("what")
            .and_then(JsonValue::as_str)
            .unwrap_or("?")
            .to_string();
        out.insert(
            tid,
            TicketInfo {
                first,
                keys,
                exclusive,
                what,
            },
        );
    }
    out
}

fn write_ticket(
    d: &Path,
    me: &str,
    first: f64,
    keys: &[String],
    exclusive: bool,
    what: &str,
    owner: Option<i32>,
) {
    let own = owner.unwrap_or_else(|| {
        me.parse::<i32>()
            .unwrap_or_else(|_| unsafe { libc::getppid() })
    });
    let mut sk = keys.to_vec();
    sk.sort();
    let payload = serde_json::json!({
        "id": me,
        "owner": own,
        "first": first,
        "since": now_epoch_f64(),
        "keys": sk,
        "exclusive": exclusive,
        "what": what,
    });
    let _ = fs::write(d.join(format!("waiting-{}.json", me)), payload.to_string());
}

pub fn drop_tickets(ctx: &ShellContext, pid: i32) {
    let d = slot_dir(ctx);
    let Ok(rd) = fs::read_dir(&d) else { return };
    let exact = format!("waiting-{}.json", pid);
    let pre = format!("waiting-{}.", pid);
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n == exact || (n.starts_with(&pre) && n.ends_with(".json")) {
            let _ = fs::remove_file(e.path());
        }
    }
}

pub struct ClaimedSlot {
    pub _file: File,
    pub parallel_with: Vec<String>,
}

impl Drop for ClaimedSlot {
    fn drop(&mut self) {
        flock_un(&self._file);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn claim_slot(
    ctx: &ShellContext,
    keys: &[String],
    exclusive: bool,
    what: &str,
    light: bool,
    ticket: Option<&str>,
    owner: Option<i32>,
) -> Result<ClaimedSlot, (String, &'static str)> {
    let cfg = test_config(ctx);
    let cap = if light { cfg.light } else { cfg.slots };
    let d = slot_dir(ctx);
    let _ = fs::create_dir_all(&d);
    let gate = OpenOptions::new()
        .create(true)
        .append(true)
        .open(d.join("gate"))
        .map_err(|e| (format!("cannot open gate lock: {}", e), "full"))?;
    flock_ex(&gate);

    let mut held = slot_holders(ctx);
    if legacy_lock_held(ctx) {
        held.push(SlotHolder {
            slot: -1,
            pid: "?".into(),
            keys: Vec::new(),
            exclusive: true,
            started: 0.0,
            what: "a run of the older nfua-shell (single lock)".into(),
        });
    }

    let me = ticket
        .map(String::from)
        .unwrap_or_else(|| unsafe { libc::getppid() }.to_string());
    let tickets = waiting_tickets(&d);
    let first = tickets.get(&me).map(|t| t.first).unwrap_or_else(now_epoch_f64);
    let older: Vec<&TicketInfo> = tickets
        .iter()
        .filter(|(k, t)| *k != &me && t.first < first)
        .map(|(_, t)| t)
        .collect();

    let key_set: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    let mut why: Option<String> = None;
    let mut code = "full";

    if held.iter().any(|h| h.exclusive) {
        why = Some("an exclusive run holds the machine".into());
    } else if exclusive && !held.is_empty() {
        why = Some("this suite is exclusive and waits until no other suite runs".into());
    } else {
        let clash_keys: BTreeSet<&str> = held
            .iter()
            .flat_map(|h| h.keys.iter().map(String::as_str))
            .filter(|k| key_set.contains(k))
            .collect();
        if !clash_keys.is_empty() {
            why = Some(format!(
                "the same app ({}) is being tested",
                clash_keys.into_iter().collect::<Vec<_>>().join(", ")
            ));
            code = "key";
        } else if held.len() >= cap {
            why = Some(if cap == cfg.slots {
                format!("all {} test slots are busy", cap)
            } else {
                format!(
                    "all {} test slots are busy ({} for light suites)",
                    cfg.slots, cap
                )
            });
        }
    }

    if why.is_none() && !older.is_empty() {
        let excl_older: Vec<&TicketInfo> = older.iter().copied().filter(|o| o.exclusive).collect();
        let same_older: Vec<&TicketInfo> = older
            .iter()
            .copied()
            .filter(|o| o.keys.iter().any(|k| key_set.contains(k.as_str())))
            .collect();
        let ahead: Vec<&TicketInfo> = if !excl_older.is_empty() {
            excl_older
        } else if exclusive {
            older.clone()
        } else if !same_older.is_empty() {
            same_older
        } else if held.len() + older.len() >= cap {
            older.clone()
        } else {
            Vec::new()
        };
        if !ahead.is_empty() {
            let mut sorted_ahead = ahead;
            sorted_ahead.sort_by(|a, b| a.first.total_cmp(&b.first));
            let desc: Vec<String> = sorted_ahead
                .into_iter()
                .take(4)
                .map(|o| {
                    format!(
                        "{} (waiting since {}{})",
                        o.what,
                        format_local_time(o.first as i64, "%H:%M:%S"),
                        if o.exclusive { ", exclusive" } else { "" }
                    )
                })
                .collect();
            code = "first";
            why = Some(format!("older requests go first: {}", desc.join(", ")));
        }
    }

    if let Some(w) = why {
        write_ticket(&d, &me, first, keys, exclusive, what, owner);
        let ht = holders_text(&held);
        return Err((
            format!(
                "{}: {}; running: {}",
                REFUSED,
                w,
                if ht.is_empty() { "nothing" } else { &ht }
            ),
            code,
        ));
    }

    let _ = fs::remove_file(d.join(format!("waiting-{}.json", me)));
    let taken: BTreeSet<i32> = held.iter().map(|h| h.slot).collect();
    let parallel_with: Vec<String> = held.iter().map(|h| h.what.clone()).collect();
    for n in 0..cap {
        if taken.contains(&(n as i32)) {
            continue;
        }
        let Ok(mut f) = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(d.join(format!("slot-{}.lock", n)))
        else {
            continue;
        };
        if !try_flock_ex_nb(&f) {
            continue;
        }
        let _ = f.set_len(0);
        let _ = f.seek(SeekFrom::Start(0));
        let mut sk = keys.to_vec();
        sk.sort();
        let payload = serde_json::json!({
            "pid": std::process::id(),
            "keys": sk,
            "exclusive": exclusive,
            "light": light,
            "started": now_epoch_f64(),
            "what": what,
            "parallel_with": parallel_with,
        });
        let _ = f.write_all(payload.to_string().as_bytes());
        let _ = f.flush();
        return Ok(ClaimedSlot {
            _file: f,
            parallel_with,
        });
    }
    Err((
        format!("{}: no free slot; running: {}", REFUSED, holders_text(&held)),
        "full",
    ))
}

pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b';') {
                i += 1;
            }
            if i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

pub fn parse_counts(text: &str) -> (usize, usize, bool) {
    let clean = strip_ansi(text);
    let mut rows: Vec<(usize, usize)> = Vec::new();
    let mut extra_failed = 0usize;

    let rx_checks_failed = Regex::new(r"(\d+) checks?,\s*(\d+) failed").unwrap();
    let rx_passed_failed = Regex::new(r"(\d+)(?: checks?)? passed,\s*(\d+) (?:failed|failure)").unwrap();
    let rx_slash = Regex::new(r"(\d+)\s*/\s*(\d+)(?: checks?)? passed").unwrap();
    let rx_ok_failed = Regex::new(r"(\d+) ok,\s*(\d+) failed").unwrap();
    let rx_all_ok = Regex::new(r"(\d+) checks?, ALL OK").unwrap();
    let rx_errors = Regex::new(r"(\d+) checks?(?: \([^)]*\))?, errors (\d+) ->").unwrap();

    for line in clean.lines() {
        if let Some((s, e)) = rx_checks_failed.find(line) {
            let nums = extract_two_nums(&line[s..e]);
            if let Some((tot, fail)) = nums {
                rows.push((tot.saturating_sub(fail), fail));
                continue;
            }
        }
        if let Some((s, e)) = rx_passed_failed.find(line) {
            if let Some((pass, fail)) = extract_two_nums(&line[s..e]) {
                rows.push((pass, fail));
                continue;
            }
        }
        if let Some((s, e)) = rx_slash.find(line) {
            if let Some((pass, tot)) = extract_two_nums(&line[s..e]) {
                rows.push((pass, tot.saturating_sub(pass)));
                continue;
            }
        }
        if let Some((s, e)) = rx_ok_failed.find(line) {
            if let Some((ok, fail)) = extract_two_nums(&line[s..e]) {
                rows.push((ok, fail));
                continue;
            }
        }
        if let Some((s, e)) = rx_all_ok.find(line) {
            if let Some(n) = extract_first_num(&line[s..e]) {
                rows.push((n, 0));
                continue;
            }
        }
        if let Some((s, e)) = rx_errors.find(line) {
            let m = &line[s..e];
            if let (Some(tot), Some(err)) = (
                extract_first_num(m),
                m.split_once("errors ").and_then(|(_, r)| extract_first_num(r)),
            ) {
                rows.push((tot.saturating_sub(err), err));
                continue;
            }
        }
        if let Some(pos) = line.find("errors ") {
            let rest = &line[pos + 7..];
            if rest.contains(" ->") {
                if let Some(n) = extract_first_num(rest) {
                    extra_failed = extra_failed.max(n);
                }
            }
        }
    }

    if !rows.is_empty() {
        // Use the last summary line if it looks like a grand total, else sum unique rows.
        let (p, f) = *rows.last().unwrap();
        return (p, f.max(extra_failed), true);
    }

    // Fall back to PASS / FAIL / ok lines.
    let mut pass_lines = 0usize;
    let mut fail_lines = 0usize;
    for line in clean.lines() {
        let t = line.trim_start();
        if t.starts_with("PASS ") || t.starts_with("PASS:") || t.starts_with("ok  ") {
            pass_lines += 1;
        } else if t.starts_with("FAIL ") || t.starts_with("FAIL:") {
            fail_lines += 1;
        }
    }
    if pass_lines > 0 || fail_lines > 0 {
        return (pass_lines, fail_lines.max(extra_failed), true);
    }
    (0, extra_failed, false)
}

fn extract_first_num(s: &str) -> Option<usize> {
    let digits: String = s
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn extract_two_nums(s: &str) -> Option<(usize, usize)> {
    let mut nums = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            cur.push(c);
        } else if !cur.is_empty() {
            if let Ok(v) = cur.parse::<usize>() {
                nums.push(v);
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        if let Ok(v) = cur.parse::<usize>() {
            nums.push(v);
        }
    }
    if nums.len() >= 2 {
        Some((nums[0], nums[1]))
    } else {
        None
    }
}

pub fn failing_lines(text: &str) -> Vec<String> {
    let clean = strip_ansi(text);
    let mut hits = Vec::new();
    for line in clean.lines() {
        let t = line.trim();
        if t.starts_with("FAIL")
            || t.starts_with("ERROR")
            || t.contains("AssertionError")
            || t.contains("Traceback (most recent call last):")
        {
            hits.push(t.chars().take(160).collect());
            if hits.len() >= 8 {
                break;
            }
        }
    }
    if hits.is_empty() {
        let tail: Vec<String> = clean
            .lines()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .take(4)
            .map(|l| l.trim().chars().take(160).collect())
            .collect();
        hits = tail.into_iter().rev().collect();
    }
    hits
}

pub fn output_problems(text: &str, rc: Option<i32>, timed_out: bool, need_summary: bool) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(code) = rc {
        if code != 0 && !timed_out {
            out.push(format!("exit code {}: the suite's command failed", code));
        }
    }
    let clean = strip_ansi(text);
    for (idx, line) in clean.lines().enumerate() {
        let t = line.trim();
        if t == "Traceback (most recent call last):"
            || t.starts_with("Segmentation fault")
            || t.starts_with("Fatal Python error")
            || line.contains("(core dumped)")
        {
            out.push(format!(
                "crash text in its output, line {}: {}",
                idx + 1,
                t.chars().take(120).collect::<String>()
            ));
            break;
        }
    }
    let (_, _, has_counts) = parse_counts(&clean);
    let has_all_ok = clean
        .lines()
        .any(|l| matches!(l.trim(), "ALL OK" | "all ok"));
    if need_summary && !has_counts && !has_all_ok {
        out.push(
            "no summary line (no \"N passed, M failed\" or another known style): it may have stopped part-way"
                .into(),
        );
    }
    out
}

pub fn is_deliberate_crash(cmdline: &str) -> bool {
    cmdline.contains("authproto_crash")
        || cmdline.contains("crash-dummy")
        || cmdline.contains("crash_dummy")
        || cmdline.contains("crash-standin")
        || cmdline.contains("crash_standin")
}

pub fn coredumps(since: i64, until: Option<i64>) -> Vec<CoreDump> {
    let mut argv = vec![
        "journalctl".into(),
        "--user".into(),
        "-o".into(),
        "json".into(),
        "--no-pager".into(),
        format!("MESSAGE_ID={}", COREDUMP_ID),
        "--since".into(),
        format!("@{}", since),
    ];
    if let Some(u) = until {
        argv.push("--until".into());
        argv.push(format!("@{}", u + 1));
    }
    let (_rc, out, _) = run_cmd(&argv, 15.0, None, None);
    let mut res = Vec::new();
    for line in out.lines() {
        let Ok(d) = serde_json::from_str::<JsonValue>(line) else {
            continue;
        };
        let ts = d
            .get("COREDUMP_TIMESTAMP")
            .or_else(|| d.get("__REALTIME_TIMESTAMP"))
            .and_then(|v| match v {
                JsonValue::String(s) => s.parse::<f64>().ok(),
                JsonValue::Number(n) => n.as_f64(),
                _ => None,
            })
            .unwrap_or(0.0)
            / 1e6;
        let pid = d
            .get("COREDUMP_PID")
            .and_then(|v| match v {
                JsonValue::String(s) => s.parse::<i32>().ok(),
                JsonValue::Number(n) => n.as_i64().map(|x| x as i32),
                _ => None,
            })
            .unwrap_or(0);
        let signal = d
            .get("COREDUMP_SIGNAL_NAME")
            .and_then(JsonValue::as_str)
            .unwrap_or("?")
            .to_string();
        let cmdline = d
            .get("COREDUMP_CMDLINE")
            .or_else(|| d.get("COREDUMP_COMM"))
            .and_then(JsonValue::as_str)
            .unwrap_or("?")
            .to_string();
        let cwd = d
            .get("COREDUMP_CWD")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();
        res.push(CoreDump {
            pid,
            signal,
            cmdline,
            cwd,
            time: ts,
        });
    }
    res
}

pub fn crash_project(ctx: &ShellContext, cwd: &str) -> String {
    let root_s = ctx.root.to_string_lossy();
    let cache_s = format!("{}/", ctx.cache.to_string_lossy());
    if let Some(rest) = cwd.strip_prefix(root_s.as_ref()) {
        return rest
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
    }
    if let Some(rest) = cwd.strip_prefix(&cache_s) {
        let parts: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
        if parts.len() > 2 && parts[0].starts_with("committed-") {
            return parts[2].to_string();
        }
    }
    String::new()
}

pub fn crash_text(d: &CoreDump) -> String {
    format!(
        "{} {} (pid {}, {})",
        d.signal,
        d.cmdline.chars().take(90).collect::<String>(),
        d.pid,
        format_local_time(d.time as i64, "%H:%M:%S")
    )
}

pub fn orphan_xvfb(ctx: &ShellContext) -> Vec<String> {
    let servers = user_x_servers();
    let holders = slot_holders(ctx);
    let live: BTreeSet<i32> = holders
        .iter()
        .filter_map(|h| h.pid.parse::<i32>().ok())
        .collect();
    let procs = user_procs_map();

    let mut out = Vec::new();
    for x in servers {
        if x.name != "Xvfb"
            || x.display == 0
            || ctx.keep_displays.contains(&format!(":{}", x.display))
        {
            continue;
        }
        let chain = ancestors(x.pid);
        if chain.iter().any(|p| live.contains(p)) {
            continue;
        }
        if let Some(env) = proc_env(x.pid) {
            let mark = env
                .get("NFUA_SHELL_SUITE")
                .cloned()
                .or_else(|| {
                    ctx.legacy_vals("env", "NFUA_SHELL_SUITE")
                        .into_iter()
                        .find_map(|k| env.get(&k).cloned())
                })
                .unwrap_or_default();
            if let Some(p) = mark.split('-').next().and_then(|s| s.parse::<i32>().ok()) {
                if live.contains(&p) {
                    continue;
                }
            }
        }
        let since = procs
            .get(&x.pid)
            .map(|p| format_local_time(p.started as i64, "%H:%M:%S"))
            .unwrap_or_else(|| "?".into());
        let parent = chain.first().copied();
        let pname = parent
            .and_then(|pp| procs.get(&pp).map(|p| p.name.as_str()))
            .unwrap_or("?");
        out.push(format!(
            "Xvfb pid {} (:{}, since {}, parent {} {}) belongs to no running test slot",
            x.pid,
            x.display,
            since,
            pname,
            parent.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
        ));
    }
    out
}

pub fn job_order<'a>(
    todo: &[(&'a AppSpec, &'a TestSpec)],
    jobs: usize,
) -> Vec<(&'a AppSpec, &'a TestSpec)> {
    if jobs <= 1 {
        return todo.to_vec();
    }
    let mut out: Vec<_> = todo.iter().copied().filter(|(_, t)| !t.exclusive).collect();
    out.extend(todo.iter().copied().filter(|(_, t)| t.exclusive));
    out
}

pub fn slot_plan(ctx: &ShellContext, todo: &[(&AppSpec, &TestSpec)], jobs: usize) -> i32 {
    let held = slot_holders(ctx);
    let legacy = legacy_lock_held(ctx);
    let cfg = test_config(ctx);
    println!(
        "jobs {}; test slots {} ({} with light suites), from {}",
        jobs, cfg.slots, cfg.light, cfg.source
    );
    println!(
        "{:<28} {:<18} {:>6}  WOULD WAIT NOW FOR",
        "SUITE", "SLOT KEY", "LIMIT"
    );
    for &(a, t) in todo {
        let keys = conflict_keys(a, Some(t));
        let key_s = keys.join("+");
        let mut why = Vec::new();
        if legacy {
            why.push("a run of the older nfua-shell (whole machine)".to_string());
        }
        for h in &held {
            if h.exclusive {
                why.push(format!("{} (exclusive)", h.what));
            }
        }
        if t.exclusive && !held.is_empty() {
            why.push(format!("every running suite ({}) to end", held.len()));
        }
        for h in &held {
            if !h.exclusive && h.keys.iter().any(|k| keys.contains(k)) {
                why.push(format!("{} (same key)", h.what));
            }
        }
        if why.is_empty() && held.len() >= if t.light { cfg.light } else { cfg.slots } {
            why.push("a free slot".into());
        }
        let slot_col = if t.exclusive {
            "EXCLUSIVE".to_string()
        } else if t.light {
            format!("{} (light)", key_s)
        } else {
            key_s
        };
        let wait_col = if why.is_empty() {
            "-".to_string()
        } else {
            why.join("; ").chars().take(110).collect()
        };
        println!(
            "{:<28} {:<18} {:>5}s  {}",
            format!("{}:{}", a.id, t.name),
            slot_col,
            t.timeout,
            wait_col
        );
    }
    println!("\nEach suite holds its slot only while it runs; between suites other chats' runs get theirs.");
    if jobs > 1 {
        println!(
            "With --jobs {} up to {} suites of this run go at once (never two of one app); its exclusive suites come last, each alone.",
            jobs, jobs
        );
    }
    0
}

pub fn static_gate_problems(
    ctx: &ShellContext,
    chosen: &[&AppSpec],
    tree_map: &BTreeMap<String, PathBuf>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut targets = Vec::new();
    let mut seen = BTreeSet::new();
    for &a in chosen {
        if !seen.insert(a.dir.clone()) {
            continue;
        }
        let folder = tree_map
            .get(&a.dir)
            .cloned()
            .unwrap_or_else(|| a.path.clone());
        if folder.is_dir() {
            targets.push((a.dir.clone(), folder));
        }
    }

    // 1. Python syntax check
    let mut py_files = Vec::new();
    for (d, folder) in &targets {
        for rel in licences::repo_files(folder) {
            if rel.ends_with(".py") {
                let p = folder.join(&rel);
                if p.is_file()
                    && !p.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(true)
                {
                    py_files.push((d.clone(), rel, p));
                }
            }
        }
    }
    if !py_files.is_empty() {
        let probe = "import sys\nfor line in sys.stdin:\n p = line.rstrip('\\n')\n if not p: continue\n try: compile(open(p,'rb').read(), p, 'exec', dont_inherit=True)\n except Exception as e: print(f'{p}\\t{e}')";
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.args(["-c", probe])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            // Feed the paths from a thread: with many syntax errors python fills
            // its stdout pipe while we would still be writing stdin (deadlock).
            let feeder = child.stdin.take().map(|mut stdin| {
                let paths: Vec<PathBuf> = py_files.iter().map(|(_, _, p)| p.clone()).collect();
                std::thread::spawn(move || {
                    for p in &paths {
                        if writeln!(stdin, "{}", p.display()).is_err() {
                            break;
                        }
                    }
                })
            });
            let waited = child.wait_with_output();
            if let Some(f) = feeder {
                let _ = f.join();
            }
            if let Ok(out) = waited {
                let txt = String::from_utf8_lossy(&out.stdout);
                for line in txt.lines() {
                    if let Some((path_s, err)) = line.split_once('\t') {
                        problems.push(format!("syntax: {}: {}", path_s, err));
                    }
                }
            }
        }
    }

    // 2. Personal-data hard gate via native brand scanner
    if let Ok(lib_base) = brand_library_dir(ctx) {
        if let Ok(rules) = load_brand_rules(ctx, &lib_base) {
            for r in brand_scan(&targets, &rules, false, &BTreeMap::new(), &BTreeMap::new()) {
                for p in &r.report.personal {
                    problems.push(format!(
                        "personal: {}/{}:{} ({})",
                        r.repo, p.file, p.line, p.label
                    ));
                }
            }
        }
    }

    // 3. GUI sudo -n ban
    let (bad_sudo, _, _, _) = sudo_change_findings(ctx, chosen, Some(tree_map));
    for hit in bad_sudo {
        problems.push(format!("sudo-n: {}", hit));
    }

    problems
}

pub fn run_suite(
    ctx: &ShellContext,
    app: &AppSpec,
    t: &TestSpec,
    log_dir: &Path,
    cwd: Option<&Path>,
    extra_env: Option<&BTreeMap<String, String>>,
) -> SuiteResult {
    let log_path = log_dir.join(format!("{}-{}.log", app.id, t.name));
    let t0 = Instant::now();
    let stamp = now_epoch_f64() as i64;
    let mark = format!("{}-{}-{}-{}", std::process::id(), app.id, t.name, stamp);

    let mut env_m: BTreeMap<String, String> = match extra_env {
        Some(m) => m.clone(),
        None => env::vars().collect(),
    };
    env_m.insert("NFUA_SHELL_SUITE".into(), mark.clone());
    env_m.insert(
        "NFUA_SHELL_ROOT".into(),
        ctx.root.to_string_lossy().into_owned(),
    );
    for o in ctx.legacy_vals("env", "NFUA_SHELL_SUITE") {
        env_m.insert(o, mark.clone());
    }
    let sudo_shim = ctx.here.join("tools/test-sudo");
    let root_log = log_dir.join(format!("{}-{}.root.log", app.id, t.name));
    let _ = fs::write(&root_log, "");
    let cur_path = env_m
        .get("PATH")
        .cloned()
        .unwrap_or_else(|| "/usr/bin:/bin".into());
    env_m.insert("PATH".into(), format!("{}:{}", sudo_shim.display(), cur_path));
    env_m.insert("NFUA_TEST_NO_ROOT".into(), "1".into());
    env_m.insert("NFUA_TEST_ROOT".into(), t.root.join(","));
    env_m.insert(
        "NFUA_TEST_ROOT_LOG".into(),
        root_log.to_string_lossy().into_owned(),
    );
    env_m.insert(
        "NFUA_TEST_SUDO_SHIM".into(),
        sudo_shim.to_string_lossy().into_owned(),
    );
    env_m.insert("NFUA_TEST_ANCESTOR".into(), std::process::id().to_string());

    let log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path);
    let Ok(f_out) = log_file else {
        return SuiteResult {
            app: app.id.clone(),
            suite: t.name.clone(),
            ok: false,
            rc: None,
            timed_out: false,
            passed: None,
            failed: 0,
            seconds: 0,
            log: log_path.to_string_lossy().into_owned(),
            failing: vec![format!("cannot create log file {}", log_path.display())],
            leftover_xvfb: Vec::new(),
            broken: vec!["runner: cannot create log file".into()],
            note: t.note.clone(),
            snapshots: Vec::new(),
            isolation: Vec::new(),
        };
    };
    let f_err = f_out.try_clone().unwrap();
    let run_dir = cwd.unwrap_or(&app.path);

    let mut cmd = Command::new("bash");
    cmd.args(["-c", &t.cmd])
        .current_dir(run_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(f_out))
        .stderr(Stdio::from(f_err))
        .env_clear();
    for (k, v) in &env_m {
        cmd.env(k, v);
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return SuiteResult {
                app: app.id.clone(),
                suite: t.name.clone(),
                ok: false,
                rc: None,
                timed_out: false,
                passed: None,
                failed: 0,
                seconds: 0,
                log: log_path.to_string_lossy().into_owned(),
                failing: vec![format!("nfua-shell could not run it: {}", e)],
                leftover_xvfb: Vec::new(),
                broken: vec![format!("runner: {}", e)],
                note: t.note.clone(),
                snapshots: Vec::new(),
                isolation: Vec::new(),
            };
        }
    };

    let child_pgid = child.id() as i32;
    let deadline = t0 + Duration::from_secs(t.timeout);
    let mut timed_out = false;
    let mut stopped = false;
    let rc = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code(),
            Ok(None) => {
                if interrupted() {
                    stopped = true;
                    stop_group(&mut child, child_pgid);
                    break None;
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    stop_group(&mut child, child_pgid);
                    break None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                stop_group(&mut child, child_pgid);
                break None;
            }
        }
    };

    let text = fs::read_to_string(&log_path).unwrap_or_default();
    let (passed, failed, found) = parse_counts(&text);
    let _expected_crashes = &t.expected_crashes;
    let _refused_ok = &t.root_refused_ok;
    let snapshots = if t.snapshots {
        text.lines()
            .filter(|l| {
                l.starts_with("from a snapshot: ")
                    || l.starts_with("   not copied: ")
                    || l.contains(" is a compiled program: ")
            })
            .map(String::from)
            .collect()
    } else {
        Vec::new()
    };
    let mut broken = output_problems(
        &text,
        rc,
        timed_out,
        t.summary.as_deref() != Some("pass-lines"),
    );
    if stopped {
        broken.insert(0, "stopped: nfua-shell got a stop signal (Ctrl-C / SIGTERM)".into());
    }
    let ok = !stopped && !timed_out && rc == Some(0) && failed == 0 && broken.is_empty();
    let failing = if ok { Vec::new() } else { failing_lines(&text) };
    SuiteResult {
        app: app.id.clone(),
        suite: t.name.clone(),
        ok,
        rc,
        timed_out,
        passed: if found { Some(passed) } else { None },
        failed,
        seconds: t0.elapsed().as_secs(),
        log: log_path.to_string_lossy().into_owned(),
        failing,
        leftover_xvfb: Vec::new(),
        broken,
        note: t.note.clone(),
        snapshots,
        isolation: Vec::new(),
    }
}

/// Execute up to `jobs` non-conflicting suites concurrently across `std::thread::scope` worker
/// threads while respecting `claim_slot` conflict keys and exclusive suites.
#[allow(clippy::too_many_arguments)]
pub fn execute_suites_concurrent(
    ctx: &ShellContext,
    todo: &[(&AppSpec, &TestSpec)],
    jobs: usize,
    log_dir: &Path,
    sources: &BTreeMap<String, PathBuf>,
    snapshot_root: Option<&Path>,
    snap_desc: Option<&str>,
    profile_env: Option<&PreparedProfile>,
    live_tree: bool,
    committed: bool,
    force: bool,
    initial_slot: Option<ClaimedSlot>,
) -> (Vec<SuiteResult>, Vec<(String, String)>) {
    if todo.is_empty() {
        drop(initial_slot);
        return (Vec::new(), Vec::new());
    }

    let worker_count = jobs.clamp(1, todo.len());
    type PendingSuite<'a> = (usize, &'a AppSpec, &'a TestSpec, Instant, bool);
    let pending: Mutex<VecDeque<PendingSuite<'_>>> = Mutex::new(
        todo.iter()
            .enumerate()
            .map(|(i, &(a, t))| (i, a, t, Instant::now(), false))
            .collect(),
    );
    let first_slot_mu: Mutex<Option<ClaimedSlot>> = Mutex::new(initial_slot);
    let active_workers = AtomicUsize::new(0);
    let print_mu: Mutex<()> = Mutex::new(());
    let results_mu: Mutex<Vec<(usize, SuiteResult)>> = Mutex::new(Vec::new());
    let skipped_mu: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let pid = std::process::id() as i32;
    let common_dir_name = ctx.folder_name("nfua-common", None);

    std::thread::scope(|scope| {
        for _w in 0..worker_count {
            scope.spawn(|| {
                loop {
                    // Pick the first pending suite that can immediately claim a slot.
                    if interrupted() {
                        break;
                    }
                    let claimed: Option<(usize, &AppSpec, &TestSpec, ClaimedSlot)> = {
                        let mut q = pending.lock().unwrap();
                        if q.is_empty() {
                            break;
                        }
                        let mut picked = None;
                        let mut idx_pos = 0usize;
                        let mut last_why = String::new();
                        while idx_pos < q.len() {
                            let (orig_idx, a, t, wait_start, said) = q[idx_pos];
                            let label = if let Some(prof) = profile_env {
                                format!("{} {}:{}", prof.variant.label, a.id, t.name)
                            } else {
                                format!("{}:{}", a.id, t.name)
                            };
                            if orig_idx == 0 {
                                if let Some(s) = first_slot_mu.lock().unwrap().take() {
                                    q.remove(idx_pos);
                                    picked = Some((orig_idx, a, t, s));
                                    break;
                                }
                            }
                            let keys = conflict_keys(a, Some(t));
                            let ticket = format!("{}.{}", pid, orig_idx);
                            match claim_slot(
                                ctx,
                                &keys,
                                t.exclusive,
                                &label,
                                t.light,
                                Some(&ticket),
                                Some(pid),
                            ) {
                                Ok(s) => {
                                    q.remove(idx_pos);
                                    picked = Some((orig_idx, a, t, s));
                                    break;
                                }
                                Err((why, _)) => {
                                    // Drop trial ticket when scanning further so sibling workers
                                    // are never blocked behind a suite we skipped in this pass.
                                    if q.len() > 1 {
                                        let _ = fs::remove_file(
                                            slot_dir(ctx).join(format!("waiting-{ticket}.json")),
                                        );
                                    }
                                    if wait_start.elapsed().as_secs() >= SLOT_WAIT_LIMIT {
                                        let _ = fs::remove_file(
                                            slot_dir(ctx).join(format!("waiting-{ticket}.json")),
                                        );
                                        q.remove(idx_pos);
                                        let _g = print_mu.lock().unwrap();
                                        println!(
                                            "{:<26} NOT RUN  no test slot within {} min",
                                            label,
                                            SLOT_WAIT_LIMIT / 60
                                        );
                                        skipped_mu.lock().unwrap().push((
                                            label,
                                            format!(
                                                "no test slot within {} min",
                                                SLOT_WAIT_LIMIT / 60
                                            ),
                                        ));
                                        continue;
                                    }
                                    if !said && active_workers.load(Ordering::Acquire) == 0 {
                                        let sw = why
                                            .strip_prefix(&format!("{}: ", REFUSED))
                                            .unwrap_or(&why);
                                        let _g = print_mu.lock().unwrap();
                                        println!(
                                            "{:<26} WAIT     {}",
                                            label,
                                            sw.chars().take(200).collect::<String>()
                                        );
                                        q[idx_pos].4 = true;
                                    }
                                    last_why = why;
                                    idx_pos += 1;
                                }
                            }
                        }
                        let _ = last_why;
                        picked
                    };

                    let Some((orig_idx, a, t, slot_guard)) = claimed else {
                        // Sleep briefly when sibling workers in this process are active, else standard retry
                        let _ = if active_workers.load(Ordering::Acquire) > 0 {
                            pause(Duration::from_millis(120))
                        } else {
                            pause(Duration::from_secs(SLOT_RETRY))
                        };
                        continue;
                    };

                    active_workers.fetch_add(1, Ordering::AcqRel);
                    let label = if let Some(prof) = profile_env {
                        format!("{} {}:{}", prof.variant.label, a.id, t.name)
                    } else {
                        format!("{}:{}", a.id, t.name)
                    };

                    let cwd_buf: Option<PathBuf> = if let Some(sroot) = snapshot_root {
                        let cand = sroot.join(&a.dir);
                        if cand.exists() {
                            Some(cand)
                        } else {
                            sources.get(&a.dir).cloned()
                        }
                    } else {
                        sources.get(&a.dir).cloned()
                    };

                    let mut extra_env: BTreeMap<String, String> = env::vars().collect();
                    if let Some(sroot) = snapshot_root {
                        extra_env.insert(
                            "NFUA_APPS_DIR".into(),
                            sroot.to_string_lossy().into_owned(),
                        );
                        let snap_common = sroot.join(&common_dir_name);
                        if snap_common.exists() {
                            extra_env.insert(
                                "NFUA_COMMON".into(),
                                snap_common.to_string_lossy().into_owned(),
                            );
                        }
                    } else if committed || force {
                        extra_env.insert(
                            "NFUA_COMMON".into(),
                            ctx.root
                                .join(&common_dir_name)
                                .to_string_lossy()
                                .into_owned(),
                        );
                    }
                    if live_tree && t.snapshots {
                        extra_env.insert("NFUA_SHELL_LIVE_TREE".into(), "1".into());
                    }
                    if !t.reads.is_empty() {
                        extra_env.insert("NFUA_SHELL_SUITE_READS".into(), t.reads.join(","));
                    }
                    if let Some(prof) = profile_env {
                        for (k, v) in &prof.env {
                            extra_env.insert(k.clone(), v.clone());
                        }
                        extra_env.insert(
                            "NFUA_TEST_GEOMETRY_LOG".into(),
                            log_dir
                                .join(format!("{}-{}.geometry.jsonl", a.id, t.name))
                                .to_string_lossy()
                                .into_owned(),
                        );
                    }

                    let mut r = run_suite(
                        ctx,
                        a,
                        t,
                        log_dir,
                        cwd_buf.as_deref(),
                        Some(&extra_env),
                    );
                    if let Some(desc) = snap_desc {
                        if !desc.is_empty() {
                            r.snapshots.insert(0, format!("from a snapshot: {desc}"));
                        }
                    }

                    drop(slot_guard);
                    active_workers.fetch_sub(1, Ordering::AcqRel);
                    {
                        let _g = print_mu.lock().unwrap();
                        print_suite_result(&r, &label);
                    }
                    results_mu.lock().unwrap().push((orig_idx, r));
                }
            });
        }
    });

    drop_tickets(ctx, pid);
    let mut pairs = results_mu.into_inner().unwrap();
    pairs.sort_by_key(|(idx, _)| *idx);
    let res_vec = pairs.into_iter().map(|(_, r)| r).collect();
    let skip_vec = skipped_mu.into_inner().unwrap();
    (res_vec, skip_vec)
}

pub fn cmd_test(ctx: &ShellContext, args: &TestArgs) -> Result<i32, String> {
    let why = test_harness(ctx);
    if !why.is_empty() && !args.list && !args.dry_run && !args.orphans {
        eprintln!("--test: {}", why);
        return Ok(2);
    }
    let variants: Vec<ProfileVariant> = match &args.profile {
        Some(prof) => profile_variants(prof)?,
        None => Vec::new(),
    };

    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for n in &args.names {
        let (a_part, s_part) = match n.split_once(':') {
            Some((a, s)) => (a, Some(s)),
            None => (n.as_str(), None),
        };
        let picked = ctx.pick(&[a_part.to_string()], "--test")?;
        let entry = wanted.entry(picked[0].id.clone()).or_default();
        if let Some(s) = s_part {
            if !s.is_empty() {
                entry.insert(s.to_string());
            }
        }
    }
    let chosen: Vec<&AppSpec> = if wanted.is_empty() {
        ctx.apps.iter().collect()
    } else {
        let ids: Vec<String> = wanted.keys().cloned().collect();
        ctx.pick(&ids, "--test")?
    };

    let mut todo: Vec<(&AppSpec, &TestSpec)> = Vec::new();
    for &a in &chosen {
        let only = wanted.get(&a.id);
        if let Some(set) = only {
            let known_suites: BTreeSet<&str> = a.tests.iter().map(|t| t.name.as_str()).collect();
            let unk: Vec<&str> = set
                .iter()
                .map(String::as_str)
                .filter(|s| !known_suites.contains(s))
                .collect();
            if !unk.is_empty() {
                let avail: Vec<&str> = a.tests.iter().map(|t| t.name.as_str()).collect();
                return Err(format!(
                    "{} has no suite {} (it has: {})",
                    a.id,
                    unk.join(", "),
                    if avail.is_empty() {
                        "none".to_string()
                    } else {
                        avail.join(", ")
                    }
                ));
            }
        }
        for t in &a.tests {
            let explicit = only.map(|s| !s.is_empty()).unwrap_or(false);
            if explicit && !only.unwrap().contains(&t.name) {
                continue;
            }
            if !explicit && t.slow && !args.slow {
                continue;
            }
            if wanted.is_empty()
                && a.id == "shell"
                && ctx.legacy_getenv("NFUA_SHELL_INSIDE_TEST").is_some()
            {
                continue;
            }
            todo.push((a, t));
        }
    }

    if args.orphans {
        let found = orphan_xvfb(ctx);
        if found.is_empty() {
            println!("every test Xvfb belongs to a running test slot");
        } else {
            println!("{}", found.join("\n"));
        }
        return Ok(0);
    }

    if args.list {
        for &a in &chosen {
            for t in &a.tests {
                let mut kind = if t.slow { "slow".to_string() } else { String::new() };
                let tag = if t.exclusive {
                    "excl"
                } else if t.light {
                    "light"
                } else {
                    ""
                };
                if !tag.is_empty() {
                    if !kind.is_empty() {
                        kind.push(',');
                    }
                    kind.push_str(tag);
                }
                let note_s = if t.note.is_empty() {
                    String::new()
                } else {
                    format!("  # {}", t.note)
                };
                println!(
                    "{:<22} {:<10} {:>5} s  {}{}",
                    format!("{}:{}", a.id, t.name),
                    kind,
                    t.timeout,
                    t.cmd.chars().take(90).collect::<String>(),
                    note_s
                );
            }
            if a.tests.is_empty() {
                println!(
                    "{:<22} no safe suite: {}",
                    a.id,
                    a.no_test
                        .as_deref()
                        .unwrap_or("none named in its README")
                );
            }
        }
        return Ok(0);
    }

    let mut sources: BTreeMap<String, PathBuf> = BTreeMap::new();
    if !args.trees.is_empty() {
        let mut pool = chosen.clone();
        for a in &ctx.apps {
            if a.kind == "library" && !pool.iter().any(|x| x.id == a.id) {
                pool.push(a);
            }
        }
        for p in &args.trees {
            let one = tree_sources(Path::new(p), &pool)?;
            for (d, src) in one {
                if let Some(prev) = sources.get(&d) {
                    if prev != &src {
                        return Err(format!(
                            "--tree: two worktrees of {} ({}, {}): give one",
                            d,
                            prev.display(),
                            src.display()
                        ));
                    }
                }
                sources.insert(d, src);
            }
        }
    }

    if !args.dry_run
        && !args.no_static_gate
        && env::var("NFUA_SHELL_NO_STATIC_GATE")
            .map(|v| v.is_empty())
            .unwrap_or(true)
    {
        let gate_bad = static_gate_problems(ctx, &chosen, &sources);
        if !gate_bad.is_empty() {
            eprintln!(
                "STATIC GATE FAIL ({} problem{} before launching test suites):",
                gate_bad.len(),
                if gate_bad.len() == 1 { "" } else { "s" }
            );
            for g in gate_bad.iter().take(40) {
                eprintln!("  {}", g);
            }
            return Ok(1);
        }
    }

    let cfg = test_config(ctx);
    let jobs = args.jobs.unwrap_or(cfg.slots).clamp(1, cfg.light);
    let todo = job_order(&todo, jobs);

    if args.dry_run {
        return Ok(slot_plan(ctx, &todo, jobs));
    }

    let _ = fs::create_dir_all(&ctx.cache);
    let stamp = format_local_time(now_epoch_f64() as i64, "%Y%m%d-%H%M%S");
    let mut log_dir = ctx.cache.join("test-logs").join(&stamp);
    if log_dir.exists() {
        log_dir = ctx
            .cache
            .join("test-logs")
            .join(format!("{}-{}", stamp, std::process::id()));
    }
    fs::create_dir_all(&log_dir).map_err(|e| format!("cannot create {}: {}", log_dir.display(), e))?;
    let last_link = ctx.cache.join("test-logs/last");
    if last_link.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        let _ = fs::remove_file(&last_link);
    }
    if last_link.symlink_metadata().is_err() {
        if let Some(bn) = log_dir.file_name() {
            let _ = std::os::unix::fs::symlink(bn, &last_link);
        }
    }

    install_stop_handlers();
    let mut first_slot: Option<ClaimedSlot> = None;
    if let Some(&(a0, t0)) = todo.first() {
        let keys0 = conflict_keys(a0, Some(t0));
        let what0 = format!("{}:{}", a0.id, t0.name);
        let t_wait = Instant::now();
        let mut last_said: Option<Instant> = None;
        loop {
            let ticket = if jobs > 1 {
                format!("{}.0", std::process::id())
            } else {
                std::process::id().to_string()
            };
            match claim_slot(
                ctx,
                &keys0,
                t0.exclusive,
                &what0,
                t0.light,
                Some(&ticket),
                Some(std::process::id() as i32),
            ) {
                Ok(s) => {
                    if last_said.is_some() {
                        println!(
                            "{:<26} START    after {} min in line",
                            what0,
                            t_wait.elapsed().as_secs() / 60
                        );
                    }
                    first_slot = Some(s);
                    break;
                }
                Err((why, _)) => {
                    if args.wait_min == 0 {
                        drop_tickets(ctx, std::process::id() as i32);
                        return Err(why);
                    }
                    let waited = t_wait.elapsed().as_secs();
                    if waited >= args.wait_min * 60 {
                        drop_tickets(ctx, std::process::id() as i32);
                        return Err(format!(
                            "{} (gave up after {} min in line: --wait {})",
                            why,
                            waited / 60,
                            args.wait_min
                        ));
                    }
                    if last_said
                        .map(|s| s.elapsed().as_secs() >= WAIT_SAY_EVERY)
                        .unwrap_or(true)
                    {
                        let short_why = why
                            .strip_prefix(&format!("{}: ", REFUSED))
                            .unwrap_or(&why);
                        println!(
                            "{:<26} WAIT     in line, {} of at most {} min: {}",
                            what0,
                            waited / 60,
                            args.wait_min,
                            short_why.chars().take(220).collect::<String>()
                        );
                        last_said = Some(Instant::now());
                    }
                    if !pause(Duration::from_secs(SLOT_RETRY)) {
                        drop_tickets(ctx, std::process::id() as i32);
                        return Err(format!("{}: stopped while waiting in line", what0));
                    }
                }
            }
        }
    }

    let parallel = first_slot
        .as_ref()
        .map(|s| s.parallel_with.clone())
        .unwrap_or_default();
    let par_s = if parallel.is_empty() {
        String::new()
    } else {
        format!("  (in parallel with: {})", parallel.join(", "))
    };
    println!(
        "logs: {}  (jobs {}; test slots {}, {} with light suites: {}){}\n",
        log_dir.display(),
        jobs,
        cfg.slots,
        cfg.light,
        cfg.source,
        par_s
    );

    let mut skipped: Vec<(String, String)> = Vec::new();
    for &a in &chosen {
        if a.tests.is_empty() && (wanted.contains_key(&a.id) || wanted.is_empty()) {
            skipped.push((
                a.id.clone(),
                format!(
                    "no safe suite: {}",
                    a.no_test
                        .as_deref()
                        .unwrap_or("none named in its README")
                ),
            ));
        }
    }

    // Build isolated git-archive HEAD snapshot tree unless --live-tree is set
    let snap_dir = ctx.cache.join(format!("committed-{}", std::process::id()));
    let snap_entries = build_snapshot_tree(
        ctx,
        &snap_dir,
        &chosen,
        &sources,
        args.committed,
        args.live_tree,
    )?;
    let _snap_guard = if !snap_entries.is_empty() {
        Some(TempDirGuard(snap_dir.clone()))
    } else {
        None
    };
    let snap_desc = describe_snapshots(&snap_entries);
    if !snap_entries.is_empty() {
        println!("from a snapshot: {}\n", snap_desc);
        for d in &snap_entries {
            for note in &d.left {
                println!("   not copied ({}): {}", d.dir, note);
            }
        }
    }
    let snapshot_root = if !snap_entries.is_empty() {
        Some(snap_dir.as_path())
    } else {
        None
    };

    let mut res_vec: Vec<SuiteResult> = Vec::new();
    let mut profile_rows: Vec<(String, SuiteResult)> = Vec::new();

    if variants.is_empty() {
        let (run_res, run_skip) = execute_suites_concurrent(
            ctx,
            &todo,
            jobs,
            &log_dir,
            &sources,
            snapshot_root,
            if snap_desc.is_empty() {
                None
            } else {
                Some(&snap_desc)
            },
            None,
            args.live_tree,
            args.committed,
            args.force,
            first_slot.take(),
        );
        res_vec.extend(run_res);
        skipped.extend(run_skip);
    } else {
        let prof_base = ctx.cache.join(format!("profile-{}", std::process::id()));
        let _prof_guard = TempDirGuard(prof_base.clone());
        let caller_path = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let skip_dirs = vec![ctx.here.join("tools/test-sudo")];

        for (v_idx, var) in variants.iter().enumerate() {
            if interrupted() {
                break;
            }
            let prepared = prepare_profile(var, &prof_base, &caller_path, &skip_dirs)?;
            let var_log_dir = log_dir.join(&var.label);
            let _ = fs::create_dir_all(&var_log_dir);
            println!(
                "--- profile {} (sysroot {}, screen {}) ---",
                var.label,
                prepared
                    .env
                    .get("NFUA_SYSROOT")
                    .map(String::as_str)
                    .unwrap_or("-"),
                var.screen.as_deref().unwrap_or("default")
            );
            let slot_for_run = if v_idx == 0 { first_slot.take() } else { None };
            let (run_res, run_skip) = execute_suites_concurrent(
                ctx,
                &todo,
                jobs,
                &var_log_dir,
                &sources,
                snapshot_root,
                if snap_desc.is_empty() {
                    None
                } else {
                    Some(&snap_desc)
                },
                Some(&prepared),
                args.live_tree,
                args.committed,
                args.force,
                slot_for_run,
            );
            for r in &run_res {
                profile_rows.push((var.label.clone(), r.clone()));
            }
            res_vec.extend(run_res);
            skipped.extend(run_skip);
        }
        println!("\nPROFILE REPORT (report only: it never changes a suite's verdict or the exit code)");
        for (vlabel, r) in &profile_rows {
            println!(
                "{:<14} {:<26}  {}",
                vlabel,
                format!("{}:{}", r.app, r.suite),
                if r.ok { "clean" } else { "suite FAIL" }
            );
        }
    }
    println!();
    let mut per_app: BTreeMap<String, (usize, usize, usize, usize, bool)> = BTreeMap::new();
    for r in &res_vec {
        let e = per_app.entry(r.app.clone()).or_insert((0, 0, 0, 0, false));
        e.0 += r.passed.unwrap_or(0);
        e.1 += r.failed;
        if !r.ok {
            e.2 += 1;
        }
        e.3 += 1;
        e.4 |= r.passed.is_none();
    }
    for (app_id, (pass, fail, bad, n, unk)) in &per_app {
        println!(
            "{:<18} {}  {}{} passed, {} failed  ({} suite{}{})",
            app_id,
            if *bad == 0 { "PASS" } else { "FAIL" },
            pass,
            if *unk { "+?" } else { "" },
            fail,
            n,
            if *n == 1 { "" } else { "s" },
            if *bad > 0 {
                format!(", {} not ok", bad)
            } else {
                String::new()
            }
        );
    }
    for (label, why) in &skipped {
        println!("{:<18} NOT RUN  {}", label, why);
    }
    let bad_list: Vec<&SuiteResult> = res_vec.iter().filter(|r| !r.ok).collect();
    for r in &bad_list {
        println!("not ok: {}:{}  {}", r.app, r.suite, r.log);
    }
    let orphans = orphan_xvfb(ctx);
    println!(
        "\norphan check: {}",
        if orphans.is_empty() {
            "every test Xvfb belongs to a running test slot".to_string()
        } else {
            orphans.join("; ")
        }
    );
    if interrupted() {
        println!(
            "\nSTOPPED by a signal: {} suite(s) finished or were stopped; the rest did not run",
            res_vec.len()
        );
        return Ok(130);
    }
    let brand_rows = if !res_vec.is_empty() {
        run_brand_step(ctx, &chosen, &sources)
    } else {
        Vec::new()
    };
    let tot_pass: usize = res_vec.iter().map(|r| r.passed.unwrap_or(0)).sum();
    let tot_fail: usize = res_vec.iter().map(|r| r.failed).sum();
    println!(
        "\nTOTAL: {} checks passed, {} failed; {} of {} suites ok{}",
        tot_pass,
        tot_fail,
        res_vec.len() - bad_list.len(),
        res_vec.len(),
        if skipped.is_empty() {
            String::new()
        } else {
            format!("; {} not run", skipped.len())
        }
    );
    if chosen.len() == 1 && chosen[0].id == "shell" {
        println!("(this ran only nfua-shell's own suites; all apps: nfua-shell --test)");
    }
    if args.as_json {
        let j = serde_json::json!({
            "results": res_vec,
            "skipped": skipped,
            "orphan_xvfb": orphans,
            "brand": brand_rows,
        });
        println!("{}", pretty_json_1(&j));
    }
    Ok(if bad_list.is_empty() { 0 } else { 1 })
}

fn print_suite_result(r: &SuiteResult, label: &str) {
    let counts = format!(
        "{} passed, {} failed",
        r.passed.map(|n| n.to_string()).unwrap_or_else(|| "?".into()),
        r.failed
    );
    let verdict = if r.ok {
        "PASS"
    } else if r.timed_out {
        "TIMEOUT"
    } else {
        "FAIL"
    };
    let mut extra = String::new();
    if !r.ok && !r.timed_out && r.failed == 0 {
        if let Some(rc) = r.rc.filter(|&c| c != 0) {
            extra.push_str(&format!("  (exit code {})", rc));
        } else if let Some(b) = r.broken.first() {
            extra.push_str(&format!("  ({})", b.split(':').next().unwrap_or(b)));
        }
    }
    if !r.note.is_empty() {
        extra.push_str(&format!("  [{}]", r.note));
    }
    println!(
        "{:<26} {:<7}  {:<24} {:>4} s{}",
        label, verdict, counts, r.seconds, extra
    );
    for why in &r.broken {
        println!("    WARN {}", why);
    }
    if !r.ok {
        println!("    log: {}", r.log);
        for line in &r.failing {
            println!("    | {}", line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_profile_variants_sysroot_and_tools() {
        let all = profile_variants("all").unwrap();
        let labels: Vec<&str> = all.iter().map(|v| v.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["vm", "laptop", "small@1366x768", "small@1280x800", "intel", "amd"]
        );
        assert!(profile_variants("bogus").is_err());

        let base = env::temp_dir().join(format!("nfua-shell-prof-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("fake_path")).unwrap();

        // Seed fake executables in caller PATH (including one that vm must hide)
        for bin in ["sh", "nvidia-smi", "Xvfb"] {
            let p = base.join("fake_path").join(bin);
            fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let fake_path = base.join("fake_path").to_string_lossy().into_owned();

        // 1. VM profile: hypervisor flag, no battery, nvidia-smi stripped from PATH
        let vm = prepare_profile(&all[0], &base.join("out"), &fake_path, &[]).unwrap();
        let vm_sys = PathBuf::from(&vm.env["NFUA_SYSROOT"]);
        assert!(fs::read_to_string(vm_sys.join("proc/cpuinfo"))
            .unwrap()
            .contains("hypervisor"));
        assert!(!vm_sys.join("sys/class/power_supply/BAT0/status").exists());
        let vm_bin = PathBuf::from(&vm.env["NFUA_TEST_TOOLS"]);
        assert!(vm_bin.join("sh").exists());
        assert!(!vm_bin.join("nvidia-smi").exists());

        // 2. Laptop profile: battery BAT0 Discharging + intel_backlight
        let lap = prepare_profile(&all[1], &base.join("out"), &fake_path, &[]).unwrap();
        let lap_sys = PathBuf::from(&lap.env["NFUA_SYSROOT"]);
        assert_eq!(
            fs::read_to_string(lap_sys.join("sys/class/power_supply/BAT0/status"))
                .unwrap()
                .trim(),
            "Discharging"
        );
        assert!(lap_sys.join("sys/class/backlight/intel_backlight/brightness").is_file());

        // 3. Small profile: NFUA_TEST_SCREEN + Xvfb wrapper script
        let small = prepare_profile(&all[2], &base.join("out"), &fake_path, &[]).unwrap();
        assert_eq!(small.env.get("NFUA_TEST_SCREEN").map(String::as_str), Some("1366x768"));
        assert_eq!(small.env.get("NFUA_TEST_SCALE").map(String::as_str), Some("1"));
        let xvfb_wrap = fs::read_to_string(PathBuf::from(&small.env["NFUA_TEST_TOOLS"]).join("Xvfb")).unwrap();
        assert!(xvfb_wrap.contains("size=1366x768"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_git_archive_snapshot_excludes_dirty_and_keeps_ignored_builds() {
        let base = env::temp_dir().join(format!("nfua-shell-snap-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let dest = base.join("export");
        fs::create_dir_all(repo.join("build")).unwrap();

        let git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "test@example.org")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "test@example.org")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };

        git(&["init", "-q"]);
        fs::write(repo.join(".gitignore"), "build/\n*.pyc\n").unwrap();
        fs::write(repo.join("committed.txt"), "clean-head-version\n").unwrap();
        git(&["add", ".gitignore", "committed.txt"]);
        git(&["commit", "-q", "-m", "initial"]);

        // Now dirty the working tree + add untracked WIP + add gitignored build output
        fs::write(repo.join("committed.txt"), "UNCOMMITTED-DIRTY-EDIT\n").unwrap();
        fs::write(repo.join("wip_untracked.txt"), "should not appear").unwrap();
        fs::write(repo.join("build/artifact.bin"), b"compiled-bytes").unwrap();
        assert_eq!(git_uncommitted_count(&repo), Some(2));

        let (commit, left) = export_git_snapshot(&repo, &dest).unwrap();
        assert!(!commit.is_empty());
        assert!(left.is_empty());
        assert_eq!(
            fs::read_to_string(dest.join("committed.txt")).unwrap(),
            "clean-head-version\n"
        );
        assert!(!dest.join("wip_untracked.txt").exists());
        assert_eq!(fs::read(dest.join("build/artifact.bin")).unwrap(), b"compiled-bytes");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_concurrent_jobs_runs_non_conflicting_suites_in_parallel() {
        let base = env::temp_dir().join(format!("nfua-shell-jobs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("apps");
        let here = root.join("nfua-shell");
        let cache = base.join("cache");
        let logs = base.join("logs");
        fs::create_dir_all(here.join("tools/test-sudo")).unwrap();
        fs::create_dir_all(root.join("app-a")).unwrap();
        fs::create_dir_all(root.join("app-b")).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&logs).unwrap();

        // Build minimal ShellContext with two independent apps
        let mk_app = |id: &str, dir: &str| AppSpec {
            id: id.into(),
            name: id.into(),
            dir: dir.into(),
            new_dir: dir.into(),
            old_dirs: Vec::new(),
            path: root.join(dir),
            kind: "app".into(),
            launcher: None,
            hotkeys: Vec::new(),
            autostart: Vec::new(),
            startup_items: Vec::new(),
            unit: None,
            order: 0,
            procs: Vec::new(),
            status: None,
            status_kind: String::new(),
            status_limit: None,
            status_needs: None,
            restart: None,
            switched_on_when: None,
            theme: None,
            theme_scaled: Vec::new(),
            x_events: None,
            shares: None,
            distro: false,
            not_shipped: Vec::new(),
            packaged: crate::env_paths::PackagedSpec::default(),
            derived_licence: BTreeMap::new(),
            root_licence: None,
            copyright: None,
            no_test: None,
            not_run: Vec::new(),
            tests: vec![TestSpec {
                name: "fast".into(),
                cmd: "sleep 0.35; echo '1 passed, 0 failed'".into(),
                timeout: 15,
                slow: false,
                exclusive: false,
                light: true,
                snapshots: false,
                shares: None,
                locks: Vec::new(),
                root: Vec::new(),
                root_refused_ok: Vec::new(),
                expected_crashes: Vec::new(),
                reads: Vec::new(),
                note: String::new(),
                summary: None,
            }],
        };
        let apps = vec![mk_app("appa", "app-a"), mk_app("appb", "app-b")];
        let ctx = ShellContext {
            here,
            root,
            home: base.clone(),
            cache,
            autostart_dir: base.join("autostart"),
            packaged_root: base.join("pkg"),
            system_bin: Vec::new(),
            legacy: BTreeMap::new(),
            agent_prefixes: Vec::new(),
            keep_displays: BTreeSet::new(),
            packaged_dirs: BTreeMap::new(),
            packaged_commands: BTreeMap::new(),
            packaged_launchers: BTreeMap::new(),
            packaged_autostart: BTreeMap::new(),
            test_slots: Some(3),
            test_slots_light: Some(4),
            apps,
        };

        let todo: Vec<(&AppSpec, &TestSpec)> = ctx
            .apps
            .iter()
            .map(|a| (a, &a.tests[0]))
            .collect();
        let t0 = Instant::now();
        let (res, skipped) = execute_suites_concurrent(
            &ctx,
            &todo,
            2,
            &logs,
            &BTreeMap::new(),
            None,
            None,
            None,
            true,
            false,
            false,
            None,
        );
        let elapsed = t0.elapsed();
        assert!(skipped.is_empty());
        assert_eq!(res.len(), 2);
        assert!(res.iter().all(|r| r.ok));
        // Two 350ms suites run in parallel should finish well under sequential 700ms!
        assert!(
            elapsed < Duration::from_millis(650),
            "expected concurrent execution < 650ms, took {:?}",
            elapsed
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// A stopped or timed-out suite takes its whole process group with it:
    /// background grandchildren (Xvfb, apps under test) do not outlive it.
    #[test]
    fn test_stop_group_kills_the_suite_and_its_background_children() {
        let base = std::env::temp_dir().join(format!("nfua-shell-stopgrp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let pidf = base.join("bg.pid");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &format!("sleep 30 & echo $! > '{}'; exec sleep 30", pidf.display())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let pgid = child.id() as i32;
        let t0 = Instant::now();
        let mut bg = 0i32;
        while t0.elapsed() < Duration::from_secs(5) {
            if let Some(p) = fs::read_to_string(&pidf).ok().and_then(|t| t.trim().parse::<i32>().ok()) {
                bg = p;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(bg > 1, "background pid not written");
        assert!(pause(Duration::from_millis(30)));
        stop_group(&mut child, pgid);
        assert!(t0.elapsed() < Duration::from_secs(6));
        let mut gone = false;
        for _ in 0..50 {
            // The background sleep is reparented to a subreaper / init: gone or a zombie.
            let st = fs::read_to_string(format!("/proc/{bg}/stat")).unwrap_or_default();
            let state = st.rsplit(')').next().unwrap_or("").split_whitespace().next().unwrap_or("");
            if st.is_empty() || state == "Z" {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !gone {
            unsafe {
                libc::kill(bg, libc::SIGKILL);
            }
        }
        assert!(gone, "background child {bg} survived stop_group");
        let _ = fs::remove_dir_all(&base);
    }
}
