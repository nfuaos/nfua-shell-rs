//! Safe uninstall planner, simulation parser, Trash fence, and polkit execution gate.
//!
//! 1:1 with `nfua-programs/uninstall.py` & `tools.py`:
//! - `may_change()` ALWAYS refuses real modifications when `NFUA_PROGRAMS_READONLY=1`
//!   or when any automation session variable (hashed agent-session, tool-family and vendor
//!   credential prefixes, see `agent_gate`; `AI_AGENT`) is present against the real system.
//! - Every deb uninstall runs `apt-get -s` first with strict `APT_OPTIONS`
//!   (`AutomaticRemove=false`, `allow-change-held-packages=false`,
//!   `allow-remove-essential=false`, `Download=false`, `Fix-Broken=false`,
//!   `DPkg::Lock::Timeout=0`, `Dpkg::Use-Pty=0`).
//! - Never runs `autoremove`, `upgrade`, `--force*`, or unverified arguments.
//! - Real root operations run exclusively through `pkexec --disable-internal-agent`
//!   after explicit red confirmation from the user.

use crate::inventory::{fmt_size, EnvCtx, Inventory, Pkg, Program, Protection};
use nfua_common_rs::i18n;
use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const APT_OPTIONS: &[&str] = &[
    "-o",
    "APT::Get::AutomaticRemove=false",
    "-o",
    "APT::Get::allow-change-held-packages=false",
    "-o",
    "APT::Get::allow-remove-essential=false",
    "-o",
    "APT::Get::Download=false",
    "-o",
    "APT::Get::Fix-Broken=false",
    "-o",
    "DPkg::Lock::Timeout=0",
    "-o",
    "Dpkg::Use-Pty=0",
];

const FORBIDDEN_WORDS: &[&str] = &[
    "autoremove",
    "auto-remove",
    "upgrade",
    "dist-upgrade",
    "full-upgrade",
    "update",
    "--fix-broken",
    "-f",
    "--fix-missing",
    "-m",
    "--unused",
    "--all",
];

/// Hard automation & read-only gate (1:1 with `tools.may_change()`).
pub fn may_change(ctx: &EnvCtx) -> (bool, String) {
    if env::var("NFUA_PROGRAMS_READONLY").ok().as_deref() == Some("1") {
        return (
            false,
            "this run is read-only (NFUA_PROGRAMS_READONLY=1)".to_string(),
        );
    }
    if ctx.is_sandbox() {
        return (true, String::new());
    }
    for (k, v) in env::vars() {
        if v.is_empty() {
            continue;
        }
        let u = k.to_ascii_uppercase();
        if nfua_common_rs::agent_gate::is_secret_env_key(u.as_bytes())
            || nfua_common_rs::agent_gate::is_family_env_key(u.as_bytes())
            || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes())
            || u == "AI_AGENT"
        {
            return (
                false,
                format!(
                    "started from an automation session ({k}): such a run only reads and simulates; \
                     start Uninstall a program from the desktop to uninstall"
                ),
            );
        }
    }
    (true, String::new())
}

pub fn is_valid_pkg_name(s: &str) -> bool {
    if s.is_empty() || s.starts_with('-') {
        return false;
    }
    let mut parts = s.split(':');
    let Some(base) = parts.next() else {
        return false;
    };
    let arch = parts.next();
    if parts.next().is_some() {
        return false;
    }
    let ok_base = base
        .bytes()
        .next()
        .map(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        .unwrap_or(false)
        && base
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'-'));
    let ok_arch = arch
        .map(|a| {
            a.bytes()
                .next()
                .map(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                .unwrap_or(false)
                && a.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        .unwrap_or(true);
    ok_base && ok_arch
}

pub fn is_valid_pkg_version(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'~' | b':' | b'-')
        })
}

