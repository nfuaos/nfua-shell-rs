//! NFUA OS Key Binder (`nfua-keybinder-rs`) — 1:1 Rust rewrite of `nfua-keybinder`.
//!
//! Full drop-in CLI, XKB, xfconf, undo journal, backup/profile, key-remap, overlay,
//! and native 200% HiDPI X11 GUI parity.

mod apply;
mod catalog;
mod combo;
mod dialogs_ui;
mod draw;
mod gate;
mod journal;
mod kb_view;
mod keyboard;
mod layouts;
mod look;
mod model;
mod names;
mod overlay;
mod plan;
mod readers;
mod session_keys;
mod store;
mod ui;
mod xkb;
mod xkbapply;

#[cfg(test)]
mod tests;

use model::{Binding, APP, NAME, VERSION};
use readers::CollectResult;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{Duration, Instant};

const USAGE: &str = "\
usage: nfua-keybinder [--list [--json] [--all] [--layer L] [--key K]] [--plan \"COMBO=ACTION\"]
       nfua-keybinder [--status] [--version] [--help]
       nfua-keybinder [--layer L] [--key K] [--group N] [--standalone]   open the window

  --list            every key binding with its source (active ones; --all adds inactive defaults)
  --json            the same as JSON (every binding, sources, counts, conflicts)
  --layer L         only that modifier layer: none, ctrl, alt, shift+ctrl, super ...
  --key K           only bindings on that physical key (XKB name: AC02, CAPS, FK01 ...)
  --plan C=A        dry run of a change: C = Alt+K, Ctrl+Alt+Delete, <Super>e ...; A = program:CMD,
                    shell:ID, wm:ACTION, key:KEYSYM (remap), none, default. Nothing is changed.
  --plan-restore-all  dry run of \"Restore all\" (the Xfce shortcut lists back to their defaults)

  writes (the user's; refused in an automation session; each one is one journal entry):
  --undo [ID]         undo the last change (or change ID) of the journal
  --changes [--json]  the journal: every change, what it did, its backup
  --changed-keys      shortcut properties changed through Key Binder (net of undos), one per line
  --export FILE       write a profile of the own shortcut lists + remaps (read only, 0600, fails if exists)
  --import FILE [--yes]  dry-run planned changes for a profile; pass --yes to backup and apply
  --backups           list the automatic backups
  --restore-backup F  put a backup (or profile) back
  --reset-remaps      remove every own key remap and load the plain keyboard map again
                      (from a text console: DISPLAY=:0 nfua-keybinder --reset-remaps)
  --apply-remaps [--after-login]  load the own remaps (the sign-in step; waits for the keyboard setup)
  --overlay         show the key overlay (cheat sheet); again = close it. Bind it to a key in the
                    window (shell action \"Key Binder overlay\"). Exit 3 = not shown over a
                    full-screen window or a game.
  --overlay-status  JSON of the shown overlay ({\"visible\": false} when none)
  --status          JSON: version, whether writes are allowed here, counts, theme (shown / chosen)
  --standalone      open window without persisting window geometry
  --theme dark|light  override theme for this window session
  --shot FILE       render window offscreen at current HiDPI scale, save PNG, and exit
";

/// Every command word other than `--list`: with one of these, `--json` is only an output format.
const COMMANDS: [&str; 15] = [
    "--changes",
    "--status",
    "--undo",
    "--import",
    "--restore-backup",
    "--reset-remaps",
    "--apply-remaps",
    "--plan",
    "--plan-restore-all",
    "--export",
    "--backups",
    "--changed-keys",
    "--overlay",
    "--overlay-status",
    "--version",
];

/// Whether the arguments ask for the binding list: `--list`, or `--json` alone. Next to another
/// command `--json` only shapes that command's output (`--import F --json`, `--changes --json`).
fn lists_bindings(args: &[String]) -> bool {
    has_flag(args, "--list")
        || (has_flag(args, "--json") && !COMMANDS.iter().any(|c| has_flag(args, c)))
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn opt_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .map(|i| args.get(i + 1).cloned().unwrap_or_default())
}

fn opt_value_nonflag(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| {
        args.get(i + 1)
            .filter(|v| !v.starts_with("--"))
            .cloned()
    })
}

fn filter_bindings<'a>(r: &'a CollectResult, args: &[String]) -> Result<Vec<&'a Binding>, String> {
    let mut bs: Vec<&Binding> = if has_flag(args, "--all") || has_flag(args, "--json") {
        r.bindings.iter().collect()
    } else {
        r.bindings
            .iter()
            .filter(|b| b.state != "inactive")
            .collect()
    };
    if let Some(layer_s) = opt_value(args, "--layer") {
        let layer = combo::layer_from_text(&layer_s)?;
        bs.retain(|b| b.mods == layer);
    }
    if let Some(key_s) = opt_value(args, "--key") {
        let k = key_s.to_uppercase();
        bs.retain(|b| b.keys.iter().any(|x| x == &k));
    }
    Ok(bs)
}

fn list_text(r: &CollectResult, bs: &[&Binding]) {
    println!(
        "{NAME} {VERSION}: {} bindings ({} active), {} conflicts",
        r.bindings.len(),
        r.active().len(),
        r.conflicts.len()
    );
    let opts = r.spec.option_list().join(",");
    println!(
        "keyboard: {}, layouts {}, options {} ({})",
        r.spec.model,
        r.spec.layout,
        if opts.is_empty() { "-" } else { &opts },
        r.spec.origin
    );
    let w = bs
        .iter()
        .map(|b| b.combo_text().chars().count())
        .max()
        .unwrap_or(10)
        .max(10);
    let mut sorted = bs.to_vec();
    sorted.sort_by(|a, b| {
        (&a.source.id, a.layer(), a.combo_text()).cmp(&(&b.source.id, b.layer(), b.combo_text()))
    });
    for b in sorted {
        let flag = match b.state.as_str() {
            "active" => " ",
            "inactive" => "-",
            "missing" => "!",
            "planned" => "~",
            _ => "?",
        };
        let lbl: String = b.label.chars().take(40).collect();
        let ch = if b.changed { " *changed" } else { "" };
        println!(
            "{flag} {:<w$}  {:<8} {:<40}  [{}]{ch}",
            b.combo_text(),
            b.kind,
            lbl,
            b.source.label
        );
    }
    for c in &r.conflicts {
        let pl = if c.planned { " (planned)" } else { "" };
        println!(
            "conflict on {} ({}): {}{pl}",
            c.combo,
            c.key,
            c.labels.join(" / ")
        );
    }
}

fn setup_running(display: &str) -> bool {
    let my_pid = std::process::id();
    let my_uid = unsafe { libc::getuid() };
    let disp_base = display.split('.').next().unwrap_or("");
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(pid_s) = name.to_str() else { continue };
        let Ok(pid) = pid_s.parse::<u32>() else { continue };
        if pid == my_pid {
            continue;
        }
        let pdir = ent.path();
        let Ok(meta) = fs::metadata(&pdir) else { continue };
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != my_uid {
            continue;
        }
        let Ok(cmd_raw) = fs::read(pdir.join("cmdline")) else {
            continue;
        };
        let cmd = String::from_utf8_lossy(&cmd_raw).replace('\0', " ");
        if !cmd.contains("keyboard-setup") {
            continue;
        }
        let Ok(env_raw) = fs::read(pdir.join("environ")) else {
            continue;
        };
        for item in env_raw.split(|&b| b == 0) {
            if let Some(rest) = item.strip_prefix(b"DISPLAY=") {
                let d = String::from_utf8_lossy(rest);
                if d.split('.').next().unwrap_or("") == disp_base {
                    return true;
                }
            }
        }
    }
    false
}

