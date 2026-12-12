//! `nfua-dispatcher` command line.

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use nfua_dispatcher::affinity::{Action, AffinityBackend, DryRunBackend, LiveBackend};
use nfua_dispatcher::classifier::{Class, Classified};
use nfua_dispatcher::config::{self, exe_key, Rule};
use nfua_dispatcher::engine::{read_cpu_sample, Role, Row, Snapshot};
use nfua_dispatcher::monitor::{self, Screen, Style};
use nfua_dispatcher::topology::{discover, SysRoots, Topology};
use nfua_dispatcher::{gate, install_signal_handlers, now_secs, sleep_interruptible, stop_requested, take_reload, Gate, Runner};

const HELP: &str = "\
nfua-dispatcher — NFUA Smart Core & CCD Dispatcher

Places games on the best CPU core group (CCD0 / large-cache CCD / performance cores),
moves background apps to the other group while a game runs, spills the game onto all
cores under sustained load, and restores everything when the game exits.

USAGE:
  nfua-dispatcher --topology [--json]            Detected CPU, core groups, L3, sched_ext
  nfua-dispatcher --plan [--json] [--simulate-game NAME] [--no-x11]
                                                 One read-only scan: what would go where
  nfua-dispatcher --daemon [--interval-ms N] [--dry-run] [--force]
                                                 Run the dispatcher loop
  nfua-dispatcher --status [--json]              Daemon status (or a live read-only preview)
  nfua-dispatcher --watch | --live [--standalone] [--active] [--force]
                                                 Live terminal cockpit (0.5 s refresh)
  nfua-dispatcher --rules [--json]               List manual rules
  nfua-dispatcher --set-rule EXE game|background|all|ignore
  nfua-dispatcher --clear-rule EXE
  nfua-dispatcher --profiles [--json]            Learned per-app profiles
  nfua-dispatcher --reset-profiles

SAFETY:
  --dry-run or NFUA_DISPATCHER_DRY_RUN=1 never changes any process. Automated agent
  sessions are dry runs unless --force is given. Only your own processes are touched;
  session, audio and window-manager processes never are.
";

struct Args {
    list: Vec<String>,
}

impl Args {
    fn has(&self, f: &str) -> bool {
        self.list.iter().any(|a| a == f)
    }
    fn value(&self, f: &str) -> Option<String> {
        let i = self.list.iter().position(|a| a == f)?;
        self.list.get(i + 1).cloned()
    }
}

fn load_topology(cfg: &config::Config) -> Topology {
    discover(&SysRoots::default(), cfg.single_ccd_reserve)
}

fn print_json<T: serde::Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into()));
}

fn read_state() -> Option<Snapshot> {
    serde_json::from_str(&fs::read_to_string(config::state_path()).ok()?).ok()
}

fn pid_is_dispatcher(pid: u32) -> bool {
    // SAFETY: signal 0 only checks existence / permission.
    if pid == 0 || unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|c| c.trim().starts_with("nfua-dispatch"))
        .unwrap_or(false)
}

fn daemon_snapshot() -> Option<Snapshot> {
    let s = read_state()?;
    if s.running && pid_is_dispatcher(s.pid) && now_secs() - s.time < 10.0 {
        Some(s)
    } else {
        None
    }
}

fn write_state(snap: &Snapshot) {
    if let Ok(text) = serde_json::to_string(snap) {
        let _ = config::write_atomic(&config::state_path(), &(text + "\n"));
    }
}

/// Exclusive daemon lock (`flock`); returns the open file to hold.
fn daemon_lock() -> io::Result<fs::File> {
    use std::os::unix::io::AsRawFd;
    let dir = config::runtime_dir();
    fs::create_dir_all(&dir)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("daemon.lock"))?;
    // SAFETY: valid descriptor.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "another dispatcher daemon is running"));
    }
    Ok(f)
}

// ------------------------------------------------------------------ commands

fn cmd_topology(a: &Args) -> ExitCode {
    let cfg = config::load_config_from(&config::config_dir());
    let t = load_topology(&cfg);
    if a.has("--json") {
        print_json(&t);
    } else {
        print!("{}", monitor::topology_text(&t, &Style::detect()));
    }
    ExitCode::SUCCESS
}

fn virtual_game(name: &str) -> Classified {
    Classified {
        pid: 0,
        ppid: 0,
        name: name.to_string(),
        key: exe_key(name),
        class: Class::Game,
        reason: "simulated (not running)".into(),
        all_cores: false,
        threads: 1,
        start: 0,
        cpu_ticks: 0,
    }
}