pub fn is_valid_snap_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .next()
            .map(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            .unwrap_or(false)
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn is_valid_flatpak_ref(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .next()
            .map(|b| b.is_ascii_alphanumeric() || b == b'_')
            .unwrap_or(false)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/'))
}

#[derive(Debug, Clone)]
pub struct SimResult {
    pub rc: i32,
    pub command: Vec<String>,
    pub output: String,
    pub remove: Vec<(String, String)>,
    pub purge: Vec<(String, String)>,
    pub install: Vec<(String, String)>,
    pub orphans: Vec<String>,
    pub held: Vec<String>,
    pub errors: Vec<String>,
}

impl SimResult {
    pub fn parse(rc: i32, out: &str, err: &str, command: Vec<String>) -> Self {
        let output = if err.trim().is_empty() {
            out.to_string()
        } else {
            format!("{out}\n{err}")
        };
        let mut remove = Vec::new();
        let mut purge = Vec::new();
        let mut install = Vec::new();
        let mut orphans = Vec::new();
        let mut held = Vec::new();
        let mut errors = Vec::new();
        let mut added: Vec<String> = Vec::new();
        enum Block {
            None,
            Orphans,
            Added,
            Held,
        }
        let mut block = Block::None;

        for line in output.lines() {
            if let Some(rest) = line
                .strip_prefix("Remv ")
                .or_else(|| line.strip_prefix("Purg "))
                .or_else(|| line.strip_prefix("Inst "))
            {
                let tag = &line[..4];
                let mut sp = rest.split_whitespace();
                let name = sp.next().unwrap_or("").to_string();
                let ver = rest
                    .find('[')
                    .and_then(|s| rest[s + 1..].find(']').map(|e| rest[s + 1..s + 1 + e].to_string()))
                    .unwrap_or_default();
                if !name.is_empty() {
                    match tag {
                        "Remv" => remove.push((name, ver)),
                        "Purg" => purge.push((name, ver)),
                        "Inst" => install.push((name, ver)),
                        _ => {}
                    }
                }
                block = Block::None;
            } else if line.contains("no longer required") {
                block = Block::Orphans;
            } else if line.contains("packages will be installed:")
                || line.contains("packages will be upgraded:")
            {
                block = Block::Added;
            } else if line.contains("held packages will be changed") {
                block = Block::Held;
            } else if let Some(e) = line.strip_prefix("E: ") {
                errors.push(e.to_string());
                block = Block::None;
            } else if line.starts_with("W: ") {
                block = Block::None;
            } else if line.starts_with("  ") {
                let words = line
                    .split_whitespace()
                    .map(|w| w.trim_end_matches('*').to_string());
                match block {
                    Block::Orphans => orphans.extend(words),
                    Block::Added => added.extend(words),
                    Block::Held => held.extend(words),
                    Block::None => {}
                }
            } else {
                block = Block::None;
            }
        }
        let have: HashSet<String> = install.iter().map(|(n, _)| n.clone()).collect();
        for a in added {
            if !have.contains(&a) {
                install.push((a, String::new()));
            }
        }
        Self {
            rc,
            command,
            output,
            remove,
            purge,
            install,
            orphans,
            held,
            errors,
        }
    }

    pub fn gone(&self) -> Vec<(String, String)> {
        let mut g = self.remove.clone();
        g.extend(self.purge.iter().cloned());
        g
    }
}

pub fn norm_pkg(name: &str, pkgs: &std::collections::HashMap<String, Pkg>) -> String {
    if pkgs.contains_key(name) {
        return name.to_string();
    }
    let bare = name.split(':').next().unwrap_or(name);
    if let Some(k) = pkgs.get(bare) {
        if !name.contains(':') {
            return bare.to_string();
        }
        let want_arch = name.split(':').nth(1).unwrap_or("");
        if k.arch == want_arch || k.arch == "all" {
            return bare.to_string();
        }
    }
    if !name.contains(':') {
        for n in pkgs.keys() {
            if n.split(':').next().unwrap_or(n) == bare {
                return n.clone();
            }
        }
    }
    name.to_string()
}

pub fn simulate_apt(ctx: &EnvCtx, verb: &str, names: &[String], extra: &[&str]) -> Result<SimResult, String> {
    for n in names {
        let base = if verb == "install" {
            n.split('=').next().unwrap_or(n)
        } else {
            n.as_str()
        };
        if !is_valid_pkg_name(base) {
            return Err(format!("not a package name: {n:?}"));
        }
    }
    let mut args: Vec<&str> = Vec::with_capacity(APT_OPTIONS.len() + extra.len() + names.len() + 2);
    args.push("-s");
    args.extend_from_slice(APT_OPTIONS);
    args.extend_from_slice(extra);
    args.push(verb);
    for n in names {
        args.push(n.as_str());
    }
    let (rc, out, err) = ctx.run_readonly("apt-get", &args);
    let mut cmd = vec![ctx.tool("apt-get").unwrap_or_else(|| "apt-get".to_string())];
    cmd.extend(args.into_iter().map(String::from));
    Ok(SimResult::parse(rc, &out, &err, cmd))
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub program_key: String,
    pub kind: String,
    pub title: String,
    pub refused: Vec<(String, Vec<String>)>,
    pub main: Vec<String>,
    pub also: Vec<(String, String, u64)>,
    pub freed: Option<u64>,
    pub orphans: Vec<String>,
    pub notes: Vec<String>,
    pub trash: Vec<(String, String)>,
    pub kept: Vec<(String, String)>,
    pub handoff: Option<Vec<String>>,
    pub repair_names: Vec<String>,
    pub sim: Option<SimResult>,
    pub flatpak_inst: String,
    pub can_purge: bool,
    pub purge_text: String,
}

impl Plan {
    pub fn ok(&self) -> bool {
        self.refused.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        let mut out = self.main.clone();
        out.extend(self.also.iter().map(|(n, _, _)| n.clone()));
        out
    }

    pub fn summary_body(&self) -> String {
        let is_en = i18n::current_locale() == "en";
        let mut lines = Vec::new();
        if !self.ok() {
            for (h, det) in &self.refused {
                lines.push(i18n::tr_dyn(h).into_owned());
                for d in det.iter().take(6) {
                    lines.push(format!("  - {}", i18n::tr_dyn(d)));
                }
            }
            lines.push(i18n::tr("Nothing was changed.").to_string());
            return lines.join("\n");
        }
        if let Some(ref h) = self.handoff {
            if is_en {
                lines.push(format!("Starts external uninstaller: {}", h.join(" ")));
            } else {
                lines.push(format!("{}: {}", i18n::tr("Run"), h.join(" ")));
            }
        }
        if !self.also.is_empty() {
            if is_en {
                lines.push(format!("Will also remove {} package(s):", self.also.len()));
            } else {
                lines.push(format!(
                    "{}: {}",
                    i18n::tr("Remove"),
                    i18n::format_items_count(i18n::current_locale(), self.also.len())
                ));
            }
            for (n, v, s) in self.also.iter().take(6) {
                if *s > 0 {
                    lines.push(format!("  - {n} {v} ({})", fmt_size(*s)));
                } else {
                    lines.push(format!("  - {n} {v}"));
                }
            }
            if self.also.len() > 6 {
                if is_en {
                    lines.push(format!("  ... and {} more", self.also.len() - 6));
                } else {
                    lines.push(format!(
                        "  ... +{}",
                        i18n::format_items_count(i18n::current_locale(), self.also.len() - 6)
                    ));
                }
            }
        }
        if !self.trash.is_empty() {
            lines.push(if is_en {
                "Will move to Trash:".to_string()
            } else {
                format!("{}:", i18n::tr("Move to Trash"))
            });
            for (p, w) in self.trash.iter().take(5) {
                lines.push(format!("  - {p} ({})", i18n::tr_dyn(w)));
            }
        }
        if let Some(freed) = self.freed.filter(|&b| b > 0) {
            lines.push(if is_en {
                format!("Space freed: {}", fmt_size(freed))
            } else {
                format!("{} {}", i18n::tr("Size:"), fmt_size(freed))
            });
        }
        for n in &self.notes {
            lines.push(i18n::tr_dyn(n).into_owned());
        }
        lines.join("\n")
    }
}

fn dir_contains_protected_marker(dir: &Path) -> Option<&'static str> {
    const MARKER_NAMES: &[(&str, &str)] = &[
        (".git", "contains a git repository (.git)"),
        (".bashrc", "contains shell configuration (.bashrc)"),
        (".bash_profile", "contains shell configuration (.bash_profile)"),
        (".profile", "contains shell configuration (.profile)"),
        (".zshrc", "contains shell configuration (.zshrc)"),
        (".zprofile", "contains shell configuration (.zprofile)"),
        (".config", "contains user config (.config)"),
        (".local", "contains user local state (.local)"),
        (".ssh", "contains SSH keys (.ssh)"),
        (".gnupg", "contains GnuPG keys (.gnupg)"),
    ];
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    let mut seen = 0usize;
    while let Some((cur, depth)) = stack.pop() {
        for &(name, why) in MARKER_NAMES {
            if cur.join(name).exists() {
                return Some(why);
            }
        }
        if depth >= 2 {
            continue;
        }
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for ent in rd.flatten() {
            seen += 1;
            if seen > 256 {
                return None;
            }
            if let Ok(ft) = ent.file_type() {
                if ft.is_dir() {
                    stack.push((ent.path(), depth + 1));
                }
            }
        }
    }
    None
}

pub fn check_trash(ctx: &EnvCtx, path: &str, program: &Program) -> Result<(), String> {
    let p = Path::new(path);
    if !p.is_absolute() || path.split('/').any(|seg| seg == "..") {
        return Err("not a plain absolute path".to_string());
    }
    if !program.files.iter().any(|(fp, _)| fp == path) {
        return Err("not in this program's file list".to_string());
    }
    let Ok(md) = fs::symlink_metadata(p) else {
        return Err("it is not there any more".to_string());
    };
    if ctx.is_sandbox()
        && !path.starts_with(&format!("{}/", ctx.home))
        && !path.starts_with(&format!("{}/", ctx.root))
    {
        return Err("outside the test sandbox".to_string());
    }
    if path == "/" || path == ctx.home {
        return Err("a folder of the home folder itself".to_string());
    }
    let canon = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let home_canon = fs::canonicalize(&ctx.home).unwrap_or_else(|_| PathBuf::from(&ctx.home));
    if canon == Path::new("/") || canon == home_canon || home_canon.starts_with(&canon) {
        return Err("a folder of the home folder itself".to_string());
    }
    if let Some(rel) = path.strip_prefix(&format!("{}/", ctx.home)) {
        if !rel.contains('/') && (md.is_dir() || canon.is_dir()) {
            return Err("a top-level folder of the home folder itself".to_string());
        }
    }
    let shell_canon = fs::canonicalize(&ctx.shell_dir).unwrap_or_else(|_| PathBuf::from(&ctx.shell_dir));
    if canon == shell_canon || shell_canon.starts_with(&canon) {
        return Err("the shell folder or one of its parent directories".to_string());
    }
    if md.is_dir() || canon.is_dir() {
        for raw_protected in [
            ctx.xdg_config_home.as_str(),
            ctx.xdg_data_home.as_str(),
        ] {
            let pc = fs::canonicalize(raw_protected).unwrap_or_else(|_| PathBuf::from(raw_protected));
            if canon == pc || pc.starts_with(&canon) || canon.starts_with(&pc) {
                return Err("a config/data folder or one of its parent directories".to_string());
            }
        }
        for sub in [".config", ".local", ".cache", ".ssh", ".gnupg", ".bashrc", ".profile", ".zshrc"] {
            let sub_p = PathBuf::from(&ctx.home).join(sub);
            let sub_c = fs::canonicalize(&sub_p).unwrap_or(sub_p);
            if canon == sub_c || sub_c.starts_with(&canon) || (sub.starts_with('.') && canon.starts_with(&sub_c) && !sub.starts_with(".local")) {
                return Err("a user shell/config folder or one of its parent directories".to_string());
            }
        }
        if let Some(why) = dir_contains_protected_marker(&canon) {
            return Err(why.to_string());
        }
    }
    let uid = unsafe { libc::getuid() };
    if md.uid() != uid {
        return Err("owned by another user".to_string());
    }
    Ok(())
}