/// Exclusive lock for loading the remaps, released when the returned file closes. `None` (no
/// lock file possible) still loads: the lock only orders loaders, it guards no data.
fn apply_lock() -> Option<fs::File> {
    use std::os::fd::AsRawFd;
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(store::folder);
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(dir.join("nfua-keybinder-remaps.lock"))
        .ok()?;
    // Bounded: a loader holds the lock for at most a few tool runs of `xkbapply::CMD_TIMEOUT`.
    let end = Instant::now() + xkbapply::CMD_TIMEOUT * 4;
    loop {
        // SAFETY: `f` is an open descriptor.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(f);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn cmd_apply_remaps(after_login: bool) -> i32 {
    let rem = store::read_remaps();
    if rem.is_empty() {
        return 0;
    }
    let (ok, why) = gate::writes_allowed(true);
    if !ok {
        eprintln!("{APP}: refused: {why}");
        return 1;
    }
    let disp = env::var("DISPLAY").unwrap_or_default();
    if disp.is_empty() {
        eprintln!("{APP}: no X display to load the remaps into");
        return 1;
    }
    // One loader at a time (a keyboard that is plugged in and out quickly starts several): the
    // next one waits for the running one, then loads on top of the newest keyboard map. Every
    // step below has a time limit, so the wait is bounded.
    let _lock = apply_lock();
    if after_login {
        let end = Instant::now() + Duration::from_secs(30);
        std::thread::sleep(Duration::from_secs(2));
        while Instant::now() < end && setup_running(&disp) {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    if let Err(e) = xkbapply::apply(Some(&disp), Some(&rem)) {
        eprintln!("{APP}: {e}");
        return 1;
    }
    if after_login {
        std::thread::sleep(Duration::from_secs(3));
        if !xkbapply::remaps_live(&disp, Some(&rem)).is_empty() {
            if let Err(e) = xkbapply::apply(Some(&disp), Some(&rem)) {
                eprintln!("{APP}: {e}");
                return 1;
            }
        }
    }
    let missing = xkbapply::remaps_live(&disp, Some(&rem));
    if !missing.is_empty() {
        eprintln!("{APP}: remaps not in effect: {missing:?}");
        return 1;
    }
    println!("{} remap(s) loaded", rem.len());
    0
}

fn write_command(word: &str, args: &[String]) -> i32 {
    match word {
        "--undo" => {
            let id = match opt_value_nonflag(args, word) {
                Some(s) => match s.parse::<u64>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        eprintln!("{APP}: invalid change id: {s}");
                        return 2;
                    }
                },
                None => None,
            };
            match apply::undo(id) {
                Ok(e) => {
                    let what = e.get("what").and_then(Value::as_str).unwrap_or("");
                    let tail = what.strip_prefix("undo: ").unwrap_or(what);
                    println!("undone: {tail} (journal entry {})", e["id"]);
                    0
                }
                Err(apply::ApplyError::Permission(why)) => {
                    eprintln!("{APP}: refused: {why}");
                    1
                }
                Err(e) => {
                    eprintln!("{APP}: {e}");
                    1
                }
            }
        }
        "--import" | "--restore-backup" => {
            let Some(f) = opt_value_nonflag(args, word) else {
                eprintln!("{APP}: {word} needs a file");
                return 2;
            };
            let prof = match apply::read_profile(Path::new(&f)) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("{APP}: {e}");
                    return 1;
                }
            };
            let ops = match apply::ops_for_profile(&prof) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("{APP}: {e}");
                    return 1;
                }
            };
            if ops.is_empty() {
                println!("nothing to change: the settings already equal {f}");
                return 0;
            }
            if word == "--import" && !has_flag(args, "--yes") {
                if has_flag(args, "--json") {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "dry_run": true,
                            "file": f,
                            "ops": ops,
                        }))
                        .unwrap_or_else(|_| "{}".into())
                    );
                } else {
                    println!("Planned changes for {f} ({} op(s)):", ops.len());
                    for op in &ops {
                        let kind = op.get("kind").and_then(Value::as_str).unwrap_or("op");
                        match kind {
                            "xfconf" => {
                                let p = op.get("path").and_then(Value::as_str).unwrap_or("");
                                match op.get("after").and_then(Value::as_str) {
                                    Some(v) => println!("  set {p} = {v:?}"),
                                    None => println!("  reset {p}"),
                                }
                            }
                            "remaps" => {
                                println!("  xkb remaps = {}", op.get("after").unwrap_or(&Value::Null));
                            }
                            "file" => {
                                let p = op.get("path").and_then(Value::as_str).unwrap_or("");
                                if op.get("after").is_some_and(Value::is_null) {
                                    println!("  remove {p}");
                                } else {
                                    println!("  write {p}");
                                }
                            }
                            _ => println!("  {op}"),
                        }
                    }
                    println!("(dry run: nothing changed; pass --yes to apply)");
                }
                return 0;
            }
            let base = Path::new(&f)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&f);
            let label = format!(
                "{} {base}",
                if word == "--import" {
                    "import"
                } else {
                    "restore backup"
                }
            );
            match apply::run(&ops, &label, "red", true) {
                Ok(e) => {
                    println!(
                        "done: {} change(s) (journal entry {}; backup first: {})",
                        ops.len(),
                        e["id"],
                        e["backup"].as_str().unwrap_or("")
                    );
                    0
                }
                Err(apply::ApplyError::Permission(why)) => {
                    eprintln!("{APP}: refused: {why}");
                    1
                }
                Err(e) => {
                    eprintln!("{APP}: {e}");
                    1
                }
            }
        }
        "--reset-remaps" => {
            let has_disp = env::var("DISPLAY")
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if store::read_remaps().is_empty() && !store::autostart_path().exists() {
                if has_disp {
                    let (ok, why) = gate::writes_allowed(true);
                    if !ok {
                        eprintln!("{APP}: refused: {why}");
                        return 1;
                    }
                    let empty = BTreeMap::new();
                    if let Err(e) = xkbapply::apply(None, Some(&empty)) {
                        eprintln!("{APP}: {e}");
                        return 1;
                    }
                }
                println!(
                    "no own remaps{}",
                    if has_disp {
                        ": the plain keyboard map was loaded again"
                    } else {
                        ""
                    }
                );
                return 0;
            }
            match apply::reset_remaps() {
                Ok(e) => {
                    let tail = match apply::x_reload_error(&e) {
                        Some(why) => format!(
                            "; the X display could not be reached ({why}): sign in again for a clean keyboard"
                        ),
                        None if !has_disp => {
                            "; no X display here: sign in again for a clean keyboard".to_string()
                        }
                        None => String::new(),
                    };
                    println!("the own key remaps are gone (journal entry {}){tail}", e["id"]);
                    0
                }
                Err(apply::ApplyError::Permission(why)) => {
                    eprintln!("{APP}: refused: {why}");
                    1
                }
                Err(e) => {
                    eprintln!("{APP}: {e}");
                    1
                }
            }
        }
        "--apply-remaps" => cmd_apply_remaps(has_flag(args, "--after-login")),
        _ => 2,
    }
}

