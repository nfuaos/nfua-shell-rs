//! `nfua-hud-ctl` — command line control for the NFUA HUD Vulkan layer.
//!
//! Commands (targets: `--pid N` / `--proc NAME`; default = the most active game, or every
//! running game for show/hide/toggle):
//!   nfua-hud-ctl status
//!   nfua-hud-ctl toggle | show | hide | ping
//!   nfua-hud-ctl vsync <auto|off|mailbox|on|adaptive|next>
//!   nfua-hud-ctl preset [minimal|minimalist|horizontal|compact|esports|full|next]
//!   nfua-hud-ctl pos <tl|tc|tr|bl|bc|br>
//!   nfua-hud-ctl limit <FPS|0>
//!   nfua-hud-ctl zoom-in | zoom-out | zoom-reset | zoom <PCT>
//!   nfua-hud-ctl reload | config | version
//!   nfua-hud-ctl record [SECS] [--out DIR] [--tag NAME] [--no-wait]
//!   nfua-hud-ctl record-toggle [SECS] [--out DIR] [--tag NAME]
//!   nfua-hud-ctl stop

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use nfua_hud::config::{default_config_path, snap_zoom, HudConfig, HudPosition, HudPreset, VsyncMode, ZOOM_STEPS};
use nfua_hud::ipc::{self, LiveEntry, Target};
use nfua_hud::telemetry::default_logs_dir;

/// Exact build marker checked by `scripts/install-hud.sh` in this very binary.
#[used]
static BUILD_MARK: &str = concat!("NFUA_HUD_BUILD=", env!("NFUA_HUD_BUILD"), "\0");

fn usage() {
    eprintln!(
        "Usage:\n  \
         nfua-hud-ctl status\n  \
         nfua-hud-ctl toggle | show | hide | ping        [--pid N | --proc NAME]\n  \
         nfua-hud-ctl vsync <auto|off|mailbox|on|adaptive|next>\n  \
         nfua-hud-ctl preset [minimal|minimalist|horizontal|compact|esports|full|next]\n  \
         nfua-hud-ctl pos <tl|tc|tr|bl|bc|br>\n  \
         nfua-hud-ctl limit <FPS|0>\n  \
         nfua-hud-ctl zoom-in | zoom-out | zoom-reset | zoom <PCT>\n  \
         nfua-hud-ctl reload | config | version\n  \
         nfua-hud-ctl record [SECS] [--out DIR] [--tag NAME] [--no-wait] [--pid N | --proc NAME]\n  \
         nfua-hud-ctl record-toggle [SECS] [--out DIR] [--tag NAME] [--pid N | --proc NAME]\n  \
         nfua-hud-ctl stop                                [--pid N | --proc NAME]"
    );
}

fn cache() -> Option<PathBuf> {
    let c = ipc::verified_cache_dir();
    if c.is_none() {
        eprintln!("nfua-hud-ctl: the HUD cache directory is not a private directory owned by you; refusing IPC");
    }
    c
}

/// `--pid N` / `--proc NAME` out of `args` (removed), else `default`.
fn take_target(args: &mut Vec<String>, default: Target) -> Result<Target, String> {
    let mut t = default;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pid" | "--proc" => {
                let flag = args.remove(i);
                if i >= args.len() {
                    return Err(format!("{flag} needs a value"));
                }
                let v = args.remove(i);
                t = if flag == "--pid" {
                    Target::Pid(v.parse().map_err(|_| format!("invalid pid '{v}'"))?)
                } else {
                    Target::Proc(v)
                };
            }
            _ => i += 1,
        }
    }
    Ok(t)
}

fn no_game() -> ExitCode {
    eprintln!(
        "nfua-hud-ctl: no running NFUA_HUD=1 Vulkan game found.\n\
         Launch the game with: DISABLE_MANGOHUD=1 NFUA_HUD=1 %command%"
    );
    ExitCode::FAILURE
}

fn label(e: &LiveEntry) -> String {
    format!("{} (pid {})", e.proc_name, e.pid)
}

