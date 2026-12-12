//! Not-responding detection (`_NET_WM_PING` state machine + `MOSTLY_MISSED`),
//! culprit priority ordering, `R25` hidden-game integration, and `--list --json` snapshot.

use std::collections::{HashMap, HashSet};
use std::env;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::protected::Protection;
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::procs;
use crate::x11_cad::{self, Atoms, WindowGeom, WindowInfo};

pub const MOSTLY_MISSED: f64 = 0.6;
pub const CONSIDERED_TYPES: &[&str] = &["normal", "dialog"];

static PING_TOKEN: AtomicU32 = AtomicU32::new(0x7cad_0000);

pub fn next_token() -> u32 {
    let prev = PING_TOKEN.fetch_add(1, Ordering::Relaxed);
    (prev.wrapping_add(1)) & 0x7fff_ffff
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowKey {
    Win(Window),
    Proc(u32),
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub win: Window,
    pub title: String,
    pub class: String,
    pub app: String,
    pub appid: String,
    pub pid: u32,
    pub pid_start: Option<u64>,
    pub sure: bool,
    pub owner: u32,
    pub geo: Option<WindowGeom>,
    pub override_redirect: bool,
    pub pinged: bool,
    pub answered: bool,
    pub hung: bool,
    pub checking: bool,
    pub miss_age: f64,
    pub win_type: &'static str,
    pub covers: bool,
    pub hint: String,
    pub window_hidden: bool,
    pub group: Vec<u32>,
    pub group_root: Option<u32>,
    pub group_starts: HashMap<u32, u64>,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub win: Window,
    pub title: String,
    pub app: String,
    pub appid: String,
    pub pid: u32,
    pub pid_start: Option<u64>,
    pub owner: u32,
    pub owner_start: Option<u64>,
    pub sure: bool,
    pub hint: String,
    pub kind: &'static str, // "hung" | "slow" | "hidden_game" | "focused" | "fullscreen" | "popup" | "window" | "picked"
    pub window_hidden: bool,
    pub protection: Protection,
    pub group: Vec<u32>,
    pub group_root: Option<u32>,
    pub group_starts: HashMap<u32, u64>,
    pub culprit: bool,
    pub state: String,
    pub age: f64,
}

impl Row {
    pub fn key(&self) -> RowKey {
        if self.win != 0 {
            RowKey::Win(self.win)
        } else {
            RowKey::Proc(self.group_root.unwrap_or(self.pid))
        }
    }
}

impl Candidate {
    pub fn key(&self) -> RowKey {
        if self.win != 0 {
            RowKey::Win(self.win)
        } else {
            RowKey::Proc(self.group_root.unwrap_or(self.pid))
        }
    }
}

pub fn covers(geo: Option<WindowGeom>, mon: (i32, i32, i32, i32)) -> bool {
    let Some(g) = geo else {
        return false;
    };
    let (mx, my, mw, mh) = mon;
    g.x <= mx && g.y <= my && g.x + g.w >= mx + mw && g.y + g.h >= my + mh
}

pub fn big(geo: Option<WindowGeom>, mon: (i32, i32, i32, i32), share: f64) -> bool {
    let Some(g) = geo else {
        return false;
    };
    if !g.viewable {
        return false;
    }
    let (mx, my, mw, mh) = mon;
    let iw = ((g.x + g.w).min(mx + mw) - g.x.max(mx)).max(0) as f64;
    let ih = ((g.y + g.h).min(my + mh) - g.y.max(my)).max(0) as f64;
    iw * ih >= share * (mw as f64) * (mh as f64)
}

pub fn considered(info: Option<WindowInfo>, pid: u32, active: bool) -> bool {
    considered_with(info, pid, active, procs::protection)
}

pub fn considered_with<F: Fn(u32) -> Protection>(
    info: Option<WindowInfo>,
    pid: u32,
    active: bool,
    protect: F,
) -> bool {
    let Some(inf) = info else {
        return false;
    };
    if !inf.viewable || !matches!(inf.state, "normal" | "none") {
        return false;
    }
    if !CONSIDERED_TYPES.contains(&inf.win_type) {
        return false;
    }
    if pid != 0 && !active && matches!(protect(pid), Protection::Critical | Protection::Session) {
        return false;
    }
    true
}

pub fn app_name(c: &Candidate) -> String {
    if !c.app.is_empty() {
        return c.app.clone();
    }
    if c.pid != 0 {
        let exe = procs::exe_name(c.pid);
        if !exe.is_empty() {
            return exe;
        }
    }
    if !c.class.is_empty() {
        return c.class.clone();
    }
    if c.pid != 0 {
        let d = procs::describe(c.pid);
        if !d.comm.is_empty() {
            return d.comm;
        }
        return if i18n::current_locale() == "en" {
            format!("process {}", c.pid)
        } else {
            format!("{} {}", i18n::tr("Process"), c.pid)
        };
    }
    i18n::tr("unknown program").to_string()
}

pub fn kind_text(kind: &str) -> &'static str {
    match kind {
        "hung" => i18n::tr("Not responding"),
        "slow" => i18n::tr("Not answering yet"),
        "hidden_game" => i18n::tr("Window hidden"),
        "focused" => i18n::tr("Last active window"),
        "fullscreen" => i18n::tr("Full screen"),
        "popup" => i18n::tr("Popup window"),
        "window" => i18n::tr("Running"),
        _ => "",
    }
}

