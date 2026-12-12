//! Clock state engine & atomic persistence matching `nfua_clock/engine.py` + `store.py` 1:1.

use crate::durations;
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const APP: &str = "nfua-clock";
pub const SHORT: &str = "clock";
pub const DISPLAY_NAME: &str = "Clock";
pub const VERSION: &str = "0.1.0";
pub const MAX_PRESETS: usize = 12;
pub const RING_KEEP: f64 = 15.0 * 60.0;
pub const DEFAULT_PRESETS: &[u64] = &[60, 180, 300, 600, 1500];
pub type LapRow = (usize, f64, f64);

pub fn wall_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub theme: String,
    pub presets: Vec<u64>,
    pub sound: String,
    pub sound_repeat: i64,
    pub notify: bool,
    pub snooze_minutes: i64,
    pub focus_minutes: i64,
    pub short_break_minutes: i64,
    pub long_break_minutes: i64,
    pub rounds_before_long: i64,
    pub focus_auto_start: bool,
    pub focus_dnd: bool,
    pub logo_progress: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "follow".into(),
            presets: DEFAULT_PRESETS.to_vec(),
            sound: "alarm-clock-elapsed".into(),
            sound_repeat: 3,
            notify: true,
            snooze_minutes: 5,
            focus_minutes: 25,
            short_break_minutes: 5,
            long_break_minutes: 15,
            rounds_before_long: 4,
            focus_auto_start: false,
            focus_dnd: false,
            logo_progress: true,
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        paths::xdg_base(XdgKind::Config)
            .join("nfua")
            .join(SHORT)
            .join("settings.json")
    }

    pub fn load() -> Self {
        let map = config::read(&Self::path());
        Self::from_map(&map)
    }

    pub fn from_map(map: &Map<String, Value>) -> Self {
        let mut s = Self::default();
        if let Some(v) = map.get("theme").and_then(Value::as_str) {
            if matches!(v, "follow" | "light" | "dark") {
                s.theme = v.to_string();
            }
        }
        if let Some(v) = map.get("presets") {
            if let Ok(p) = parse_presets_value(v) {
                s.presets = p;
            }
        }
        if let Some(v) = map.get("sound").and_then(Value::as_str) {
            let t = v.trim();
            if !t.is_empty() && t.len() <= 200 && !t.chars().any(|c| (c as u32) < 32) {
                s.sound = if t.eq_ignore_ascii_case("off") {
                    "off".into()
                } else {
                    t.into()
                };
            }
        }
        if let Some(n) = map.get("sound_repeat").and_then(Value::as_i64) {
            if (1..=20).contains(&n) {
                s.sound_repeat = n;
            }
        }
        if let Some(b) = map.get("notify").and_then(Value::as_bool) {
            s.notify = b;
        }
        if let Some(n) = map.get("snooze_minutes").and_then(Value::as_i64) {
            if (1..=60).contains(&n) {
                s.snooze_minutes = n;
            }
        }
        if let Some(n) = map.get("focus_minutes").and_then(Value::as_i64) {
            if (1..=180).contains(&n) {
                s.focus_minutes = n;
            }
        }
        if let Some(n) = map.get("short_break_minutes").and_then(Value::as_i64) {
            if (1..=60).contains(&n) {
                s.short_break_minutes = n;
            }
        }
        if let Some(n) = map.get("long_break_minutes").and_then(Value::as_i64) {
            if (1..=120).contains(&n) {
                s.long_break_minutes = n;
            }
        }
        if let Some(n) = map.get("rounds_before_long").and_then(Value::as_i64) {
            if (1..=12).contains(&n) {
                s.rounds_before_long = n;
            }
        }
        if let Some(b) = map.get("focus_auto_start").and_then(Value::as_bool) {
            s.focus_auto_start = b;
        }
        if let Some(b) = map.get("focus_dnd").and_then(Value::as_bool) {
            s.focus_dnd = b;
        }
        if let Some(b) = map.get("logo_progress").and_then(Value::as_bool) {
            s.logo_progress = b;
        }
        s
    }

    pub fn save_key(&self, key: &str, val: Value) -> Result<(), String> {
        // Unit tests drive the UI (spinboxes, presets) and must never touch the real
        // settings file of the person running them.
        if cfg!(test) {
            return Ok(());
        }
        let mut patch = Map::new();
        patch.insert(key.to_string(), val);
        config::merge_write(&Self::path(), &patch, &[], true).map(|_| ())
    }

    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("theme".into(), json!(self.theme));
        m.insert("presets".into(), json!(self.presets));
        m.insert("sound".into(), json!(self.sound));
        m.insert("sound_repeat".into(), json!(self.sound_repeat));
        m.insert("notify".into(), json!(self.notify));
        m.insert("snooze_minutes".into(), json!(self.snooze_minutes));
        m.insert("focus_minutes".into(), json!(self.focus_minutes));
        m.insert("short_break_minutes".into(), json!(self.short_break_minutes));
        m.insert("long_break_minutes".into(), json!(self.long_break_minutes));
        m.insert("rounds_before_long".into(), json!(self.rounds_before_long));
        m.insert("focus_auto_start".into(), json!(self.focus_auto_start));
        m.insert("focus_dnd".into(), json!(self.focus_dnd));
        m.insert("logo_progress".into(), json!(self.logo_progress));
        m
    }
}

pub fn parse_presets_value(v: &Value) -> Result<Vec<u64>, String> {
    let mut out = Vec::new();
    match v {
        Value::String(s) => {
            for part in s.replace(';', ",").split(',') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                let secs = durations::parse(p)?;
                if !out.contains(&secs) {
                    out.push(secs);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                let secs = match item {
                    Value::Number(n) => {
                        let f = n.as_f64().ok_or("invalid preset number")?;
                        let r = f.round();
                        if !(1.0..=(durations::MAX_SECS as f64)).contains(&r) {
                            return Err("preset out of range".into());
                        }
                        r as u64
                    }
                    Value::String(s) => durations::parse(s)?,
                    _ => return Err("a list of lengths, e.g. 1m,3m,5m,10m,25m".into()),
                };
                if !out.contains(&secs) {
                    out.push(secs);
                }
            }
        }
        _ => return Err("a list of lengths, e.g. 1m,3m,5m,10m,25m".into()),
    }
    if out.len() > MAX_PRESETS {
        return Err(format!("at most {MAX_PRESETS} presets"));
    }
    out.sort_unstable();
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerState {
    Running,
    Paused,
    Idle,
    Done,
}

impl TimerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Idle => "idle",
            Self::Done => "done",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "running" => Some(Self::Running),
            "paused" => Some(Self::Paused),
            "idle" => Some(Self::Idle),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TimerItem {
    pub id: String,
    pub label: String,
    pub total: f64,
    pub state: TimerState,
    pub ends_at: Option<f64>,
    pub left: f64,
    pub done_at: Option<f64>,
    pub missed: bool,
    pub rung: bool,
}

#[derive(Debug, Clone, Default)]
pub struct StopwatchState {
    pub running: bool,
    pub started_at: Option<f64>,
    pub base: f64,
    pub laps: Vec<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPhase {
    Idle,
    Focus,
    Short,
    Long,
}

impl FocusPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Focus => "focus",
            Self::Short => "short",
            Self::Long => "long",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Idle => "Not started",
            Self::Focus => "Focus",
            Self::Short => "Short break",
            Self::Long => "Long break",
        }
    }

    pub fn localized_name(self) -> &'static str {
        i18n::tr(self.display_name())
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "idle" => Some(Self::Idle),
            "focus" => Some(Self::Focus),
            "short" => Some(Self::Short),
            "long" => Some(Self::Long),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusRunState {
    Idle,
    Running,
    Paused,
    Waiting,
}

impl FocusRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Waiting => "waiting",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "idle" => Some(Self::Idle),
            "running" => Some(Self::Running),
            "paused" => Some(Self::Paused),
            "waiting" => Some(Self::Waiting),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FocusState {
    pub phase: FocusPhase,
    pub round: u32,
    pub state: FocusRunState,
    pub ends_at: Option<f64>,
    pub left: f64,
    pub total: f64,
    pub today_date: String,
    pub today_count: u32,
}