fn cmd_status() -> ExitCode {
    let Some(cache) = cache() else { return ExitCode::FAILURE };
    let live = ipc::list_live(&cache);
    let online: Vec<&LiveEntry> = live.iter().filter(|e| e.online()).collect();
    if online.is_empty() {
        println!("IDLE (no running NFUA_HUD=1 Vulkan game)");
    }
    let primary = ipc::most_active(&live).map(|e| e.pid);
    for e in &online {
        let mark = if Some(e.pid) == primary { "*" } else { " " };
        let note = if e.idle_hidden() { " (hidden, idle: heartbeat only on change)" } else { "" };
        println!("{mark} {} age={}s{note}", e.raw, e.age_s);
    }
    for e in live.iter().filter(|e| !e.online()) {
        println!("  {} (pid {}): {}", e.proc_name, e.pid, e.state);
    }
    if let Some((pid, st, age)) = ipc::newest_status(&cache) {
        println!("LAST (pid {pid}, {age}s ago): {st}");
    }
    ExitCode::SUCCESS
}

/// Show / hide / toggle. Toggle is resolved HERE into an explicit show or hide (from the most
/// active game's state), then sent to every selected game, so all games end up the same.
fn cmd_visibility(action: &str, mut args: Vec<String>) -> ExitCode {
    let Some(cache) = cache() else { return ExitCode::FAILURE };
    let target = match take_target(&mut args, Target::All) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nfua-hud-ctl: {e}");
            return ExitCode::from(2);
        }
    };
    let entries = ipc::list_live(&cache);
    let selected = ipc::select(&entries, &target);
    if selected.is_empty() {
        return no_game();
    }
    let explicit = match action {
        "toggle" => {
            let primary = ipc::most_active(&entries)
                .filter(|p| selected.iter().any(|s| s.pid == p.pid))
                .unwrap_or(selected[0]);
            if primary.hud {
                "hide"
            } else {
                "show"
            }
        }
        other => other,
    };
    let mut ok = 0;
    for e in &selected {
        match ipc::send_cmd(&cache, e.pid, explicit, "-", "-", "-") {
            Ok(_) => ok += 1,
            Err(err) => eprintln!("nfua-hud-ctl: {}: {err}", label(e)),
        }
    }
    println!("{} -> {ok}/{} game(s)", explicit.to_ascii_uppercase(), selected.len());
    if ok > 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn cmd_ping(mut args: Vec<String>) -> ExitCode {
    let Some(cache) = cache() else { return ExitCode::FAILURE };
    let target = take_target(&mut args, Target::All).unwrap_or(Target::All);
    let entries = ipc::list_live(&cache);
    let sel: Vec<LiveEntry> = ipc::select(&entries, &target).into_iter().cloned().collect();
    if sel.is_empty() {
        return no_game();
    }
    let fresh = ipc::ping_all(&cache, &sel, Duration::from_millis(500));
    for e in fresh.iter().filter(|e| sel.iter().any(|s| s.pid == e.pid)) {
        println!("{} fps={:.1} hud={} vsync={}->{}", label(e), e.fps, u8::from(e.hud), e.vsync, e.vsync_active);
    }
    ExitCode::SUCCESS
}

/// Apply one config change under the config lock; running games pick it up live.
fn update_config(what: &str, f: impl FnOnce(&mut HudConfig)) -> Option<HudConfig> {
    match HudConfig::update_locked(&default_config_path(), f) {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("nfua-hud-ctl: failed to save config ({what}): {e}");
            None
        }
    }
}

fn cmd_vsync(arg: Option<&str>) -> ExitCode {
    let next = arg == Some("next");
    let parsed = arg.and_then(VsyncMode::parse_name);
    if !next && parsed.is_none() {
        eprintln!("nfua-hud-ctl: vsync requires one of auto|off|mailbox|on|adaptive|next");
        return ExitCode::from(2);
    }
    let Some(c) = update_config("vsync", |c| c.vsync = if next { c.vsync.next() } else { parsed.unwrap_or(c.vsync) }) else {
        return ExitCode::FAILURE;
    };
    println!("VSYNC -> {} (running games recreate their swapchain only if the mode changes)", c.vsync.as_str());
    ExitCode::SUCCESS
}