/// Exact subtitle line matching `nfua_cad/page.py:row_detail(r)`.
pub fn row_detail(r: &Row) -> String {
    let is_en = i18n::current_locale() == "en";
    let mut bits: Vec<String> = Vec::new();
    if !r.app.is_empty()
        && r.app != r.title
        && !r.title.starts_with(&format!("{} (", r.app))
    {
        bits.push(r.app.clone());
    }
    if r.pid != 0 {
        if r.sure {
            bits.push(format!("pid {}", r.pid));
        } else {
            bits.push(format!("pid {} (claimed)", r.pid));
        }
    } else {
        bits.push(i18n::tr("unknown process").to_string());
    }
    if !r.hint.is_empty() {
        bits.push(r.hint.clone());
    }
    if r.kind == "hung" && r.age > 0.0 {
        if is_en {
            bits.push(format!("Not responding for {} s", r.age as i64));
        } else {
            bits.push(format!(
                "{}: {} {}",
                i18n::tr("Not responding"),
                r.age as i64,
                i18n::tr("s")
            ));
        }
    } else if r.kind == "slow" {
        if is_en {
            bits.push(format!("Not answering for {} s", (r.age as i64).max(1)));
        } else {
            bits.push(format!(
                "{}: {} {}",
                i18n::tr("Not answering yet"),
                (r.age as i64).max(1),
                i18n::tr("s")
            ));
        }
    } else {
        let kt = kind_text(r.kind);
        if !kt.is_empty() {
            bits.push(kt.to_string());
        }
    }
    match r.protection {
        Protection::Critical => bits.push(i18n::tr("part of the system: can't be ended here").to_string()),
        Protection::Session => bits.push(i18n::tr("part of the session").to_string()),
        Protection::None => {}
    }
    if !r.group.is_empty() {
        let n = r.group.len();
        if is_en {
            bits.push(format!(
                "game: {} {}",
                n,
                if n == 1 { "process" } else { "processes" }
            ));
        } else {
            bits.push(format!(
                "{}: {} {}",
                i18n::tr("Game"),
                n,
                if n == 1 {
                    i18n::tr("Process")
                } else {
                    i18n::tr("Processes")
                }
            ));
        }
    }
    if !r.state.is_empty() {
        bits.push(r.state.clone());
    }
    bits.join(" \u{00b7} ")
}