impl Default for FocusState {
    fn default() -> Self {
        Self {
            phase: FocusPhase::Idle,
            round: 1,
            state: FocusRunState::Idle,
            ends_at: None,
            left: 0.0,
            total: 0.0,
            today_date: String::new(),
            today_count: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AlarmItem {
    pub id: String,
    pub label: String,
    pub time: String, // "HH:MM"
    pub days: Vec<u8>, // 0=Mon..6=Sun; empty=once
    pub on: bool,
    pub next: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct RingingAlarm {
    pub id: String,
    pub label: String,
    pub at: f64,
    pub missed: bool,
}

#[derive(Debug, Clone)]
pub enum DueEvent {
    Timer {
        id: String,
        label: String,
        at: f64,
        missed: bool,
        total: f64,
    },
    Focus {
        phase_name: String,
        next_name: String,
        at: f64,
        missed: bool,
        waiting: bool,
    },
    Alarm {
        id: String,
        label: String,
        at: f64,
        missed: bool,
    },
}

pub fn local_tm(ts: f64) -> libc::tm {
    let t = ts.floor() as libc::time_t;
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut out);
    }
    out
}

pub fn local_date(ts: f64) -> String {
    let tm = local_tm(ts);
    format!(
        "{:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    )
}

/// Format local time matching `nfua_common.fmt.time`: `"08:19"` or `"08:19:05"`.
pub fn fmt_time_local(ts: f64, long: bool) -> String {
    let tm = local_tm(ts);
    if long {
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    } else {
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

/// Format `"HH:MM"` matching system locale (`"07:00"`).
pub fn fmt_hhmm_12h(hhmm: &str) -> String {
    let mut it = hhmm.split(':');
    let h24: i32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let m: i32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    format!("{h24:02}:{m:02}")
}

/// Ukrainian month names in the genitive, the form used after a day number ("10 грудня").
/// The nominative ("Грудень 2026") is only for month and year headers.
pub const UK_MONTHS_GENITIVE: [&str; 12] = [
    "січня", "лютого", "березня", "квітня", "травня", "червня", "липня", "серпня", "вересня", "жовтня",
    "листопада", "грудня",
];

/// `10 грудня`: day, then the month in the genitive.
pub fn uk_day_month(month: i32, day: i32) -> String {
    let m = UK_MONTHS_GENITIVE[(month.clamp(1, 12) - 1) as usize];
    format!("{day} {m}")
}

/// Local date and time for the alarm "Next" column, in the active language.
pub fn fmt_datetime_local(ts: f64) -> String {
    fmt_datetime_local_in(i18n::current_locale(), ts, wall_now())
}

/// [`fmt_datetime_local`] for `lang`, `now` deciding whether the year is shown: English
/// `12/10/2026 18:19`; Ukrainian `10 грудня, 18:19` (`10 грудня 2027 р., 18:19` in another year).
pub fn fmt_datetime_local_in(lang: &str, ts: f64, now: f64) -> String {
    let tm = local_tm(ts);
    if i18n::resolve_locale(lang).code == "uk" {
        let date = uk_day_month(tm.tm_mon + 1, tm.tm_mday);
        let year = tm.tm_year + 1900;
        return if year == local_tm(now).tm_year + 1900 {
            format!("{date}, {:02}:{:02}", tm.tm_hour, tm.tm_min)
        } else {
            format!("{date} {year} р., {:02}:{:02}", tm.tm_hour, tm.tm_min)
        };
    }
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

pub fn parse_hhmm(text: &str) -> Result<String, String> {
    let t = text.trim();
    let (hs, ms) = t
        .split_once(':')
        .ok_or_else(|| "a time of day is HH:MM, e.g. 07:30".to_string())?;
    let h: i32 = hs
        .parse()
        .map_err(|_| "a time of day is HH:MM, e.g. 07:30".to_string())?;
    let m: i32 = ms
        .parse()
        .map_err(|_| "a time of day is HH:MM, e.g. 07:30".to_string())?;
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        return Err("a time of day is HH:MM between 00:00 and 23:59".into());
    }
    Ok(format!("{h:02}:{m:02}"))
}

pub fn parse_days_str(text: &str) -> Result<Vec<u8>, String> {
    let t = text.trim().to_ascii_lowercase();
    match t.as_str() {
        "" | "once" => return Ok(vec![]),
        "daily" => return Ok(vec![0, 1, 2, 3, 4, 5, 6]),
        "weekdays" => return Ok(vec![0, 1, 2, 3, 4]),
        "weekends" => return Ok(vec![5, 6]),
        _ => {}
    }
    const NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    let mut set = HashSet::new();
    for part in t.replace(' ', "").split(',') {
        if part.is_empty() {
            continue;
        }
        let pref = part.get(..3).unwrap_or(part);
        if let Some(pos) = NAMES.iter().position(|&n| n == pref) {
            set.insert(pos as u8);
        } else if let Ok(num) = part.parse::<u8>() {
            if num <= 6 {
                set.insert(num);
            } else {
                return Err("days are 0 (Monday) to 6 (Sunday)".into());
            }
        } else {
            return Err("days: once, daily, weekdays, weekends or mon,tue,...".into());
        }
    }
    let mut out: Vec<u8> = set.into_iter().collect();
    out.sort_unstable();
    Ok(out)
}

pub fn days_label(days: &[u8]) -> String {
    match days {
        [] => i18n::tr("Once").to_owned(),
        [0, 1, 2, 3, 4, 5, 6] => i18n::tr("Every day").to_owned(),
        [0, 1, 2, 3, 4] => i18n::tr("Weekdays").to_owned(),
        [5, 6] => i18n::tr("Weekends").to_owned(),
        _ => {
            const NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
            days.iter()
                .filter_map(|&d| NAMES.get(d as usize).copied())
                .map(|n| i18n::tr(n).to_owned())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

/// Compute next local wall timestamp strictly after `after` matching `hhmm` and `days` (0=Mon..6=Sun).
pub fn next_alarm(hhmm: &str, days: &[u8], after: f64) -> Option<f64> {
    let (hs, ms) = hhmm.split_once(':')?;
    let h: i32 = hs.parse().ok()?;
    let m: i32 = ms.parse().ok()?;
    let base_tm = local_tm(after);
    for add in 0..9 {
        let mut cand = base_tm;
        cand.tm_mday += add;
        cand.tm_hour = h;
        cand.tm_min = m;
        cand.tm_sec = 0;
        cand.tm_isdst = -1;
        let ts = unsafe { libc::mktime(&mut cand) };
        if ts < 0 {
            continue;
        }
        let tsf = ts as f64;
        if tsf <= after {
            continue;
        }
        // libc tm_wday: 0=Sun, 1=Mon..6=Sat -> convert to Python weekday 0=Mon..6=Sun
        let py_wday = ((cand.tm_wday + 6) % 7) as u8;
        if !days.is_empty() && !days.contains(&py_wday) {
            continue;
        }
        return Some(tsf);
    }
    None
}

#[derive(Debug, Clone)]
pub struct Engine {
    pub next_id: u64,
    pub timers: Vec<TimerItem>,
    pub stopwatch: StopwatchState,
    pub focus: FocusState,
    pub alarms: Vec<AlarmItem>,
    pub ringing_alarms: Vec<RingingAlarm>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            next_id: 1,
            timers: Vec::new(),
            stopwatch: StopwatchState::default(),
            focus: FocusState::default(),
            alarms: Vec::new(),
            ringing_alarms: Vec::new(),
        }
    }
}

impl Engine {
    pub fn state_path() -> PathBuf {
        paths::xdg_base(XdgKind::State)
            .join("nfua")
            .join(SHORT)
            .join("clock.json")
    }

    pub fn publish_path() -> PathBuf {
        paths::runtime_dir().join("nfua").join(SHORT).join("state.json")
    }

    pub fn load() -> Self {
        let p = Self::state_path();
        let map = config::read(&p);
        if !map.is_empty() {
            let mut eng = Self::default();
            eng.load_map(&map);
            return eng;
        }
        let lg = PathBuf::from(format!("{}.lastgood", p.display()));
        let map2 = config::read(&lg);
        let mut eng = Self::default();
        if !map2.is_empty() {
            eng.load_map(&map2);
        }
        eng
    }

    pub fn save(&self) {
        let p = Self::state_path();
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let d = self.to_map();
        let _ = config::atomic_write_json(&p, &d);
        if self.has_state() {
            let lg = PathBuf::from(format!("{}.lastgood", p.display()));
            let _ = config::atomic_write_json(&lg, &d);
        }
    }

    pub fn publish(&self, logo: bool, now: f64) {
        self.publish_to(&Self::publish_path(), logo, now);
    }

    pub fn publish_to(&self, p: &std::path::Path, logo: bool, now: f64) {
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let items: Vec<Value> = self
            .live_items(now)
            .into_iter()
            .map(|mut obj| {
                if let Some(m) = obj.as_object_mut() {
                    let paused = m.get("paused").and_then(Value::as_bool).unwrap_or(false);
                    if !paused {
                        m.insert("left".into(), Value::Null);
                    }
                }
                obj
            })
            .collect();
        let active = items.first().cloned().unwrap_or(Value::Null);
        let ringing: Vec<Value> = self
            .ringing_timers(now)
            .into_iter()
            .map(|t| {
                json!({
                    "kind": "timer",
                    "id": t.id,
                    "label": t.label,
                    "done_at": t.done_at,
                })
            })
            .collect();
        let mut out = Map::new();
        out.insert("version".into(), json!(1));
        out.insert("app".into(), json!(APP));
        out.insert("updated".into(), json!(now));
        out.insert("show_on_logo".into(), json!(logo));
        out.insert("active".into(), active);
        out.insert("items".into(), Value::Array(items));
        out.insert("ringing".into(), Value::Array(ringing));
        out.insert(
            "stopwatch".into(),
            json!({
                "running": self.stopwatch.running,
                "started_at": self.stopwatch.started_at,
                "base": self.stopwatch.base,
            }),
        );
        let _ = config::atomic_write_json(p, &out);
    }

    fn has_state(&self) -> bool {
        !self.timers.is_empty()
            || !self.alarms.is_empty()
            || self.stopwatch.running
            || self.stopwatch.base > 0.0
            || !self.stopwatch.laps.is_empty()
            || self.focus.phase != FocusPhase::Idle
            || self.focus.today_count > 0
    }

    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("version".into(), json!(1));
        m.insert("next_id".into(), json!(self.next_id));
        m.insert(
            "timers".into(),
            Value::Array(
                self.timers
                    .iter()
                    .map(|t| {
                        json!({
                            "id": t.id,
                            "label": t.label,
                            "total": t.total,
                            "state": t.state.as_str(),
                            "ends_at": t.ends_at,
                            "left": t.left,
                            "done_at": t.done_at,
                            "missed": t.missed,
                            "rung": t.rung,
                        })
                    })
                    .collect(),
            ),
        );
        m.insert(
            "stopwatch".into(),
            json!({
                "running": self.stopwatch.running,
                "started_at": self.stopwatch.started_at,
                "base": self.stopwatch.base,
                "laps": self.stopwatch.laps,
            }),
        );
        m.insert(
            "focus".into(),
            json!({
                "phase": self.focus.phase.as_str(),
                "round": self.focus.round,
                "state": self.focus.state.as_str(),
                "ends_at": self.focus.ends_at,
                "left": self.focus.left,
                "total": self.focus.total,
                "today": {
                    "date": self.focus.today_date,
                    "count": self.focus.today_count,
                }
            }),
        );
        m.insert(
            "alarms".into(),
            Value::Array(
                self.alarms
                    .iter()
                    .map(|a| {
                        json!({
                            "id": a.id,
                            "label": a.label,
                            "time": a.time,
                            "days": a.days,
                            "on": a.on,
                            "next": a.next,
                        })
                    })
                    .collect(),
            ),
        );
        m
    }

    pub fn load_map(&mut self, d: &Map<String, Value>) {
        self.next_id = d
            .get("next_id")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            // A hand-edited huge id would overflow the next `+= 1`.
            .clamp(1, u64::from(u32::MAX));
        self.timers.clear();
        if let Some(arr) = d.get("timers").and_then(Value::as_array) {
            for item in arr {
                let Some(o) = item.as_object() else { continue };
                let Some(id) = o.get("id").and_then(Value::as_str) else { continue };
                let Some(total) = o.get("total").and_then(Value::as_f64) else { continue };
                let state = o
                    .get("state")
                    .and_then(Value::as_str)
                    .and_then(TimerState::from_str)
                    .unwrap_or(TimerState::Idle);
                let ends_at = o.get("ends_at").and_then(Value::as_f64);
                if state == TimerState::Running && ends_at.is_none() {
                    continue;
                }
                self.timers.push(TimerItem {
                    id: id.to_string(),
                    label: o
                        .get("label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Timer")
                        .to_string(),
                    total,
                    state,
                    ends_at,
                    left: o.get("left").and_then(Value::as_f64).unwrap_or(0.0),
                    done_at: o.get("done_at").and_then(Value::as_f64),
                    missed: o.get("missed").and_then(Value::as_bool).unwrap_or(false),
                    rung: o.get("rung").and_then(Value::as_bool).unwrap_or(false),
                });
            }
        }
        if let Some(sw) = d.get("stopwatch").and_then(Value::as_object) {
            let started_at = sw.get("started_at").and_then(Value::as_f64);
            let running =
                sw.get("running").and_then(Value::as_bool).unwrap_or(false) && started_at.is_some();
            let base = sw.get("base").and_then(Value::as_f64).unwrap_or(0.0);
            let laps = sw
                .get("laps")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            self.stopwatch = StopwatchState {
                running,
                started_at,
                base,
                laps,
            };
        }
        if let Some(f) = d.get("focus").and_then(Value::as_object) {
            let phase = f
                .get("phase")
                .and_then(Value::as_str)
                .and_then(FocusPhase::from_str)
                .unwrap_or(FocusPhase::Idle);
            let state = f
                .get("state")
                .and_then(Value::as_str)
                .and_then(FocusRunState::from_str)
                .unwrap_or(FocusRunState::Idle);
            let ends_at = f.get("ends_at").and_then(Value::as_f64);
            if !(state == FocusRunState::Running && ends_at.is_none()) {
                let today = f.get("today").and_then(Value::as_object);
                self.focus = FocusState {
                    phase,
                    round: f.get("round").and_then(Value::as_u64).unwrap_or(1).clamp(1, 10_000) as u32,
                    state,
                    ends_at,
                    left: f.get("left").and_then(Value::as_f64).unwrap_or(0.0),
                    total: f.get("total").and_then(Value::as_f64).unwrap_or(0.0),
                    today_date: today
                        .and_then(|t| t.get("date"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    today_count: today
                        .and_then(|t| t.get("count"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .min(u64::from(u32::MAX)) as u32,
                };
            }
        }
        self.alarms.clear();
        if let Some(arr) = d.get("alarms").and_then(Value::as_array) {
            for item in arr {
                let Some(o) = item.as_object() else { continue };
                let Some(id) = o.get("id").and_then(Value::as_str) else { continue };
                let Some(raw_time) = o.get("time").and_then(Value::as_str) else { continue };
                let Ok(hhmm) = parse_hhmm(raw_time) else { continue };
                let days: Vec<u8> = o
                    .get("days")
                    .and_then(Value::as_array)
                    .map(|a| {
                        let mut v: Vec<u8> = a
                            .iter()
                            .filter_map(|x| x.as_u64())
                            .filter(|&n| n <= 6)
                            .map(|n| n as u8)
                            .collect();
                        v.sort_unstable();
                        v.dedup();
                        v
                    })
                    .unwrap_or_default();
                self.alarms.push(AlarmItem {
                    id: id.to_string(),
                    label: o
                        .get("label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Alarm")
                        .to_string(),
                    time: hhmm,
                    days,
                    on: o.get("on").and_then(Value::as_bool).unwrap_or(true),
                    next: o.get("next").and_then(Value::as_f64),
                });
            }
        }
    }

    fn new_id(&mut self, prefix: &str) -> String {
        let i = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        format!("{prefix}{i}")
    }

    // ---- Timers -------------------------------------------------------------------------

    pub fn timer_left(t: &TimerItem, now: f64) -> f64 {
        match t.state {
            TimerState::Running => (t.ends_at.unwrap_or(now) - now).max(0.0),
            TimerState::Done => 0.0,
            TimerState::Paused | TimerState::Idle => t.left,
        }
    }

    fn find_timer_idx(&self, ref_key: &str) -> Result<usize, String> {
        if let Some(pos) = self.timers.iter().position(|t| t.id == ref_key) {
            return Ok(pos);
        }
        let want = ref_key.trim().to_ascii_lowercase();
        let mut hits: Vec<usize> = self
            .timers
            .iter()
            .enumerate()
            .filter(|(_, t)| t.label.to_ascii_lowercase() == want)
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() {
            return Err(format!("no timer called '{ref_key}'"));
        }
        hits.sort_by(|&a, &b| Self::order_cmp(&self.timers[a], &self.timers[b]));
        Ok(hits[0])
    }

    fn order_cmp(a: &TimerItem, b: &TimerItem) -> std::cmp::Ordering {
        let ka = match a.state {
            TimerState::Running => (0u8, a.ends_at.unwrap_or(f64::MAX)),
            TimerState::Paused => (1u8, a.left),
            _ => (2u8, 0.0),
        };
        let kb = match b.state {
            TimerState::Running => (0u8, b.ends_at.unwrap_or(f64::MAX)),
            TimerState::Paused => (1u8, b.left),
            _ => (2u8, 0.0),
        };
        ka.0.cmp(&kb.0)
            .then_with(|| ka.1.partial_cmp(&kb.1).unwrap_or(std::cmp::Ordering::Equal))
    }

    pub fn default_timer_label(&self, secs: u64) -> String {
        let base = format!("{} timer", durations::human(secs as f64));
        if !self.timers.iter().any(|t| t.label == base) {
            return base;
        }
        let mut n = 2u32;
        loop {
            let cand = format!("{base} ({n})");
            if !self.timers.iter().any(|t| t.label == cand) {
                return cand;
            }
            n += 1;
        }
    }

    pub fn add_timer(
        &mut self,
        secs: u64,
        label: Option<&str>,
        start: bool,
        now: f64,
    ) -> TimerItem {
        let lbl = label
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(60).collect::<String>())
            .unwrap_or_else(|| self.default_timer_label(secs));
        let item = TimerItem {
            id: self.new_id("t"),
            label: lbl,
            total: secs as f64,
            state: if start {
                TimerState::Running
            } else {
                TimerState::Idle
            },
            ends_at: if start { Some(now + secs as f64) } else { None },
            left: secs as f64,
            done_at: None,
            missed: false,
            rung: false,
        };
        self.timers.push(item.clone());
        item
    }

    pub fn timer_pause(&mut self, ref_key: &str, now: f64) -> Result<TimerItem, String> {
        let i = self.find_timer_idx(ref_key)?;
        let t = &mut self.timers[i];
        if t.state != TimerState::Running {
            return Err(format!("{} is not running", t.label));
        }
        t.left = (t.ends_at.unwrap_or(now) - now).max(0.0);
        t.ends_at = None;
        t.state = TimerState::Paused;
        Ok(t.clone())
    }

    pub fn timer_resume(&mut self, ref_key: &str, now: f64) -> Result<TimerItem, String> {
        let i = self.find_timer_idx(ref_key)?;
        let t = &mut self.timers[i];
        if !matches!(t.state, TimerState::Paused | TimerState::Idle) {
            return Err(format!("{} is not paused", t.label));
        }
        t.ends_at = Some(now + t.left.max(1.0));
        t.state = TimerState::Running;
        Ok(t.clone())
    }

    pub fn timer_plus(&mut self, ref_key: &str, secs: f64, now: f64) -> Result<TimerItem, String> {
        let i = self.find_timer_idx(ref_key)?;
        let t = &mut self.timers[i];
        match t.state {
            TimerState::Running => {
                t.ends_at = Some(t.ends_at.unwrap_or(now) + secs);
                t.total += secs;
            }
            TimerState::Paused | TimerState::Idle => {
                t.left += secs;
                t.total += secs;
            }
            TimerState::Done => {
                t.state = TimerState::Running;
                t.ends_at = Some(now + secs);
                t.left = secs;
                t.total = secs;
                t.done_at = None;
                t.missed = false;
                t.rung = false;
            }
        }
        Ok(t.clone())
    }

    pub fn timer_reset(&mut self, ref_key: &str) -> Result<TimerItem, String> {
        let i = self.find_timer_idx(ref_key)?;
        let t = &mut self.timers[i];
        t.state = TimerState::Idle;
        t.ends_at = None;
        t.left = t.total;
        t.done_at = None;
        t.missed = false;
        t.rung = false;
        Ok(t.clone())
    }

    pub fn timer_restart(&mut self, ref_key: &str, now: f64) -> Result<TimerItem, String> {
        let i = self.find_timer_idx(ref_key)?;
        let t = &mut self.timers[i];
        let tot = t.total.max(1.0);
        t.state = TimerState::Running;
        t.ends_at = Some(now + tot);
        t.left = tot;
        t.done_at = None;
        t.missed = false;
        t.rung = false;
        Ok(t.clone())
    }

    pub fn timer_snooze(
        &mut self,
        ref_key: &str,
        secs: f64,
        now: f64,
    ) -> Result<TimerItem, String> {
        let i = self.find_timer_idx(ref_key)?;
        let t = &mut self.timers[i];
        t.state = TimerState::Running;
        t.ends_at = Some(now + secs);
        t.left = secs;
        t.total = secs;
        t.done_at = None;
        t.missed = false;
        t.rung = false;
        Ok(t.clone())
    }

    pub fn timer_dismiss(&mut self, ref_key: &str) -> Result<TimerItem, String> {
        let i = self.find_timer_idx(ref_key)?;
        self.timers[i].rung = true;
        Ok(self.timers[i].clone())
    }

    pub fn timer_remove(&mut self, ref_key: &str) -> Result<TimerItem, String> {
        let i = self.find_timer_idx(ref_key)?;
        Ok(self.timers.remove(i))
    }

    pub fn ringing_timers(&self, now: f64) -> Vec<&TimerItem> {
        self.timers
            .iter()
            .filter(|t| {
                t.state == TimerState::Done
                    && !t.rung
                    && t.done_at.unwrap_or(0.0) > now - RING_KEEP
            })
            .collect()
    }

    pub fn active_ringing_alarms(&mut self, now: f64) -> &[RingingAlarm] {
        self.ringing_alarms.retain(|a| a.at > now - RING_KEEP);
        &self.ringing_alarms
    }

    pub fn stop_item(&mut self, ref_key: Option<&str>, now: f64) -> Result<Value, String> {
        match ref_key {
            None | Some("") | Some("all") => {
                let mut stopped = Vec::new();
                for t in &mut self.timers {
                    if t.state == TimerState::Done
                        && !t.rung
                        && t.done_at.unwrap_or(0.0) > now - RING_KEEP
                    {
                        t.rung = true;
                        stopped.push(t.label.clone());
                    }
                }
                for a in self.ringing_alarms.drain(..) {
                    stopped.push(a.label);
                }
                if stopped.is_empty() {
                    return Err("nothing is ringing".into());
                }
                Ok(json!({"stopped": stopped, "silenced": true}))
            }
            Some(r) if r.eq_ignore_ascii_case("focus") || r.eq_ignore_ascii_case("pomodoro") => {
                if self.focus.state == FocusRunState::Idle {
                    return Err("no focus session is running".into());
                }
                self.focus_stop();
                Ok(json!({"stopped": ["focus"], "silenced": true}))
            }
            Some(r) => {
                if let Ok(idx) = self.find_timer_idx(r) {
                    let lbl = self.timers[idx].label.clone();
                    if self.timers[idx].state == TimerState::Done {
                        self.timers[idx].rung = true;
                    } else {
                        self.timers.remove(idx);
                    }
                    return Ok(json!({"stopped": [lbl], "silenced": true}));
                }
                let aidx = self.find_alarm_idx(r)?;
                let aid = self.alarms[aidx].id.clone();
                let lbl = self.alarms[aidx].label.clone();
                self.ringing_alarms.retain(|x| x.id != aid);
                Ok(json!({"stopped": [lbl], "silenced": true}))
            }
        }
    }

    pub fn cancel_item(&mut self, ref_key: Option<&str>) -> Result<Value, String> {
        if let Some(r) = ref_key {
            if r.eq_ignore_ascii_case("all") {
                let mut cancelled: Vec<String> = Vec::new();
                self.timers.retain(|t| {
                    if matches!(t.state, TimerState::Running | TimerState::Paused) {
                        cancelled.push(t.label.clone());
                        false
                    } else {
                        true
                    }
                });
                if self.focus.state != FocusRunState::Idle {
                    self.focus_stop();
                    cancelled.push("focus".into());
                }
                if cancelled.is_empty() {
                    return Err("nothing is running".into());
                }
                return Ok(json!({"cancelled": cancelled}));
            }
            if r.eq_ignore_ascii_case("focus") || r.eq_ignore_ascii_case("pomodoro") {
                if self.focus.state == FocusRunState::Idle {
                    return Err("no focus round is running".into());
                }
                self.focus_stop();
                return Ok(json!({"cancelled": ["focus"]}));
            }
            let t = self.timer_remove(r)?;
            return Ok(json!({"cancelled": [t.label]}));
        }
        let mut live: Vec<usize> = self
            .timers
            .iter()
            .enumerate()
            .filter(|(_, t)| matches!(t.state, TimerState::Running | TimerState::Paused))
            .map(|(i, _)| i)
            .collect();
        if live.is_empty() {
            if self.focus.state != FocusRunState::Idle {
                self.focus_stop();
                return Ok(json!({"cancelled": ["focus"]}));
            }
            return Err("no timer is running".into());
        }
        live.sort_by(|&a, &b| Self::order_cmp(&self.timers[a], &self.timers[b]));
        let removed = self.timers.remove(live[0]);
        Ok(json!({"cancelled": [removed.label]}))
    }

    // ---- Stopwatch ----------------------------------------------------------------------

    pub fn sw_elapsed(&self, now: f64) -> f64 {
        let extra = if self.stopwatch.running {
            (now - self.stopwatch.started_at.unwrap_or(now)).max(0.0)
        } else {
            0.0
        };
        self.stopwatch.base + extra
    }

    pub fn sw_action(&mut self, what: &str, now: f64) -> Result<Value, String> {
        match what {
            "start" => {
                if !self.stopwatch.running {
                    self.stopwatch.running = true;
                    self.stopwatch.started_at = Some(now);
                }
            }
            "stop" => {
                if self.stopwatch.running {
                    self.stopwatch.base = self.sw_elapsed(now);
                    self.stopwatch.running = false;
                    self.stopwatch.started_at = None;
                }
            }
            "lap" => {
                if !self.stopwatch.running {
                    return Err("the stopwatch is not running".into());
                }
                let el = self.sw_elapsed(now);
                self.stopwatch.laps.push(el);
            }
            "reset" => {
                self.stopwatch = StopwatchState::default();
            }
            "toggle" => {
                let next = if self.stopwatch.running { "stop" } else { "start" };
                return self.sw_action(next, now);
            }
            _ => return Err("stopwatch: start, stop, lap or reset".into()),
        }
        Ok(self.sw_status(now))
    }

    /// Returns `(vec of (lap_num, lap_split, lap_total), best_lap_num, worst_lap_num)`.
    pub fn sw_laps(&self) -> (Vec<LapRow>, Option<usize>, Option<usize>) {
        let mut out = Vec::with_capacity(self.stopwatch.laps.len());
        let mut prev = 0.0;
        for (i, &tot) in self.stopwatch.laps.iter().enumerate() {
            out.push((i + 1, (tot - prev).max(0.0), tot));
            prev = tot;
        }
        if out.len() < 2 {
            return (out, None, None);
        }
        let best = out
            .iter()
            .min_by(|a, b| {
                a.1.partial_cmp(&b.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            })
            .map(|r| r.0);
        let worst = out
            .iter()
            .max_by(|a, b| {
                a.1.partial_cmp(&b.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.0.cmp(&a.0))
            })
            .map(|r| r.0);
        (out, best, worst)
    }

    pub fn sw_laps_text(&self) -> String {
        let (rows, best, worst) = self.sw_laps();
        let mut lines = vec!["Lap\tSplit time\tTotal".to_string()];
        for (n, lp, tot) in rows {
            let mark = if best == Some(n) {
                " (best)"
            } else if worst == Some(n) {
                " (worst)"
            } else {
                ""
            };
            lines.push(format!(
                "{n}\t{}\t{}{mark}",
                durations::stopwatch_text(lp),
                durations::stopwatch_text(tot)
            ));
        }
        lines.join("\n") + "\n"
    }

    pub fn sw_status(&self, now: f64) -> Value {
        let (rows, best, worst) = self.sw_laps();
        let el = (self.sw_elapsed(now) * 1000.0).round() / 1000.0;
        json!({
            "running": self.stopwatch.running,
            "elapsed": el,
            "started_at": self.stopwatch.started_at,
            "base": self.stopwatch.base,
            "laps": rows.into_iter().map(|(n, l, t)| json!({
                "lap": n,
                "time": (l * 1000.0).round() / 1000.0,
                "total": (t * 1000.0).round() / 1000.0,
            })).collect::<Vec<_>>(),
            "best": best,
            "worst": worst,
        })
    }

    // ---- Focus --------------------------------------------------------------------------

    pub fn phase_length(phase: FocusPhase, settings: &Settings) -> f64 {
        match phase {
            FocusPhase::Focus | FocusPhase::Idle => 60.0 * settings.focus_minutes.max(1) as f64,
            FocusPhase::Short => 60.0 * settings.short_break_minutes.max(1) as f64,
            FocusPhase::Long => 60.0 * settings.long_break_minutes.max(1) as f64,
        }
    }

    fn ensure_today(&mut self, now: f64) {
        let d = local_date(now);
        if self.focus.today_date != d {
            self.focus.today_date = d;
            self.focus.today_count = 0;
        }
    }

    pub fn today_count(&self, now: f64) -> u32 {
        if self.focus.today_date == local_date(now) {
            self.focus.today_count
        } else {
            0
        }
    }

    fn focus_enter(&mut self, phase: FocusPhase, run: bool, now: f64, settings: &Settings) {
        let total = Self::phase_length(phase, settings);
        self.focus.phase = phase;
        self.focus.total = total;
        self.focus.left = total;
        self.focus.state = if run {
            FocusRunState::Running
        } else {
            FocusRunState::Waiting
        };
        self.focus.ends_at = if run { Some(now + total) } else { None };
    }

    pub fn focus_start(&mut self, now: f64, settings: &Settings) -> Result<Value, String> {
        match self.focus.state {
            FocusRunState::Running => return Err("a focus round is already running".into()),
            FocusRunState::Paused => return self.focus_resume(now, settings),
            FocusRunState::Waiting => {
                self.focus.state = FocusRunState::Running;
                self.focus.ends_at = Some(now + self.focus.left.max(1.0));
            }
            FocusRunState::Idle => {
                self.focus.round = 1;
                self.focus_enter(FocusPhase::Focus, true, now, settings);
            }
        }
        Ok(self.focus_status(now, settings))
    }

    pub fn focus_pause(&mut self, now: f64, settings: &Settings) -> Result<Value, String> {
        if self.focus.state != FocusRunState::Running {
            return Err("no focus round is running".into());
        }
        self.focus.left = (self.focus.ends_at.unwrap_or(now) - now).max(0.0);
        self.focus.ends_at = None;
        self.focus.state = FocusRunState::Paused;
        Ok(self.focus_status(now, settings))
    }

    pub fn focus_resume(&mut self, now: f64, settings: &Settings) -> Result<Value, String> {
        if self.focus.state != FocusRunState::Paused {
            return Err("the focus round is not paused".into());
        }
        self.focus.ends_at = Some(now + self.focus.left.max(1.0));
        self.focus.state = FocusRunState::Running;
        Ok(self.focus_status(now, settings))
    }

    pub fn focus_stop(&mut self) {
        let date = self.focus.today_date.clone();
        let count = self.focus.today_count;
        self.focus = FocusState {
            today_date: date,
            today_count: count,
            ..Default::default()
        };
    }

    pub fn focus_skip(&mut self, now: f64, settings: &Settings) -> Result<Value, String> {
        if self.focus.state == FocusRunState::Idle {
            return Err("no focus round is running".into());
        }
        self.focus_advance(now, false, None, settings);
        Ok(self.focus_status(now, settings))
    }

    fn focus_advance(
        &mut self,
        now: f64,
        count: bool,
        run_override: Option<bool>,
        settings: &Settings,
    ) -> FocusPhase {
        let nxt = if self.focus.phase == FocusPhase::Focus {
            if count {
                self.ensure_today(now);
                self.focus.today_count += 1;
            }
            let rbl = settings.rounds_before_long.max(1) as u32;
            if self.focus.round.is_multiple_of(rbl) {
                FocusPhase::Long
            } else {
                FocusPhase::Short
            }
        } else {
            self.focus.round += 1;
            FocusPhase::Focus
        };
        let run = run_override.unwrap_or(settings.focus_auto_start);
        self.focus_enter(nxt, run, now, settings);
        nxt
    }

    pub fn focus_left(&self, now: f64) -> f64 {
        if self.focus.state == FocusRunState::Running {
            (self.focus.ends_at.unwrap_or(now) - now).max(0.0)
        } else {
            self.focus.left
        }
    }

    pub fn focus_status(&self, now: f64, settings: &Settings) -> Value {
        let left = (self.focus_left(now) * 1000.0).round() / 1000.0;
        json!({
            "phase": self.focus.phase.as_str(),
            "phase_name": self.focus.phase.display_name(),
            "state": self.focus.state.as_str(),
            "round": self.focus.round,
            "rounds_before_long": settings.rounds_before_long,
            "ends_at": self.focus.ends_at,
            "left": left,
            "total": self.focus.total,
            "today": self.today_count(now),
        })
    }

    // ---- Alarms -------------------------------------------------------------------------

    pub fn add_alarm(
        &mut self,
        hhmm: &str,
        label: Option<&str>,
        days: Vec<u8>,
        on: bool,
        now: f64,
    ) -> Result<AlarmItem, String> {
        let norm = parse_hhmm(hhmm)?;
        let lbl = label
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(60).collect::<String>())
            .unwrap_or_else(|| "Alarm".into());
        let next = if on {
            next_alarm(&norm, &days, now)
        } else {
            None
        };
        let item = AlarmItem {
            id: self.new_id("a"),
            label: lbl,
            time: norm,
            days,
            on,
            next,
        };
        self.alarms.push(item.clone());
        Ok(item)
    }

    fn find_alarm_idx(&self, ref_key: &str) -> Result<usize, String> {
        if let Some(pos) = self.alarms.iter().position(|a| a.id == ref_key) {
            return Ok(pos);
        }
        let want = ref_key.trim().to_ascii_lowercase();
        if let Some(pos) = self
            .alarms
            .iter()
            .position(|a| a.label.to_ascii_lowercase() == want)
        {
            return Ok(pos);
        }
        Err(format!("no alarm called '{ref_key}'"))
    }

    pub fn alarm_switch(&mut self, ref_key: &str, on: bool, now: f64) -> Result<AlarmItem, String> {
        let i = self.find_alarm_idx(ref_key)?;
        let a = &mut self.alarms[i];
        a.on = on;
        a.next = if on {
            next_alarm(&a.time, &a.days, now)
        } else {
            None
        };
        let id = a.id.clone();
        self.ringing_alarms.retain(|r| r.id != id);
        Ok(self.alarms[i].clone())
    }

    /// Update an existing alarm in-place (preserving its `id` and list position),
    /// validating `hhmm` and recomputing `next`.
    pub fn alarm_update(
        &mut self,
        ref_key: &str,
        hhmm: &str,
        label: Option<&str>,
        mut days: Vec<u8>,
        on: bool,
        now: f64,
    ) -> Result<AlarmItem, String> {
        let i = self.find_alarm_idx(ref_key)?;
        let norm = parse_hhmm(hhmm)?;
        days.retain(|&d| d <= 6);
        days.sort_unstable();
        days.dedup();
        let lbl = label
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(60).collect::<String>())
            .unwrap_or_else(|| "Alarm".into());
        let next = if on {
            next_alarm(&norm, &days, now)
        } else {
            None
        };
        let id = self.alarms[i].id.clone();
        self.alarms[i].label = lbl;
        self.alarms[i].time = norm;
        self.alarms[i].days = days;
        self.alarms[i].on = on;
        self.alarms[i].next = next;
        self.ringing_alarms.retain(|r| r.id != id);
        Ok(self.alarms[i].clone())
    }

    pub fn alarm_remove(&mut self, ref_key: &str) -> Result<AlarmItem, String> {
        let i = self.find_alarm_idx(ref_key)?;
        let removed = self.alarms.remove(i);
        self.ringing_alarms.retain(|r| r.id != removed.id);
        Ok(removed)
    }

    // ---- Time passing -------------------------------------------------------------------

    pub fn next_deadline(&self) -> Option<f64> {
        let mut best: Option<f64> = None;
        let mut consider = |v: f64| {
            best = Some(match best {
                Some(cur) => cur.min(v),
                None => v,
            });
        };
        for t in &self.timers {
            if t.state == TimerState::Running {
                if let Some(e) = t.ends_at {
                    consider(e);
                }
            }
        }
        if self.focus.state == FocusRunState::Running {
            if let Some(e) = self.focus.ends_at {
                consider(e);
            }
        }
        for a in &self.alarms {
            if a.on {
                if let Some(n) = a.next {
                    consider(n);
                }
            }
        }
        best
    }

    pub fn due(&mut self, now: f64, missed_before: Option<f64>, settings: &Settings) -> Vec<DueEvent> {
        let mut ev = Vec::new();
        let is_missed = |at: f64| missed_before.is_some_and(|mb| at < mb);

        for t in &mut self.timers {
            if t.state == TimerState::Running {
                if let Some(at) = t.ends_at {
                    if at <= now {
                        let m = is_missed(at);
                        t.state = TimerState::Done;
                        t.done_at = Some(at);
                        t.ends_at = None;
                        t.left = 0.0;
                        t.missed = m;
                        t.rung = false;
                        ev.push(DueEvent::Timer {
                            id: t.id.clone(),
                            label: t.label.clone(),
                            at,
                            missed: m,
                            total: t.total,
                        });
                    }
                }
            }
        }

        let mut guard = 0;
        while self.focus.state == FocusRunState::Running && guard < 50 {
            let Some(at) = self.focus.ends_at else { break };
            if at > now {
                break;
            }
            guard += 1;
            let phase = self.focus.phase;
            let m = is_missed(at);
            let nxt = self.focus_advance(at, true, if m { Some(false) } else { None }, settings);
            if self.focus.state == FocusRunState::Running {
                self.focus.ends_at = Some(at + self.focus.total);
            }
            ev.push(DueEvent::Focus {
                phase_name: phase.display_name().into(),
                next_name: nxt.display_name().into(),
                at,
                missed: m,
                waiting: self.focus.state == FocusRunState::Waiting,
            });
        }

        for a in &mut self.alarms {
            if a.on {
                if let Some(at) = a.next {
                    if at <= now {
                        let m = is_missed(at);
                        ev.push(DueEvent::Alarm {
                            id: a.id.clone(),
                            label: a.label.clone(),
                            at,
                            missed: m,
                        });
                        if !self.ringing_alarms.iter().any(|r| r.id == a.id) {
                            self.ringing_alarms.push(RingingAlarm {
                                id: a.id.clone(),
                                label: a.label.clone(),
                                at,
                                missed: m,
                            });
                        }
                        if !a.days.is_empty() {
                            a.next = next_alarm(&a.time, &a.days, now.max(at));
                        } else {
                            a.on = false;
                            a.next = None;
                        }
                    }
                }
            }
        }

        ev
    }

    pub fn needs_holder(&self, now: f64) -> bool {
        self.next_deadline().is_some()
            || !self.ringing_timers(now).is_empty()
            || self.ringing_alarms.iter().any(|a| a.at > now - RING_KEEP)
    }

    pub fn timer_item_json(t: &TimerItem, now: f64) -> Value {
        json!({
            "kind": "timer",
            "id": t.id,
            "label": t.label,
            "phase": Value::Null,
            "ends_at": t.ends_at,
            "total": t.total,
            "left": (Self::timer_left(t, now) * 1000.0).round() / 1000.0,
            "paused": t.state == TimerState::Paused,
            "state": t.state.as_str(),
        })
    }

    pub fn live_items(&self, now: f64) -> Vec<Value> {
        let mut items: Vec<(bool, f64, Value)> = Vec::new();
        for t in &self.timers {
            if matches!(t.state, TimerState::Running | TimerState::Paused) {
                let paused = t.state == TimerState::Paused;
                let key = if paused {
                    t.left
                } else {
                    t.ends_at.unwrap_or(f64::MAX)
                };
                items.push((paused, key, Self::timer_item_json(t, now)));
            }
        }
        if self.focus.state != FocusRunState::Idle {
            let paused = matches!(self.focus.state, FocusRunState::Paused | FocusRunState::Waiting);
            let left = self.focus_left(now);
            let key = if paused {
                left
            } else {
                self.focus.ends_at.unwrap_or(f64::MAX)
            };
            items.push((
                paused,
                key,
                json!({
                    "kind": "focus",
                    "id": "focus",
                    "label": self.focus.phase.display_name(),
                    "phase": self.focus.phase.as_str(),
                    "ends_at": self.focus.ends_at,
                    "total": self.focus.total,
                    "left": (left * 1000.0).round() / 1000.0,
                    "paused": paused,
                    "state": self.focus.state.as_str(),
                    "round": self.focus.round,
                }),
            ));
        }
        items.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        });
        items.into_iter().map(|(_, _, v)| v).collect()
    }

    pub fn snapshot(&self, now: f64, settings: &Settings) -> Value {
        let ringing_ids: HashSet<&str> = self
            .ringing_timers(now)
            .into_iter()
            .map(|t| t.id.as_str())
            .collect();
        let timers_json: Vec<Value> = self
            .timers
            .iter()
            .map(|t| {
                let mut v = Self::timer_item_json(t, now);
                if let Some(m) = v.as_object_mut() {
                    m.insert("done_at".into(), json!(t.done_at));
                    m.insert("missed".into(), json!(t.missed));
                    m.insert("ringing".into(), json!(ringing_ids.contains(t.id.as_str())));
                }
                v
            })
            .collect();
        let alarms_json: Vec<Value> = self
            .alarms
            .iter()
            .map(|a| {
                json!({
                    "id": a.id,
                    "label": a.label,
                    "time": a.time,
                    "days": a.days,
                    "on": a.on,
                    "next": a.next,
                })
            })
            .collect();
        json!({
            "now": now,
            "timers": timers_json,
            "stopwatch": self.sw_status(now),
            "focus": self.focus_status(now, settings),
            "alarms": alarms_json,
            "next_deadline": self.next_deadline(),
        })
    }

    /// Execute one JSON command dict (shared by GUI buttons, CLI, and Unix socket!).
    pub fn do_op(&mut self, op: &Value, settings: &Settings, now: f64) -> Result<Value, String> {
        let kind = op.get("op").and_then(Value::as_str).unwrap_or("");
        match kind {
            "list" => Ok(self.snapshot(now, settings)),
            "timer" => {
                let secs = match op.get("length") {
                    Some(Value::Number(n)) => {
                        let f = n.as_f64().ok_or("bad timer length")?;
                        if f < 1.0 {
                            return Err("the length must be at least one second".into());
                        }
                        f.round() as u64
                    }
                    Some(Value::String(s)) => durations::parse(s)?,
                    _ => return Err("no length given".into()),
                };
                let label = op.get("label").and_then(Value::as_str);
                let paused = op.get("paused").and_then(Value::as_bool).unwrap_or(false);
                let t = self.add_timer(secs, label, !paused, now);
                Ok(Self::timer_item_json(&t, now))
            }
            "timer_action" => {
                let what = op.get("what").and_then(Value::as_str).unwrap_or("");
                let ref_key = op.get("ref").and_then(Value::as_str).unwrap_or("");
                let t = match what {
                    "pause" => self.timer_pause(ref_key, now)?,
                    "resume" => self.timer_resume(ref_key, now)?,
                    "plus" => {
                        let secs = op.get("seconds").and_then(Value::as_f64).unwrap_or(60.0);
                        self.timer_plus(ref_key, secs, now)?
                    }
                    "reset" => self.timer_reset(ref_key)?,
                    "restart" => self.timer_restart(ref_key, now)?,
                    "snooze" => {
                        let mins = op
                            .get("minutes")
                            .and_then(Value::as_i64)
                            .unwrap_or(settings.snooze_minutes);
                        self.timer_snooze(ref_key, (mins.max(1) * 60) as f64, now)?
                    }
                    "dismiss" => self.timer_dismiss(ref_key)?,
                    "remove" => self.timer_remove(ref_key)?,
                    _ => return Err(format!("unknown timer action '{what}'")),
                };
                Ok(Self::timer_item_json(&t, now))
            }
            "stopwatch" => {
                let what = op.get("what").and_then(Value::as_str).unwrap_or("");
                self.sw_action(what, now)
            }
            "focus" => {
                let what = op.get("what").and_then(Value::as_str).unwrap_or("");
                match what {
                    "start" => self.focus_start(now, settings),
                    "pause" => self.focus_pause(now, settings),
                    "resume" => self.focus_resume(now, settings),
                    "stop" => {
                        self.focus_stop();
                        Ok(self.focus_status(now, settings))
                    }
                    "skip" => self.focus_skip(now, settings),
                    _ => Err("focus: start, stop, pause, resume or skip".into()),
                }
            }
            "stop" => {
                let r = op.get("ref").and_then(Value::as_str);
                self.stop_item(r, now)
            }
            "cancel" => {
                let r = op.get("ref").and_then(Value::as_str);
                self.cancel_item(r)
            }
            "alarm" => {
                let hhmm = op.get("time").and_then(Value::as_str).unwrap_or("");
                let label = op.get("label").and_then(Value::as_str);
                let days = match op.get("days") {
                    Some(Value::Array(arr)) => {
                        let mut v: Vec<u8> = arr
                            .iter()
                            .filter_map(Value::as_u64)
                            .filter(|&n| n <= 6)
                            .map(|n| n as u8)
                            .collect();
                        v.sort_unstable();
                        v.dedup();
                        v
                    }
                    Some(Value::String(s)) => parse_days_str(s)?,
                    _ => vec![],
                };
                let a = self.add_alarm(hhmm, label, days, true, now)?;
                Ok(json!({
                    "id": a.id, "label": a.label, "time": a.time,
                    "days": a.days, "on": a.on, "next": a.next,
                }))
            }
            "alarm_action" => {
                let what = op.get("what").and_then(Value::as_str).unwrap_or("");
                let ref_key = op.get("ref").and_then(Value::as_str).unwrap_or("");
                match what {
                    "on" | "off" => {
                        let a = self.alarm_switch(ref_key, what == "on", now)?;
                        Ok(json!({
                            "id": a.id, "label": a.label, "time": a.time,
                            "days": a.days, "on": a.on, "next": a.next,
                        }))
                    }
                    "edit" => {
                        let idx = self.find_alarm_idx(ref_key)?;
                        let cur = self.alarms[idx].clone();
                        let hhmm = op
                            .get("time")
                            .and_then(Value::as_str)
                            .unwrap_or(&cur.time);
                        let label = op
                            .get("label")
                            .and_then(Value::as_str)
                            .or(Some(cur.label.as_str()));
                        let days = match op.get("days") {
                            Some(Value::Array(arr)) => {
                                let mut v: Vec<u8> = arr
                                    .iter()
                                    .filter_map(Value::as_u64)
                                    .filter(|&n| n <= 6)
                                    .map(|n| n as u8)
                                    .collect();
                                v.sort_unstable();
                                v.dedup();
                                v
                            }
                            Some(Value::String(s)) => parse_days_str(s)?,
                            _ => cur.days.clone(),
                        };
                        let on = op.get("on").and_then(Value::as_bool).unwrap_or(cur.on);
                        let a = self.alarm_update(ref_key, hhmm, label, days, on, now)?;
                        Ok(json!({
                            "id": a.id, "label": a.label, "time": a.time,
                            "days": a.days, "on": a.on, "next": a.next,
                        }))
                    }
                    "remove" => {
                        let a = self.alarm_remove(ref_key)?;
                        Ok(json!({
                            "id": a.id, "label": a.label, "time": a.time,
                            "days": a.days, "on": a.on, "next": a.next,
                        }))
                    }
                    "stop" => {
                        let idx = self.find_alarm_idx(ref_key)?;
                        let a = self.alarms[idx].clone();
                        self.ringing_alarms.retain(|r| r.id != a.id);
                        Ok(json!({
                            "id": a.id, "label": a.label, "time": a.time,
                            "days": a.days, "on": a.on, "next": a.next,
                        }))
                    }
                    "snooze" => {
                        let idx = self.find_alarm_idx(ref_key)?;
                        let a = self.alarms[idx].clone();
                        self.ringing_alarms.retain(|r| r.id != a.id);
                        let mins = op
                            .get("minutes")
                            .and_then(Value::as_i64)
                            .unwrap_or(settings.snooze_minutes);
                        let t = self.add_timer(
                            (mins.max(1) * 60) as u64,
                            Some(&format!("{} (snoozed)", a.label)),
                            true,
                            now,
                        );
                        Ok(json!({
                            "alarm": {
                                "id": a.id, "label": a.label, "time": a.time,
                                "days": a.days, "on": a.on, "next": a.next,
                            },
                            "snoozed": Self::timer_item_json(&t, now),
                        }))
                    }
                    _ => Err("alarm: on, off, remove, stop or snooze".into()),
                }
            }
            _ => Err(format!("unknown operation '{kind}'")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ukrainian_dates_use_the_genitive_after_the_day() {
        assert_eq!(uk_day_month(12, 10), "10 грудня");
        assert_eq!(uk_day_month(1, 1), "1 січня");
        assert_eq!(uk_day_month(11, 30), "30 листопада");
        for m in UK_MONTHS_GENITIVE {
            assert!(m.chars().all(char::is_lowercase), "{m}");
            assert!(!m.ends_with('ь'), "{m} is the nominative");
        }
    }

    /// Local wall time to a timestamp.
    fn local_ts(y: i32, mo: i32, d: i32, h: i32, mi: i32) -> f64 {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_isdst) = (y - 1900, mo - 1, d, h, mi, -1);
        unsafe { libc::mktime(&mut tm) as f64 }
    }

    #[test]
    fn the_next_alarm_reads_as_a_ukrainian_date() {
        let ts = local_ts(2026, 12, 10, 18, 19);
        let now = local_ts(2026, 12, 1, 9, 0);
        assert_eq!(fmt_datetime_local_in("uk", ts, now), "10 грудня, 18:19");
        let next_year = local_ts(2027, 1, 2, 7, 5);
        assert_eq!(fmt_datetime_local_in("uk", next_year, now), "2 січня 2027 р., 07:05");
        assert_eq!(fmt_datetime_local_in("en", ts, now), "12/10/2026 18:19");
    }

    #[test]
    fn test_timer_lifecycle_and_due() {
        let settings = Settings::default();
        let mut eng = Engine::default();
        let t0 = 1_800_000_000.0;
        let t = eng.add_timer(300, Some("Tea"), true, t0);
        assert_eq!(t.label, "Tea");
        assert!((Engine::timer_left(&eng.timers[0], t0 + 30.2) - 269.8).abs() < 1e-6);
        eng.timer_pause(&t.id, t0 + 30.0).unwrap();
        assert_eq!(eng.timers[0].state, TimerState::Paused);
        eng.timer_resume(&t.id, t0 + 40.0).unwrap();
        let ev = eng.due(t0 + 315.0, None, &settings);
        assert_eq!(ev.len(), 1);
        assert_eq!(eng.timers[0].state, TimerState::Done);
        assert_eq!(eng.ringing_timers(t0 + 315.0).len(), 1);
        eng.stop_item(None, t0 + 316.0).unwrap();
        assert_eq!(eng.ringing_timers(t0 + 316.0).len(), 0);
    }

    #[test]
    fn test_stopwatch_laps_best_worst() {
        let mut eng = Engine::default();
        let t0 = 1_800_000_000.0;
        eng.sw_action("start", t0).unwrap();
        eng.sw_action("lap", t0 + 3.21).unwrap();
        eng.sw_action("lap", t0 + 5.21).unwrap();
        eng.sw_action("lap", t0 + 10.21).unwrap();
        eng.sw_action("stop", t0 + 10.21).unwrap();
        let (rows, best, worst) = eng.sw_laps();
        assert_eq!(rows.len(), 3);
        assert_eq!(best, Some(2));
        assert_eq!(worst, Some(3));
        assert!(eng.sw_laps_text().contains("0:02.00"));
        eng.sw_action("reset", t0 + 11.0).unwrap();
        assert_eq!(eng.sw_elapsed(t0 + 12.0), 0.0);
        assert!(eng.stopwatch.laps.is_empty());
    }

    #[test]
    fn test_focus_rounds_and_break() {
        let settings = Settings::default();
        let mut eng = Engine::default();
        let t0 = 1_800_000_000.0;
        eng.focus_start(t0, &settings).unwrap();
        assert_eq!(eng.focus.phase, FocusPhase::Focus);
        assert_eq!(eng.focus.state, FocusRunState::Running);
        let ev = eng.due(t0 + 1500.0, None, &settings);
        assert_eq!(ev.len(), 1);
        assert_eq!(eng.focus.phase, FocusPhase::Short);
        assert_eq!(eng.focus.state, FocusRunState::Waiting);
        assert_eq!(eng.today_count(t0 + 1500.0), 1);
    }

    #[test]
    fn test_alarm_toggle_and_roundtrip() {
        let mut eng = Engine::default();
        let t0 = 1_800_000_000.0;
        let a = eng
            .add_alarm("07:00", Some("Wake up"), parse_days_str("weekdays").unwrap(), true, t0)
            .unwrap();
        assert!(a.on && a.next.is_some());
        let off = eng.alarm_switch(&a.id, false, t0).unwrap();
        assert!(!off.on && off.next.is_none());
        let saved = eng.to_map();
        let mut eng2 = Engine::default();
        eng2.load_map(&saved);
        assert_eq!(eng2.alarms.len(), 1);
        assert_eq!(eng2.alarms[0].label, "Wake up");
        assert!(!eng2.alarms[0].on);
    }

    #[test]
    fn test_publish_writes_start_logo_contract_for_timer_focus_and_ringing() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-clock-publish-contract-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let pub_path = dir.join("state.json");

        let settings = Settings::default();
        let mut eng = Engine::default();
        let t0 = 1_800_000_000.0;
        let timer = eng.add_timer(60, Some("Tea"), true, t0);
        eng.publish_to(&pub_path, settings.logo_progress, t0 + 30.0);

        let raw = fs::read_to_string(&pub_path).expect("published state.json");
        let v: Value = serde_json::from_str(&raw).expect("valid published json");
        assert_eq!(v["version"], 1);
        assert_eq!(v["app"], "nfua-clock");
        assert_eq!(v["show_on_logo"], true);
        assert_eq!(v["active"]["kind"], "timer");
        assert_eq!(v["active"]["label"], "Tea");
        assert_eq!(v["active"]["total"], 60.0);
        assert_eq!(v["active"]["ends_at"], t0 + 60.0);
        assert_eq!(v["active"]["paused"], false);
        assert!(v["active"]["left"].is_null());

        eng.timer_pause(&timer.id, t0 + 30.0).unwrap();
        eng.publish_to(&pub_path, false, t0 + 30.0);
        let v_paused: Value = serde_json::from_str(&fs::read_to_string(&pub_path).unwrap()).unwrap();
        assert_eq!(v_paused["show_on_logo"], false);
        assert_eq!(v_paused["active"]["paused"], true);
        assert_eq!(v_paused["active"]["left"], 30.0);

        eng.timer_resume(&timer.id, t0 + 31.0).unwrap();
        let _ = eng.due(t0 + 65.0, None, &settings);
        eng.publish_to(&pub_path, true, t0 + 65.0);
        let v_ring: Value = serde_json::from_str(&fs::read_to_string(&pub_path).unwrap()).unwrap();
        assert!(v_ring["active"].is_null());
        assert_eq!(v_ring["ringing"].as_array().unwrap().len(), 1);
        assert_eq!(v_ring["ringing"][0]["label"], "Tea");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_days_str_ukrainian_utf8_never_panics() {
        // Multi-byte Cyrillic tokens ("пн" = 4 bytes) used to panic on &part[..3].
        assert!(parse_days_str("пн,вт").is_err());
        assert!(parse_days_str("понеділок,середа").is_err());
        assert_eq!(parse_days_str("mon,wed,fri").unwrap(), vec![0, 2, 4]);
    }
}