pub fn cached_deb(ctx: &EnvCtx, k: &Pkg) -> Option<PathBuf> {
    let bare = k.name.split(':').next().unwrap_or(&k.name);
    let fname = format!("{}_{}_{}.deb", bare, k.version.replace(':', "%3a"), k.arch);
    let p = PathBuf::from(ctx.sys_path(&format!("/var/cache/apt/archives/{fname}")));
    p.is_file().then_some(p)
}

pub fn can_repair(ctx: &EnvCtx, p: &Program, inv: &Inventory) -> bool {
    if p.kind != "deb" || p.packages.len() != 1 || !p.protected.is_empty() {
        return false;
    }
    inv.pkgs
        .get(&p.packages[0])
        .and_then(|k| cached_deb(ctx, k))
        .is_some()
}

pub fn plan_uninstall(
    ctx: &EnvCtx,
    program: &Program,
    inv: &Inventory,
    prot: &Protection,
    limit: usize,
) -> Plan {
    let mut pl = Plan {
        program_key: program.key.clone(),
        kind: program.kind.clone(),
        title: program.name.clone(),
        refused: Vec::new(),
        main: Vec::new(),
        also: Vec::new(),
        freed: None,
        orphans: Vec::new(),
        notes: Vec::new(),
        trash: Vec::new(),
        kept: Vec::new(),
        handoff: None,
        repair_names: Vec::new(),
        sim: None,
        flatpak_inst: program.extra.get("installation").cloned().unwrap_or_default(),
        can_purge: false,
        purge_text: "Also delete settings / user data (purge)".to_string(),
    };
    if !program.protected.is_empty() {
        pl.refused.push((
            format!("{} is protected.", program.name),
            program.protected.clone(),
        ));
    }

    match program.kind.as_str() {
        "deb" => {
            pl.main = program.packages.clone();
            let sim = match simulate_apt(ctx, "remove", &program.packages, &[]) {
                Ok(s) => s,
                Err(e) => {
                    pl.refused
                        .push(("The package tool cannot be asked.".to_string(), vec![e]));
                    return pl;
                }
            };
            if !sim.install.is_empty() {
                let mut det: Vec<String> = sim
                    .install
                    .iter()
                    .map(|(n, v)| format!("{n} {v}").trim().to_string())
                    .collect();
                det.push(
                    "Another installed program needs it, and the package tool would put a replacement in. \
                     An uninstall never installs or upgrades anything."
                        .to_string(),
                );
                pl.refused.push((
                    "Removing it would install or change other packages.".to_string(),
                    det,
                ));
                pl.sim = Some(sim);
                return pl;
            }
            if sim.rc != 0 || !sim.errors.is_empty() {
                let det = if sim.errors.is_empty() {
                    vec![format!("apt-get ended with code {}", sim.rc)]
                } else {
                    sim.errors.clone()
                };
                pl.refused
                    .push(("The package tool cannot work out this removal.".to_string(), det));
                pl.sim = Some(sim);
                return pl;
            }
            let gone: Vec<(String, String)> = sim
                .gone()
                .into_iter()
                .map(|(n, v)| (norm_pkg(&n, &inv.pkgs), v))
                .collect();
            let gone_names: Vec<String> = gone.iter().map(|(n, _)| n.clone()).collect();
            let missing: Vec<String> = program
                .packages
                .iter()
                .filter(|n| !gone_names.contains(n))
                .cloned()
                .collect();
            if !missing.is_empty() {
                pl.refused.push((
                    format!("The simulation does not remove {}.", missing.join(", ")),
                    vec!["It may be gone already. Refresh the list (F5).".to_string()],
                ));
                pl.sim = Some(sim);
                return pl;
            }
            let mut held: Vec<String> = sim.held.clone();
            for n in &gone_names {
                let bare = n.split(':').next().unwrap_or(n);
                if (inv.held.contains(n) || inv.held.contains(bare)) && !held.contains(n) {
                    held.push(n.clone());
                }
            }
            held.sort();
            if !held.is_empty() {
                let mut det: Vec<String> = held
                    .iter()
                    .map(|n| format!("{n} is on hold (apt-mark hold)"))
                    .collect();
                det.push("Held packages are never touched.".to_string());
                pl.refused
                    .push(("Held packages would be changed.".to_string(), det));
            }
            let guarded: Vec<String> = gone_names
                .iter()
                .filter_map(|n| prot.why(n).map(|w| format!("{n}: {w}")))
                .collect();
            if !guarded.is_empty() {
                pl.refused.push((
                    "Removing it would also remove protected parts of this system:".to_string(),
                    guarded,
                ));
            }
            for (n, v) in &gone {
                if !program.packages.contains(n) {
                    let sz = inv.pkgs.get(n).map(|k| k.size).unwrap_or(0);
                    pl.also.push((n.clone(), v.clone(), sz));
                }
            }
            pl.also.sort();
            if pl.also.len() > limit {
                pl.refused.push((
                    format!(
                        "Removing it would take {} other packages with it (the limit is {limit}).",
                        pl.also.len()
                    ),
                    vec![
                        "One program rarely needs more than a few packages of its own; a larger number means that other programs depend on it.".to_string(),
                        "The limit is the setting max_also_removed (0 to 25).".to_string(),
                    ],
                ));
            }
            let freed: u64 = gone_names
                .iter()
                .map(|n| inv.pkgs.get(n).map(|k| k.size).unwrap_or(0))
                .sum();
            pl.freed = Some(freed);
            pl.orphans = sim
                .orphans
                .iter()
                .filter(|o| !gone_names.contains(o))
                .cloned()
                .collect();
            pl.can_purge = true;
            pl.purge_text = "Also delete settings / user data (purge)".to_string();
            pl.sim = Some(sim);
        }
        "folder" | "appimage" => {
            let un = program.extra.get("uninstaller").cloned();
            let top_ok = program.files.first().map(|(x, _)| x.as_str()) == Some(program.path.as_str());
            if let Some(un_str) = un {
                if !top_ok {
                    pl.handoff = Some(un_str.split('\t').map(String::from).collect());
                    pl.notes.push(
                        "This program has its own uninstaller; it will be started. Nothing is deleted from here.".to_string(),
                    );
                    pl.kept = program.kept.clone();
                    pl.freed = program.size;
                    return pl;
                }
            }
            for (path, what) in &program.files {
                match check_trash(ctx, path, program) {
                    Ok(()) => pl.trash.push((path.clone(), what.clone())),
                    Err(e) => pl.kept.push((path.clone(), e)),
                }
            }
            pl.kept.extend(program.kept.iter().cloned());
            pl.freed = program.size;
            if pl.trash.first().map(|(x, _)| x.as_str()) != Some(program.path.as_str())
                && pl.refused.is_empty()
            {
                pl.refused.push((
                    format!("{} cannot be moved to the Trash.", program.path),
                    vec!["It is not yours to move.".to_string()],
                ));
            }
        }
        "snap" => {
            let name = program.key.strip_prefix("snap:").unwrap_or("");
            if !is_valid_snap_name(name) {
                pl.refused
                    .push((format!("Not a snap name: {name:?}"), Vec::new()));
            }
            pl.main = vec![name.to_string()];
            pl.freed = program.size;
            pl.can_purge = true;
            pl.purge_text = "Also delete settings / user data (purge, no snapshot)".to_string();
            pl.notes.push(
                "snap has no simulation: it removes this snap only, and refuses by itself when another snap needs it.".to_string(),
            );
        }
        "flatpak" => {
            let rref = program.extra.get("ref").cloned().unwrap_or_default();
            let inst = program.extra.get("installation").cloned().unwrap_or_default();
            if !is_valid_flatpak_ref(&rref) || (inst != "user" && inst != "system") {
                pl.refused
                    .push((format!("Not a flatpak reference: {rref:?}"), Vec::new()));
            }
            pl.main = vec![rref];
            pl.freed = program.size;
            pl.can_purge = true;
            pl.purge_text = "Also delete settings / user data (~/.var/app)".to_string();
            pl.notes.push(
                "flatpak has no simulation: it removes this application only; runtimes stay."
                    .to_string(),
            );
        }
        "steam" => {
            let appid = program.extra.get("appid").cloned().unwrap_or_default();
            if appid.is_empty() || !appid.chars().all(|c| c.is_ascii_digit()) || ctx.tool("steam").is_none() {
                pl.refused.push((
                    "Steam is not installed or the game has no id.".to_string(),
                    Vec::new(),
                ));
            }
            pl.handoff = Some(vec![
                ctx.tool("steam").unwrap_or_else(|| "steam".to_string()),
                format!("steam://uninstall/{appid}"),
            ]);
            pl.freed = program.size;
            pl.notes.push(
                "Games are removed by Steam itself: Steam opens and asks once more. Nothing is deleted from here.".to_string(),
            );
        }
        _ => {}
    }

    pl
}