/// Pure culprit ordering matching `nfua_cad/hang.py:build_rows()` 1:1.
pub fn build_rows(
    cands: &[Candidate],
    active_history: &[Window],
    raw: bool,
    own_pid: u32,
    mon: (i32, i32, i32, i32),
    limit: usize,
) -> Vec<Row> {
    build_rows_with(
        cands,
        active_history,
        raw,
        own_pid,
        mon,
        limit,
        procs::protection,
        procs::game_group,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_rows_with<P, G>(
    cands: &[Candidate],
    active_history: &[Window],
    raw: bool,
    own_pid: u32,
    mon: (i32, i32, i32, i32),
    limit: usize,
    protect: P,
    group_fn: G,
) -> Vec<Row>
where
    P: Fn(u32) -> Protection,
    G: Fn(u32) -> (Option<u32>, Vec<u32>),
{
    let mut by_win: HashMap<Window, usize> = HashMap::new();
    for (idx, c) in cands.iter().enumerate() {
        if c.win != 0 {
            by_win.insert(c.win, idx);
        }
    }

    // Top-first stack of non-override, non-hidden windows
    let stack: Vec<usize> = (0..cands.len())
        .rev()
        .filter(|&i| !cands[i].override_redirect && !cands[i].window_hidden)
        .collect();
    let hidden: Vec<usize> = (0..cands.len())
        .filter(|&i| cands[i].window_hidden)
        .collect();
    let hung: Vec<usize> = stack.iter().copied().filter(|&i| cands[i].hung).collect();
    let last: Option<usize> = active_history.iter().find_map(|w| {
        let &idx = by_win.get(w)?;
        if !cands[idx].override_redirect {
            Some(idx)
        } else {
            None
        }
    });

    let mut mapped_pids: HashSet<u32> = HashSet::new();
    for &i in &stack {
        if cands[i].pid != 0 {
            mapped_pids.insert(cands[i].pid);
        }
        if cands[i].owner != 0 {
            mapped_pids.insert(cands[i].owner);
        }
    }

    let mut order: Vec<(usize, &'static str)> = Vec::new();
    let mut seen_wins: HashSet<Window> = HashSet::new();
    let mut seen_pids: HashSet<u32> = HashSet::new();

    let mut add = |idx: usize, kind: &'static str| {
        let c = &cands[idx];
        if c.win != 0 && seen_wins.contains(&c.win) {
            return;
        }
        if kind != "hung" && c.pid != 0 && protect(c.pid) == Protection::Critical {
            return;
        }
        if c.pid != 0 && (c.pid == own_pid || seen_pids.contains(&c.pid)) {
            return;
        }
        if kind == "hidden_game"
            && c.group
                .iter()
                .any(|p| seen_pids.contains(p) || mapped_pids.contains(p))
        {
            return;
        }
        order.push((idx, kind));
        if c.win != 0 {
            seen_wins.insert(c.win);
        }
        if c.pid != 0 {
            seen_pids.insert(c.pid);
        }
    };

    // (a) hung and last focused, (b) hung and full screen, (c) other hung, top first
    if let Some(li) = last {
        if cands[li].hung {
            add(li, "hung");
        }
    }
    for &i in &hung {
        if cands[i].covers {
            add(i, "hung");
        }
    }
    for &i in &hung {
        add(i, "hung");
    }

    // (c2) slow/checking windows: offered (never preselected)
    if let Some(li) = last {
        if cands[li].checking {
            add(li, "slow");
        }
    }
    for &i in &stack {
        if cands[i].checking {
            add(i, "slow");
        }
    }

    if raw {
        // (d) raw mode candidates: last focused, topmost full-screen, viewable popups
        if let Some(li) = last {
            add(li, "focused");
        }
        for &i in &stack {
            if cands[i].covers {
                add(i, "fullscreen");
                break;
            }
        }
        for i in (0..cands.len()).rev() {
            if cands[i].override_redirect && cands[i].geo.is_some_and(|g| g.viewable) {
                add(i, "popup");
            }
        }
    }

    // (d2) R25 withdrawn / unmapped games from /proc: before ordinary running windows
    for &i in &hidden {
        add(i, "hidden_game");
    }

    // (e) every other program with a window, top first, plus big override-redirect windows
    for &i in &stack {
        add(i, if cands[i].covers { "fullscreen" } else { "window" });
    }
    for i in (0..cands.len()).rev() {
        if cands[i].override_redirect && big(cands[i].geo, mon, 0.5) {
            add(i, if cands[i].covers { "fullscreen" } else { "window" });
        }
    }

    // Culprit (preselected in raw mode): ONLY confirmed hung window that is last active or covers screen
    let culprit_idx = order.first().and_then(|&(idx, kind)| {
        let c0 = &cands[idx];
        if kind == "hung" && c0.hung && (Some(idx) == last || c0.covers) {
            Some(idx)
        } else {
            None
        }
    });

    let mut rows = Vec::new();
    for &(idx, kind) in order.iter().take(limit) {
        let c = &cands[idx];
        let pid = c.pid;
        let owner = if c.owner != 0 { c.owner } else { pid };
        let (root, members, starts, row_group) = if !c.sure {
            (None, Vec::new(), HashMap::new(), Vec::new())
        } else if c.window_hidden {
            let mems = if !c.group.is_empty() {
                c.group.clone()
            } else if pid != 0 {
                vec![pid]
            } else {
                Vec::new()
            };
            let st = if !c.group_starts.is_empty() {
                c.group_starts.clone()
            } else {
                procs::snapshot_identities(&mems)
            };
            (c.group_root, mems.clone(), st, mems)
        } else {
            let (r, mems) = if pid != 0 {
                group_fn(pid)
            } else {
                (None, Vec::new())
            };
            let st = if !mems.is_empty() {
                procs::snapshot_identities(&mems)
            } else {
                HashMap::new()
            };
            let rg = if mems.len() > 1 || r.is_some() {
                mems.clone()
            } else {
                Vec::new()
            };
            (r, mems, st, rg)
        };
        let _ = members;
        let pid_start = if c.sure {
            c.pid_start
                .or_else(|| if pid != 0 { procs::pid_start(pid) } else { None })
        } else {
            None
        };
        let owner_start = if c.sure && owner != 0 {
            procs::pid_start(owner)
        } else {
            None
        };
        let appid = if !c.appid.is_empty() {
            c.appid.clone()
        } else if pid != 0 {
            procs::appid_of(pid)
        } else {
            String::new()
        };
        let app = app_name(c);
        let title = if !c.title.is_empty() {
            c.title.clone()
        } else {
            app.clone()
        };
        rows.push(Row {
            win: c.win,
            title,
            app,
            appid,
            pid,
            pid_start,
            owner,
            owner_start,
            sure: c.sure,
            hint: c.hint.clone(),
            kind,
            window_hidden: c.window_hidden,
            protection: if pid != 0 {
                protect(pid)
            } else {
                Protection::None
            },
            group: row_group,
            group_root: root,
            group_starts: starts,
            culprit: Some(idx) == culprit_idx,
            state: String::new(),
            age: c.miss_age,
        });
    }
    rows
}

/// Non-blocking periodic `_NET_WM_PING` state machine running inside the daemon's main loop.
pub struct PingTracker {
    pub first_miss: HashMap<Window, Instant>,
    pub hist: HashMap<Window, Vec<(Instant, bool)>>,
    pub rounds: u64,
    active_round: Option<ActiveRound>,
    next_round_at: Option<Instant>,
}

struct ActiveRound {
    token: u32,
    t0: Instant,
    deadline: Instant,
    pinged: HashSet<Window>,
    answered: HashSet<Window>,
    cands: Vec<Candidate>,
    cpu: HashMap<u32, u64>,
}

impl PingTracker {
    pub fn new() -> Self {
        Self {
            first_miss: HashMap::new(),
            hist: HashMap::new(),
            rounds: 0,
            active_round: None,
            next_round_at: None,
        }
    }

    pub fn reset(&mut self) {
        self.first_miss.clear();
        self.hist.clear();
        self.active_round = None;
        self.next_round_at = None;
    }

    pub fn start_now(&mut self) {
        self.reset();
        self.next_round_at = Some(Instant::now());
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if let Some(ref ar) = self.active_round {
            Some(ar.deadline)
        } else {
            self.next_round_at
        }
    }

    pub fn on_pong(&mut self, win: Window, token: u32) {
        if let Some(ref mut ar) = self.active_round {
            if ar.token == token {
                ar.answered.insert(win);
            }
        }
    }

    /// Advance the ping state machine; returns `Some(cands)` whenever a round completes.
    #[allow(clippy::too_many_arguments)]
    pub fn poll_step(
        &mut self,
        conn: &RustConnection,
        root: Window,
        atoms: &Atoms,
        xres_ok: bool,
        own_windows: &[Window],
        mon: (i32, i32, i32, i32),
        ping_ms: u64,
        hung_after_s: f64,
    ) -> Option<Vec<Candidate>> {
        let now = Instant::now();
        if let Some(ref ar) = self.active_round {
            let all_answered = ar.pinged.is_subset(&ar.answered);
            if all_answered || now >= ar.deadline {
                if let Some(finished) = self.active_round.take() {
                    let cands = self.finalize_round(finished, hung_after_s);
                    let elapsed = now.saturating_duration_since(
                        now.checked_sub(Duration::from_millis(ping_ms)).unwrap_or(now),
                    );
                    let _ = elapsed;
                    self.next_round_at = Some(Instant::now() + Duration::from_millis(600));
                    return Some(cands);
                }
            }
            return None;
        }

        if let Some(at) = self.next_round_at {
            if now >= at {
                self.next_round_at = None;
                let ar = begin_round(conn, root, atoms, xres_ok, own_windows, mon, ping_ms);
                let all_done = ar.pinged.is_empty();
                if all_done {
                    let cands = self.finalize_round(ar, hung_after_s);
                    self.next_round_at = Some(Instant::now() + Duration::from_secs(1));
                    return Some(cands);
                }
                self.active_round = Some(ar);
            }
        }
        None
    }

    fn finalize_round(&mut self, mut ar: ActiveRound, hung_after_s: f64) -> Vec<Candidate> {
        let now = Instant::now();
        let secs = now.saturating_duration_since(ar.t0).as_secs_f64().max(0.05);

        self.first_miss.retain(|w, _| ar.pinged.contains(w));
        self.hist.retain(|w, _| ar.pinged.contains(w));
        let keep_s = (2.0 * hung_after_s).max(1.0);

        for c in &mut ar.cands {
            let w = c.win;
            c.answered = ar.answered.contains(&w);
            if c.pinged {
                let h = self.hist.entry(w).or_default();
                h.push((ar.t0, c.answered));
                h.retain(|(ts, _)| now.saturating_duration_since(*ts).as_secs_f64() <= keep_s);
            }
            if c.pinged && !c.answered {
                self.first_miss.entry(w).or_insert(ar.t0);
            } else if c.answered {
                self.first_miss.remove(&w);
            }

            let mut age = self
                .first_miss
                .get(&w)
                .map(|t| now.saturating_duration_since(*t).as_secs_f64())
                .unwrap_or(0.0);
            let h = self.hist.get(&w);
            let total_h = h.map(|v| v.len()).unwrap_or(0);
            let misses: Vec<Instant> = h
                .map(|v| v.iter().filter(|(_, ans)| !*ans).map(|(ts, _)| *ts).collect())
                .unwrap_or_default();
            let first_miss_hist_age = misses
                .first()
                .map(|ts| now.saturating_duration_since(*ts).as_secs_f64())
                .unwrap_or(0.0);
            let mostly = misses.len() >= 3
                && first_miss_hist_age >= hung_after_s
                && (misses.len() as f64) >= MOSTLY_MISSED * (total_h as f64);
            if mostly && age == 0.0 {
                age = first_miss_hist_age;
            }
            c.miss_age = (age * 10.0).round() / 10.0;
            c.hung = (self.first_miss.contains_key(&w) && age >= hung_after_s) || mostly;
            c.checking = !c.hung
                && (self.first_miss.contains_key(&w)
                    || (misses.len() >= 3
                        && (misses.len() as f64) >= MOSTLY_MISSED * (total_h as f64)));
            if c.pid != 0 {
                c.hint = procs::hint(c.pid, ar.cpu.get(&c.pid).copied(), secs);
            }
        }

        // Append R25 hidden games from /proc
        let mut mapped_pids = HashSet::new();
        for c in &ar.cands {
            if c.pid != 0 {
                mapped_pids.insert(c.pid);
            }
            if c.owner != 0 {
                mapped_pids.insert(c.owner);
            }
        }
        let disp = env::var("DISPLAY").unwrap_or_default();
        for g in procs::hidden_games(&mapped_pids, Some(&disp)) {
            ar.cands.push(Candidate {
                win: 0,
                title: g.title,
                class: g.app.clone(),
                app: g.app,
                appid: g.appid,
                pid: g.pid,
                pid_start: Some(g.pid_start),
                sure: true,
                owner: g.pid,
                geo: None,
                override_redirect: false,
                pinged: false,
                answered: false,
                hung: false,
                checking: false,
                miss_age: 0.0,
                win_type: "hidden_game",
                covers: false,
                hint: g.hint,
                window_hidden: true,
                group: g.members,
                group_root: g.root,
                group_starts: g.starts,
            });
        }

        self.rounds = self.rounds.saturating_add(1);
        ar.cands
    }
}

impl Default for PingTracker {
    fn default() -> Self {
        Self::new()
    }
}

fn begin_round(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    xres_ok: bool,
    own_windows: &[Window],
    mon: (i32, i32, i32, i32),
    ping_ms: u64,
) -> ActiveRound {
    let active = x11_cad::active_window(conn, root, atoms);
    let clients: Vec<Window> = x11_cad::clients(conn, root, atoms)
        .into_iter()
        .filter(|w| !own_windows.contains(w))
        .collect();
    let mut seen_clients: HashSet<Window> = clients.iter().copied().collect();
    let token = next_token();
    let t0 = Instant::now();
    let mut pinged = HashSet::new();
    let mut cands = Vec::new();
    let mut cpu = HashMap::new();

    for w in clients {
        let info = x11_cad::window_info(conn, atoms, w);
        let (mut pid, mut sure) = x11_cad::window_pid(conn, atoms, xres_ok, w);
        let mut owner = pid;
        let claimed = x11_cad::claimed_pid(conn, atoms, w);
        if claimed != 0 && claimed != pid {
            let (rp, ro) = procs::resolve(if sure { pid } else { 0 }, claimed);
            pid = rp;
            owner = ro;
            sure = sure && owner != 0;
        }
        if !considered(info, pid, w == active) {
            continue;
        }
        if x11_cad::ping_window(conn, atoms, w, token) {
            pinged.insert(w);
        }
        if pid != 0 {
            cpu.entry(pid).or_insert_with(|| procs::cpu_ticks(pid).unwrap_or(0));
        }
        let (title, _name, class) = x11_cad::window_text(conn, atoms, w);
        let geo = x11_cad::geometry(conn, root, w);
        let cov = covers(geo, mon);
        cands.push(Candidate {
            win: w,
            title,
            class,
            app: String::new(),
            appid: String::new(),
            pid,
            pid_start: None,
            sure,
            owner,
            geo,
            override_redirect: false,
            pinged: pinged.contains(&w),
            answered: false,
            hung: false,
            checking: false,
            miss_age: 0.0,
            win_type: info.map(|i| i.win_type).unwrap_or("normal"),
            covers: cov,
            hint: String::new(),
            window_hidden: false,
            group: Vec::new(),
            group_root: None,
            group_starts: HashMap::new(),
        });
    }
    let _ = conn.sync();

    for w in x11_cad::overrides(conn, root, own_windows) {
        let target = x11_cad::client_of(conn, atoms, w);
        let is_wrapped_client = target != w;
        if is_wrapped_client
            && (own_windows.contains(&target) || !seen_clients.insert(target)) {
                continue;
            }
        let (mut pid, mut sure) = x11_cad::window_pid(conn, atoms, xres_ok, target);
        let mut owner = pid;
        if is_wrapped_client {
            let claimed = x11_cad::claimed_pid(conn, atoms, target);
            if claimed != 0 && claimed != pid {
                let (rp, ro) = procs::resolve(if sure { pid } else { 0 }, claimed);
                pid = rp;
                owner = ro;
                sure = sure && owner != 0;
            }
            let info = x11_cad::window_info(conn, atoms, target);
            if !considered(info, pid, target == active) {
                continue;
            }
        }
        if pid != 0 && matches!(procs::protection(pid), Protection::Critical | Protection::Session) {
            continue;
        }
        let (title, _name, class) = x11_cad::window_text(conn, atoms, target);
        let geo = x11_cad::geometry(conn, root, if is_wrapped_client { target } else { w })
            .or_else(|| x11_cad::geometry(conn, root, w));
        let cov = covers(geo, mon);
        cands.push(Candidate {
            win: target,
            title,
            class,
            app: String::new(),
            appid: String::new(),
            pid,
            pid_start: None,
            sure,
            owner,
            geo,
            override_redirect: !is_wrapped_client,
            pinged: false,
            answered: false,
            hung: false,
            checking: false,
            miss_age: 0.0,
            win_type: if is_wrapped_client { "normal" } else { "override" },
            covers: cov,
            hint: String::new(),
            window_hidden: false,
            group: Vec::new(),
            group_root: None,
            group_starts: HashMap::new(),
        });
    }

    ActiveRound {
        token,
        t0,
        deadline: t0 + Duration::from_millis(ping_ms),
        pinged,
        answered: HashSet::new(),
        cands,
        cpu,
    }
}

/// One-shot `--list --json` snapshot matching `nfua_cad/listing.py:snapshot()` 1:1.
pub fn list_snapshot(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    xres_ok: bool,
    xi2_ok: bool,
    ping_ms: u64,
) -> Value {
    x11_cad::select_root_events(conn, root, false, true);
    let clients = x11_cad::clients(conn, root, atoms);
    let token = next_token();
    let mut pinged = HashSet::new();
    for &w in &clients {
        if x11_cad::ping_window(conn, atoms, w, token) {
            pinged.insert(w);
        }
    }
    let _ = conn.sync();

    let mut answered = HashSet::new();
    let deadline = Instant::now() + Duration::from_millis(ping_ms);
    let xfd = conn.stream().as_raw_fd();
    while Instant::now() < deadline && !pinged.is_subset(&answered) {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            if let Event::ClientMessage(cm) = ev {
                let d32 = cm.data.as_data32();
                if cm.type_ == atoms.wm_protocols
                    && d32[0] == atoms.net_wm_ping
                    && d32[1] == token
                {
                    answered.insert(d32[2]);
                }
            }
        }
        if pinged.is_subset(&answered) {
            break;
        }
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(50) as libc::c_int;
        if rem <= 0 {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, rem);
        }
    }
    x11_cad::select_root_events(conn, root, false, false);

    let active = x11_cad::active_window(conn, root, atoms);
    let mut out_windows = Vec::new();
    let mut mapped_pids = HashSet::new();

    for &w in clients.iter().rev() {
        let (mut pid, sure) = x11_cad::window_pid(conn, atoms, xres_ok, w);
        let mut owner = pid;
        let claimed = x11_cad::claimed_pid(conn, atoms, w);
        if claimed != 0 && claimed != pid {
            let (rp, ro) = procs::resolve(if sure { pid } else { 0 }, claimed);
            pid = rp;
            owner = ro;
        }
        let (title, instance_name, class_name) = x11_cad::window_text(conn, atoms, w);
        let desc = if pid != 0 {
            procs::describe(pid)
        } else {
            procs::ProcDesc {
                comm: String::new(),
                state: String::new(),
            }
        };
        let (groot, ggroup) = if pid != 0 {
            procs::game_group(pid)
        } else {
            (None, Vec::new())
        };
        let info = x11_cad::window_info(conn, atoms, w);
        let is_cons = considered(info, pid, w == active);
        if is_cons {
            if pid != 0 {
                mapped_pids.insert(pid);
            }
            if owner != 0 {
                mapped_pids.insert(owner);
            }
        }
        let geom = x11_cad::geometry(conn, root, w).map(|g| {
            json!({
                "x": g.x, "y": g.y, "w": g.w, "h": g.h,
                "override": g.override_redirect, "viewable": g.viewable
            })
        });
        let prot = if pid != 0 {
            procs::protection(pid).as_str()
        } else {
            None
        };
        let game_group_out: Vec<u32> = if ggroup.len() > 1 || groot.is_some() {
            ggroup
        } else {
            Vec::new()
        };
        out_windows.push(json!({
            "window": w,
            "title": title,
            "class": class_name,
            "instance": instance_name,
            "pid": pid,
            "pid_from_xres": sure,
            "x_owner": owner,
            "claimed_pid": claimed,
            "exe_name": if pid != 0 { procs::exe_name(pid) } else { String::new() },
            "appid": if pid != 0 { procs::appid_of(pid) } else { String::new() },
            "type": info.map(|i| i.win_type),
            "wm_state": info.map(|i| i.state),
            "viewable": info.map(|i| i.viewable),
            "considered": is_cons,
            "comm": desc.comm,
            "state": desc.state,
            "pings": pinged.contains(&w),
            "answered": answered.contains(&w),
            "hung": pinged.contains(&w) && !answered.contains(&w),
            "active": w == active,
            "protection": prot,
            "game_group": game_group_out,
            "geometry": geom,
        }));
    }

    let disp = env::var("DISPLAY").unwrap_or_default();
    let hidden: Vec<Value> = procs::hidden_games(&mapped_pids, Some(&disp))
        .into_iter()
        .map(|g| {
            json!({
                "window": 0,
                "title": g.title,
                "app": g.app,
                "pid": g.pid,
                "pid_start": g.pid_start,
                "exe_name": g.exe_name,
                "comm": g.comm,
                "state": g.state,
                "appid": g.appid,
                "window_hidden": true,
                "label": "Window hidden",
                "protection": g.protection.as_str(),
                "group_root": g.root,
                "game_group": g.members,
                "hint": g.hint,
            })
        })
        .collect();

    json!({
        "ping_ms": ping_ms,
        "note": "hung = no answer within ping_ms in this one round; the page lists a window as Not responding after not_responding_s without an answer (or with most pings missed); hidden_games = live game processes with no mapped window",
        "xres": xres_ok,
        "xi2": xi2_ok,
        "windows": out_windows,
        "hidden_games": hidden,
        "protected_list": procs::protected_file_path(),
    })
}