fn dispatch(args: &[String]) -> i32 {
    if has_flag(args, "--help") || has_flag(args, "-h") {
        print!("{USAGE}");
        return 0;
    }
    if has_flag(args, "--version") {
        println!("{APP} {VERSION}");
        return 0;
    }
    if lists_bindings(args) {
        let r = readers::collect();
        let bs = match filter_bindings(&r, args) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{APP}: {e}");
                return 2;
            }
        };
        if has_flag(args, "--json") {
            let mut d = r.as_json();
            if has_flag(args, "--layer") || has_flag(args, "--key") {
                d["bindings"] = Value::Array(bs.iter().map(|b| b.as_json()).collect());
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&d).unwrap_or_else(|_| "{}".into())
            );
        } else {
            list_text(&r, &bs);
        }
        return 0;
    }
    if has_flag(args, "--status") {
        let (ok, why) = gate::writes_allowed(false);
        let r = readers::collect();
        let tf = look::status_fields();
        let mut obj = serde_json::Map::new();
        obj.insert("app".into(), json!(APP));
        obj.insert("name".into(), json!(NAME));
        obj.insert("version".into(), json!(VERSION));
        obj.insert("writes_allowed".into(), json!(ok));
        obj.insert("why".into(), json!(why));
        obj.insert("bindings".into(), json!(r.bindings.len()));
        obj.insert("active".into(), json!(r.active().len()));
        obj.insert("conflicts".into(), json!(r.conflicts.len()));
        if let Some(m) = tf.as_object() {
            for (k, v) in m {
                obj.insert(k.clone(), v.clone());
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_else(|_| "{}".into())
        );
        return 0;
    }
    if has_flag(args, "--overlay") {
        return overlay::run_overlay();
    }
    if has_flag(args, "--overlay-status") {
        println!("{}", overlay::ask_status());
        return 0;
    }
    for word in [
        "--undo",
        "--import",
        "--restore-backup",
        "--reset-remaps",
        "--apply-remaps",
    ] {
        if has_flag(args, word) {
            return write_command(word, args);
        }
    }
    if has_flag(args, "--changes") {
        let es = journal::entries();
        if has_flag(args, "--json") {
            println!(
                "{}",
                serde_json::to_string_pretty(&es).unwrap_or_else(|_| "[]".into())
            );
        } else if es.is_empty() {
            println!("no changes yet");
        } else {
            let gone = journal::undone_ids(&es);
            for e in &es {
                let id = e.get("id").and_then(Value::as_u64).unwrap_or(0);
                let mark = if gone.contains(&id) {
                    "undone".to_string()
                } else if let Some(u) = e.get("undo_of").and_then(Value::as_u64) {
                    format!("undo of {u}")
                } else if let Some(pu) = e.get("partial_undo_of").and_then(Value::as_u64) {
                    format!("partial undo of {pu}")
                } else {
                    String::new()
                };
                let time = e.get("time").and_then(Value::as_str).unwrap_or("");
                let what: String = e
                    .get("what")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(50)
                    .collect();
                let nops = e
                    .get("ops")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                println!("{id:4}  {time}  {what:<50} {nops} op(s)  {mark}");
            }
        }
        return 0;
    }
    if has_flag(args, "--changed-keys") {
        for p in journal::changed_keys() {
            println!("{p}");
        }
        return 0;
    }
    if has_flag(args, "--backups") {
        let d = store::subfolder("backups");
        if let Ok(rd) = fs::read_dir(&d) {
            let mut names: Vec<String> = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for n in names {
                println!("{}", d.join(n).display());
            }
        }
        return 0;
    }
    if has_flag(args, "--export") {
        let Some(dst) = opt_value_nonflag(args, "--export") else {
            eprintln!("{APP}: --export needs a file");
            return 2;
        };
        let snap = match apply::snapshot("profile") {
            Ok(d) => d,
            Err(e) => {
                eprintln!("{APP}: {e}");
                return 1;
            }
        };
        let body = serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".into());
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&dst)
        {
            Ok(mut file) => {
                if let Err(e) = file.write_all(body.as_bytes()) {
                    eprintln!("{APP}: {e}");
                    return 1;
                }
            }
            Err(e) => {
                eprintln!("{APP}: {e}");
                return 1;
            }
        }
        let n_xf = snap["xfconf"].as_object().map(|m| m.len()).unwrap_or(0);
        let n_rm = snap["xkb"]["remaps"]
            .as_object()
            .map(|m| m.len())
            .unwrap_or(0);
        println!("{dst}: {n_xf} shortcut properties, {n_rm} remaps");
        return 0;
    }
    if has_flag(args, "--plan-restore-all") {
        let r = readers::collect();
        let d = plan::restore_all(&r);
        println!(
            "{}",
            serde_json::to_string_pretty(&d).unwrap_or_else(|_| "{}".into())
        );
        println!("(dry run: nothing changed)");
        return 0;
    }
    if has_flag(args, "--plan") {
        let spec = opt_value(args, "--plan").unwrap_or_default();
        if !spec.contains('=') {
            eprintln!("{APP}: --plan needs \"COMBO=ACTION\"");
            return 2;
        }
        let r = readers::collect();
        match plan::make(&spec, &r) {
            Ok(d) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&d).unwrap_or_else(|_| "{}".into())
                );
                println!("(dry run: nothing changed)");
                0
            }
            Err(e) => {
                eprintln!("{APP}: {e}");
                2
            }
        }
    } else {
        let known = [
            "--layer",
            "--key",
            "--group",
            "--json",
            "--after-login",
            "--standalone",
            "--theme",
            "--shot",
        ];
        for a in args {
            if a.starts_with('-') && !known.contains(&a.as_str()) {
                eprintln!("{APP}: unknown option {a}\n{USAGE}");
                return 2;
            }
        }
        let opts = ui::LaunchOpts {
            layer: opt_value(args, "--layer"),
            key: opt_value(args, "--key"),
            group: opt_value(args, "--group").and_then(|s| s.parse::<usize>().ok()),
            theme_override: opt_value(args, "--theme"),
            shot_path: opt_value(args, "--shot").map(PathBuf::from),
            standalone: has_flag(args, "--standalone"),
        };
        ui::run_window(opts)
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    process::exit(dispatch(&args));
}