pub fn plan_repair(ctx: &EnvCtx, program: &Program, inv: &Inventory) -> Plan {
    let mut pl = Plan {
        program_key: program.key.clone(),
        kind: program.kind.clone(),
        title: program.name.clone(),
        refused: Vec::new(),
        main: Vec::new(),
        also: Vec::new(),
        freed: None,
        orphans: Vec::new(),
        notes: Vec::new(),
        trash: Vec::new(),
        kept: Vec::new(),
        handoff: None,
        repair_names: Vec::new(),
        sim: None,
        flatpak_inst: String::new(),
        can_purge: false,
        purge_text: String::new(),
    };
    if program.kind != "deb" || program.packages.len() != 1 {
        pl.refused
            .push(("Repair is only for a single package.".to_string(), Vec::new()));
        return pl;
    }
    if !program.protected.is_empty() {
        pl.refused.push((
            format!("{} is protected.", program.name),
            program.protected.clone(),
        ));
        return pl;
    }
    let Some(k) = inv.pkgs.get(&program.packages[0]) else {
        pl.refused.push((
            "The package is no longer installed.".to_string(),
            Vec::new(),
        ));
        return pl;
    };
    if cached_deb(ctx, k).is_none() {
        pl.refused.push((
            "The package file of this version is not in the local cache.".to_string(),
            vec!["Repair never downloads. Nothing was done.".to_string()],
        ));
        return pl;
    }
    let target = format!("{}={}", k.name, k.version);
    if !is_valid_pkg_version(&k.version) {
        pl.refused
            .push((format!("Invalid version string: {}", k.version), Vec::new()));
        return pl;
    }
    let sim = match simulate_apt(ctx, "install", std::slice::from_ref(&target), &["--reinstall", "--no-download"]) {
        Ok(s) => s,
        Err(e) => {
            pl.refused
                .push(("The package tool cannot be asked.".to_string(), vec![e]));
            return pl;
        }
    };
    let inst_names: Vec<String> = sim
        .install
        .iter()
        .map(|(n, _)| norm_pkg(n, &inv.pkgs))
        .collect();
    if sim.rc != 0 || !sim.errors.is_empty() || !sim.gone().is_empty() || inst_names != [k.name.clone()] {
        pl.refused.push((
            "Repairing it would change more than this one package.".to_string(),
            if sim.errors.is_empty() {
                vec![inst_names.join(", ")]
            } else {
                sim.errors.clone()
            },
        ));
        pl.sim = Some(sim);
        return pl;
    }
    pl.main = vec![k.name.clone()];
    pl.repair_names = vec![target];
    pl.sim = Some(sim);
    pl
}

/// Validate every command token against forbidden options / malformed bytes.
fn verify_command_tokens(argv: &[String]) -> Result<(), String> {
    if argv.is_empty() {
        return Err("empty command".to_string());
    }
    for tok in argv {
        if tok.is_empty() || tok.contains('\0') || tok.contains('\n') {
            return Err("malformed command token".to_string());
        }
        let low = tok.to_ascii_lowercase();
        if FORBIDDEN_WORDS.contains(&low.as_str())
            || low.starts_with("--force")
            || low.starts_with("--allow-")
            || low.starts_with("--auto-remove")
            || low.starts_with("--autoremove")
            || (low.contains("automaticremove") && low.ends_with("=true"))
        {
            return Err(format!("forbidden word in command line: {tok}"));
        }
    }
    Ok(())
}

