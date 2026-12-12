//! Text output: topology report, plan report and the flicker-free live cockpit.

use std::fmt::Write as _;
use std::io::{self, Write};

use crate::engine::{Row, Snapshot};
use crate::topology::{fmt_kb, Topology};

pub struct Style {
    pub color: bool,
}

impl Style {
    pub fn detect() -> Self {
        // SAFETY: isatty has no preconditions.
        let tty = unsafe { libc::isatty(1) } == 1;
        Style { color: tty && std::env::var_os("NO_COLOR").is_none() }
    }
    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
    pub fn bold(&self, t: &str) -> String {
        self.paint("1", t)
    }
    pub fn dim(&self, t: &str) -> String {
        self.paint("2", t)
    }
    pub fn green(&self, t: &str) -> String {
        self.paint("32", t)
    }
    pub fn yellow(&self, t: &str) -> String {
        self.paint("33", t)
    }
    pub fn red(&self, t: &str) -> String {
        self.paint("31", t)
    }
    pub fn cyan(&self, t: &str) -> String {
        self.paint("36", t)
    }
    pub fn magenta(&self, t: &str) -> String {
        self.paint("35", t)
    }
}

pub fn topology_text(t: &Topology, s: &Style) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "{}  {}", s.bold("CPU:       "), t.cpu_model);
    let _ = writeln!(o, "{}  {}", s.bold("Topology:  "), s.cyan(&t.badge()));
    let _ = writeln!(o, "{}  {} ({} online)", s.bold("CPUs:      "), t.online.to_list(), t.online.len());
    for g in &t.groups {
        let mut extra = String::new();
        if let Some(c) = g.capacity {
            let _ = write!(extra, ", capacity {c}");
        }
        if let Some(f) = g.max_khz {
            let _ = write!(extra, ", max {:.2} GHz", f as f64 / 1e6);
        }
        let _ = writeln!(
            o,
            "{}  {:<12} {} L3{}",
            s.bold(&format!("Group {:<5}", g.id)),
            g.cpus.to_list(),
            fmt_kb(g.l3_kb),
            extra
        );
    }
    let _ = writeln!(o, "{}  {} → {}", s.bold("Game lane: "), s.green(&t.game_label), t.game_cpus.to_list());
    let bg = if t.bg_cpus.is_empty() { "-".to_string() } else { t.bg_cpus.to_list() };
    let _ = writeln!(o, "{}  {} → {}", s.bold("Background:"), s.yellow(&t.bg_label), bg);
    let mode = if t.has_split() {
        "affinity split + priority"
    } else {
        "priority only (no second lane)"
    };
    let _ = writeln!(o, "{}  {}", s.bold("Dispatch:  "), mode);
    let se = &t.sched_ext;
    let se_text = if se.available {
        format!("{} (state: {})", se.label(), se.state)
    } else {
        "unavailable (kernel without sched_ext)".into()
    };
    let _ = writeln!(o, "{}  {}", s.bold("sched_ext: "), se_text);
    o
}

pub fn bar(pct: f64, width: usize, s: &Style) -> String {
    let pct = pct.clamp(0.0, 100.0);
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    let fill = "█".repeat(filled.min(width));
    let empty = "░".repeat(width - filled.min(width));
    let painted = if pct >= 85.0 {
        s.red(&fill)
    } else if pct >= 60.0 {
        s.yellow(&fill)
    } else {
        s.green(&fill)
    };
    format!("{painted}{}", s.dim(&empty))
}

fn trunc(t: &str, n: usize) -> String {
    if t.chars().count() <= n {
        t.to_string()
    } else {
        let mut x: String = t.chars().take(n.saturating_sub(1)).collect();
        x.push('…');
        x
    }
}

fn rows_table(o: &mut String, rows: &[Row], max: usize, s: &Style) {
    if rows.is_empty() {
        let _ = writeln!(o, "  {}", s.dim("(none)"));
        return;
    }
    let _ = writeln!(
        o,
        "  {}",
        s.dim(&format!("{:>7}  {:<22} {:>4} {:>7}  {:<10} {:>4}  {}", "PID", "NAME", "THR", "CPU%", "CPUS", "NICE", "WHY"))
    );
    for r in rows.iter().take(max) {
        let nice = r.nice.map(|n| format!("{n:+}")).unwrap_or_else(|| "-".into());
        let _ = writeln!(
            o,
            "  {:>7}  {:<22} {:>4} {:>7.1}  {:<10} {:>4}  {}",
            r.pid,
            trunc(&r.name, 22),
            r.threads,
            r.cpu_pct,
            trunc(&r.cpus, 10),
            nice,
            s.dim(&trunc(&r.reason, 30))
        );
    }
    if rows.len() > max {
        let _ = writeln!(o, "  {}", s.dim(&format!("… {} more", rows.len() - max)));
    }
}