fn cmd_preset(arg: Option<&str>) -> ExitCode {
    let parsed = match arg {
        None | Some("next") => None,
        Some(name) => match HudPreset::parse_name(name) {
            Some(p) => Some(p),
            None => {
                eprintln!("nfua-hud-ctl: unknown preset '{name}' (use minimal|minimalist|horizontal|compact|esports|full|next)");
                return ExitCode::from(2);
            }
        },
    };
    let Some(c) = update_config("preset", |c| {
        let p = parsed.unwrap_or_else(|| c.preset.next());
        c.apply_preset(p);
    }) else {
        return ExitCode::FAILURE;
    };
    println!("PRESET -> {}", c.preset.as_str());
    ExitCode::SUCCESS
}

fn cmd_pos(arg: Option<&str>) -> ExitCode {
    let Some(pos) = arg.and_then(HudPosition::parse_name) else {
        eprintln!("nfua-hud-ctl: pos requires one of tl|tc|tr|bl|bc|br");
        return ExitCode::from(2);
    };
    let Some(c) = update_config("position", |c| c.position = pos) else {
        return ExitCode::FAILURE;
    };
    println!("POSITION -> {}", c.position.as_str());
    ExitCode::SUCCESS
}

fn cmd_limit(arg: Option<&str>) -> ExitCode {
    let Some(val) = arg.and_then(|a| a.parse::<u32>().ok()) else {
        eprintln!("nfua-hud-ctl: limit requires an FPS number (0 = unlimited)");
        return ExitCode::from(2);
    };
    let lim = if val == 0 { 0 } else { val.clamp(24, 1000) };
    let Some(c) = update_config("fps limit", |c| c.fps_limit = lim) else {
        return ExitCode::FAILURE;
    };
    println!("FPS LIMIT -> {}", if c.fps_limit == 0 { "unlimited".to_string() } else { c.fps_limit.to_string() });
    ExitCode::SUCCESS
}

fn cmd_zoom(action: &str, arg: Option<&str>) -> ExitCode {
    let pct = match (action, arg) {
        ("zoom", Some(a)) => match a.trim_end_matches('%').parse::<u32>() {
            Ok(n) => Some(snap_zoom(n)),
            Err(_) => {
                eprintln!("nfua-hud-ctl: zoom requires a percentage ({ZOOM_STEPS:?})");
                return ExitCode::from(2);
            }
        },
        ("zoom", None) => {
            eprintln!("nfua-hud-ctl: zoom requires a percentage ({ZOOM_STEPS:?})");
            return ExitCode::from(2);
        }
        _ => None,
    };
    let mut moved = true;
    let Some(c) = update_config("zoom", |c| {
        moved = match (action, pct) {
            ("zoom-in", _) => c.zoom_in(),
            ("zoom-out", _) => c.zoom_out(),
            ("zoom-reset", _) => c.zoom_reset(),
            (_, Some(p)) => {
                let changed = c.zoom_pct != p;
                c.zoom_pct = p;
                changed
            }
            _ => false,
        };
    }) else {
        return ExitCode::FAILURE;
    };
    println!("ZOOM -> {}%{}", c.zoom_pct, if moved { "" } else { " (limit)" });
    ExitCode::SUCCESS
}

fn cmd_reload() -> ExitCode {
    let Some(cache) = cache() else { return ExitCode::FAILURE };
    let entries = ipc::list_live(&cache);
    let n = ipc::select(&entries, &Target::All)
        .iter()
        .filter(|e| ipc::send_cmd(&cache, e.pid, "reload", "-", "-", "-").is_ok())
        .count();
    println!("RELOAD sent to {n} game(s)");
    ExitCode::SUCCESS
}

fn cmd_config() -> ExitCode {
    let path = default_config_path();
    let cfg = HudConfig::load_from(&path);
    println!("# {}", display_home(&path));
    print!("{}", cfg.to_conf_string());
    ExitCode::SUCCESS
}

/// `~/...` for paths under `$HOME` (never print the login name).
fn display_home(p: &Path) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if let Ok(rest) = p.strip_prefix(home.trim()) {
            return format!("~/{}", rest.display());
        }
    }
    p.display().to_string()
}