/// Build verified step command(s) for real execution (ONLY called after user confirmation &
/// `may_change()`). Supports `purge` for `deb`, `snap`, and `flatpak`.
pub fn build_commands(
    ctx: &EnvCtx,
    pl: &Plan,
    repair: bool,
    purge: bool,
) -> Result<Vec<(String, Vec<String>)>, String> {
    if !pl.ok() {
        return Err("this plan was refused".to_string());
    }
    let pkexec = || -> Result<Vec<String>, String> {
        let pk = ctx
            .tool("pkexec")
            .ok_or_else(|| "pkexec (polkit) is not installed".to_string())?;
        Ok(vec![pk, "--disable-internal-agent".to_string()])
    };

    let mut steps: Vec<(String, Vec<String>)> = Vec::new();
    if repair {
        if pl.repair_names.is_empty() {
            return Err("repair target missing".to_string());
        }
        let apt = ctx
            .tool("apt-get")
            .ok_or_else(|| "apt-get is not installed".to_string())?;
        let mut a = pkexec()?;
        a.extend([
            "/usr/bin/env".to_string(),
            "DEBIAN_FRONTEND=noninteractive".to_string(),
            "LC_ALL=C.UTF-8".to_string(),
            apt,
            "install".to_string(),
            "--yes".to_string(),
        ]);
        a.extend(APT_OPTIONS.iter().map(|s| (*s).to_string()));
        a.extend(["--reinstall".to_string(), "--no-download".to_string()]);
        a.extend(pl.repair_names.iter().cloned());
        steps.push((format!("Repairing {}", pl.title), a));
    } else {
        match pl.kind.as_str() {
            "deb" => {
                let apt = ctx
                    .tool("apt-get")
                    .ok_or_else(|| "apt-get is not installed".to_string())?;
                let mut names = pl.names();
                names.sort();
                if names.is_empty() {
                    return Err("no package named".to_string());
                }
                for n in &names {
                    if !is_valid_pkg_name(n) {
                        return Err(format!("invalid package name: {n}"));
                    }
                }
                let mut rm_cmd = pkexec()?;
                rm_cmd.extend([
                    "/usr/bin/env".to_string(),
                    "DEBIAN_FRONTEND=noninteractive".to_string(),
                    "LC_ALL=C.UTF-8".to_string(),
                    apt.clone(),
                    "remove".to_string(),
                    "--yes".to_string(),
                ]);
                rm_cmd.extend(APT_OPTIONS.iter().map(|s| (*s).to_string()));
                rm_cmd.extend(names);
                steps.push((format!("Uninstalling {}", pl.title), rm_cmd));

                if purge && !pl.main.is_empty() {
                    let mut main_sorted = pl.main.clone();
                    main_sorted.sort();
                    main_sorted.dedup();
                    for n in &main_sorted {
                        if !is_valid_pkg_name(n) {
                            return Err(format!("invalid package name: {n}"));
                        }
                    }
                    let mut purge_cmd = pkexec()?;
                    purge_cmd.extend([
                        "/usr/bin/env".to_string(),
                        "DEBIAN_FRONTEND=noninteractive".to_string(),
                        "LC_ALL=C.UTF-8".to_string(),
                        apt,
                        "purge".to_string(),
                        "--yes".to_string(),
                    ]);
                    purge_cmd.extend(APT_OPTIONS.iter().map(|s| (*s).to_string()));
                    purge_cmd.extend(main_sorted);
                    steps.push((format!("Deleting settings of {}", pl.title), purge_cmd));
                }
            }
            "snap" => {
                let snap = ctx
                    .tool("snap")
                    .ok_or_else(|| "snap is not installed".to_string())?;
                let target = pl.main.first().ok_or_else(|| "missing snap name".to_string())?;
                if !is_valid_snap_name(target) {
                    return Err("invalid snap name".to_string());
                }
                let mut a = pkexec()?;
                a.extend([snap, "remove".to_string()]);
                if purge {
                    a.push("--purge".to_string());
                }
                a.push(target.clone());
                steps.push((format!("Uninstalling {}", pl.title), a));
            }
            "flatpak" => {
                let fp = ctx
                    .tool("flatpak")
                    .ok_or_else(|| "flatpak is not installed".to_string())?;
                let target = pl.main.first().ok_or_else(|| "missing flatpak ref".to_string())?;
                if !is_valid_flatpak_ref(target)
                    || (pl.flatpak_inst != "user" && pl.flatpak_inst != "system")
                {
                    return Err("invalid flatpak target".to_string());
                }
                let mut a = if pl.flatpak_inst == "system" {
                    pkexec()?
                } else {
                    Vec::new()
                };
                a.extend([
                    fp,
                    "uninstall".to_string(),
                    "--noninteractive".to_string(),
                    "-y".to_string(),
                    format!("--{}", pl.flatpak_inst),
                ]);
                if purge {
                    a.push("--delete-data".to_string());
                }
                a.push(target.clone());
                steps.push((format!("Uninstalling {}", pl.title), a));
            }
            "folder" | "appimage" => {
                let gio = ctx
                    .tool("gio")
                    .ok_or_else(|| "gio (the Trash tool) is not installed".to_string())?;
                if pl.trash.is_empty() {
                    return Err("nothing to move to Trash".to_string());
                }
                let mut a = vec![gio, "trash".to_string(), "--".to_string()];
                a.extend(pl.trash.iter().map(|(p, _)| p.clone()));
                steps.push((format!("Moving {} to the Trash", pl.title), a));
            }
            _ => return Err("nothing to run for this kind of program".to_string()),
        }
    }

    for (_, argv) in &steps {
        verify_command_tokens(argv)?;
    }
    Ok(steps)
}

/// Build the first verified command line (compatibility helper).
#[allow(dead_code)]
pub fn build_command(ctx: &EnvCtx, pl: &Plan, repair: bool) -> Result<Vec<String>, String> {
    build_commands(ctx, pl, repair, false)?
        .into_iter()
        .next()
        .map(|(_, argv)| argv)
        .ok_or_else(|| "nothing to run".to_string())
}

/// Live events emitted from the background uninstall/repair worker thread to the Progress modal.
#[derive(Debug, Clone)]
pub enum ExecEvent {
    StepStarted(String),
    OutputLine(String),
    Finished(bool, String),
}

fn run_step_streaming(
    argv: &[String],
    cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<ExecEvent>,
    combined_log: &mut String,
) -> Result<i32, String> {
    let _ = tx.send(ExecEvent::OutputLine(format!("$ {}", argv.join(" "))));
    combined_log.push_str(&format!("$ {}\n", argv.join(" ")));

    let Some((exe, rest)) = argv.split_first() else {
        return Err("Failed to start command: empty command line".to_string());
    };
    let mut child = Command::new(exe)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to start command: {e}"))?;

    let (line_tx, line_rx) = mpsc::channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        let ltx = line_tx.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if ltx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let ltx = line_tx.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if ltx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    drop(line_tx);

    let mut killed_by_cancel = false;
    let exit_code = loop {
        while let Ok(line) = line_rx.try_recv() {
            combined_log.push_str(&line);
            combined_log.push('\n');
            let _ = tx.send(ExecEvent::OutputLine(line));
        }
        if cancel.load(Ordering::Relaxed) && !killed_by_cancel {
            killed_by_cancel = true;
            let _ = tx.send(ExecEvent::OutputLine("[Cancelling operation...]".to_string()));
            let _ = child.kill();
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // Drain remaining buffered lines briefly
                let drain_until = std::time::Instant::now() + Duration::from_millis(120);
                while std::time::Instant::now() < drain_until {
                    match line_rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(line) => {
                            combined_log.push_str(&line);
                            combined_log.push('\n');
                            let _ = tx.send(ExecEvent::OutputLine(line));
                        }
                        Err(_) => break,
                    }
                }
                break status.code().unwrap_or(if killed_by_cancel { 130 } else { 1 });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(35)),
            Err(e) => return Err(format!("Failed waiting for command: {e}")),
        }
    };

    if killed_by_cancel {
        return Err("Cancelled by user.".to_string());
    }
    Ok(exit_code)
}