fn clock(t: f64) -> String {
    let secs = t as i64;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let tt: libc::time_t = secs as libc::time_t;
    // SAFETY: valid pointers to locals.
    unsafe {
        libc::localtime_r(&tt, &mut tm);
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Render one cockpit frame (pure: used by `--watch` and tests).
pub fn cockpit(snap: &Snapshot, source: &str, width: usize, s: &Style) -> String {
    let mut o = String::new();
    let t = &snap.topology;
    let _ = writeln!(o, "{}  {}", s.bold("NFUA Smart Core & CCD Dispatcher"), s.dim(source));
    let _ = writeln!(o, "{}", t.cpu_model);
    let _ = writeln!(o, "{}  ·  sched_ext: {}", s.cyan(&t.badge), t.sched_ext);
    let _ = writeln!(o);
    let bw = width.saturating_sub(40).clamp(10, 50);
    let _ = writeln!(
        o,
        "{:<26} {} {:>5.1}%",
        format!("{} (Game Lane)", trunc(&t.game_label, 12)),
        bar(snap.util.game_pct, bw, s),
        snap.util.game_pct
    );
    if !t.bg_cpus.is_empty() {
        let _ = writeln!(
            o,
            "{:<26} {} {:>5.1}%",
            format!("{} (Background)", trunc(&t.bg_label, 12)),
            bar(snap.util.bg_pct, bw, s),
            snap.util.bg_pct
        );
    }
    let _ = writeln!(o, "{:<26} {} {:>5.1}%", "All cores", bar(snap.util.total_pct, bw, s), snap.util.total_pct);
    let _ = writeln!(o);
    let state = match snap.mode {
        crate::engine::Mode::Idle => s.green(&snap.mode_label),
        crate::engine::Mode::GamingPinned => s.magenta(&snap.mode_label),
        crate::engine::Mode::GamingSpill => s.red(&snap.mode_label),
    };
    let apply = if snap.live { s.green("LIVE") } else { s.yellow("DRY RUN") };
    let _ = writeln!(o, "{} {}   [{}]", s.bold("State:"), state, apply);
    if let Some(g) = &snap.game {
        let hint = match g.hint {
            crate::config::Hint::PreferAllCores => "prefers all cores",
            crate::config::Hint::PreferSingleCcd => "prefers one CCD",
        };
        let _ = writeln!(
            o,
            "{} {}  ({:.0}s, {}{})",
            s.bold("Game: "),
            g.name,
            g.seconds,
            hint,
            g.all_cores_reason.as_ref().map(|r| format!(", {r}")).unwrap_or_default()
        );
    }
    let _ = writeln!(o);
    let _ = writeln!(o, "{}", s.bold(&format!("Game processes → {} ({})", t.game_label, t.game_cpus)));
    rows_table(&mut o, &snap.games, 6, s);
    let _ = writeln!(o);
    let bg_title = if t.bg_cpus.is_empty() {
        "Background processes → lower priority".to_string()
    } else {
        format!("Evicted background → {} ({})", t.bg_label, t.bg_cpus)
    };
    let _ = writeln!(o, "{}", s.bold(&bg_title));
    rows_table(&mut o, &snap.background, 8, s);
    let _ = writeln!(o);
    let _ = writeln!(o, "{}", s.bold("Recent events"));
    if snap.events.is_empty() {
        let _ = writeln!(o, "  {}", s.dim("(none yet)"));
    }
    for e in snap.events.iter().rev().take(6) {
        let _ = writeln!(o, "  {}  {}", s.dim(&clock(e.t)), trunc(&e.text, width.saturating_sub(14).max(20)));
    }
    if snap.errors > 0 {
        let _ = writeln!(o, "  {}", s.yellow(&format!("{} change(s) refused by the system", snap.errors)));
    }
    let _ = writeln!(o);
    let _ = write!(o, "{}", s.dim("Ctrl+C to quit"));
    o
}

pub fn term_width() -> usize {
    // SAFETY: ioctl with a valid winsize pointer.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    100
}

/// Alternate-screen frame painter: overwrites lines in place (no clear → no flicker).
pub struct Screen {
    active: bool,
}

impl Screen {
    pub fn enter() -> Self {
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[H\x1b[2J");
        let _ = out.flush();
        Screen { active: true }
    }
    pub fn frame(&mut self, text: &str) {
        let mut buf = String::with_capacity(text.len() + 256);
        buf.push_str("\x1b[H");
        for line in text.lines() {
            buf.push_str(line);
            buf.push_str("\x1b[K\r\n");
        }
        buf.push_str("\x1b[J");
        let mut out = io::stdout();
        let _ = out.write_all(buf.as_bytes());
        let _ = out.flush();
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.active {
            let mut out = io::stdout();
            let _ = out.write_all(b"\x1b[?25h\x1b[?1049l");
            let _ = out.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::affinity::MockBackend;
    use crate::config::{Config, Profiles};
    use crate::engine::Engine;
    use crate::topology::{discover, testfs::cpu_tree};

    #[test]
    fn cockpit_and_topology_render() {
        let t = cpu_tree("mon", "Test 16-Core Processor", "AuthenticAMD", 16, &[("0-7", "32768K"), ("8-15", "32768K")]);
        let topo = discover(&t.roots(), 0);
        let plain = Style { color: false };
        let text = topology_text(&topo, &plain);
        assert!(text.contains("Dual-CCD 8+8 · 32MB+32MB L3"));
        assert!(text.contains("Game lane:   CCD0 → 0-7"));
        assert!(text.contains("sched_ext:   unavailable"));
        let e = Engine::new(topo, Config::default(), MockBackend::new(0), Profiles::new());
        let frame = cockpit(&e.snapshot(0.0, true), "test", 100, &plain);
        assert!(frame.contains("State: IDLE"));
        assert!(frame.contains("CCD0 (Game Lane)"));
        assert!(frame.contains("CCD1 (Background)"));
        assert!(!frame.contains('\x1b'), "no escapes without color");
        assert_eq!(bar(50.0, 10, &plain), "█████░░░░░");
    }
}