fn resolve_one(cache: &Path, target: &Target) -> Option<LiveEntry> {
    ipc::resolve_targets(cache, target).into_iter().next()
}

fn cmd_stop(mut args: Vec<String>) -> ExitCode {
    let Some(cache) = cache() else { return ExitCode::FAILURE };
    let target = take_target(&mut args, Target::Auto).unwrap_or(Target::Auto);
    let entries = ipc::list_live(&cache);
    // Default: whichever game is actually recording, else the most active one.
    let pick = match target {
        Target::Auto => entries.iter().find(|e| e.online() && e.rec).or_else(|| ipc::most_active(&entries)),
        ref t => ipc::select(&entries, t).into_iter().next(),
    };
    let Some(e) = pick else {
        return no_game();
    };
    match ipc::send_cmd(&cache, e.pid, "stop", "-", "-", "-") {
        Ok(n) => {
            println!("STOP sent to {} (nonce={n})", label(e));
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("nfua-hud-ctl: {}: {err}", label(e));
            ExitCode::FAILURE
        }
    }
}

fn wait_status(cache: &Path, pid: u32, nonce: &str, timeout: Duration, accept: &[&str]) -> Option<String> {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if let Some(st) = ipc::read_status(cache, pid) {
            if ipc::parse_kv(&st, "nonce") == Some(nonce) && accept.iter().any(|a| st.starts_with(a)) {
                return Some(st);
            }
        }
        if !ipc::same_process(pid, 0) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn cmd_record(mut args: Vec<String>, is_toggle: bool) -> ExitCode {
    let Some(cache) = cache() else { return ExitCode::FAILURE };
    let target = match take_target(&mut args, Target::Auto) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nfua-hud-ctl: {e}");
            return ExitCode::from(2);
        }
    };
    let cfg = HudConfig::load_default();
    let mut secs: u64 = cfg.bench_duration_s as u64;
    let mut out_dir: Option<PathBuf> = None;
    let mut tag = String::from("-");
    let mut no_wait = is_toggle;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                let Some(d) = args.get(i) else {
                    eprintln!("nfua-hud-ctl: --out requires a directory");
                    return ExitCode::from(2);
                };
                out_dir = Some(PathBuf::from(d));
            }
            "--tag" => {
                i += 1;
                let Some(t) = args.get(i) else {
                    eprintln!("nfua-hud-ctl: --tag requires a name");
                    return ExitCode::from(2);
                };
                tag = t.clone();
            }
            "--no-wait" => no_wait = true,
            val if !val.starts_with('-') => match val.parse::<u64>() {
                Ok(n) => secs = n.clamp(1, 300),
                Err(_) => {
                    eprintln!("nfua-hud-ctl: invalid duration '{val}'");
                    return ExitCode::from(2);
                }
            },
            other => {
                eprintln!("nfua-hud-ctl: unknown option '{other}'");
                usage();
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(game) = resolve_one(&cache, &target) else {
        return no_game();
    };
    if game.rec {
        if is_toggle {
            return match ipc::send_cmd(&cache, game.pid, "stop", "-", "-", "-") {
                Ok(_) => {
                    println!("STOP -> {}", label(&game));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("nfua-hud-ctl: {}: {e}", label(&game));
                    ExitCode::FAILURE
                }
            };
        }
        eprintln!("nfua-hud-ctl: {} is already recording (use stop or record-toggle)", label(&game));
        return ExitCode::FAILURE;
    }
    let out_arg = match &out_dir {
        Some(d) => {
            if let Err(e) = std::fs::create_dir_all(d) {
                eprintln!("nfua-hud-ctl: cannot create output dir {}: {e}", display_home(d));
                return ExitCode::FAILURE;
            }
            d.display().to_string()
        }
        None => "-".into(),
    };
    let tag_clean: String = tag
        .chars()
        .filter(|&c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        .take(64)
        .collect();
    let tag_clean = if tag_clean.is_empty() { "-".to_string() } else { tag_clean };
    let nonce = match ipc::send_cmd(&cache, game.pid, "record", &secs.to_string(), &out_arg, &tag_clean) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("nfua-hud-ctl: {}: {e}", label(&game));
            return ExitCode::FAILURE;
        }
    };
    if no_wait {
        println!("RECORD {secs}s -> {} (nonce={nonce})", label(&game));
        return ExitCode::SUCCESS;
    }
    let shown_out = out_dir.as_deref().map(display_home).unwrap_or_else(|| display_home(&default_logs_dir()));
    let Some(ack) = wait_status(&cache, game.pid, &nonce, Duration::from_secs(5), &["RECORDING", "DONE", "ERROR"]) else {
        eprintln!("nfua-hud-ctl: {} did not acknowledge within 5 s", label(&game));
        return ExitCode::FAILURE;
    };
    if ack.starts_with("ERROR") {
        eprintln!("nfua-hud-ctl: recording refused: {}", ack.trim());
        return ExitCode::FAILURE;
    }
    println!(
        "Recording {secs}s on {} (nvml={}) -> {shown_out}",
        label(&game),
        ipc::parse_kv(&ack, "nvml").unwrap_or("0")
    );
    let t0 = Instant::now();
    let mut last = u64::MAX;
    loop {
        if let Some(st) = wait_status(&cache, game.pid, &nonce, Duration::from_millis(100), &["DONE", "ERROR"]) {
            println!();
            if st.starts_with("ERROR") {
                eprintln!("nfua-hud-ctl: recording failed: {}", st.trim());
                return ExitCode::FAILURE;
            }
            let g = |k: &str| ipc::parse_kv(&st, k).unwrap_or("?").to_string();
            let path = g("path");
            println!("Saved:   {}", display_home(Path::new(&path)));
            println!("Frames:  {} (nvml={})", g("frames"), g("nvml"));
            if ipc::parse_kv(&st, "truncated") == Some("1") {
                println!("WARNING: capture truncated ({} frames lost)", g("lost"));
            }
            println!("FPS:     Avg {} | 1% Low {} | 0.1% Low {}", g("avg"), g("low1"), g("low01"));
            println!(
                "Times:   p50 {} ms | p95 {} ms | p99 {} ms | p99.9 {} ms | Max {} ms",
                g("p50"),
                g("p95"),
                g("p99"),
                g("p999"),
                g("max")
            );
            println!("Hitches: >8ms={}, >10ms={}, >16.7ms={}", g("h8"), g("h10"), g("h16"));
            return ExitCode::SUCCESS;
        }
        if !ipc::same_process(game.pid, game.start) {
            println!();
            eprintln!("nfua-hud-ctl: {} exited before the benchmark finished", label(&game));
            return ExitCode::FAILURE;
        }
        let el = t0.elapsed().as_secs();
        if el > secs + 15 {
            println!();
            eprintln!("nfua-hud-ctl: timed out waiting for the benchmark result");
            return ExitCode::FAILURE;
        }
        if el != last {
            last = el;
            print!("\r  [{:>3}/{secs}s] capturing frames...", el.min(secs));
            let _ = io::stdout().flush();
        }
    }
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        return ExitCode::from(2);
    }
    let cmd = args.remove(0);
    let a1 = args.first().map(|s| s.as_str());
    match cmd.as_str() {
        "status" => cmd_status(),
        "toggle" | "show" | "hide" => cmd_visibility(&cmd, args),
        "ping" => cmd_ping(args),
        "vsync" => cmd_vsync(a1),
        "version" | "--version" => {
            println!("nfua-hud-ctl {}", nfua_hud::BUILD_ID);
            ExitCode::SUCCESS
        }
        "preset" => cmd_preset(a1),
        "pos" | "position" => cmd_pos(a1),
        "limit" | "fps-limit" => cmd_limit(a1),
        "zoom-in" | "zoom-out" | "zoom-reset" | "zoom" => cmd_zoom(&cmd, a1),
        "reload" => cmd_reload(),
        "config" => cmd_config(),
        "record" => cmd_record(args, false),
        "record-toggle" => cmd_record(args, true),
        "stop" => cmd_stop(args),
        "-h" | "--help" | "help" => {
            usage();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("nfua-hud-ctl: unknown command '{other}'");
            usage();
            ExitCode::from(2)
        }
    }
}
