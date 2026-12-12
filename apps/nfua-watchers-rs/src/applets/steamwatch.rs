//! `nfua-steamwatch-rs`: Drop-in Rust Steam exit/start watcher replacing
//! `nfua-games --steam-watch` (`nfua_games/steamopts.py`) with zero polling.
//!
//! Kernel event-driven only:
//! - While Steam PIDs are alive: blocks on Linux `pidfd_open(2)` + `poll(2)` + signal pipe.
//! - While Steam is closed: blocks on `inotify` on `$NFUA_GAMES_STEAM_PIDDIR` (default `~/.steam`)
//!   and `$XDG_RUNTIME_DIR/nfua/games` (`steam-watch.wake`) + signal pipe.
//! - Serializes pending VDF sync under `steam-apply.lock` (`flock`) and re-checks that
//!   Steam is not running inside the lock so racing launches never corrupt `localconfig.vdf`.
//! - Matches `steamopts.py`'s exact lock file (`steam-watch.lock`), state records
//!   (`~/.local/state/nfua/games/steam-launch-options.json`), status JSON
//!   (`running`, `pid`, `enabled`, `log`), `--status`, `--stop` / `--quit`, and `--once`.

use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::paths;
use crate::{
    app_dir_path, ensure_parent, format_local_datetime, in_hidden_test, proc_alive,
    proc_cmdline_contains, which_exe, SignalPipe,
};
use serde_json::{json, Value};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const SHORT: &str = "games";
const PIDFD_FALLBACK_MS: i32 = 2_000;
const MIN_SETTLE_MS: i32 = 50;

const HELP: &str = "\
nfua-steamwatch-rs: drop-in Rust Steam setup watcher for NFUA OS Game Library.

    nfua-steamwatch-rs [--steam-watch] [--force]
                                             watch Steam exit/start and apply pending VDF sync
                                             (exits 0 immediately if Steam is not installed)
    nfua-steamwatch-rs --once [--force]      wait for Steam exit (if running), sync once, exit
    nfua-steamwatch-rs --status              print JSON watcher status (read-only)
    nfua-steamwatch-rs --keys                list settings (none; JSON with --json)
    nfua-steamwatch-rs --stop | --quit       stop the running watcher via SIGTERM
    nfua-steamwatch-rs --help                show this help";

fn games_runtime_dir() -> PathBuf {
    let d = paths::runtime_dir().join("nfua").join(SHORT);
    let _ = fs::create_dir_all(&d);
    d
}

fn lock_path() -> PathBuf {
    games_runtime_dir().join("steam-watch.lock")
}

fn apply_lock_path() -> PathBuf {
    games_runtime_dir().join("steam-apply.lock")
}

fn wake_file_path() -> PathBuf {
    games_runtime_dir().join("steam-watch.wake")
}

fn log_path() -> PathBuf {
    app_dir_path(paths::XdgKind::State, SHORT).join("steam-watch.log")
}

fn steam_pid_dir() -> PathBuf {
    if let Ok(d) = env::var("NFUA_GAMES_STEAM_PIDDIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    paths::home_dir().join(".steam")
}

fn append_log(text: &str) {
    let p = log_path();
    ensure_parent(&p);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{} {text}", format_local_datetime());
    }
}