fn write_job_log(
    ctx: &EnvCtx,
    tag: &str,
    title: &str,
    program_key: &str,
    sim: Option<&SimResult>,
    log_text: &str,
    exit_code: i32,
) {
    let log_dir = PathBuf::from(&ctx.xdg_data_home).join("nfua/programs/log");
    let _ = fs::create_dir_all(&log_dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let slug: String = title
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' })
        .take(50)
        .collect();
    let log_path = log_dir.join(format!("{ts}-{tag}-{}.log", slug.trim_matches('-')));
    if let Ok(mut f) = OpenOptions::new().create(true).write(true).truncate(true).open(&log_path) {
        let _ = writeln!(f, "program: {title} ({program_key})");
        if let Some(s) = sim {
            let _ = writeln!(f, "simulation: {}", s.command.join(" "));
            let _ = writeln!(f, "--- simulation ---\n{}", s.output.trim_end());
        }
        let _ = writeln!(f, "exit: {exit_code}");
        let _ = writeln!(f, "--- output ---\n{log_text}");
    }
}

/// Execute a verified uninstall/repair plan on a background worker, streaming stdout/stderr lines
/// into `tx` and honoring `cancel`. Refuses immediately if `may_change()` is false.
pub fn execute_plan_streaming(
    ctx: &EnvCtx,
    pl: &Plan,
    repair: bool,
    purge: bool,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<ExecEvent>,
) {
    let (allowed, why) = may_change(ctx);
    if !allowed {
        let msg = if i18n::current_locale() == "en" {
            format!("Nothing was changed: {why}.")
        } else {
            format!("{} ({why})", i18n::tr("Nothing was changed."))
        };
        let _ = tx.send(ExecEvent::Finished(false, msg));
        return;
    }
    if let Some(ref handoff) = pl.handoff {
        if let Some((exe, args)) = handoff.split_first() {
            let _ = tx.send(ExecEvent::StepStarted(format!("Starting {}...", pl.title)));
            let _ = tx.send(ExecEvent::OutputLine(format!("$ {}", handoff.join(" "))));
            // The hand-off uninstaller outlives this step: reap it on a helper thread so it
            // never lingers as a zombie of the app.
            match nfua_common_rs::paths::spawn_reaped(
                Command::new(exe)
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null()),
            ) {
                Ok(_) => {
                    let _ = tx.send(ExecEvent::Finished(
                        true,
                        format!("Started: {}", handoff.join(" ")),
                    ));
                }
                Err(e) => {
                    let _ = tx.send(ExecEvent::Finished(
                        false,
                        format!("Could not start uninstaller: {e}"),
                    ));
                }
            }
            return;
        }
    }

    let steps = match build_commands(ctx, pl, repair, purge) {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(ExecEvent::Finished(
                false,
                format!("Nothing was changed: {e}."),
            ));
            return;
        }
    };

    let mut combined_log = String::new();
    let tag = if repair { "repair" } else { "uninstall" };
    for (step_title, argv) in &steps {
        if cancel.load(Ordering::Relaxed) {
            write_job_log(ctx, tag, &pl.title, &pl.program_key, pl.sim.as_ref(), &combined_log, 130);
            let _ = tx.send(ExecEvent::Finished(
                false,
                i18n::tr("Cancelled. Nothing more was changed.").to_string(),
            ));
            return;
        }
        let _ = tx.send(ExecEvent::StepStarted(format!("{step_title}...")));
        match run_step_streaming(argv, &cancel, &tx, &mut combined_log) {
            Ok(0) => {}
            Ok(126) => {
                write_job_log(ctx, tag, &pl.title, &pl.program_key, pl.sim.as_ref(), &combined_log, 126);
                let msg = if i18n::current_locale() == "en" {
                    format!(
                        "{} was not {}. The password window was closed, so nothing was changed.",
                        pl.title,
                        if repair { "repaired" } else { "removed" }
                    )
                } else {
                    format!("{}: {}", pl.title, i18n::tr("Operation cancelled."))
                };
                let _ = tx.send(ExecEvent::Finished(false, msg));
                return;
            }
            Ok(code) => {
                write_job_log(ctx, tag, &pl.title, &pl.program_key, pl.sim.as_ref(), &combined_log, code);
                let msg = if i18n::current_locale() == "en" {
                    format!(
                        "{} was not {} (exit code {code}).",
                        pl.title,
                        if repair { "repaired" } else { "removed" }
                    )
                } else {
                    format!("{}: {} ({code})", pl.title, i18n::tr("Failed"))
                };
                let _ = tx.send(ExecEvent::Finished(false, msg));
                return;
            }
            Err(e) => {
                write_job_log(ctx, tag, &pl.title, &pl.program_key, pl.sim.as_ref(), &combined_log, 130);
                let _ = tx.send(ExecEvent::Finished(false, i18n::tr_dyn(&e).into_owned()));
                return;
            }
        }
    }

    write_job_log(ctx, tag, &pl.title, &pl.program_key, pl.sim.as_ref(), &combined_log, 0);
    let done_msg = if i18n::current_locale() == "en" {
        let verb = if repair {
            "repaired"
        } else if purge && pl.can_purge {
            "uninstalled and purged"
        } else {
            "uninstalled"
        };
        format!("{} was {verb}.", pl.title)
    } else if purge && pl.can_purge && !repair {
        format!("{}: {}", pl.title, i18n::tr("uninstalled and purged"))
    } else {
        format!("{}: {}", pl.title, i18n::tr("Finished"))
    };
    let _ = tx.send(ExecEvent::Finished(true, done_msg));
}

/// Execute a verified leftover-removal argv on a background worker with live streaming.
pub fn execute_argv_streaming(
    ctx: &EnvCtx,
    title: &str,
    argv: Vec<String>,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<ExecEvent>,
) {
    let (allowed, why) = may_change(ctx);
    if !allowed {
        let msg = if i18n::current_locale() == "en" {
            format!("Nothing was changed: {why}.")
        } else {
            format!("{} ({why})", i18n::tr("Nothing was changed."))
        };
        let _ = tx.send(ExecEvent::Finished(false, msg));
        return;
    }
    if let Err(e) = verify_command_tokens(&argv) {
        let _ = tx.send(ExecEvent::Finished(
            false,
            format!("Nothing was changed: {e}."),
        ));
        return;
    }
    let _ = tx.send(ExecEvent::StepStarted(format!("{title}...")));
    let mut combined_log = String::new();
    match run_step_streaming(&argv, &cancel, &tx, &mut combined_log) {
        Ok(0) => {
            write_job_log(ctx, "leftovers", title, "leftovers", None, &combined_log, 0);
            let _ = tx.send(ExecEvent::Finished(
                true,
                i18n::tr("Leftover packages were removed.").to_string(),
            ));
        }
        Ok(126) => {
            write_job_log(ctx, "leftovers", title, "leftovers", None, &combined_log, 126);
            let _ = tx.send(ExecEvent::Finished(
                false,
                i18n::tr("Leftover packages were not removed. The password window was closed.")
                    .to_string(),
            ));
        }
        Ok(code) => {
            write_job_log(ctx, "leftovers", title, "leftovers", None, &combined_log, code);
            let msg = if i18n::current_locale() == "en" {
                format!("Leftover removal failed (exit code {code}).")
            } else {
                format!("{} ({code})", i18n::tr("Failed"))
            };
            let _ = tx.send(ExecEvent::Finished(false, msg));
        }
        Err(e) => {
            write_job_log(ctx, "leftovers", title, "leftovers", None, &combined_log, 130);
            let _ = tx.send(ExecEvent::Finished(false, i18n::tr_dyn(&e).into_owned()));
        }
    }
}

/// Synchronous wrapper kept for CLI/tests.
#[allow(dead_code)]
pub fn execute_plan(ctx: &EnvCtx, pl: &Plan, repair: bool, purge: bool) -> (bool, String) {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    execute_plan_streaming(ctx, pl, repair, purge, cancel, tx);
    let mut result = (false, "Operation did not finish.".to_string());
    for ev in rx {
        if let ExecEvent::Finished(ok, msg) = ev {
            result = (ok, msg);
        }
    }
    result
}