fn cmd_plan(a: &Args) -> ExitCode {
    let cfg = config::load_config_from(&config::config_dir());
    let topo = load_topology(&cfg);
    let profiles = config::load_profiles_from(&config::config_dir());
    // Always read-only: the dry-run backend never changes anything.
    let mut r = Runner::new(SysRoots::default(), topo, cfg, DryRunBackend::new(), profiles);
    r.use_x11 = !a.has("--no-x11");
    r.ctx.simulate = a.value("--simulate-game");
    r.prime();
    std::thread::sleep(std::time::Duration::from_millis(250));
    let mut classified = r.classify_now();
    let mut virtual_row = None;
    if let Some(sim) = &r.ctx.simulate {
        if !classified.iter().any(|c| c.class == Class::Game) {
            let v = virtual_game(sim);
            virtual_row = Some(Row {
                pid: 0,
                name: v.name.clone(),
                role: Role::Game,
                threads: 0,
                cpu_pct: 0.0,
                cpus: if r.engine.topo.has_split() { r.engine.topo.game_cpus.to_list() } else { "-".into() },
                nice: None,
                reason: v.reason.clone(),
            });
            classified.push(v);
        }
    }
    let sample = read_cpu_sample(&r.roots.proc_);
    r.engine.tick(&classified, sample, now_secs());
    let actions = r.engine.backend.take_actions();
    let mut snap = r.engine.snapshot(now_secs(), false);
    if let Some(v) = virtual_row {
        snap.games.insert(0, v);
    }
    let n_aff = actions.iter().filter(|x| matches!(x, Action::Affinity { .. })).count();
    let n_nice = actions.iter().filter(|x| matches!(x, Action::Nice { .. })).count();
    let protected: Vec<&Classified> = classified.iter().filter(|c| c.class == Class::Protected).collect();

    if a.has("--json") {
        print_json(&serde_json::json!({
            "dry_run": true,
            "snapshot": snap,
            "planned_affinity_changes": n_aff,
            "planned_nice_changes": n_nice,
            "protected": protected.iter().map(|c| serde_json::json!({"pid": c.pid, "name": c.name})).collect::<Vec<_>>(),
            "classified": classified,
        }));
        return ExitCode::SUCCESS;
    }
    let s = Style::detect();
    let mut out = monitor::cockpit(&snap, "plan · read-only", monitor::term_width(), &s);
    if let Some(i) = out.rfind("Ctrl+C") {
        out.truncate(i);
    }
    print!("{out}");
    println!(
        "{} {} affinity change(s), {} nice change(s) would be made — {}",
        s.bold("Plan:"),
        n_aff,
        n_nice,
        s.yellow("dry run, nothing changed")
    );
    let names: Vec<String> = {
        let mut v: Vec<String> = protected.iter().map(|c| c.name.clone()).collect();
        v.sort();
        v.dedup();
        v
    };
    println!("{} {} protected process(es) never touched: {}", s.bold("Protected:"), protected.len(), names.join(", "));
    if snap.mode == nfua_dispatcher::engine::Mode::Idle {
        println!("{}", s.dim("No game detected. Try --simulate-game NAME to preview."));
    }
    ExitCode::SUCCESS
}

fn run_loop<B: AffinityBackend>(mut r: Runner<B>, interval: u64, watch: bool) {
    let cfg_path = config::config_dir().join("config.json");
    let mtime = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut last_m = mtime(&cfg_path);
    r.engine.profiles_dir = Some(config::config_dir());
    r.prime();
    let mut screen = if watch { Some(Screen::enter()) } else { None };
    let style = Style::detect();
    let source = if r.engine.backend.is_live() { "standalone · LIVE" } else { "standalone · read-only preview" };
    while !stop_requested() {
        sleep_interruptible(interval);
        if stop_requested() {
            break;
        }
        let m = mtime(&cfg_path);
        if take_reload() || m != last_m {
            last_m = m;
            let c = config::load_config_from(&config::config_dir());
            r.engine.cfg = c;
            r.engine.event(now_secs(), "Config reloaded");
        }
        r.tick();
        let snap = r.engine.snapshot(now_secs(), true);
        if let Some(sc) = screen.as_mut() {
            sc.frame(&monitor::cockpit(&snap, source, monitor::term_width(), &style));
        } else {
            write_state(&snap);
        }
    }
    let now = now_secs();
    r.engine.shutdown(now);
    if screen.is_none() {
        write_state(&r.engine.snapshot(now, false));
    }
    drop(screen);
}