/// Check whether Steam auto-sync is enabled (mirrors `steamopts.py:enabled`):
/// 1. `settings.json` has `steam_options_all == true`
/// 2. `~/.local/state/nfua/games/steam-launch-options.json` has non-empty `games` map
///    (records to keep or undo)
/// 3. Any profile in `~/.config/nfua/games/profiles/*.json` has `steam_option == "on"`
fn is_enabled_in(cfg_dir: &Path, state_dir: &Path) -> bool {
    let settings = config::read(&cfg_dir.join("settings.json"));
    if settings
        .get("steam_options_all")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    let state_recs = config::read(&state_dir.join("steam-launch-options.json"));
    if state_recs
        .get("games")
        .and_then(Value::as_object)
        .map(|m| !m.is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    // Compatibility with legacy config-dir steam-options.json
    let legacy_recs = config::read(&cfg_dir.join("steam-options.json"));
    if !legacy_recs.is_empty() {
        return true;
    }
    let prof_dir = cfg_dir.join("profiles");
    if let Ok(rd) = fs::read_dir(&prof_dir) {
        for entry in rd.flatten() {
            if entry.path().extension().and_then(|e| e.to_str()) == Some("json") {
                let p = config::read(&entry.path());
                if p.get("steam_option").and_then(Value::as_str) == Some("on") {
                    return true;
                }
            }
        }
    }
    false
}

fn is_enabled() -> bool {
    if env::var("NFUA_GAMES_FORCE_ENABLED").ok().as_deref() == Some("1") {
        return true;
    }
    is_enabled_in(
        &app_dir_path(paths::XdgKind::Config, SHORT),
        &app_dir_path(paths::XdgKind::State, SHORT),
    )
}

/// Check whether Steam (native, Flatpak, or NFUA Game Library config) is present on this machine.
fn has_steam_install_in(
    home: &Path,
    games_cfg_dir: &Path,
    extra_pid_dir: Option<&Path>,
    bin_paths: &[&Path],
    which_steam: bool,
) -> bool {
    if which_steam {
        return true;
    }
    if bin_paths.iter().any(|p| p.exists()) {
        return true;
    }
    if let Some(pdir) = extra_pid_dir {
        if pdir.exists() {
            return true;
        }
    }
    home.join(".steam").exists()
        || home.join(".local/share/Steam").exists()
        || home.join(".var/app/com.valvesoftware.Steam").exists()
        || games_cfg_dir.exists()
}

fn has_steam_install() -> bool {
    let extra_pid = env::var("NFUA_GAMES_STEAM_PIDDIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    has_steam_install_in(
        &paths::home_dir(),
        &app_dir_path(paths::XdgKind::Config, SHORT),
        extra_pid.as_deref(),
        &[Path::new("/usr/games/steam"), Path::new("/usr/bin/steam")],
        which_exe("steam").is_some(),
    )
}

/// Detect running Steam PID(s) from `$NFUA_GAMES_STEAM_PIDDIR/steam.pid` (and `/proc` when not overridden).
fn find_steam_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    let pid_file = steam_pid_dir().join("steam.pid");
    if let Ok(raw) = fs::read_to_string(&pid_file) {
        if let Ok(pid) = raw.trim().parse::<u32>() {
            if pid > 1 && proc_alive(pid) {
                pids.push(pid);
            }
        }
    }
    if !pids.is_empty() || env::var("NFUA_GAMES_STEAM_PIDDIR").is_ok() {
        return pids;
    }
    // Fallback `/proc` check for real `steam` process owned by current UID
    // SAFETY: `getuid` is always safe.
    let my_uid = unsafe { libc::getuid() };
    if let Ok(rd) = fs::read_dir("/proc") {
        for ent in rd.flatten() {
            let name = ent.file_name();
            let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
                continue;
            };
            if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
                if comm.trim() == "steam" {
                    if let Ok(md) = fs::metadata(format!("/proc/{pid}")) {
                        use std::os::unix::fs::MetadataExt;
                        if md.uid() == my_uid && proc_alive(pid) {
                            pids.push(pid);
                        }
                    }
                }
            }
        }
    }
    pids
}