use std::os::fd::AsRawFd;

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_cand(win: Window, title: &str, pid: u32) -> Candidate {
        Candidate {
            win,
            title: title.to_string(),
            class: title.to_string(),
            app: String::new(),
            appid: String::new(),
            pid,
            pid_start: Some(100),
            sure: true,
            owner: pid,
            geo: Some(WindowGeom {
                x: 0,
                y: 0,
                w: 800,
                h: 600,
                override_redirect: false,
                viewable: true,
            }),
            override_redirect: false,
            pinged: true,
            answered: true,
            hung: false,
            checking: false,
            miss_age: 0.0,
            win_type: "normal",
            covers: false,
            hint: String::new(),
            window_hidden: false,
            group: Vec::new(),
            group_root: None,
            group_starts: HashMap::new(),
        }
    }

    #[test]
    fn test_build_rows_culprit_order_and_hidden_games() {
        struct Restore(String);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(&self.0);
            }
        }
        let _lk = crate::TEST_LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = i18n::active_locale();
        let _ = i18n::set_active_locale("en");
        let _restore = Restore(prev);

        let mut normal = mk_cand(10, "Browser", 1010);
        normal.answered = true;

        let mut hung_fs = mk_cand(20, "Hung Game", 1020);
        hung_fs.hung = true;
        hung_fs.covers = true;
        hung_fs.miss_age = 6.2;

        let mut hidden = mk_cand(0, "GTAIV.exe (AppId 12210)", 1030);
        hidden.window_hidden = true;
        hidden.app = "GTAIV.exe".into();
        hidden.appid = "12210".into();
        hidden.group = vec![1029, 1030, 1031];
        hidden.group_root = Some(1029);

        let cands = vec![normal, hung_fs, hidden];
        let rows = build_rows_with(
            &cands,
            &[10],
            true,
            99999,
            (0, 0, 3840, 2160),
            40,
            |_| Protection::None,
            |_| (None, Vec::new()),
        );
        // Order: hung fullscreen first (culprit!), then last focused (raw), then hidden game,
        // no duplicates
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].win, 20);
        assert!(rows[0].culprit);
        assert_eq!(rows[0].kind, "hung");
        assert_eq!(rows[1].win, 10);
        assert_eq!(rows[1].kind, "focused");
        assert_eq!(rows[2].win, 0);
        assert_eq!(rows[2].kind, "hidden_game");
        assert!(rows[2].window_hidden);
        assert!(row_detail(&rows[2]).contains("Window hidden"));
        assert!(row_detail(&rows[2]).contains("game: 3 processes"));
    }
}