fn cmd_daemon(a: &Args) -> ExitCode {
    let cfg = config::load_config_from(&config::config_dir());
    let interval = a.value("--interval-ms").and_then(|v| v.parse().ok()).unwrap_or(cfg.interval_ms).clamp(100, 10_000);
    let _lock = match daemon_lock() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("nfua-dispatcher: {e}");
            return ExitCode::FAILURE;
        }
    };
    install_signal_handlers();
    let topo = load_topology(&cfg);
    let profiles = config::load_profiles_from(&config::config_dir());
    match gate(a.has("--dry-run"), a.has("--force")) {
        Gate::Live => {
            eprintln!("nfua-dispatcher: live dispatch on {} ({})", topo.badge(), topo.game_cpus.to_list());
            run_loop(Runner::new(SysRoots::default(), topo, cfg, LiveBackend::new(), profiles), interval, false);
        }
        Gate::DryRun(why) => {
            eprintln!("nfua-dispatcher: dry run ({why}); no process will be changed");
            run_loop(Runner::new(SysRoots::default(), topo, cfg, DryRunBackend::new(), profiles), interval, false);
        }
    }
    ExitCode::SUCCESS
}

fn cmd_watch(a: &Args) -> ExitCode {
    install_signal_handlers();
    let cfg = config::load_config_from(&config::config_dir());
    let interval = a.value("--interval-ms").and_then(|v| v.parse().ok()).unwrap_or(500u64).clamp(100, 10_000);
    let standalone = a.has("--standalone") || a.has("--active") || daemon_snapshot().is_none();
    if !standalone {
        let style = Style::detect();
        let mut screen = Screen::enter();
        while !stop_requested() {
            match daemon_snapshot() {
                Some(s) => screen.frame(&monitor::cockpit(&s, "daemon", monitor::term_width(), &style)),
                None => screen.frame("Dispatcher daemon stopped. Ctrl+C to quit."),
            }
            sleep_interruptible(interval);
        }
        return ExitCode::SUCCESS;
    }
    let topo = load_topology(&cfg);
    let profiles = config::load_profiles_from(&config::config_dir());
    let live = a.has("--active") && gate(a.has("--dry-run"), a.has("--force")) == Gate::Live;
    if a.has("--active") && !live {
        eprintln!("nfua-dispatcher: --active refused here (dry run gate); showing a read-only preview");
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
    if live {
        if daemon_lock().is_err() {
            eprintln!("nfua-dispatcher: a daemon is already dispatching; use plain --watch");
            return ExitCode::FAILURE;
        }
        run_loop(Runner::new(SysRoots::default(), topo, cfg, LiveBackend::new(), profiles), interval, true);
    } else {
        let mut r = Runner::new(SysRoots::default(), topo, cfg, DryRunBackend::new(), profiles);
        r.engine.profiles_dir = None;
        run_loop_preview(r, interval);
    }
    ExitCode::SUCCESS
}

/// Read-only preview never saves learned profiles.
fn run_loop_preview(mut r: Runner<DryRunBackend>, interval: u64) {
    r.prime();
    let style = Style::detect();
    let mut screen = Screen::enter();
    while !stop_requested() {
        sleep_interruptible(interval);
        if stop_requested() {
            break;
        }
        r.tick();
        let snap = r.engine.snapshot(now_secs(), true);
        screen.frame(&monitor::cockpit(&snap, "standalone · read-only preview", monitor::term_width(), &style));
    }
}

fn cmd_status(a: &Args) -> ExitCode {
    let (snap, source) = match daemon_snapshot() {
        Some(s) => (s, "daemon"),
        None => {
            let cfg = config::load_config_from(&config::config_dir());
            let topo = load_topology(&cfg);
            let mut r = Runner::new(SysRoots::default(), topo, cfg, DryRunBackend::new(), config::load_profiles_from(&config::config_dir()));
            r.prime();
            std::thread::sleep(std::time::Duration::from_millis(250));
            r.tick();
            (r.engine.snapshot(now_secs(), false), "daemon not running · read-only preview")
        }
    };
    if a.has("--json") {
        print_json(&serde_json::json!({ "source": source, "state": snap }));
    } else {
        let mut out = monitor::cockpit(&snap, source, monitor::term_width(), &Style::detect());
        if let Some(i) = out.rfind("Ctrl+C") {
            out.truncate(i);
        }
        print!("{out}");
    }
    ExitCode::SUCCESS
}

fn cmd_rules(a: &Args) -> ExitCode {
    let dir = config::config_dir();
    let mut cfg = config::load_config_from(&dir);
    if let Some(exe) = a.value("--set-rule") {
        let rule_text = a.list.iter().position(|x| x == "--set-rule").and_then(|i| a.list.get(i + 2)).cloned();
        let Some(rule) = rule_text.as_deref().and_then(Rule::parse) else {
            eprintln!("usage: nfua-dispatcher --set-rule EXE game|background|all|ignore");
            return ExitCode::FAILURE;
        };
        let key = exe_key(&exe);
        if key.is_empty() {
            eprintln!("nfua-dispatcher: empty executable name");
            return ExitCode::FAILURE;
        }
        cfg.rules.insert(key.clone(), rule);
        if let Err(e) = config::save_config_to(&dir, &cfg) {
            eprintln!("nfua-dispatcher: cannot save config: {e}");
            return ExitCode::FAILURE;
        }
        println!("{key} → {}", rule.as_str());
        return ExitCode::SUCCESS;
    }
    if let Some(exe) = a.value("--clear-rule") {
        let key = exe_key(&exe);
        if cfg.rules.remove(&key).is_none() {
            println!("no rule for {key}");
            return ExitCode::SUCCESS;
        }
        if let Err(e) = config::save_config_to(&dir, &cfg) {
            eprintln!("nfua-dispatcher: cannot save config: {e}");
            return ExitCode::FAILURE;
        }
        println!("cleared rule for {key}");
        return ExitCode::SUCCESS;
    }
    if a.has("--json") {
        print_json(&cfg.rules);
    } else if cfg.rules.is_empty() {
        println!("No manual rules. Add one: nfua-dispatcher --set-rule EXE game|background|all|ignore");
    } else {
        for (k, v) in &cfg.rules {
            println!("{k:<32} {}", v.as_str());
        }
    }
    ExitCode::SUCCESS
}

fn cmd_profiles(a: &Args) -> ExitCode {
    let dir = config::config_dir();
    if a.has("--reset-profiles") {
        let p = dir.join("profiles.json");
        match fs::remove_file(&p) {
            Ok(()) => println!("learned profiles reset"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => println!("no learned profiles"),
            Err(e) => {
                eprintln!("nfua-dispatcher: {e}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }
    let profiles = config::load_profiles_from(&dir);
    let cfg = config::load_config_from(&dir);
    if a.has("--json") {
        print_json(&profiles);
        return ExitCode::SUCCESS;
    }
    if profiles.is_empty() {
        println!("No learned profiles yet.");
        return ExitCode::SUCCESS;
    }
    println!(
        "{:<28} {:>9} {:>7} {:>8} {:>6}  {:<18} RULE",
        "EXECUTABLE", "PLAYED", "THREADS", "PEAK%", "SPILLS", "LEARNED"
    );
    for (k, p) in &profiles {
        let hint = match p.hint {
            config::Hint::PreferAllCores => "prefer_all_cores",
            config::Hint::PreferSingleCcd => "prefer_single_ccd",
        };
        let rule = cfg.rules.get(k).map(|r| r.as_str()).unwrap_or("-");
        println!(
            "{:<28} {:>8.0}s {:>7} {:>8.1} {:>6}  {:<18} {}",
            k, p.gaming_seconds, p.peak_threads, p.peak_cpu_pct, p.spill_count, hint, rule
        );
    }
    let _ = io::stdout().flush();
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let a = Args { list: std::env::args().skip(1).collect() };
    if a.list.is_empty() || a.has("--help") || a.has("-h") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if a.has("--version") {
        println!("nfua-dispatcher {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if a.has("--topology") {
        cmd_topology(&a)
    } else if a.has("--plan") {
        cmd_plan(&a)
    } else if a.has("--daemon") {
        cmd_daemon(&a)
    } else if a.has("--watch") || a.has("--live") {
        cmd_watch(&a)
    } else if a.has("--status") {
        cmd_status(&a)
    } else if a.has("--set-rule") || a.has("--clear-rule") || a.has("--rules") {
        cmd_rules(&a)
    } else if a.has("--profiles") || a.has("--reset-profiles") {
        cmd_profiles(&a)
    } else {
        eprintln!("nfua-dispatcher: unknown arguments: {}\n\n{HELP}", a.list.join(" "));
        ExitCode::from(2)
    }
}