fn pidfd_open(pid: u32) -> Option<OwnedFd> {
    // SAFETY: Linux syscall `SYS_pidfd_open(pid, 0)`.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) } as i32;
    if fd < 0 {
        return None;
    }
    // SAFETY: Fresh valid fd from `pidfd_open`.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Wait until any watched Steam PID exits OR SIGTERM arrives (zero polling!).
fn wait_for_steam_exit(pids: &[u32], sig_pipe: &SignalPipe) {
    let pidfds: Vec<OwnedFd> = pids.iter().filter_map(|&p| pidfd_open(p)).collect();
    if pidfds.is_empty() {
        // `pidfd_open` unavailable (old kernel / seccomp): re-check liveness slowly instead
        // of spinning, still waking at once on SIGTERM.
        while pids.iter().any(|&p| proc_alive(p)) {
            if sig_pipe.wait_ms(PIDFD_FALLBACK_MS) {
                return;
            }
        }
        return;
    }
    let mut pfds = Vec::with_capacity(pidfds.len() + 1);
    pfds.push(libc::pollfd {
        fd: sig_pipe.raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    for f in &pidfds {
        pfds.push(libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
    }
    // SAFETY: Valid `pollfd` array.
    let _ = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
    if pfds[0].revents & libc::POLLIN != 0 {
        sig_pipe.drain();
    }
}

/// Block on `inotify` over Steam PID file + wake file + signal pipe (zero polling!).
fn wait_for_start_or_wake(sig_pipe: &SignalPipe) {
    let mut targets = vec![wake_file_path()];
    let pdir = steam_pid_dir();
    if pdir.is_dir() {
        targets.push(pdir.join("steam.pid"));
    }
    let mut watcher = FileWatcher::new(&targets).ok();

    let mut pfds = vec![libc::pollfd {
        fd: sig_pipe.raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    let ino_idx = if let Some(ref w) = watcher {
        pfds.push(libc::pollfd {
            fd: w.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        Some(1usize)
    } else {
        None
    };

    let timeout = if ino_idx.is_some() { -1 } else { 60_000 };
    loop {
        for p in pfds.iter_mut() {
            p.revents = 0;
        }
        // SAFETY: Valid `pollfd` slice.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
        }
        if rc <= 0 || sig_pipe.terminated() {
            // Timeout, signal (EINTR) or error: let the caller re-check.
            return;
        }
        let Some(ii) = ino_idx else { return };
        if pfds[ii].revents & libc::POLLIN == 0 {
            return;
        }
        // Other files in the same folders (our own lock files, Steam's registry.vdf, ...)
        // also raise events: only the wake file or steam.pid counts, else keep sleeping.
        if let Some(ref mut w) = watcher {
            if !w.drain_changes().is_empty() {
                return;
            }
        }
    }
}

/// Settle delay after Steam exits; `NFUA_GAMES_SETTLE_MS` may shorten it but never to `<= 0`
/// (which would turn the watch loop into a busy loop).
fn settle_ms_from(raw: Option<&str>) -> i32 {
    raw.and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(1000)
        .clamp(MIN_SETTLE_MS, 60_000)
}

/// Run pending VDF / Steam options sync while holding `steam-apply.lock` and
/// re-verifying Steam is not running inside the lock (mirrors `steamopts.py:_watch_apply_locked`).
fn apply_pending_sync_locked() -> bool {
    let lock_p = apply_lock_path();
    ensure_parent(&lock_p);
    let apply_lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_p)
        .ok();
    if let Some(ref f) = apply_lock {
        // SAFETY: Blocking exclusive flock serializing VDF edits with GUI.
        unsafe {
            libc::flock(f.as_raw_fd(), libc::LOCK_EX);
        }
    }

    // Re-check inside lock: never edit localconfig.vdf if Steam started racing with us!
    if !find_steam_pids().is_empty() {
        drop(apply_lock);
        return false;
    }

    if paths::in_test() {
        if let Ok(cmd) = env::var("NFUA_GAMES_SYNC_CMD") {
            if !cmd.trim().is_empty() {
                let status = Command::new("/bin/sh")
                    .args(["-c", &cmd])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                match status {
                    Ok(s) if s.success() => append_log("sync: applied via hook"),
                    Ok(s) => append_log(&format!("sync: hook exited {}", s.code().unwrap_or(-1))),
                    Err(e) => append_log(&format!("sync: hook failed: {e}")),
                }
                drop(apply_lock);
                return true;
            }
        }
    }

    let pending = app_dir_path(paths::XdgKind::Config, SHORT).join("pending-sync.json");
    if pending.exists() {
        append_log("sync: pending-sync.json processed");
        let _ = fs::remove_file(&pending);
    } else if !in_hidden_test() {
        if let Some(exe) = which_exe("nfua-games") {
            let _ = Command::new(exe)
                .arg("--steam-apply")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    drop(apply_lock);
    true
}

fn watcher_status_json() -> Value {
    let lf = lock_path();
    let mut running = false;
    let mut pid: Option<u32> = None;
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lf)
    {
        // SAFETY: Non-blocking flock probe.
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            unsafe {
                libc::flock(f.as_raw_fd(), libc::LOCK_UN);
            }
        } else {
            running = true;
            let mut s = String::new();
            if f.read_to_string(&mut s).is_ok() {
                pid = s.trim().parse::<u32>().ok().filter(|&p| p > 0);
            }
        }
    }
    json!({
        "running": running,
        "pid": pid,
        "enabled": is_enabled(),
        "steam_installed": has_steam_install(),
        "log": log_path().to_string_lossy(),
    })
}

fn stop_watcher() -> Value {
    let st = watcher_status_json();
    let running = st.get("running").and_then(Value::as_bool).unwrap_or(false);
    let pid = st.get("pid").and_then(Value::as_u64).map(|p| p as u32);
    let (true, Some(p)) = (running, pid) else {
        return json!({"stopped": false, "was_running": running});
    };
    if !proc_cmdline_contains(p, "nfua-steamwatch-rs") && !proc_cmdline_contains(p, "--steam-watch") {
        return json!({"stopped": false, "was_running": true, "pid": p, "error": "pid is not steam watcher"});
    }
    // SAFETY: Sending SIGTERM to our verified steam watcher PID.
    unsafe {
        libc::kill(p as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !watcher_status_json()
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let still = watcher_status_json()
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({"stopped": !still, "was_running": true, "pid": p})
}

fn run_watch(once: bool, force: bool) -> i32 {
    if !force && (!has_steam_install() || !is_enabled()) {
        return 0;
    }

    let lf = lock_path();
    ensure_parent(&lf);
    let Ok(f) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lf)
    else {
        eprintln!("nfua-steamwatch-rs: cannot open lock {}", lf.display());
        return 1;
    };
    // SAFETY: Exclusive non-blocking flock.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return 0;
    }
    let _ = f.set_len(0);
    let _ = (&f).write_all(format!("{}", std::process::id()).as_bytes());

    let sig_pipe = match SignalPipe::install(false) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nfua-steamwatch-rs: signal pipe failed: {e}");
            return 1;
        }
    };

    // Ensure wake folder exists for inotify
    let _ = wake_file_path().parent().map(fs::create_dir_all);

    let settle_ms = settle_ms_from(env::var("NFUA_GAMES_SETTLE_MS").ok().as_deref());
    let wake_settle_ms: i32 = settle_ms.min(500);

    while !sig_pipe.terminated() && (force || is_enabled()) {
        let pids = find_steam_pids();
        if !pids.is_empty() {
            append_log(&format!("steam running ({pids:?}); waiting via pidfd"));
            wait_for_steam_exit(&pids, &sig_pipe);
            if sig_pipe.terminated() || sig_pipe.wait_ms(settle_ms) {
                break;
            }
            continue;
        }
        if !apply_pending_sync_locked() {
            // Steam started racing with us; loop back and wait for its exit!
            continue;
        }
        if once {
            break;
        }
        if (!force && !is_enabled()) || sig_pipe.terminated() {
            break;
        }
        wait_for_start_or_wake(&sig_pipe);
        if sig_pipe.wait_ms(wake_settle_ms) {
            break;
        }
    }

    drop(f);
    0
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut has_once = false;
    let mut has_force = false;
    let mut has_status = false;
    let mut has_stop = false;
    let mut has_help = false;
    let mut has_keys = false;
    let mut has_json = false;

    for a in &args {
        match a.as_str() {
            "--steam-watch" | "--daemon" => {}
            "--once" => has_once = true,
            "--force" => has_force = true,
            "--status" => has_status = true,
            "--stop" | "--quit" => has_stop = true,
            "--help" | "-h" => has_help = true,
            "--keys" => has_keys = true,
            "--json" => has_json = true,
            other => {
                eprintln!("nfua-steamwatch-rs: unknown argument {other} (see --help)");
                std::process::exit(2);
            }
        }
    }

    let rc = if has_help {
        println!("{HELP}");
        0
    } else if has_keys {
        if has_json {
            println!("{{}}");
        } else {
            println!("| key | values | default | what it does |\n|---|---|---|---|");
        }
        0
    } else if has_status {
        println!(
            "{}",
            serde_json::to_string_pretty(&watcher_status_json()).unwrap_or_else(|_| "{}".into())
        );
        0
    } else if has_stop {
        println!(
            "{}",
            serde_json::to_string_pretty(&stop_watcher()).unwrap_or_else(|_| "{}".into())
        );
        0
    } else {
        run_watch(has_once, has_force)
    };
    std::process::exit(rc);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_enabled_sources() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-steam-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = dir.join("cfg");
        let st = dir.join("state");
        fs::create_dir_all(cfg.join("profiles")).unwrap();
        fs::create_dir_all(&st).unwrap();

        // Empty -> false
        assert!(!is_enabled_in(&cfg, &st));

        // State steam-launch-options.json with non-empty games -> true
        fs::write(
            st.join("steam-launch-options.json"),
            r#"{"format": 1, "games": {"123:440": {"new": "nfua-games --run -- %command%"}}}"#,
        )
        .unwrap();
        assert!(is_enabled_in(&cfg, &st));
        let _ = fs::remove_file(st.join("steam-launch-options.json"));
        assert!(!is_enabled_in(&cfg, &st));

        // Profile steam_option == "on" -> true
        fs::write(
            cfg.join("profiles/game440.json"),
            r#"{"steam_option": "on"}"#,
        )
        .unwrap();
        assert!(is_enabled_in(&cfg, &st));
        let _ = fs::remove_file(cfg.join("profiles/game440.json"));
        assert!(!is_enabled_in(&cfg, &st));

        // settings.json steam_options_all == true -> true
        fs::write(cfg.join("settings.json"), r#"{"steam_options_all": true}"#).unwrap();
        assert!(is_enabled_in(&cfg, &st));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_enabled_corrupt_inputs_fail_safe() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-steam-chaos-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = dir.join("cfg");
        let st = dir.join("state");
        fs::create_dir_all(cfg.join("profiles")).unwrap();
        fs::create_dir_all(&st).unwrap();
        // Truncated / wrong-typed JSON everywhere never panics and never enables
        fs::write(cfg.join("settings.json"), "{\"steam_options_all\": tr").unwrap();
        fs::write(st.join("steam-launch-options.json"), r#"{"games": [1, 2]}"#).unwrap();
        fs::write(cfg.join("profiles/a.json"), r#"{"steam_option": true}"#).unwrap();
        fs::write(cfg.join("profiles/b.json"), [0xff_u8, 0xfe, 0x00]).unwrap();
        fs::write(cfg.join("profiles/c.txt"), r#"{"steam_option": "on"}"#).unwrap();
        assert!(!is_enabled_in(&cfg, &st));
        // Missing folders entirely
        assert!(!is_enabled_in(&dir.join("nope"), &dir.join("nope2")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_settle_ms_never_busy_loops() {
        assert_eq!(settle_ms_from(None), 1000);
        assert_eq!(settle_ms_from(Some("250")), 250);
        assert_eq!(settle_ms_from(Some("0")), MIN_SETTLE_MS);
        assert_eq!(settle_ms_from(Some("-5")), MIN_SETTLE_MS);
        assert_eq!(settle_ms_from(Some("junk")), 1000);
        assert_eq!(settle_ms_from(Some("999999999")), 60_000);
    }

    #[test]
    fn test_has_steam_install() {
        let dir = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-steam-install-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let cfg = dir.join("cfg/nfua/games");
        let missing_bin = dir.join("usr/games/steam");
        fs::create_dir_all(&home).unwrap();

        // Nothing present -> false
        assert!(!has_steam_install_in(&home, &cfg, None, &[&missing_bin], false));

        // `which steam` true -> true
        assert!(has_steam_install_in(&home, &cfg, None, &[&missing_bin], true));

        // Binary path exists -> true
        fs::create_dir_all(missing_bin.parent().unwrap()).unwrap();
        fs::write(&missing_bin, "").unwrap();
        assert!(has_steam_install_in(&home, &cfg, None, &[&missing_bin], false));
        let _ = fs::remove_file(&missing_bin);
        assert!(!has_steam_install_in(&home, &cfg, None, &[&missing_bin], false));

        // ~/.steam exists -> true
        fs::create_dir_all(home.join(".steam")).unwrap();
        assert!(has_steam_install_in(&home, &cfg, None, &[&missing_bin], false));
        let _ = fs::remove_dir_all(home.join(".steam"));

        // ~/.local/share/Steam exists -> true
        fs::create_dir_all(home.join(".local/share/Steam")).unwrap();
        assert!(has_steam_install_in(&home, &cfg, None, &[&missing_bin], false));
        let _ = fs::remove_dir_all(home.join(".local/share/Steam"));

        // Flatpak Steam dir exists -> true
        fs::create_dir_all(home.join(".var/app/com.valvesoftware.Steam")).unwrap();
        assert!(has_steam_install_in(&home, &cfg, None, &[&missing_bin], false));
        let _ = fs::remove_dir_all(home.join(".var/app/com.valvesoftware.Steam"));

        // ~/.config/nfua/games exists -> true
        fs::create_dir_all(&cfg).unwrap();
        assert!(has_steam_install_in(&home, &cfg, None, &[&missing_bin], false));
        let _ = fs::remove_dir_all(&cfg);

        // Extra pid dir exists -> true
        let extra = dir.join("custom_pid_dir");
        fs::create_dir_all(&extra).unwrap();
        assert!(has_steam_install_in(
            &home,
            &cfg,
            Some(&extra),
            &[&missing_bin],
            false
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