/// Result of checking for newly orphaned leftover packages/runtimes after uninstall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftoverCheck {
    pub kind: String,
    pub packages: Vec<String>,
    pub remove_argv: Vec<String>,
}

/// Parse `apt-get --dry-run autoremove` output into package names that would be removed.
pub fn parse_apt_autoremove_dry_run(output: &str) -> Vec<String> {
    let mut pkgs = Vec::new();
    let mut seen = HashSet::new();
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("Remv ").or_else(|| line.strip_prefix("Purg ")) {
            if let Some(name) = rest.split_whitespace().next() {
                if is_valid_pkg_name(name) && seen.insert(name.to_string()) {
                    pkgs.push(name.to_string());
                }
            }
        }
    }
    pkgs.sort();
    pkgs
}

/// Parse `flatpak uninstall --unused --dry-run` output into unused Flatpak ref/IDs.
pub fn parse_flatpak_unused_dry_run(output: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut seen = HashSet::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("Nothing unused")
            || line.starts_with("ID")
            || line.starts_with("These runtimes")
            || line.starts_with("Proceed")
        {
            continue;
        }
        // Columns typically start with `1.  org.freedesktop.Platform  ...` or `org.freedesktop.Platform  ...`
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let cand = if tokens.len() >= 2
            && tokens[0].ends_with('.')
            && tokens[0][..tokens[0].len() - 1].chars().all(|c| c.is_ascii_digit())
        {
            tokens[1]
        } else if !tokens.is_empty() {
            tokens[0]
        } else {
            continue;
        };
        if cand.contains('.') && is_valid_flatpak_ref(cand) && seen.insert(cand.to_string()) {
            refs.push(cand.to_string());
        }
    }
    refs.sort();
    refs
}

fn is_protected_or_held(pkg: &str, inv: &Inventory, prot: &Protection) -> bool {
    let norm = norm_pkg(pkg, &inv.pkgs);
    let bare = norm.split(':').next().unwrap_or(&norm);
    let orig_bare = pkg.split(':').next().unwrap_or(pkg);
    prot.why(&norm).is_some()
        || prot.why(pkg).is_some()
        || inv.held.contains(&norm)
        || inv.held.contains(pkg)
        || inv.held.contains(bare)
        || inv.held.contains(orig_bare)
}

fn sim_is_safe_leftover_removal(sim: &SimResult, inv: &Inventory, prot: &Protection) -> Option<Vec<String>> {
    if sim.rc != 0 || !sim.errors.is_empty() || !sim.install.is_empty() || !sim.held.is_empty() {
        return None;
    }
    let mut gone: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (n, _) in sim.gone() {
        let norm = norm_pkg(&n, &inv.pkgs);
        if !is_valid_pkg_name(&norm) || is_protected_or_held(&norm, inv, prot) {
            return None;
        }
        if seen.insert(norm.clone()) {
            gone.push(norm);
        }
    }
    gone.sort();
    (!gone.is_empty()).then_some(gone)
}

/// Check for orphaned leftover packages (`apt-get --dry-run autoremove`) or unused Flatpak
/// runtimes (`flatpak uninstall --unused --dry-run`) after a successful uninstall.
/// Filters out protected & held packages and re-simulates cleanly before offering removal.
/// Always read-only! Returns `None` if nothing safe & orphaned is found.
pub fn check_leftovers(
    ctx: &EnvCtx,
    kind: &str,
    flatpak_inst: &str,
    inv: &Inventory,
    prot: &Protection,
) -> Option<LeftoverCheck> {
    match kind {
        "deb" => {
            let (rc, out, err) = ctx.run_readonly("apt-get", &["--dry-run", "autoremove"]);
            if rc != 0 {
                return None;
            }
            let combined = format!("{out}\n{err}");
            let filtered: Vec<String> = parse_apt_autoremove_dry_run(&combined)
                .into_iter()
                .filter(|p| is_valid_pkg_name(p) && !is_protected_or_held(p, inv, prot))
                .collect();
            if filtered.is_empty() {
                return None;
            }

            // Re-simulate cleanly on the filtered candidate list; if removing the whole batch
            // pulls a protected/held/replacement package, narrow to candidates that simulate cleanly.
            let mut safe_targets = filtered.clone();
            let sim_ok = simulate_apt(ctx, "remove", &safe_targets, &[])
                .ok()
                .and_then(|s| sim_is_safe_leftover_removal(&s, inv, prot));
            let packages = if let Some(verified) = sim_ok {
                verified
            } else {
                safe_targets.retain(|pkg| {
                    simulate_apt(ctx, "remove", std::slice::from_ref(pkg), &[])
                        .ok()
                        .and_then(|s| sim_is_safe_leftover_removal(&s, inv, prot))
                        .is_some()
                });
                if safe_targets.is_empty() {
                    return None;
                }
                let re_sim = simulate_apt(ctx, "remove", &safe_targets, &[]).ok()?;
                sim_is_safe_leftover_removal(&re_sim, inv, prot)?
            };

            let pk = ctx.tool("pkexec")?;
            let apt = ctx.tool("apt-get")?;
            let mut argv = vec![
                pk,
                "--disable-internal-agent".to_string(),
                "/usr/bin/env".to_string(),
                "DEBIAN_FRONTEND=noninteractive".to_string(),
                "LC_ALL=C.UTF-8".to_string(),
                apt,
                "remove".to_string(),
                "--yes".to_string(),
            ];
            argv.extend(APT_OPTIONS.iter().map(|s| (*s).to_string()));
            argv.extend(safe_targets);
            verify_command_tokens(&argv).ok()?;
            Some(LeftoverCheck {
                kind: "deb".to_string(),
                packages,
                remove_argv: argv,
            })
        }
        "flatpak" => {
            let inst = if flatpak_inst == "system" {
                "system"
            } else {
                "user"
            };
            let inst_flag = format!("--{inst}");
            let (rc, out, _err) =
                ctx.run_readonly("flatpak", &["uninstall", "--unused", "--dry-run", &inst_flag]);
            if rc != 0 {
                return None;
            }
            let packages = parse_flatpak_unused_dry_run(&out);
            if packages.is_empty() {
                return None;
            }
            let fp = ctx.tool("flatpak")?;
            let mut argv = if inst == "system" {
                vec![ctx.tool("pkexec")?, "--disable-internal-agent".to_string()]
            } else {
                Vec::new()
            };
            argv.extend([
                fp,
                "uninstall".to_string(),
                "--noninteractive".to_string(),
                "-y".to_string(),
                inst_flag,
            ]);
            argv.extend(packages.iter().cloned());
            verify_command_tokens(&argv).ok()?;
            Some(LeftoverCheck {
                kind: "flatpak".to_string(),
                packages,
                remove_argv: argv,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_command_line_is_an_error_not_a_panic() {
        let (tx, _rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut log = String::new();
        let r = run_step_streaming(&[], &cancel, &tx, &mut log);
        assert!(r.is_err());
    }

    fn dummy_plan(kind: &str, main: Vec<&str>) -> Plan {
        Plan {
            program_key: format!("{kind}:demo"),
            kind: kind.to_string(),
            title: "Demo App".to_string(),
            refused: Vec::new(),
            main: main.into_iter().map(String::from).collect(),
            also: Vec::new(),
            freed: Some(1024),
            orphans: Vec::new(),
            notes: Vec::new(),
            trash: Vec::new(),
            kept: Vec::new(),
            handoff: None,
            repair_names: Vec::new(),
            sim: None,
            flatpak_inst: "user".to_string(),
            can_purge: true,
            purge_text: "Also delete settings / user data (purge)".to_string(),
        }
    }

    #[test]
    fn parse_apt_autoremove_dry_run_extracts_orphans() {
        let sample = "\
Reading package lists...
Building dependency tree...
The following packages will be REMOVED:
  libfoo1 libbar-data
0 upgraded, 0 newly installed, 2 to remove and 0 not upgraded.
Remv libbar-data [1.0-1]
Remv libfoo1:amd64 [2.3-4]
";
        assert_eq!(
            parse_apt_autoremove_dry_run(sample),
            vec!["libbar-data".to_string(), "libfoo1:amd64".to_string()]
        );
        assert!(parse_apt_autoremove_dry_run("0 to remove\n").is_empty());
    }

    #[test]
    fn parse_flatpak_unused_dry_run_extracts_refs() {
        let sample = "\
These runtimes in installation 'user' are pinned or unused:
        ID                              Branch   Op
 1.     org.freedesktop.Platform.GL     23.08    r
 2.     org.gnome.Platform              46       r
";
        assert_eq!(
            parse_flatpak_unused_dry_run(sample),
            vec![
                "org.freedesktop.Platform.GL".to_string(),
                "org.gnome.Platform".to_string()
            ]
        );
        assert!(parse_flatpak_unused_dry_run("Nothing unused to uninstall\n").is_empty());
    }

    #[test]
    fn build_commands_adds_purge_flags_when_requested() {
        let ctx = EnvCtx::from_env();
        let deb_pl = dummy_plan("deb", vec!["demo-pkg"]);
        if ctx.tool("apt-get").is_some() && ctx.tool("pkexec").is_some() {
            let no_purge = build_commands(&ctx, &deb_pl, false, false).unwrap();
            assert_eq!(no_purge.len(), 1);
            assert!(no_purge[0].1.contains(&"remove".to_string()));

            let with_purge = build_commands(&ctx, &deb_pl, false, true).unwrap();
            assert_eq!(with_purge.len(), 2);
            assert!(with_purge[1].1.contains(&"purge".to_string()));
        }

        let fp_pl = dummy_plan("flatpak", vec!["org.example.Demo"]);
        if ctx.tool("flatpak").is_some() {
            let no_purge = build_commands(&ctx, &fp_pl, false, false).unwrap();
            assert!(!no_purge[0].1.contains(&"--delete-data".to_string()));
            let with_purge = build_commands(&ctx, &fp_pl, false, true).unwrap();
            assert!(with_purge[0].1.contains(&"--delete-data".to_string()));
        }
    }

    #[test]
    fn check_trash_refuses_git_shell_and_config_parent_dirs() {
        let base = env::temp_dir().join(format!("nfua-prog-trash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let home = base.join("home");
        let cfg = home.join(".config");
        let data = home.join(".local/share");
        let shell_dir = data.join("nfua/shell");
        let dl_parent = home.join("Downloads/ParentWithGit");
        let dl_git = dl_parent.join("repo/.git");
        let top_dir = home.join("TopFolder");
        let ok_app = home.join("Applications/CleanApp");
        let appimage = home.join("CleanTool.AppImage");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&shell_dir).unwrap();
        fs::create_dir_all(&dl_git).unwrap();
        fs::create_dir_all(&top_dir).unwrap();
        fs::create_dir_all(&ok_app).unwrap();
        fs::write(&appimage, b"app").unwrap();

        let ctx = EnvCtx {
            root: root.to_string_lossy().into_owned(),
            bin: String::new(),
            home: home.to_string_lossy().into_owned(),
            shell_dir: shell_dir.to_string_lossy().into_owned(),
            xdg_config_home: cfg.to_string_lossy().into_owned(),
            xdg_data_home: data.to_string_lossy().into_owned(),
        };
        let mk_prog = |path: &Path| Program {
            key: "folder:test".into(),
            kind: "folder".into(),
            name: "test".into(),
            path: path.to_string_lossy().into_owned(),
            files: vec![(path.to_string_lossy().into_owned(), "folder".into())],
            ..Program::new("folder:test", "folder", "test")
        };

        assert!(check_trash(&ctx, dl_parent.to_str().unwrap(), &mk_prog(&dl_parent)).is_err());
        assert!(check_trash(&ctx, data.to_str().unwrap(), &mk_prog(&data)).is_err());
        assert!(check_trash(&ctx, top_dir.to_str().unwrap(), &mk_prog(&top_dir)).is_err());
        assert!(check_trash(&ctx, ok_app.to_str().unwrap(), &mk_prog(&ok_app)).is_ok());
        assert!(check_trash(&ctx, appimage.to_str().unwrap(), &mk_prog(&appimage)).is_ok());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_leftovers_filters_protected_and_held_and_resimulates() {
        let base = env::temp_dir().join(format!("nfua-prog-leftovers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let bin = base.join("bin");
        let home = base.join("home");
        fs::create_dir_all(root.join("var/lib/dpkg")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&home).unwrap();

        let mk_exec = |name: &str, body: &str| {
            let p = bin.join(name);
            fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            let mut perm = fs::metadata(&p).unwrap().permissions();
            perm.set_mode(0o755);
            fs::set_permissions(&p, perm).unwrap();
        };
        mk_exec("pkexec", "exit 0");
        mk_exec(
            "apt-get",
            r#"
case "$*" in
  *"--dry-run autoremove"*)
    echo "Remv libsafe-orphan [1.0]"
    echo "Remv cryptsetup [2.7]"
    echo "Remv held-pkg [1.2]"
    exit 0 ;;
  *"-s "*"remove"*"cryptsetup"*)
    echo "Remv cryptsetup [2.7]"
    exit 0 ;;
  *"-s "*"remove libsafe-orphan"*)
    echo "Remv libsafe-orphan [1.0]"
    exit 0 ;;
esac
exit 1
"#,
        );

        fs::write(
            root.join("var/lib/dpkg/status"),
            "\
Package: libsafe-orphan
Status: install ok installed
Priority: optional
Architecture: amd64
Version: 1.0
Description: orphan

Package: cryptsetup
Status: install ok installed
Priority: optional
Architecture: amd64
Version: 2.7
Description: crypto

Package: held-pkg
Status: hold ok installed
Priority: optional
Architecture: amd64
Version: 1.2
Description: held
",
        )
        .unwrap();

        let ctx = EnvCtx {
            root: root.to_string_lossy().into_owned(),
            bin: bin.to_string_lossy().into_owned(),
            home: home.to_string_lossy().into_owned(),
            shell_dir: home.join(".local/share/nfua/shell").to_string_lossy().into_owned(),
            xdg_config_home: home.join(".config").to_string_lossy().into_owned(),
            xdg_data_home: home.join(".local/share").to_string_lossy().into_owned(),
        };
        let (inv, _) = crate::inventory::scan_with_index(&ctx, false);
        let prot = Protection::build(&ctx, &inv);
        let res = check_leftovers(&ctx, "deb", "", &inv, &prot).expect("safe leftover remains");
        assert_eq!(res.packages, vec!["libsafe-orphan".to_string()]);
        assert!(!res.remove_argv.iter().any(|a| a == "cryptsetup" || a == "held-pkg"));

        let _ = fs::remove_dir_all(&base);
    }
}
