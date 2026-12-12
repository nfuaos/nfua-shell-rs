//! Rules-only spoken-text command planner mirroring `nfua-voice/parse.py`.
//!
//! No spoken text ever reaches a shell. Apps come from `Catalog`, sites and search
//! engines from fixed tables, folders from user XDG dirs, and power/destructive
//! requests are strictly refused.

use crate::catalog::{norm, sequence_matcher_ratio, title_case, Catalog};
use crate::{uk, wire};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const FILLER_START: &[&str] = &[
    "hey computer",
    "ok computer",
    "okay computer",
    "hey pc",
    "hey desktop",
    "computer",
    "hey",
    "ok",
    "okay",
    "please",
    "can you",
    "could you",
    "would you",
    "will you",
    "i want to",
    "i wanna",
    "i would like to",
    "id like to",
    "lets",
    "let us",
    "go ahead and",
    "just",
    "now",
    "and",
    "um",
    "uh",
    "so",
];

const FILLER_END: &[&str] = &[
    "please",
    "for me",
    "now",
    "thanks",
    "thank you",
    "right now",
    "quickly",
];

const ARTICLES: &[&str] = &["the", "my", "a", "an", "up", "me", "some"];
const SUFFIXES: &[&str] = &[
    "app",
    "application",
    "program",
    "game",
    "window",
    "windows",
    "client",
    "browser window",
];

const OPEN_VERBS: &[&str] = &[
    "fire up", "bring up", "boot up", "turn on", "open", "launch", "start", "run", "play", "load",
    "execute", "boot",
];
const CLOSE_VERBS: &[&str] = &[
    "get rid of",
    "shut down",
    "turn off",
    "close",
    "quit",
    "exit",
    "kill",
    "terminate",
    "end",
    "shut",
    "stop",
];
const FOCUS_VERBS: &[&str] = &[
    "go back to",
    "take me to",
    "switch to",
    "focus on",
    "jump to",
    "show me",
    "go to",
    "show",
    "focus",
    "activate",
    "bring",
];
const SEARCH_VERBS: &[&str] = &[
    "search for",
    "look up",
    "look for",
    "search",
    "lookup",
    "find",
    "google",
    "youtube",
];

const TLDS: &[&str] = &[
    "com", "org", "net", "io", "ai", "tv", "gov", "edu", "co", "uk", "ua", "de", "me", "app",
    "dev", "gg",
];

pub const SITES: &[(&str, &str)] = &[
    ("youtube", "https://www.youtube.com/"),
    ("gmail", "https://mail.google.com/"),
    ("google", "https://www.google.com/"),
    ("github", "https://github.com/"),
    ("reddit", "https://www.reddit.com/"),
    ("twitch", "https://www.twitch.tv/"),
    ("wikipedia", "https://en.wikipedia.org/"),
    ("netflix", "https://www.netflix.com/"),
    ("chat gpt", "https://chatgpt.com/"),
    ("chatgpt", "https://chatgpt.com/"),
    ("facebook", "https://www.facebook.com/"),
    ("instagram", "https://www.instagram.com/"),
    ("twitter", "https://x.com/"),
    ("x", "https://x.com/"),
    ("amazon", "https://www.amazon.com/"),
    ("google maps", "https://www.google.com/maps"),
    ("maps", "https://www.google.com/maps"),
    ("google translate", "https://translate.google.com/"),
    ("translate", "https://translate.google.com/"),
    ("translator", "https://translate.google.com/"),
    ("google drive", "https://drive.google.com/"),
    ("drive", "https://drive.google.com/"),
    ("google calendar", "https://calendar.google.com/"),
    ("calendar", "https://calendar.google.com/"),
    ("discord", "https://discord.com/app"),
    ("spotify", "https://open.spotify.com/"),
    ("telegram", "https://web.telegram.org/"),
    ("whatsapp", "https://web.whatsapp.com/"),
    ("steam store", "https://store.steampowered.com/"),
    ("weather", "https://www.google.com/search?q=weather"),
    ("news", "https://news.google.com/"),
    ("google news", "https://news.google.com/"),
    ("speed test", "https://www.speedtest.net/"),
    ("speedtest", "https://www.speedtest.net/"),
];

pub const ENGINES: &[(&str, &str)] = &[
    ("google translate", "https://translate.google.com/?sl=auto&tl=en&text="),
    ("google images", "https://www.google.com/search?tbm=isch&q="),
    ("google maps", "https://www.google.com/maps/search/"),
    ("duckduckgo", "https://duckduckgo.com/?q="),
    ("wikipedia", "https://en.wikipedia.org/w/index.php?search="),
    ("translate", "https://translate.google.com/?sl=auto&tl=en&text="),
    ("youtube", "https://www.youtube.com/results?search_query="),
    ("google", "https://www.google.com/search?q="),
    ("amazon", "https://www.amazon.com/s?k="),
    ("github", "https://github.com/search?q="),
    ("reddit", "https://www.reddit.com/search/?q="),
    ("twitch", "https://www.twitch.tv/search?term="),
    ("images", "https://www.google.com/search?tbm=isch&q="),
    ("steam", "https://store.steampowered.com/search/?term="),
    ("maps", "https://www.google.com/maps/search/"),
    ("wiki", "https://en.wikipedia.org/w/index.php?search="),
    ("bing", "https://www.bing.com/search?q="),
];

const FILE_SEARCH: &[&str] = &[
    "my computer",
    "my files",
    "this pc",
    "my pc",
    "documents",
    "computer",
    "folders",
    "files",
    "drive",
    "file",
    "disk",
    "pc",
];

const PHRASES: &[&str] = &[
    "volume up",
    "volume down",
    "louder",
    "quieter",
    "mute",
    "unmute",
    "brightness max",
    "dim the screen",
    "next track",
    "previous track",
    "pause",
    "play",
    "close this window",
    "minimize",
    "maximize",
    "restore the window",
    "show desktop",
    "lock the screen",
    "take a screenshot",
    "what time is it",
    "whats the date",
    "turn on game mode",
    "turn off game mode",
    "cancel",
];

const SUGGEST_VERBS: &[&str] = &["open", "close", "quit", "minimize", "switch to"];

const SOUND_WORDS: &[&str] = &[
    "sound",
    "volume",
    "audio",
    "it",
    "music",
    "speaker",
    "speakers",
    "everything",
    "all",
    "this",
    "the sound",
    "the volume",
    "set",
    "set the",
    "turn",
    "turn the",
    "make",
    "make it",
];

const CLOSERS: &[&str] = &[
    "thank you",
    "thanks",
    "thank you very much",
    "please",
    "ok",
    "okay",
    "bye",
    "you",
];

/// Cheat sheet groups & examples matching `parse.HELP` 1:1.
pub const HELP: &[(&str, &[&str])] = &[
    (
        "Apps",
        &[
            "open chrome",
            "open chrome and paint",
            "close chrome",
            "switch to steam",
            "minimize chrome",
            "play <a game>",
        ],
    ),
    (
        "Open windows and desktops",
        &[
            "close this window",
            "minimize",
            "maximize",
            "restore the window",
            "show desktop",
            "snap left / snap right",
            "switch to desktop 2",
            "next desktop",
            "new desktop",
            "move this window to desktop 2",
            "task view",
        ],
    ),
    (
        "Sound",
        &[
            "louder / quieter",
            "volume up by 20",
            "set sound 60",
            "mute / unmute",
            "volume of chrome 30",
            "mute chrome",
        ],
    ),
    (
        "Screen",
        &[
            "brightness 50",
            "dim the screen",
            "brightness max",
            "take a screenshot",
            "lock the computer",
        ],
    ),
    ("Media", &["play / pause", "next track", "previous track"]),
    (
        "Web and files",
        &[
            "open youtube",
            "search youtube for funny cats",
            "google best pizza",
            "find files called invoice",
            "open downloads",
        ],
    ),
    (
        "Typing and settings",
        &[
            "type hello world",
            "switch layout",
            "switch the keyboard to Ukrainian",
            "open display settings",
            "settings for default apps",
        ],
    ),
    (
        "Clock",
        &[
            "start a 5 minute timer",
            "start a 10 minute timer called tea",
            "remind me in 10 minutes to call mom",
            "how long is left",
            "cancel the timer",
            "start the stopwatch / lap",
            "start focus",
            "wake me at 7:30",
        ],
    ),
    (
        "Other",
        &[
            "what time is it",
            "what's the date",
            "do not disturb for 30 minutes",
            "turn off do not disturb",
            "turn on game mode",
            "what can I say",
            "show voice history",
            "cancel",
        ],
    ),
];

/// Local wall-clock breakdown for time/date commands (injectable for deterministic tests).
#[derive(Debug, Clone, Copy)]
pub struct LocalNow {
    pub year: i32,
    pub month: u32,   // 1..=12
    pub day: u32,     // 1..=31
    pub weekday: u32, // 0=Sunday..=6=Saturday
    pub hour: u32,    // 0..=23
    pub minute: u32,  // 0..=59
}

impl LocalNow {
    pub fn current() -> Self {
        unsafe {
            let mut t: libc::time_t = 0;
            libc::time(&mut t);
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            Self {
                year: tm.tm_year + 1900,
                month: (tm.tm_mon + 1) as u32,
                day: tm.tm_mday as u32,
                weekday: tm.tm_wday as u32,
                hour: tm.tm_hour as u32,
                minute: tm.tm_min as u32,
            }
        }
    }

    pub fn format_hm(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    pub fn format_date(&self) -> String {
        const WEEKDAYS: &[&str] = &[
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
        ];
        const MONTHS: &[&str] = &[
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ];
        let wd = WEEKDAYS.get(self.weekday as usize).copied().unwrap_or("Monday");
        let mo = MONTHS
            .get(self.month.saturating_sub(1) as usize)
            .copied()
            .unwrap_or("January");
        format!("{wd}, {:02} {mo} {}", self.day, self.year)
    }
}

fn word_fix(w: &str) -> &str {
    match w {
        "lover" | "lovers" => "lower",
        "rightness" | "frightness" | "brightnes" => "brightness",
        "mouth" => "mouse",
        "unmet" | "unmut" => "unmute",
        "loader" | "lauder" => "louder",
        "silenter" => "quieter",
        _ => w,
    }
}

fn verb_fix(w: &str) -> Option<&'static str> {
    match w {
        "lost" | "clothes" | "closed" | "clause" | "claws" | "cloths" => Some("close"),
        "opened" | "opens" | "upon" => Some("open"),
        "quick" => Some("quit"),
        _ => None,
    }
}

fn site_url(name: &str) -> Option<&'static str> {
    SITES.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

fn engine_url(name: &str) -> Option<&'static str> {
    ENGINES.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

fn user_dir(key: &str, default: &str) -> PathBuf {
    let home = wire::home_dir();
    let cfg = home.join(".config/user-dirs.dirs");
    if let Ok(raw) = fs::read_to_string(cfg) {
        let prefix = format!("XDG_{key}_DIR=");
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix(&prefix) {
                let val = rest
                    .trim()
                    .trim_matches('"')
                    .replace("$HOME", &home.to_string_lossy());
                if !val.is_empty() {
                    return PathBuf::from(val);
                }
            }
        }
    }
    home.join(default)
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        wire::home_dir().join(rest).to_string_lossy().into_owned()
    } else if path == "~" {
        wire::home_dir().to_string_lossy().into_owned()
    } else {
        path.to_string()
    }
}

pub fn screenshots_dir() -> PathBuf {
    if let Some(over) = wire::env_var("SCREENSHOTS").filter(|s| !s.is_empty()) {
        return PathBuf::from(expand_tilde(&over));
    }
    if let Some(cmd) = wire::find_command("snip") {
        if let Ok(o) = Command::new(cmd).args(["--get", "save_dir"]).output() {
            if o.status.success() {
                if let Ok(Value::String(s)) =
                    serde_json::from_slice::<Value>(&o.stdout)
                {
                    if !s.is_empty() {
                        return PathBuf::from(expand_tilde(&s));
                    }
                }
            }
        }
    }
    user_dir("PICTURES", "Pictures").join("Screenshots")
}

pub fn folders() -> HashMap<String, String> {
    let home = wire::home_dir();
    let candidates: Vec<(&str, PathBuf)> = vec![
        ("home", home.clone()),
        ("home folder", home.clone()),
        ("my home", home.clone()),
        ("desktop", user_dir("DESKTOP", "Desktop")),
        ("downloads", user_dir("DOWNLOAD", "Downloads")),
        ("download", user_dir("DOWNLOAD", "Downloads")),
        ("documents", user_dir("DOCUMENTS", "Documents")),
        ("pictures", user_dir("PICTURES", "Pictures")),
        ("images", user_dir("PICTURES", "Pictures")),
        ("music", user_dir("MUSIC", "Music")),
        ("videos", user_dir("VIDEOS", "Videos")),
        ("screenshots", screenshots_dir()),
        ("games", home.join("Games")),
    ];
    let mut out = HashMap::new();
    for (k, p) in candidates {
        if p.is_dir() {
            out.insert(k.to_string(), p.to_string_lossy().into_owned());
        }
    }
    out.insert("recycle bin".into(), "trash:///".into());
    out.insert("trash".into(), "trash:///".into());
    out
}

/// URL query encoding matching Python `urllib.parse.quote_plus`.
pub fn quote_plus(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

/// Replace `([a-z0-9-]+).(com|org|...)` on word boundaries with `\1 dot \2`.
fn expand_domains(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 8);
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphanumeric() {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if prev_ok {
                let mut j = i;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'.' && j > i {
                    let tld_start = j + 1;
                    let mut k = tld_start;
                    while k < bytes.len() && bytes[k].is_ascii_alphabetic() {
                        k += 1;
                    }
                    let next_ok = k == bytes.len()
                        || !(bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_');
                    let tld = &s[tld_start..k];
                    if next_ok && TLDS.contains(&tld) {
                        out.push_str(&s[i..j]);
                        out.push_str(" dot ");
                        out.push_str(tld);
                        i = k;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Clean spoken sentence -> plain lower-case words (domains as `name dot tld`).
pub fn clean(text: &str) -> String {
    let low = text.trim().to_lowercase();
    let dom = expand_domains(&low);
    let mut t = norm(&dom);
    let mut changed = true;
    while changed && !t.is_empty() {
        changed = false;
        for &f in FILLER_START {
            if t == f {
                return String::new();
            }
            if let Some(rest) = t.strip_prefix(f).and_then(|r| r.strip_prefix(' ')) {
                t = rest.to_string();
                changed = true;
            }
        }
        for &f in FILLER_END {
            if let Some(rest) = t.strip_suffix(f).and_then(|r| r.strip_suffix(' ')) {
                t = rest.to_string();
                changed = true;
            }
        }
    }
    t.trim().to_string()
}

pub fn strip_target(t: &str) -> String {
    let mut words: Vec<&str> = t.split_whitespace().collect();
    while !words.is_empty() && ARTICLES.contains(&words[0]) {
        words.remove(0);
    }
    let mut s = words.join(" ");
    for &suf in SUFFIXES {
        if let Some(rest) = s.strip_suffix(suf).and_then(|r| r.strip_suffix(' ')) {
            s = rest.to_string();
            break;
        }
    }
    s.trim().to_string()
}

pub fn split_targets(t: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let bytes = t.as_bytes();
    let mut i = 0usize;
    const SEPS: &[&str] = &[" and ", " then ", ", ", " plus "];
    while i < bytes.len() {
        let mut matched_len = None;
        for &sep in SEPS {
            if t[i..].starts_with(sep) {
                matched_len = Some(sep.len());
                break;
            }
        }
        if let Some(slen) = matched_len {
            let p = strip_target(&t[start..i]);
            if !p.is_empty() {
                parts.push(p);
            }
            i += slen;
            start = i;
        } else {
            let ch = t[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
    }
    let tail = strip_target(&t[start..]);
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn tens_val(w: &str) -> Option<i32> {
    match w {
        "twenty" => Some(20),
        "thirty" => Some(30),
        "forty" | "fourty" => Some(40),
        "fifty" => Some(50),
        "sixty" => Some(60),
        "seventy" => Some(70),
        "eighty" => Some(80),
        "ninety" => Some(90),
        _ => None,
    }
}

fn teens_val(w: &str) -> Option<i32> {
    match w {
        "thirteen" => Some(13),
        "fourteen" => Some(14),
        "fifteen" => Some(15),
        "sixteen" => Some(16),
        "seventeen" => Some(17),
        "eighteen" => Some(18),
        "nineteen" => Some(19),
        _ => None,
    }
}

/// First spoken number `0..=100` in words.
pub fn parse_number(t: &str) -> Option<i32> {
    let words: Vec<&str> = t.split_whitespace().collect();
    for i in 0..words.len() {
        let w = words[i];
        let nxt = words.get(i + 1).copied().unwrap_or("");
        if w == "hundred" || (matches!(w, "a" | "1" | "one") && nxt == "hundred") {
            return Some(100);
        }
        if !w.is_empty() && w.len() <= 3 && w.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(v) = w.parse::<i32>() {
                return Some(v.clamp(0, 100));
            }
        }
        if let Some(v) = teens_val(w) {
            return Some(v);
        }
        if let Some(tv) = tens_val(w) {
            let add = if nxt.len() == 1 && nxt.chars().all(|c| c.is_ascii_digit()) {
                nxt.parse::<i32>().unwrap_or(0)
            } else {
                0
            };
            return Some(tv + add);
        }
    }
    None
}

/// Consume a single `NUM` token from the front of `words`, returning `(value, words_used)`.
fn take_num_front(words: &[&str]) -> Option<(i32, usize)> {
    let &w0 = words.first()?;
    let w1 = words.get(1).copied().unwrap_or("");
    if matches!(w0, "a" | "1") && w1 == "hundred" {
        return Some((100, 2));
    }
    if w0 == "hundred" {
        return Some((100, 1));
    }
    if !w0.is_empty() && w0.len() <= 3 && w0.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(v) = w0.parse::<i32>() {
            return Some((v.clamp(0, 100), 1));
        }
    }
    if let Some(v) = teens_val(w0) {
        return Some((v, 1));
    }
    if let Some(tv) = tens_val(w0) {
        if w1.len() == 1 && w1.chars().all(|c| c.is_ascii_digit()) {
            return Some((tv + w1.parse::<i32>().unwrap_or(0), 2));
        }
        return Some((tv, 1));
    }
    None
}

/// True if the entire slice `words` is exactly one `NUM`.
fn is_exact_num(words: &[&str]) -> Option<i32> {
    let (v, used) = take_num_front(words)?;
    if used == words.len() {
        Some(v)
    } else {
        None
    }
}

fn say_join(names: &[String]) -> String {
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        n => format!("{} and {}", names[..n - 1].join(", "), names[n - 1]),
    }
}

fn unique_actions(acts: Vec<Value>) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for a in acts {
        let do_k = a
            .get("do")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let target_k = a
            .get("app")
            .or_else(|| a.get("url"))
            .or_else(|| a.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if seen.insert((do_k, target_k)) {
            out.push(a);
        }
    }
    out
}

fn has_word(t: &str, word: &str) -> bool {
    t.split_whitespace().any(|w| w == word)
}

fn is_power_tail(t: &str) -> bool {
    // Optional trailing target noun
    const NOUNS: &[&str] = &["computer", "pc", "system", "machine", "session", "device"];
    const DETS: &[&str] = &["the", "my", "this"];
    let words: Vec<&str> = t.split_whitespace().collect();
    let mut end = words.len();
    if end >= 2 && NOUNS.contains(&words[end - 1]) {
        end -= 1;
        if end >= 2 && DETS.contains(&words[end - 1]) {
            end -= 1;
        }
    }
    let head = words[..end].join(" ");
    matches!(
        head.as_str(),
        "shut down"
            | "shut off"
            | "shut it down"
            | "shut it off"
            | "power down"
            | "power off"
            | "power it down"
            | "power it off"
            | "turn off"
            | "turn it off"
            | "shutdown"
            | "reboot"
            | "restart"
            | "log off"
            | "logoff"
            | "log out"
            | "logout"
            | "sign out"
            | "signout"
            | "sleep"
            | "suspend"
            | "hibernate"
            | "go to sleep"
    )
}

fn is_power_command(t: &str) -> bool {
    if is_power_tail(t) {
        return true;
    }
    for verbs in [OPEN_VERBS, FOCUS_VERBS] {
        if let Some(rest) = strip_any_prefix(t, verbs) {
            if is_power_tail(rest) || is_power_tail(&strip_target(rest)) {
                return true;
            }
            for part in split_targets(rest) {
                if is_power_tail(&part) || is_power_tail(&strip_target(&part)) {
                    return true;
                }
                for sub_verbs in [OPEN_VERBS, FOCUS_VERBS] {
                    if let Some(sub_rest) = strip_any_prefix(&part, sub_verbs) {
                        if is_power_tail(sub_rest) || is_power_tail(&strip_target(sub_rest)) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn is_danger_command(t: &str) -> bool {
    const WORDS: &[&str] = &[
        "delete",
        "remove",
        "uninstall",
        "format",
        "erase",
        "wipe",
        "destroy",
        "rm",
        "sudo",
        "install",
    ];
    if t.split_whitespace().any(|w| WORDS.contains(&w)) {
        return true;
    }
    const PHRASES_DANGER: &[&str] = &[
        "empty trash",
        "empty the trash",
        "empty recycle bin",
        "empty the recycle bin",
        "kill all",
        "close all",
        "close everything",
    ];
    for &p in PHRASES_DANGER {
        // Match on word boundaries
        if contains_word_phrase(t, p) {
            return true;
        }
    }
    false
}

fn contains_word_phrase(t: &str, phrase: &str) -> bool {
    let tw: Vec<&str> = t.split_whitespace().collect();
    let pw: Vec<&str> = phrase.split_whitespace().collect();
    if pw.is_empty() || tw.len() < pw.len() {
        return false;
    }
    tw.windows(pw.len()).any(|w| w == pw.as_slice())
}

// ------------------------------------------------------------------ duration / clock helpers

fn unit_seconds(u: &str) -> Option<i32> {
    match u {
        "hour" | "hours" | "hr" | "hrs" => Some(3600),
        "minute" | "minutes" | "min" | "mins" => Some(60),
        "second" | "seconds" | "sec" | "secs" => Some(1),
        _ => None,
    }
}

/// Consume one `DUR_PART` (`<NUM|a|an|half a|half an> <unit>`) from front of `words`.
fn take_dur_part(words: &[&str]) -> Option<(i32, usize)> {
    if words.len() >= 3 && words[0] == "half" && matches!(words[1], "a" | "an") {
        let u = unit_seconds(words[2])?;
        return Some((u / 2, 3));
    }
    if words.len() >= 2 && matches!(words[0], "a" | "an") {
        let u = unit_seconds(words[1])?;
        return Some((u, 2));
    }
    let (n, used) = take_num_front(words)?;
    let u = unit_seconds(words.get(used)?)?;
    Some((n * u, used + 1))
}

/// Consume a full `DUR` (`DUR_PART ((and)? DUR_PART)*`) from the front of `words`.
fn take_dur_front(words: &[&str]) -> Option<(i32, usize)> {
    let (mut total, mut idx) = take_dur_part(words)?;
    loop {
        let mut probe = idx;
        if words.get(probe).copied() == Some("and") {
            probe += 1;
        }
        if let Some((part, used)) = take_dur_part(&words[probe..]) {
            total += part;
            idx = probe + used;
        } else {
            break;
        }
    }
    Some((total, idx))
}

/// Parse exact `DUR` covering the entire slice `words`.
fn parse_exact_dur(words: &[&str]) -> Option<i32> {
    let (secs, used) = take_dur_front(words)?;
    if used == words.len() {
        Some(secs)
    } else {
        None
    }
}

pub fn clock_length(secs: i32) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 {
        out.push_str(&format!("{s}s"));
    }
    if out.is_empty() {
        "0s".into()
    } else {
        out
    }
}

pub fn human_length(secs: i32) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    let mut parts = Vec::new();
    for (n, w) in [(h, "hour"), (m, "minute"), (s, "second")] {
        if n > 0 {
            parts.push(format!("{n} {w}{}", if n == 1 { "" } else { "s" }));
        }
    }
    if parts.is_empty() {
        "0 seconds".into()
    } else {
        parts.join(" ")
    }
}

fn parse_clock_time(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }
    let (mut h, mi, ap): (i32, i32, &str) = if words.len() >= 3 && words[0] == "half" && words[1] == "past" {
        if words.len() > 4 {
            return None;
        }
        let hv: i32 = words[2].parse().ok()?;
        let ap = if words.len() == 4 {
            if matches!(words[3], "am" | "pm") {
                words[3]
            } else {
                return None;
            }
        } else {
            ""
        };
        (hv, 30, ap)
    } else {
        let mut idx = 0usize;
        if words[idx].len() > 2 || !words[idx].chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let hv: i32 = words[idx].parse().ok()?;
        idx += 1;
        let mut mv = 0i32;
        if idx < words.len()
            && words[idx].len() == 2
            && words[idx].chars().all(|c| c.is_ascii_digit())
        {
            mv = words[idx].parse().ok()?;
            idx += 1;
        }
        let tail = words[idx..].join(" ");
        let ap = match tail.as_str() {
            "" => "",
            "am" | "a m" => "am",
            "pm" | "p m" => "pm",
            "oclock" | "o clock" => "oclock",
            _ => return None,
        };
        (hv, mv, ap)
    };
    if ap == "pm" && h < 12 {
        h += 12;
    }
    if ap == "am" && h == 12 {
        h = 0;
    }
    if !(0..24).contains(&h) || !(0..60).contains(&mi) {
        return None;
    }
    Some(format!("{h:02}:{mi:02}"))
}

fn clean_label(text: Option<&str>) -> Option<String> {
    let t = text?.trim();
    let stripped = t
        .strip_prefix("the ")
        .or_else(|| t.strip_prefix("my "))
        .or_else(|| t.strip_prefix("a "))
        .or_else(|| t.strip_prefix("an "))
        .unwrap_or(t)
        .trim();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => {
            let mut out = String::new();
            for uc in c.to_uppercase() {
                out.push(uc);
            }
            out.push_str(chars.as_str());
            out
        }
    }
}

fn day_code(d: &str) -> Option<&'static str> {
    match d {
        "weekdays" => Some("weekdays"),
        "weekends" => Some("weekends"),
        "every day" | "daily" => Some("daily"),
        "monday" => Some("mon"),
        "tuesday" => Some("tue"),
        "wednesday" => Some("wed"),
        "thursday" => Some("thu"),
        "friday" => Some("fri"),
        "saturday" => Some("sat"),
        "sunday" => Some("sun"),
        _ => None,
    }
}

enum ClockPlan {
    Ok(Vec<Value>, String),
    Refused(String),
}

fn plan_clock(t: &str, context: Option<&str>) -> Option<ClockPlan> {
    let make_timer = |secs: i32, label: Option<String>, what: Option<String>| -> ClockPlan {
        if !(1..=24 * 3600).contains(&secs) {
            return ClockPlan::Refused("A timer can be 1 second to 24 hours".into());
        }
        let mut args = vec!["--timer".to_string(), clock_length(secs)];
        if let Some(ref l) = label {
            args.push("--label".into());
            args.push(l.clone());
        }
        let human = human_length(secs);
        let fb_text = what
            .clone()
            .or_else(|| label.clone())
            .unwrap_or_default();
        let act = json!({
            "do": "clock",
            "args": args,
            "what": "timer",
            "fallback": {
                "do": "timer",
                "seconds": secs,
                "text": fb_text,
                "human": human,
            }
        });
        let say = if what.is_some() {
            format!("Reminder in {human}")
        } else if let Some(ref l) = label {
            format!("{} timer: {human}", capitalize_first(l))
        } else {
            format!("Timer for {human}")
        };
        ClockPlan::Ok(vec![act], say)
    };

    let words: Vec<&str> = t.split_whitespace().collect();

    // 1. Reminders
    if let Some(rest) = t.strip_prefix("remind me in ") {
        let rw: Vec<&str> = rest.split_whitespace().collect();
        if let Some((secs, used)) = take_dur_front(&rw) {
            let mut tail = &rw[used..];
            if tail.first().copied() == Some("to") && tail.len() > 1 {
                tail = &tail[1..];
            }
            let what = if tail.is_empty() {
                "Reminder".to_string()
            } else {
                tail.join(" ")
            };
            return Some(make_timer(secs, Some(what.clone()), Some(what)));
        }
    }
    if let Some(rest) = t.strip_prefix("remind me to ") {
        let rw: Vec<&str> = rest.split_whitespace().collect();
        for i in 1..rw.len() {
            if rw[i] == "in" {
                if let Some(secs) = parse_exact_dur(&rw[i + 1..]) {
                    let what = rw[..i].join(" ");
                    if !what.is_empty() {
                        return Some(make_timer(secs, Some(what.clone()), Some(what)));
                    }
                }
            }
        }
    }

    // 2. Timers: `[verb] [det] <DUR> timer [called|named|for <label>]`
    {
        let mut idx = 0usize;
        if words.len() >= 2 && words[0] == "put" && words[1] == "on" {
            idx = 2;
        } else if matches!(
            words.first().copied(),
            Some("start" | "set" | "make" | "create")
        ) {
            idx = 1;
        }
        if matches!(words.get(idx).copied(), Some("a" | "an" | "the")) {
            idx += 1;
        }
        // Form A: <DUR> timer [called|named|for <label>]
        if let Some((secs, used)) = take_dur_front(&words[idx..]) {
            let after = idx + used;
            if words.get(after).copied() == Some("timer") {
                let tail = &words[after + 1..];
                if tail.is_empty() {
                    return Some(make_timer(secs, None, None));
                }
                if matches!(tail[0], "called" | "named" | "for") && tail.len() > 1 {
                    let lab = clean_label(Some(&tail[1..].join(" ")));
                    return Some(make_timer(secs, lab, None));
                }
            }
        }
        // Form B: timer [for|of] <DUR> [called|named <label>]
        if !matches!(words.first().copied(), Some("put")) && words.get(idx).copied() == Some("timer")
        {
            let mut p = idx + 1;
            if matches!(words.get(p).copied(), Some("for" | "of")) {
                p += 1;
            }
            if let Some((secs, used)) = take_dur_front(&words[p..]) {
                let tail = &words[p + used..];
                if tail.is_empty() {
                    return Some(make_timer(secs, None, None));
                }
                if matches!(tail[0], "called" | "named") && tail.len() > 1 {
                    let lab = clean_label(Some(&tail[1..].join(" ")));
                    return Some(make_timer(secs, lab, None));
                }
            }
        }
        // Form C: `[start|set|make] [a|an|the] <label> timer (for|of) <DUR>`
        if matches!(words.first().copied(), Some("start" | "set" | "make")) || idx == 0 || matches!(words.first().copied(), Some("a" | "an" | "the")) {
            let mut p0 = 0usize;
            if matches!(words.first().copied(), Some("start" | "set" | "make")) {
                p0 = 1;
            }
            if matches!(words.get(p0).copied(), Some("a" | "an" | "the")) {
                p0 += 1;
            }
            for ti in (p0 + 1)..words.len() {
                if words[ti] == "timer" && matches!(words.get(ti + 1).copied(), Some("for" | "of")) {
                    if let Some(secs) = parse_exact_dur(&words[ti + 2..]) {
                        let raw_lab = words[p0..ti].join(" ");
                        if !matches!(raw_lab.as_str(), "a" | "an" | "the") {
                            let lab = clean_label(Some(&raw_lab));
                            return Some(make_timer(secs, lab, None));
                        }
                    }
                }
            }
        }
    }

    // Bare duration in clock context
    if context == Some("clock") {
        if let Some(secs) = parse_exact_dur(&words) {
            return Some(make_timer(secs, None, None));
        }
    }

    // 3. Cancel timer(s) / reminder(s)
    if words.len() >= 2 && matches!(words[0], "cancel" | "stop" | "end") {
        let last = *words.last().unwrap();
        if matches!(last, "timer" | "timers" | "reminder" | "reminders") {
            let mut p = 1usize;
            let mut explicit_all = false;
            if words.get(p).copied() == Some("all") {
                explicit_all = true;
                p += 1;
                if words.get(p).copied() == Some("the") {
                    p += 1;
                }
            } else if matches!(words.get(p).copied(), Some("the" | "my")) {
                p += 1;
            }
            let mid = if p < words.len() - 1 {
                Some(words[p..words.len() - 1].join(" "))
            } else {
                None
            };
            let lab = clean_label(mid.as_deref());
            let allof = last.ends_with('s') || explicit_all;
            let args: Vec<String> = if allof && lab.is_none() {
                vec!["--cancel".into(), "all".into()]
            } else if let Some(ref l) = lab {
                vec!["--cancel".into(), l.clone()]
            } else {
                vec!["--cancel".into()]
            };
            let say = if allof && lab.is_none() {
                "Timers cancelled".into()
            } else if let Some(ref l) = lab {
                format!("{} timer cancelled", capitalize_first(l))
            } else {
                "Timer cancelled".into()
            };
            return Some(ClockPlan::Ok(
                vec![json!({
                    "do": "clock",
                    "args": args,
                    "what": "cancel",
                    "fallback": { "do": "timer_cancel" }
                })],
                say,
            ));
        }
    }

    // 4. Pause / resume timer
    if matches!(
        words.first().copied(),
        Some("pause" | "resume" | "continue" | "unpause")
    ) {
        let mut matched_pr: Option<(&str, Option<String>)> = None;
        if words.len() >= 2 && *words.last().unwrap() == "timer" {
            let mut p = 1usize;
            if matches!(words.get(p).copied(), Some("the" | "my")) {
                p += 1;
            }
            let mid = if p < words.len() - 1 {
                Some(words[p..words.len() - 1].join(" "))
            } else {
                None
            };
            matched_pr = Some((words[0], clean_label(mid.as_deref())));
        } else if context == Some("clock") && words.len() == 1 {
            matched_pr = Some((words[0], None));
        }
        if let Some((verb, lab)) = matched_pr {
            let op = if verb == "pause" { "--pause" } else { "--resume" };
            let mut args = vec![op.to_string()];
            if let Some(ref l) = lab {
                args.push(l.clone());
            }
            let say = format!(
                "{}{}",
                if op == "--pause" { "Paused" } else { "Resumed" },
                match &lab {
                    Some(l) => format!(" {l}"),
                    None => " the timer".to_string(),
                }
            );
            return Some(ClockPlan::Ok(
                vec![json!({
                    "do": "clock",
                    "args": args,
                    "what": "timer",
                    "need_label": lab.is_none(),
                })],
                say,
            ));
        }
    }

    // 5. Add time to timer: `add <DUR> to [the|my] <label>[ timer]`
    if words.first().copied() == Some("add") {
        if let Some((secs, used)) = take_dur_front(&words[1..]) {
            let to_idx = 1 + used;
            if words.get(to_idx).copied() == Some("to") && to_idx + 1 < words.len() {
                let mut p = to_idx + 1;
                if matches!(words.get(p).copied(), Some("the" | "my")) {
                    p += 1;
                }
                let mut target_w = &words[p..];
                if target_w.len() > 1 && *target_w.last().unwrap() == "timer" {
                    target_w = &target_w[..target_w.len() - 1];
                }
                let raw = target_w.join(" ");
                let lab = if raw == "timer" || raw == "the timer" || raw.is_empty() {
                    None
                } else {
                    clean_label(Some(&raw))
                };
                let mut args = vec!["--plus".to_string()];
                if let Some(ref l) = lab {
                    args.push(l.clone());
                }
                args.push(secs.to_string());
                return Some(ClockPlan::Ok(
                    vec![json!({
                        "do": "clock",
                        "args": args,
                        "what": "timer",
                        "need_label": lab.is_none(),
                    })],
                    format!("Added {}", human_length(secs)),
                ));
            }
        }
    }

    // 6. Stopwatch
    if words.len() >= 2
        && matches!(
            words[0],
            "start" | "stop" | "reset" | "pause" | "resume" | "restart"
        )
    {
        let mut p = 1usize;
        if matches!(words.get(p).copied(), Some("the" | "my")) {
            p += 1;
        }
        let rem = &words[p..];
        if rem == ["stopwatch"] || rem == ["stop", "watch"] {
            let op = match words[0] {
                "pause" => "stop",
                "resume" => "start",
                "restart" => "reset",
                other => other,
            };
            return Some(ClockPlan::Ok(
                vec![json!({ "do": "clock", "args": ["--stopwatch", op], "what": "stopwatch" })],
                format!("Stopwatch: {op}"),
            ));
        }
    }
    if matches!(
        t,
        "lap"
            | "lap time"
            | "take a lap"
            | "take a lap time"
            | "mark a lap"
            | "mark a lap time"
            | "new lap"
            | "new lap time"
            | "add a lap"
            | "add a lap time"
    ) || (context == Some("clock") && t == "reset")
    {
        let op = if t == "reset" { "reset" } else { "lap" };
        return Some(ClockPlan::Ok(
            vec![json!({ "do": "clock", "args": ["--stopwatch", op], "what": "stopwatch" })],
            format!("Stopwatch: {op}"),
        ));
    }

    // 7. Focus rounds
    if words.len() >= 2
        && matches!(
            words[0],
            "start" | "begin" | "stop" | "end" | "pause" | "resume" | "continue"
        )
    {
        let mut p = 1usize;
        if matches!(words.get(p).copied(), Some("a" | "the" | "my")) {
            p += 1;
        }
        let rem = words[p..].join(" ");
        if matches!(
            rem.as_str(),
            "focus" | "focus session" | "focus round" | "focus time" | "pomodoro"
        ) {
            let op = match words[0] {
                "begin" => "start",
                "end" => "stop",
                "continue" => "resume",
                other => other,
            };
            return Some(ClockPlan::Ok(
                vec![json!({ "do": "clock", "args": ["--focus", op], "what": "focus" })],
                format!("Focus: {op}"),
            ));
        }
    }
    if matches!(
        t,
        "skip break"
            | "skip the break"
            | "skip this break"
            | "skip focus"
            | "skip the focus"
            | "skip this focus"
            | "skip focus round"
            | "skip the focus round"
            | "skip this focus round"
            | "skip round"
            | "skip the round"
            | "skip this round"
    ) {
        return Some(ClockPlan::Ok(
            vec![json!({ "do": "clock", "args": ["--focus", "skip"], "what": "focus" })],
            "Skipped".into(),
        ));
    }

    // 8. Alarms
    let alarm_rest = t
        .strip_prefix("wake me up at ")
        .or_else(|| t.strip_prefix("wake me up "))
        .or_else(|| t.strip_prefix("wake me at "))
        .or_else(|| t.strip_prefix("wake me "))
        .or_else(|| t.strip_prefix("set an alarm for at "))
        .or_else(|| t.strip_prefix("set an alarm for "))
        .or_else(|| t.strip_prefix("set an alarm at "))
        .or_else(|| t.strip_prefix("set an alarm "))
        .or_else(|| t.strip_prefix("set the alarm for "))
        .or_else(|| t.strip_prefix("set the alarm at "))
        .or_else(|| t.strip_prefix("set the alarm "))
        .or_else(|| t.strip_prefix("set my alarm for "))
        .or_else(|| t.strip_prefix("set my alarm at "))
        .or_else(|| t.strip_prefix("set my alarm "))
        .or_else(|| t.strip_prefix("set alarm for "))
        .or_else(|| t.strip_prefix("set alarm at "))
        .or_else(|| t.strip_prefix("set alarm "))
        .or_else(|| t.strip_prefix("alarm for "))
        .or_else(|| t.strip_prefix("alarm at "))
        .or_else(|| t.strip_prefix("alarm "));
    if let Some(mut rest) = alarm_rest {
        // Optional trailing `called|named <label>`
        let mut label: Option<String> = None;
        for kw in [" called ", " named "] {
            if let Some((before, after)) = rest.split_once(kw) {
                if !after.trim().is_empty() {
                    label = Some(after.trim().to_string());
                    rest = before;
                    break;
                }
            }
        }
        // Optional trailing `[on |every ]<days>`
        let mut days_raw: Option<&str> = None;
        const DAY_KEYS: &[&str] = &[
            "every day",
            "weekdays",
            "weekends",
            "daily",
            "monday",
            "tuesday",
            "wednesday",
            "thursday",
            "friday",
            "saturday",
            "sunday",
        ];
        for &dk in DAY_KEYS {
            if let Some(before) = rest.strip_suffix(dk) {
                let b = before.trim_end();
                if before.len() != rest.len() && (before.ends_with(' ') || before.is_empty()) {
                    let b = b
                        .strip_suffix(" on")
                        .or_else(|| b.strip_suffix(" every"))
                        .unwrap_or(b)
                        .trim_end();
                    days_raw = Some(dk);
                    rest = b;
                    break;
                }
            }
        }
        if let Some(at) = parse_clock_time(rest.trim()) {
            let mut args = vec!["--alarm".to_string(), at.clone()];
            if let Some(dk) = days_raw {
                if let Some(code) = day_code(dk) {
                    args.push("--days".into());
                    args.push(code.into());
                }
            }
            if let Some(ref l) = label {
                args.push("--label".into());
                args.push(l.clone());
            }
            let say = match days_raw {
                Some(dk) => format!("Alarm at {at} ({dk})"),
                None => format!("Alarm at {at}"),
            };
            return Some(ClockPlan::Ok(
                vec![json!({ "do": "clock", "args": args, "what": "alarm" })],
                say,
            ));
        }
    }

    // 9. How long is left
    if t == "time left" {
        return Some(ClockPlan::Ok(
            vec![json!({ "do": "clock_left", "label": Value::Null })],
            "Time left".into(),
        ));
    }
    for prefix in [
        "how long is left",
        "how long left",
        "how much time is left",
        "how much time left",
    ] {
        if t == prefix {
            return Some(ClockPlan::Ok(
                vec![json!({ "do": "clock_left", "label": Value::Null })],
                "Time left".into(),
            ));
        }
        if let Some(rest) = t.strip_prefix(prefix).and_then(|r| r.strip_prefix(" on ")) {
            let r = rest
                .strip_prefix("the ")
                .or_else(|| rest.strip_prefix("my "))
                .unwrap_or(rest);
            let r = r.strip_suffix(" timer").unwrap_or(r);
            return Some(ClockPlan::Ok(
                vec![json!({ "do": "clock_left", "label": clean_label(Some(r)) })],
                "Time left".into(),
            ));
        }
    }
    if let Some(rest) = t.strip_prefix("how long until ") {
        for end in [" is done", " is over", " is up", " done", " over", " up"] {
            if let Some(mid) = rest.strip_suffix(end) {
                let r = mid
                    .strip_prefix("the ")
                    .or_else(|| mid.strip_prefix("my "))
                    .unwrap_or(mid);
                let r = r.strip_suffix(" timer").unwrap_or(r);
                return Some(ClockPlan::Ok(
                    vec![json!({ "do": "clock_left", "label": clean_label(Some(r)) })],
                    "Time left".into(),
                ));
            }
        }
    }

    None
}

// ------------------------------------------------------------------ per-app volume

fn app_for_volume<'a>(target_raw: &str, cat: &'a Catalog) -> Option<&'a crate::catalog::App> {
    let target = strip_target(target_raw);
    if target.is_empty() || SOUND_WORDS.contains(&target.as_str()) || parse_number(&target).is_some()
    {
        return None;
    }
    let (app, _) = cat.find(&target, 86);
    app
}

fn plan_app_volume(t: &str, cat: &Catalog) -> Option<(Value, String)> {
    let words: Vec<&str> = t.split_whitespace().collect();

    // Pattern 1: `[set|turn|put] [the] (volume|sound|audio) (of|for|in|on) <app> [to|at] <NUM>[ percent]`
    {
        let mut p = 0usize;
        if matches!(words.get(p).copied(), Some("set" | "turn" | "put")) {
            p += 1;
        }
        if words.get(p).copied() == Some("the") {
            p += 1;
        }
        if matches!(words.get(p).copied(), Some("volume" | "sound" | "audio"))
            && matches!(words.get(p + 1).copied(), Some("of" | "for" | "in" | "on"))
        {
            let rest = &words[p + 2..];
            let mut end = rest.len();
            if end > 0 && rest[end - 1] == "percent" {
                end -= 1;
            }
            for nlen in [2usize, 1] {
                if end > nlen {
                    if let Some(val) = is_exact_num(&rest[end - nlen..end]) {
                        let mut app_end = end - nlen;
                        if app_end > 0 && matches!(rest[app_end - 1], "to" | "at") {
                            app_end -= 1;
                        }
                        if app_end > 0 {
                            let target = rest[..app_end].join(" ");
                            if let Some(app) = app_for_volume(&target, cat) {
                                let label = app.label();
                                return Some((
                                    json!({ "do": "app_volume", "op": "set", "app": app.id, "name": label, "value": val }),
                                    format!("{label} volume {val}%"),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // Pattern 2: `[set|turn|put] [the] <app> (volume|sound|audio) [to|at] <NUM>[ percent]`
    {
        let mut p = 0usize;
        if matches!(words.get(p).copied(), Some("set" | "turn" | "put")) {
            p += 1;
        }
        if words.get(p).copied() == Some("the") {
            p += 1;
        }
        let rest = &words[p..];
        let mut end = rest.len();
        if end > 0 && rest[end - 1] == "percent" {
            end -= 1;
        }
        for nlen in [2usize, 1] {
            if end > nlen + 1 {
                if let Some(val) = is_exact_num(&rest[end - nlen..end]) {
                    let mut pre_end = end - nlen;
                    if pre_end > 0 && matches!(rest[pre_end - 1], "to" | "at") {
                        pre_end -= 1;
                    }
                    if pre_end >= 2 && matches!(rest[pre_end - 1], "volume" | "sound" | "audio") {
                        let target = rest[..pre_end - 1].join(" ");
                        if let Some(app) = app_for_volume(&target, cat) {
                            let label = app.label();
                            return Some((
                                json!({ "do": "app_volume", "op": "set", "app": app.id, "name": label, "value": val }),
                                format!("{label} volume {val}%"),
                            ));
                        }
                    }
                }
            }
        }
    }

    // Pattern 3: `(mute|silence) <app>`
    if let Some(rest) = t.strip_prefix("mute ").or_else(|| t.strip_prefix("silence ")) {
        if let Some(app) = app_for_volume(rest, cat) {
            let label = app.label();
            return Some((
                json!({ "do": "app_volume", "op": "mute", "app": app.id, "name": label }),
                format!("Muted {label}"),
            ));
        }
    }

    // Pattern 4: `un ?mute <app>`
    if let Some(rest) = t
        .strip_prefix("unmute ")
        .or_else(|| t.strip_prefix("un mute "))
    {
        if let Some(app) = app_for_volume(rest, cat) {
            let label = app.label();
            return Some((
                json!({ "do": "app_volume", "op": "unmute", "app": app.id, "name": label }),
                format!("Sound on for {label}"),
            ));
        }
    }

    // Pattern 5/6: `[make|turn] <app> (louder|higher|quieter|softer|lower)`
    if words.len() >= 2 {
        let last = *words.last().unwrap();
        let op = match last {
            "louder" | "higher" => Some("up"),
            "quieter" | "softer" | "lower" => Some("down"),
            _ => None,
        };
        if let Some(op) = op {
            let start = if matches!(words[0], "make" | "turn") {
                1
            } else {
                0
            };
            if start < words.len() - 1 {
                let target = words[start..words.len() - 1].join(" ");
                if let Some(app) = app_for_volume(&target, cat) {
                    let label = app.label();
                    return Some((
                        json!({ "do": "app_volume", "op": op, "app": app.id, "name": label, "by": 10 }),
                        format!("{label} volume {op} 10%"),
                    ));
                }
            }
        }
    }

    // Pattern 7/8: `turn <app> (up|down)`
    if words.len() >= 3 && words[0] == "turn" {
        let last = *words.last().unwrap();
        if matches!(last, "up" | "down") {
            let target = words[1..words.len() - 1].join(" ");
            if let Some(app) = app_for_volume(&target, cat) {
                let label = app.label();
                return Some((
                    json!({ "do": "app_volume", "op": last, "app": app.id, "name": label, "by": 10 }),
                    format!("{label} volume {last} 10%"),
                ));
            }
        }
    }

    None
}

// ------------------------------------------------------------------ resolve open & search

fn resolve_open(target: &str, cat: &mut Catalog) -> Option<Value> {
    // Domain: `foo dot com`
    if let Some((left, tld)) = target.rsplit_once(" dot ") {
        if TLDS.contains(&tld)
            && !left.is_empty()
            && left
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == ' ' || c == '-')
        {
            let host = format!("{}.{tld}", left.replace(' ', ""));
            return Some(json!({ "do": "url", "url": format!("https://{host}/"), "name": host }));
        }
    }
    if let Some(alias) = cat.target(target) {
        if let Some(u) = alias.strip_prefix("url:") {
            return Some(json!({ "do": "url", "url": u, "name": title_case(target) }));
        }
        if let Some(p) = alias.strip_prefix("folder:") {
            return Some(json!({ "do": "folder", "path": expand_tilde(p), "name": title_case(target) }));
        }
    }
    let fold = folders();
    let ft = target
        .strip_prefix("folder ")
        .or_else(|| target.strip_prefix("directory "))
        .unwrap_or(target);
    let ft = ft
        .strip_suffix(" folder")
        .or_else(|| ft.strip_suffix(" directory"))
        .unwrap_or(ft);
    if ft != target {
        if let Some(alias) = cat.target(ft) {
            if let Some(p) = alias.strip_prefix("folder:") {
                return Some(
                    json!({ "do": "folder", "path": expand_tilde(p), "name": title_case(ft) }),
                );
            }
        }
    }
    if let Some(path) = fold.get(ft) {
        let name = if ft == "trash" {
            "Recycle Bin".to_string()
        } else {
            title_case(ft)
        };
        return Some(json!({ "do": "folder", "path": path, "name": name }));
    }

    let app_match = cat.find(target, 80);
    let score = app_match.1;
    let app_info = app_match.0.map(|a| (a.id.clone(), a.label()));

    // Settings page check (an exact app/alias with score >= 100 still wins)
    let page_query = target
        .strip_prefix("settings for the ")
        .or_else(|| target.strip_prefix("settings of the "))
        .or_else(|| target.strip_prefix("settings for "))
        .or_else(|| target.strip_prefix("settings of "))
        .or_else(|| target.strip_prefix("settings the "))
        .or_else(|| target.strip_prefix("settings "))
        .or_else(|| {
            let s = target.strip_prefix("the ").unwrap_or(target);
            s.strip_suffix(" settings")
                .or_else(|| s.strip_suffix(" options"))
                .or_else(|| s.strip_suffix(" preferences"))
                .or_else(|| s.strip_suffix(" page"))
        });
    if let Some(pq) = page_query {
        if !pq.is_empty() && score < 100 {
            if let Some(page) = cat.settings_page(pq) {
                let name = if page.title.is_empty() {
                    page.name.clone()
                } else {
                    page.title.clone()
                };
                return Some(json!({ "do": "settings", "page": page.name, "name": name }));
            }
        }
    }

    if let Some((ref id, ref label)) = app_info {
        if score >= 95 {
            return Some(json!({ "do": "launch", "app": id, "name": label }));
        }
    }
    let site = target
        .strip_suffix(" website")
        .or_else(|| target.strip_suffix(" site"))
        .unwrap_or(target);
    if let Some(url) = site_url(site) {
        return Some(json!({ "do": "url", "url": url, "name": title_case(site) }));
    }
    if let Some((id, label)) = app_info {
        return Some(json!({ "do": "launch", "app": id, "name": label }));
    }
    if let Some(base) = target
        .strip_suffix(" settings")
        .or_else(|| target.strip_suffix(" options"))
        .or_else(|| target.strip_suffix(" preferences"))
        .or_else(|| target.strip_suffix(" panel"))
    {
        if !base.is_empty() {
            return resolve_open(base, cat);
        }
    }
    None
}

fn make_search(query: &str, engine: &str) -> Option<Value> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    if FILE_SEARCH.contains(&engine) {
        return Some(json!({ "do": "file_search", "query": q, "name": "files" }));
    }
    let prefix = engine_url(engine).unwrap_or("https://www.google.com/search?q=");
    let name = if engine.is_empty() { "google" } else { engine };
    Some(json!({
        "do": "url",
        "url": format!("{prefix}{}", quote_plus(q)),
        "name": name,
        "query": q,
    }))
}

fn strip_any_prefix<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for &p in prefixes {
        if let Some(rest) = s.strip_prefix(p).and_then(|r| r.strip_prefix(' ')) {
            return Some(rest);
        }
    }
    None
}

fn plan_search(t: &str) -> Option<Value> {
    let mut all_eng: Vec<&str> = ENGINES
        .iter()
        .map(|(k, _)| *k)
        .chain(FILE_SEARCH.iter().copied())
        .collect();
    all_eng.sort_by_key(|a| std::cmp::Reverse(a.len()));

    // 1. `<SEARCH> [on|in|the] <eng> [for|called|named|about] <query>`
    if let Some(after_v) = strip_any_prefix(t, SEARCH_VERBS) {
        let after_prep = after_v
            .strip_prefix("on ")
            .or_else(|| after_v.strip_prefix("in "))
            .or_else(|| after_v.strip_prefix("the "))
            .unwrap_or(after_v);
        for &eng in &all_eng {
            if let Some(after_e) = after_prep
                .strip_prefix(eng)
                .and_then(|r| r.strip_prefix(' '))
            {
                let q = after_e
                    .strip_prefix("for ")
                    .or_else(|| after_e.strip_prefix("called "))
                    .or_else(|| after_e.strip_prefix("named "))
                    .or_else(|| after_e.strip_prefix("about "))
                    .unwrap_or(after_e);
                if !q.trim().is_empty() {
                    return make_search(q, eng);
                }
            }
        }
        // 2. `<SEARCH> <query> (on|in|using|with) [the] <eng>`
        for &eng in &all_eng {
            for prep in [
                " on the ",
                " in the ",
                " using the ",
                " with the ",
                " on ",
                " in ",
                " using ",
                " with ",
            ] {
                let pat = format!("{prep}{eng}");
                if let Some(q) = after_v.strip_suffix(&pat) {
                    if !q.trim().is_empty() {
                        return make_search(q, eng);
                    }
                }
            }
        }
    }

    // 3. `(play|watch) <query> on youtube`
    if let Some(rest) = t.strip_prefix("play ").or_else(|| t.strip_prefix("watch ")) {
        if let Some(q) = rest.strip_suffix(" on youtube") {
            if !q.trim().is_empty() {
                return make_search(q, "youtube");
            }
        }
    }

    // 4. `(google|youtube|wikipedia|amazon) <query>`
    for eng in ["google", "youtube", "wikipedia", "amazon"] {
        if let Some(q) = t.strip_prefix(eng).and_then(|r| r.strip_prefix(' ')) {
            if !q.trim().is_empty() {
                return make_search(q, eng);
            }
        }
    }

    // 5. `(search for|search|look up|lookup|look for) <query>`
    if let Some(q) = strip_any_prefix(t, &["search for", "look up", "look for", "search", "lookup"])
    {
        if !q.trim().is_empty() {
            return make_search(q, "google");
        }
    }

    // 6. Question words -> google
    if strip_any_prefix(
        t,
        &[
            "is there",
            "meaning of",
            "what",
            "whats",
            "who",
            "whos",
            "how",
            "when",
            "where",
            "why",
            "which",
            "define",
        ],
    )
    .is_some()
    {
        return make_search(t, "google");
    }

    None
}

// ------------------------------------------------------------------ corrections & suggestions

pub fn correct(t: &str, cat: &Catalog) -> String {
    let mut words: Vec<String> = t.split_whitespace().map(|w| word_fix(w).to_string()).collect();
    if words.len() > 1 {
        if let Some(fixed_verb) = verb_fix(&words[0]) {
            let rest = strip_target(&words[1..].join(" "));
            let (app, _) = cat.find(&rest, 90);
            if app.is_some() {
                words[0] = fixed_verb.to_string();
            }
        }
    }
    words.join(" ")
}

pub fn suggest(t: &str, cat: &Catalog) -> Option<String> {
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.len() >= 2 {
        let mut best_verb = SUGGEST_VERBS[0];
        let mut best_vr = -1.0f64;
        for &v in SUGGEST_VERBS {
            let v0 = v.split_whitespace().next().unwrap_or(v);
            let r = sequence_matcher_ratio(words[0], v0);
            if r > best_vr {
                best_vr = r;
                best_verb = v;
            }
        }
        let rest_s = strip_target(&words[1..].join(" "));
        let rest: Vec<&str> = rest_s.split_whitespace().collect();
        let mut found_label: Option<String> = None;
        if !rest.is_empty() && best_vr >= 0.5 {
            if let (Some(app), _) = cat.find(&rest.join(" "), 66) {
                found_label = Some(app.label());
            } else {
                let mut best_sc = 0i32;
                let mut best_i = 0usize;
                for size in (1..rest.len()).rev() {
                    for i in 0..=(rest.len() - size) {
                        let (a, sc) = cat.find(&rest[i..i + size].join(" "), 90);
                        if let Some(app) = a {
                            if (sc, i) > (best_sc, best_i) || found_label.is_none() {
                                best_sc = sc;
                                best_i = i;
                                found_label = Some(app.label());
                            }
                        }
                    }
                }
            }
        }
        if let Some(label) = found_label {
            return Some(format!("{best_verb} {}", norm(&label)));
        }
    }

    let mut best_phrase = PHRASES[0];
    let mut best_pr = -1.0f64;
    for &p in PHRASES {
        let r = sequence_matcher_ratio(t, p);
        if r > best_pr {
            best_pr = r;
            best_phrase = p;
        }
    }
    if best_pr >= 0.72 {
        return Some(best_phrase.to_string());
    }

    let (app, _) = cat.find(&strip_target(t), 66);
    if let Some(app) = app {
        return Some(format!("open {}", norm(&app.label())));
    }
    None
}

// ------------------------------------------------------------------ sentences & repeat collapse

fn word_key(w: &str) -> String {
    w.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}

pub fn collapse_repeat(sentence: &str) -> String {
    let words: Vec<&str> = sentence
        .split_whitespace()
        .filter(|w| !word_key(w).is_empty())
        .collect();
    let keys: Vec<String> = words.iter().map(|w| word_key(w)).collect();
    let n = keys.len();
    for size in 1..=(n / 2) {
        if n.is_multiple_of(size) {
            let chunk = &keys[..size];
            if keys.chunks(size).all(|c| c == chunk) {
                return words[..size].join(" ");
            }
        }
    }
    sentence.trim().to_string()
}

pub fn sentences(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut raw_parts = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\n' {
            if !cur.trim().is_empty() {
                raw_parts.push(std::mem::take(&mut cur));
            }
            while i < chars.len() && chars[i] == '\n' {
                i += 1;
            }
            continue;
        }
        cur.push(ch);
        if matches!(ch, '.' | '!' | '?') && i + 1 < chars.len() && chars[i + 1].is_whitespace() {
            raw_parts.push(std::mem::take(&mut cur));
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    if !cur.trim().is_empty() {
        raw_parts.push(cur);
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for part in raw_parts {
        let collapsed = collapse_repeat(&part);
        let key = collapsed
            .split_whitespace()
            .map(word_key)
            .filter(|k| !k.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !key.is_empty() && seen.insert(key) {
            out.push(collapsed);
        }
    }
    out
}

fn is_type_start(t: &str) -> bool {
    let s = t
        .strip_prefix("hey computer ")
        .or_else(|| t.strip_prefix("ok computer "))
        .or_else(|| t.strip_prefix("okay computer "))
        .or_else(|| t.strip_prefix("computer "))
        .unwrap_or(t);
    let s = s.strip_prefix("please ").unwrap_or(s);
    s == "type" || s.starts_with("type ") || s == "write" || s.starts_with("write ")
}

/// Match `^\W*(?:(?:hey |ok |okay )?computer\W+)?(?:please\W+)?(?:type|write)\W+(.+?)\s*$`
fn extract_type_payload(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let mut s = trimmed;
    // Skip leading non-word chars
    let start = s
        .char_indices()
        .find(|(_, c)| c.is_alphanumeric() || *c == '_')
        .map(|(i, _)| i)?;
    s = &s[start..];

    fn skip_non_word(input: &str) -> Option<&str> {
        let idx = input
            .char_indices()
            .find(|(_, c)| c.is_alphanumeric() || *c == '_')
            .map(|(i, _)| i)?;
        if idx == 0 {
            None
        } else {
            Some(&input[idx..])
        }
    }

    fn strip_kw<'a>(input: &'a str, kw: &str) -> Option<&'a str> {
        if input.len() >= kw.len()
            && input.is_char_boundary(kw.len())
            && input[..kw.len()].eq_ignore_ascii_case(kw)
        {
            skip_non_word(&input[kw.len()..])
        } else {
            None
        }
    }

    for prefix in ["hey computer", "ok computer", "okay computer", "computer"] {
        if let Some(rest) = strip_kw(s, prefix) {
            s = rest;
            break;
        }
    }
    if let Some(rest) = strip_kw(s, "please") {
        s = rest;
    }
    for kw in ["type", "write"] {
        if let Some(rest) = strip_kw(s, kw) {
            let mut words = rest.trim().to_string();
            if words.ends_with('.') && !words.ends_with("..") {
                words.pop();
            }
            if !words.is_empty() {
                return Some(words);
            }
        }
    }
    None
}

// ------------------------------------------------------------------ louder / quieter volume

fn match_volume_step(t: &str) -> Option<(&'static str, &'static str, i32)> {
    if matches!(t, "up" | "down" | "lower" | "higher") {
        return None;
    }
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }

    // Strip optional trailing `by <N>[ percent]`
    let mut end = words.len();
    let mut explicit_by: Option<i32> = None;
    if let Some(by_pos) = words.iter().rposition(|&w| w == "by") {
        let mut tail = &words[by_pos + 1..];
        if tail.last().copied() == Some("percent") {
            tail = &tail[..tail.len() - 1];
        }
        if !tail.is_empty() && tail.len() <= 2 {
            if let Some(n) = parse_number(&tail.join(" ")) {
                explicit_by = Some(n);
                end = by_pos;
            }
        }
    }

    // Strip optional trailing degree: `a bit | a little | a lot | much | more`
    if end >= 2 && matches!((words[end - 2], words[end - 1]), ("a", "bit" | "little" | "lot")) {
        end -= 2;
    } else if end >= 1 && matches!(words[end - 1], "much" | "more") {
        end -= 1;
    }

    // Strip optional trailing `[the] (sound|volume|audio|speaker|speakers|music)`
    let is_snd = |w: &str| matches!(w, "sound" | "volume" | "audio" | "speaker" | "speakers" | "music");
    if end >= 1 && is_snd(words[end - 1]) {
        end -= 1;
        if end >= 1 && words[end - 1] == "the" {
            end -= 1;
        }
    }

    let core = words[..end].join(" ");
    let step = explicit_by.unwrap_or_else(|| {
        if contains_word_phrase(t, "a lot") || has_word(t, "much") || has_word(t, "way") {
            20
        } else {
            10
        }
    });

    // Special direct forms (without lead)
    if matches!(
        core.as_str(),
        "more sound" | "more volume" | "up sound" | "up the sound" | "up volume" | "up the volume"
    ) {
        return Some(("up", "up", step));
    }
    if matches!(
        core.as_str(),
        "less sound" | "less volume" | "too loud" | "its too loud" | "it is too loud" | "not so loud"
    ) {
        return Some(("down", "down", step));
    }

    // `(increase|raise|boost|decrease|lower|reduce) [the] <snd>`
    let cw: Vec<&str> = core.split_whitespace().collect();
    if !cw.is_empty() {
        let mut p = 1usize;
        if cw.get(p).copied() == Some("the") {
            p += 1;
        }
        if p + 1 == cw.len() && is_snd(cw[p]) {
            if matches!(cw[0], "increase" | "raise" | "boost") {
                return Some(("up", "up", step));
            }
            if matches!(cw[0], "decrease" | "lower" | "reduce") {
                return Some(("down", "down", step));
            }
        }
    }

    // Strip lead: `[set|make|turn|get|put] [it|[the] <snd>] [a bit|a little|much|a lot|way|slightly]`
    let mut p = 0usize;
    if matches!(cw.get(p).copied(), Some("set" | "make" | "turn" | "get" | "put")) {
        p += 1;
    }
    if cw.get(p).copied() == Some("it") {
        p += 1;
    } else if cw.get(p).copied() == Some("the") && cw.get(p + 1).copied().map(is_snd).unwrap_or(false)
    {
        p += 2;
    } else if cw.get(p).copied().map(is_snd).unwrap_or(false) {
        p += 1;
    }
    if p + 1 < cw.len() && matches!((cw[p], cw[p + 1]), ("a", "bit" | "little" | "lot")) {
        p += 2;
    } else if matches!(cw.get(p).copied(), Some("much" | "way" | "slightly")) {
        p += 1;
    }

    let rem = cw[p..].join(" ");
    if matches!(rem.as_str(), "louder" | "loader" | "lauder" | "higher" | "up") {
        return Some(("up", "up", step));
    }
    if matches!(
        rem.as_str(),
        "quieter"
            | "quiet"
            | "softer"
            | "lower"
            | "down"
            | "more silent"
            | "more silence"
            | "more quiet"
            | "less loud"
            | "silenter"
    ) {
        return Some(("down", "down", step));
    }

    // Also handle `turn up [the] music` / `turn down [the] volume` (where trailing snd was already stripped)
    None
}

// ------------------------------------------------------------------ main planner

pub fn plan(
    text: &str,
    cat: &mut Catalog,
    now: Option<LocalNow>,
    offer: bool,
    context: Option<&str>,
) -> Value {
    let parts = sentences(text);
    if parts.is_empty() {
        return plan_one(text, cat, now, offer, context);
    }
    let first = &parts[0];
    let first_t = clean(&if uk::has_cyrillic(first) {
        uk::translate_map(first).0
    } else {
        first.clone()
    });
    if is_type_start(&first_t) {
        return plan_one(text, cat, now, offer, context);
    }
    if parts.len() == 1 {
        let mut p = plan_one(&parts[0], cat, now, offer, context);
        if parts[0] != text.trim() {
            if let Some(obj) = p.as_object_mut() {
                obj.entry("said".to_string())
                    .or_insert_with(|| Value::String(text.trim().to_string()));
            }
        }
        return p;
    }
    let plans: Vec<Value> = parts
        .iter()
        .map(|x| plan_one(x, cat, now, offer, context))
        .filter(|p| {
            let h = p.get("heard").and_then(Value::as_str).unwrap_or("");
            !h.is_empty() && !CLOSERS.contains(&h)
        })
        .collect();
    if plans.is_empty() {
        return plan_one(&parts[0], cat, now, offer, context);
    }
    for p in &plans {
        if p.get("ok").and_then(Value::as_bool) == Some(true)
            && p.get("say").and_then(Value::as_str) == Some("Cancelled")
        {
            let mut out = p.clone();
            if let Some(obj) = out.as_object_mut() {
                obj.insert("said".into(), json!(text.trim()));
            }
            return out;
        }
    }
    let good: Vec<&Value> = plans
        .iter()
        .filter(|p| p.get("ok").and_then(Value::as_bool) == Some(true))
        .collect();
    if plans.len() == 1 || good.is_empty() {
        let mut out = plans[0].clone();
        if let Some(obj) = out.as_object_mut() {
            obj.insert("said".into(), json!(text.trim()));
        }
        return out;
    }
    let bad: Vec<&Value> = plans
        .iter()
        .filter(|p| p.get("ok").and_then(Value::as_bool) != Some(true))
        .collect();
    let mut say = good
        .iter()
        .filter_map(|p| p.get("say").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .collect::<Vec<_>>()
        .join(". ");
    if !bad.is_empty() {
        let skipped = bad
            .iter()
            .map(|p| p.get("heard").and_then(Value::as_str).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("; ");
        say.push_str(&format!(" (skipped: {skipped})"));
    }
    let heard = plans
        .iter()
        .map(|p| p.get("heard").and_then(Value::as_str).unwrap_or(""))
        .collect::<Vec<_>>()
        .join(". ");
    let mut all_acts = Vec::new();
    for p in &good {
        if let Some(arr) = p.get("actions").and_then(Value::as_array) {
            all_acts.extend(arr.iter().cloned());
        }
    }
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("heard".into(), json!(heard));
    out.insert("said".into(), json!(text.trim()));
    out.insert("actions".into(), Value::Array(unique_actions(all_acts)));
    out.insert("say".into(), json!(say));
    if plans.iter().any(|p| p.get("fixed").is_some()) {
        let fixed_str = plans
            .iter()
            .map(|p| {
                p.get("fixed")
                    .or_else(|| p.get("heard"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
            })
            .collect::<Vec<_>>()
            .join(". ");
        out.insert("fixed".into(), json!(fixed_str));
    }
    Value::Object(out)
}

fn finish_done(
    mut out: Map<String, Value>,
    mut actions: Vec<Value>,
    mut say: String,
    back: &HashMap<String, String>,
) -> Value {
    if !back.is_empty() {
        for a in &mut actions {
            if let Some(obj) = a.as_object_mut() {
                for key in ["query", "text"] {
                    if let Some(old) = obj
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                    {
                        let restored = uk::restore(&old, back);
                        if key == "query" && old != restored {
                            if let Some(url) = obj.get("url").and_then(Value::as_str).map(String::from)
                            {
                                let new_url =
                                    url.replace(&quote_plus(&old), &quote_plus(&restored));
                                obj.insert("url".into(), json!(new_url));
                            }
                        }
                        say = say.replace(&old, &restored);
                        obj.insert(key.into(), json!(restored));
                    }
                }
                if let Some(args) = obj.get_mut("args").and_then(Value::as_array_mut) {
                    for x in args.iter_mut() {
                        if let Some(s) = x.as_str() {
                            if !s.starts_with("--") {
                                *x = json!(uk::restore(s, back));
                            }
                        }
                    }
                }
                if let Some(fb) = obj.get_mut("fallback").and_then(Value::as_object_mut) {
                    if let Some(ft) = fb.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        let restored = uk::restore(ft, back);
                        fb.insert("text".into(), json!(restored));
                    }
                }
                if let Some(lab) = obj.get("label").and_then(Value::as_str).filter(|s| !s.is_empty())
                {
                    let restored = uk::restore(lab, back);
                    obj.insert("label".into(), json!(restored));
                }
            }
        }
        say = say
            .split(' ')
            .map(|w| back.get(w).map(String::as_str).unwrap_or(w))
            .collect::<Vec<_>>()
            .join(" ");
    }
    out.insert("ok".into(), json!(true));
    out.insert("actions".into(), Value::Array(actions));
    out.insert("say".into(), json!(say));
    Value::Object(out)
}

struct FailCtx<'a> {
    near: bool,
    offer: bool,
    t: &'a str,
    cat: &'a mut Catalog,
    now: Option<LocalNow>,
    context: Option<&'a str>,
}

fn finish_fail(mut out: Map<String, Value>, say: String, ctx: FailCtx<'_>) -> Value {
    let FailCtx {
        near,
        offer,
        t,
        cat,
        now,
        context,
    } = ctx;
    out.insert("ok".into(), json!(false));
    out.insert("say".into(), json!(say));
    if near && offer {
        if let Some(s) = suggest(t, cat) {
            if s != t
                && plan(&s, cat, now, false, context)
                    .get("ok")
                    .and_then(Value::as_bool)
                    == Some(true)
            {
                let msg = format!(
                    "Did you mean \"{}\"? Press Menu to run it",
                    capitalize_first(&s)
                );
                out.insert("suggest".into(), json!(s));
                out.insert("say".into(), json!(msg));
            }
        }
    }
    Value::Object(out)
}

fn plan_one(
    raw_text: &str,
    cat: &mut Catalog,
    now: Option<LocalNow>,
    offer: bool,
    context: Option<&str>,
) -> Value {
    let said = raw_text;
    let (text, back) = if uk::has_cyrillic(raw_text) {
        uk::translate_map(raw_text)
    } else {
        (raw_text.to_string(), HashMap::new())
    };
    let mut t = clean(&text);
    let mut out = Map::new();
    out.insert("ok".into(), json!(false));
    out.insert("heard".into(), json!(t));
    out.insert("actions".into(), json!([]));
    out.insert("say".into(), json!(""));
    if !back.is_empty() || said != text {
        out.insert("said".into(), json!(said));
    }
    let fixed = correct(&t, cat);
    if fixed != t {
        out.insert("fixed".into(), json!(fixed));
        t = fixed;
    }

    if t.is_empty() {
        return finish_fail(
            out,
            "Didn't catch a command".into(),
            FailCtx { near: false, offer, t: &t, cat, now, context },
        );
    }
    if matches!(
        t.as_str(),
        "cancel" | "never mind" | "nevermind" | "nothing" | "forget it" | "stop listening" | "stop" | "no"
    ) {
        return finish_done(out, vec![], "Cancelled".into(), &back);
    }
    if is_power_command(&t) {
        return finish_fail(
            out,
            "Power commands are not available by voice".into(),
            FailCtx { near: false, offer, t: &t, cat, now, context },
        );
    }

    // "type <text>" / "write <text>" (checked BEFORE DANGER so "type remove the file" works)
    if (t == "type" || t.starts_with("type ") || t == "write" || t.starts_with("write "))
        && extract_type_payload(&text).is_some()
    {
        let words = extract_type_payload(&text).unwrap();
        let preview = if words.chars().count() <= 40 {
            words.clone()
        } else {
            let mut s: String = words.chars().take(39).collect();
            s.push('…');
            s
        };
        return finish_done(
            out,
            vec![json!({ "do": "type", "text": words })],
            format!("Typing \"{preview}\""),
            &back,
        );
    }

    if is_danger_command(&t) {
        return finish_fail(
            out,
            format!("Not available by voice: {t}"),
            FailCtx { near: false, offer, t: &t, cat, now, context },
        );
    }

    // Time & date
    let now_val = now.unwrap_or_else(LocalNow::current);
    if matches!(
        t.as_str(),
        "what time is it" | "whats the time" | "what is the time" | "time" | "the time" | "tell me the time"
    ) {
        return finish_done(out, vec![], format!("It's {}", now_val.format_hm()), &back);
    }
    if matches!(
        t.as_str(),
        "whats the date" | "what is the date" | "what day is it" | "whats today" | "date" | "todays date"
    ) {
        return finish_done(
            out,
            vec![],
            format!("Today is {}", now_val.format_date()),
            &back,
        );
    }

    // Screenshot & lock
    {
        let s = t
            .strip_prefix("take ")
            .or_else(|| t.strip_prefix("make "))
            .or_else(|| t.strip_prefix("grab "))
            .unwrap_or(&t);
        let s = s.strip_prefix("a ").unwrap_or(s);
        let base = s.split_once(" of ").map(|(a, _)| a).unwrap_or(s);
        if matches!(
            base,
            "screenshot" | "screen shot" | "screen capture" | "snip" | "snippet" | "print screen"
        ) {
            return finish_done(
                out,
                vec![json!({ "do": "screenshot" })],
                "Taking a screenshot".into(),
                &back,
            );
        }
    }
    if t == "lock"
        || t.strip_prefix("lock ")
            .map(|r| {
                let r = r
                    .strip_prefix("the ")
                    .or_else(|| r.strip_prefix("my "))
                    .unwrap_or(r);
                matches!(r, "screen" | "computer" | "pc" | "it" | "session")
            })
            .unwrap_or(false)
    {
        return finish_done(
            out,
            vec![json!({ "do": "lock" })],
            "Locking the screen".into(),
            &back,
        );
    }

    // Help / history panel
    if matches!(
        t.as_str(),
        "what can i say"
            | "what do i say"
            | "help"
            | "voice help"
            | "commands"
            | "the commands"
            | "voice commands"
            | "show commands"
            | "show the commands"
            | "show voice commands"
            | "show me commands"
            | "show me the commands"
            | "show me voice commands"
            | "what are the commands"
            | "list commands"
            | "list the commands"
    ) {
        return finish_done(
            out,
            vec![json!({ "do": "help", "tab": "commands" })],
            "What you can say".into(),
            &back,
        );
    }
    {
        let s = t
            .strip_prefix("show me ")
            .or_else(|| t.strip_prefix("show "))
            .unwrap_or(&t);
        let s = s
            .strip_prefix("the ")
            .or_else(|| s.strip_prefix("my "))
            .unwrap_or(s);
        if t == "what did i say"
            || matches!(
                s,
                "history"
                    | "voice history"
                    | "last history"
                    | "recent history"
                    | "commands history"
                    | "voice commands history"
                    | "last commands history"
                    | "recent commands history"
                    | "last commands"
                    | "recent commands"
            )
        {
            return finish_done(
                out,
                vec![json!({ "do": "help", "tab": "history" })],
                "Recent commands".into(),
                &back,
            );
        }
    }

    // Clock: timers, reminders, stopwatch, focus, alarms
    if let Some(cp) = plan_clock(&t, context) {
        return match cp {
            ClockPlan::Refused(why) => {
                finish_fail(
                    out,
                    why,
                    FailCtx { near: false, offer, t: &t, cat, now, context },
                )
            }
            ClockPlan::Ok(acts, say) => finish_done(out, acts, say, &back),
        };
    }

    // Game Mode on/off/toggle
    {
        let gm = t.replace("game mode", "gamemode");
        let op = match gm.as_str() {
            "turn on gamemode"
            | "switch on gamemode"
            | "put on gamemode"
            | "turn gamemode on"
            | "switch gamemode on"
            | "put gamemode on"
            | "gamemode on"
            | "enable gamemode"
            | "start gamemode" => Some(("on", "Game Mode on")),
            "turn off gamemode"
            | "switch off gamemode"
            | "put off gamemode"
            | "turn gamemode off"
            | "switch gamemode off"
            | "put gamemode off"
            | "gamemode off"
            | "disable gamemode"
            | "stop gamemode"
            | "end gamemode" => Some(("off", "Game Mode off")),
            "toggle gamemode" => Some(("toggle", "Game Mode switched")),
            _ => None,
        };
        if let Some((op, say)) = op {
            return finish_done(
                out,
                vec![json!({ "do": "gamemode", "op": op })],
                say.into(),
                &back,
            );
        }
    }

    // Virtual desktop by number
    {
        let s = t
            .strip_prefix("switch to ")
            .or_else(|| t.strip_prefix("go to "))
            .or_else(|| t.strip_prefix("jump to "))
            .or_else(|| t.strip_prefix("move to "))
            .or_else(|| t.strip_prefix("show me "))
            .or_else(|| t.strip_prefix("show "))
            .unwrap_or(&t);
        let s = s.strip_prefix("the ").unwrap_or(s);
        let s = s.strip_prefix("virtual ").unwrap_or(s);
        if let Some(rest) = s
            .strip_prefix("desktop ")
            .or_else(|| s.strip_prefix("workspace "))
        {
            let rest = rest.strip_prefix("number ").unwrap_or(rest);
            let rw: Vec<&str> = rest.split_whitespace().collect();
            if let Some(n) = is_exact_num(&rw) {
                if n >= 1 {
                    return finish_done(
                        out,
                        vec![json!({ "do": "desktop", "op": "go", "n": n })],
                        format!("Desktop {n}"),
                        &back,
                    );
                }
            }
        }
    }

    // Next / previous / new virtual desktop, move window to desktop N, Task View
    {
        let s = t
            .strip_prefix("switch to ")
            .or_else(|| t.strip_prefix("go to "))
            .or_else(|| t.strip_prefix("move to "))
            .unwrap_or(&t);
        let s = s.strip_prefix("the ").unwrap_or(s);
        if t == "desktop right"
            || matches!(
                s,
                "next desktop" | "next virtual desktop" | "next workspace" | "next virtual workspace"
            )
        {
            return finish_done(
                out,
                vec![json!({ "do": "desktop", "op": "next" })],
                "Next desktop".into(),
                &back,
            );
        }
        if t == "desktop left"
            || matches!(
                s,
                "previous desktop"
                    | "previous virtual desktop"
                    | "previous workspace"
                    | "previous virtual workspace"
                    | "last desktop"
                    | "last virtual desktop"
                    | "last workspace"
                    | "last virtual workspace"
            )
        {
            return finish_done(
                out,
                vec![json!({ "do": "desktop", "op": "previous" })],
                "Previous desktop".into(),
                &back,
            );
        }
    }
    if let Some(rest) = strip_any_prefix(&t, &["add", "create", "make", "open", "new"]) {
        let r = rest.strip_prefix("a ").unwrap_or(rest);
        let r = r.strip_prefix("new ").unwrap_or(r);
        let r = r.strip_prefix("virtual ").unwrap_or(r);
        if matches!(r, "desktop" | "workspace") {
            return finish_done(
                out,
                vec![json!({ "do": "desktop", "op": "new" })],
                "New desktop".into(),
                &back,
            );
        }
    }
    if let Some(rest) = strip_any_prefix(&t, &["move", "send", "put"]) {
        let r = rest
            .strip_prefix("this ")
            .or_else(|| rest.strip_prefix("the "))
            .or_else(|| rest.strip_prefix("that "))
            .unwrap_or(rest);
        let r = r
            .strip_prefix("window ")
            .or_else(|| r.strip_prefix("app "))
            .unwrap_or(r);
        if let Some(after_to) = r.strip_prefix("to ") {
            let after_to = after_to.strip_prefix("the ").unwrap_or(after_to);
            let after_to = after_to.strip_prefix("virtual ").unwrap_or(after_to);
            if let Some(num_s) = after_to
                .strip_prefix("desktop ")
                .or_else(|| after_to.strip_prefix("workspace "))
            {
                let num_s = num_s.strip_prefix("number ").unwrap_or(num_s);
                let rw: Vec<&str> = num_s.split_whitespace().collect();
                if let Some(n) = is_exact_num(&rw) {
                    if n >= 1 {
                        return finish_done(
                            out,
                            vec![json!({ "do": "desktop", "op": "move", "n": n })],
                            format!("Moving the window to desktop {n}"),
                            &back,
                        );
                    }
                }
            }
        }
    }
    {
        let tv = t
            .strip_prefix("open ")
            .or_else(|| t.strip_prefix("show me "))
            .or_else(|| t.strip_prefix("show "))
            .unwrap_or(&t);
        let tv = tv.strip_prefix("the ").unwrap_or(tv);
        if matches!(tv, "taskview" | "task view")
            || t.strip_prefix("show ")
                .map(|r| {
                    let r = r.strip_prefix("me ").unwrap_or(r);
                    let r = r.strip_prefix("all ").unwrap_or(r);
                    let r = r.strip_prefix("the ").unwrap_or(r);
                    let r = r.strip_prefix("open ").unwrap_or(r);
                    r == "windows"
                })
                .unwrap_or(false)
        {
            return finish_done(
                out,
                vec![json!({ "do": "taskview" })],
                "Task View".into(),
                &back,
            );
        }
    }

    // Snap active window left/right
    if let Some(rest) = strip_any_prefix(&t, &["snap", "move", "put", "dock"]) {
        let r = rest
            .strip_prefix("this ")
            .or_else(|| rest.strip_prefix("the "))
            .or_else(|| rest.strip_prefix("that "))
            .unwrap_or(rest);
        let r = r
            .strip_prefix("window ")
            .or_else(|| r.strip_prefix("app "))
            .unwrap_or(r);
        let r = r.strip_prefix("to ").unwrap_or(r);
        let r = r.strip_prefix("the ").unwrap_or(r);
        let r = r
            .strip_suffix(" side")
            .or_else(|| r.strip_suffix(" half"))
            .unwrap_or(r);
        if matches!(r, "left" | "right") {
            return finish_done(
                out,
                vec![json!({ "do": "window", "op": "snap", "side": r })],
                format!("Snapping {r}"),
                &back,
            );
        }
    }

    // Do not disturb / Focus assist
    {
        let off_body = t
            .strip_prefix("turn off ")
            .or_else(|| t.strip_prefix("disable "))
            .or_else(|| t.strip_prefix("stop "))
            .or_else(|| t.strip_prefix("end "))
            .or_else(|| t.strip_prefix("switch off "))
            .or_else(|| t.strip_suffix(" off"));
        if let Some(b) = off_body {
            if matches!(b, "do not disturb" | "focus assist" | "quiet mode") {
                return finish_done(
                    out,
                    vec![json!({ "do": "dnd", "op": "off" })],
                    "Do not disturb off".into(),
                    &back,
                );
            }
        }
        let s = t
            .strip_prefix("turn on ")
            .or_else(|| t.strip_prefix("enable "))
            .or_else(|| t.strip_prefix("start "))
            .or_else(|| t.strip_prefix("switch on "))
            .unwrap_or(&t);
        for kw in ["do not disturb", "focus assist", "quiet mode"] {
            if let Some(after) = s.strip_prefix(kw) {
                let after = after.trim();
                let after = after.strip_prefix("on").map(str::trim).unwrap_or(after);
                if after.is_empty() {
                    return finish_done(
                        out,
                        vec![json!({ "do": "dnd", "op": "on", "minutes": Value::Null })],
                        "Do not disturb".into(),
                        &back,
                    );
                }
                if let Some(dur_s) = after.strip_prefix("for ") {
                    let dw: Vec<&str> = dur_s.split_whitespace().collect();
                    if dw.len() >= 2 {
                        let unit = *dw.last().unwrap();
                        if matches!(unit, "minute" | "minutes" | "hour" | "hours") {
                            let n_slice = &dw[..dw.len() - 1];
                            let n = if n_slice == ["a"] || n_slice == ["an"] {
                                Some(1)
                            } else {
                                is_exact_num(n_slice)
                            };
                            if let Some(n) = n {
                                let mins = n * if unit.starts_with("hour") { 60 } else { 1 };
                                return finish_done(
                                    out,
                                    vec![json!({ "do": "dnd", "op": "on", "minutes": mins })],
                                    format!("Do not disturb for {mins} min"),
                                    &back,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // Keyboard layout
    if let Some(rest) = t.strip_prefix("switch ").or_else(|| t.strip_prefix("change ")) {
        let r = rest.strip_prefix("the ").unwrap_or(rest);
        let matched_to: Option<Option<String>> = if let Some(after_kb) = r.strip_prefix("keyboard to ") {
            Some(Some(after_kb.replace(" layout", "").trim().to_string()))
        } else {
            let r2 = r.strip_prefix("keyboard ").unwrap_or(r);
            if matches!(r2, "layout" | "language") {
                Some(None)
            } else if let Some(after_to) = r2
                .strip_prefix("layout to ")
                .or_else(|| r2.strip_prefix("language to "))
            {
                let cleaned = after_to.replace(" layout", "").trim().to_string();
                Some(if cleaned.is_empty() { None } else { Some(cleaned) })
            } else {
                None
            }
        };
        if let Some(to) = matched_to {
            let say = match &to {
                Some(lang) => format!("Keyboard: {}", title_case(lang)),
                None => "Keyboard: next layout".into(),
            };
            return finish_done(out, vec![json!({ "do": "layout", "to": to })], say, &back);
        }
    }

    // Media keys
    {
        let media_hit = (|| -> Option<(&'static str, &'static str)> {
            let strip_media_tail = |s: &str, nouns: &[&str]| -> bool {
                if s.is_empty() {
                    return true;
                }
                let s = s.strip_prefix("the ").unwrap_or(s);
                nouns.contains(&s)
            };
            if let Some(rest) = t
                .strip_prefix("play")
                .or_else(|| t.strip_prefix("resume"))
                .or_else(|| t.strip_prefix("unpause"))
                .or_else(|| t.strip_prefix("continue"))
            {
                if rest.is_empty()
                    || (rest.starts_with(' ')
                        && strip_media_tail(
                            rest.trim(),
                            &["music", "song", "track", "video", "playback", "media", "it"],
                        ))
                {
                    return Some(("Play", "Playing"));
                }
            }
            if let Some(rest) = t.strip_prefix("pause").or_else(|| t.strip_prefix("stop")) {
                if rest.is_empty()
                    || (rest.starts_with(' ')
                        && strip_media_tail(
                            rest.trim(),
                            &["music", "song", "track", "video", "playback", "media", "it"],
                        ))
                {
                    return Some(("Pause", "Paused"));
                }
            }
            if let Some(rest) = t.strip_prefix("next").or_else(|| t.strip_prefix("skip")) {
                if rest.is_empty()
                    || (rest.starts_with(' ')
                        && strip_media_tail(rest.trim(), &["song", "track", "video", "one"]))
                {
                    return Some(("Next", "Next track"));
                }
            }
            if let Some(rest) = t
                .strip_prefix("play the next")
                .or_else(|| t.strip_prefix("play next"))
            {
                if rest.is_empty()
                    || (rest.starts_with(' ')
                        && matches!(rest.trim(), "song" | "track" | "video"))
                {
                    return Some(("Next", "Next track"));
                }
            }
            if let Some(rest) = t
                .strip_prefix("previous")
                .or_else(|| t.strip_prefix("last"))
                .or_else(|| t.strip_prefix("go back"))
            {
                if rest.is_empty()
                    || (rest.starts_with(' ')
                        && strip_media_tail(rest.trim(), &["song", "track", "video", "one"]))
                {
                    return Some(("Previous", "Previous track"));
                }
            }
            if let Some(rest) = t
                .strip_prefix("play the previous")
                .or_else(|| t.strip_prefix("play previous"))
            {
                if rest.is_empty()
                    || (rest.starts_with(' ') && matches!(rest.trim(), "song" | "track"))
                {
                    return Some(("Previous", "Previous track"));
                }
            }
            None
        })();
        if let Some((op, say)) = media_hit {
            return finish_done(out, vec![json!({ "do": "media", "op": op })], say.into(), &back);
        }
    }

    // Brightness (BEFORE volume!)
    if has_word(&t, "brightness") {
        if let Some(n) = parse_number(&t) {
            return finish_done(
                out,
                vec![json!({ "do": "brightness", "value": n })],
                format!("Brightness {n}%"),
                &back,
            );
        }
    }
    {
        let b = t
            .strip_prefix("set ")
            .or_else(|| t.strip_prefix("turn "))
            .unwrap_or(&t);
        let b = b.strip_prefix("the ").unwrap_or(b);
        if t == "brighter"
            || matches!(
                b,
                "brightness up"
                    | "brightness max"
                    | "brightness maximum"
                    | "brightness full"
                    | "brightness high"
                    | "max brightness"
                    | "maximum brightness"
                    | "full brightness"
            )
        {
            return finish_done(
                out,
                vec![json!({ "do": "brightness", "value": 100 })],
                "Brightness 100%".into(),
                &back,
            );
        }
        if t == "darker"
            || matches!(b, "brightness down" | "brightness low")
            || t == "dim"
            || t.strip_prefix("dim ")
                .map(|r| {
                    let r = r.strip_prefix("the ").unwrap_or(r);
                    matches!(r, "screen" | "display" | "monitor")
                })
                .unwrap_or(false)
        {
            return finish_done(
                out,
                vec![json!({ "do": "brightness", "value": 60 })],
                "Brightness 60%".into(),
                &back,
            );
        }
    }

    // Per-app volume (BEFORE master volume)
    if let Some((act, say)) = plan_app_volume(&t, cat) {
        return finish_done(out, vec![act], say, &back);
    }

    // Master volume
    {
        let strip_opt_snd = |s: &str, allow_it: bool| -> bool {
            if s.is_empty() {
                return true;
            }
            let s = s.strip_prefix("the ").unwrap_or(s);
            matches!(s, "sound" | "volume" | "audio") || (allow_it && s == "it")
        };
        let is_unmute = matches!(
            t.as_str(),
            "unmute"
                | "un mute"
                | "unmuted"
                | "un muted"
                | "unmet"
                | "on mute"
                | "and mute"
                | "unmut"
                | "sound on"
                | "turn sound on"
                | "turn the sound on"
                | "turn sound back on"
                | "turn the sound back on"
                | "turn volume on"
                | "turn the volume on"
                | "turn volume back on"
                | "turn the volume back on"
                | "turn audio on"
                | "turn the audio on"
                | "turn audio back on"
                | "turn the audio back on"
        ) || strip_any_prefix(
            &t,
            &["unmute", "un mute", "unmuted", "un muted", "unmet", "on mute", "and mute", "unmut"],
        )
        .map(|r| strip_opt_snd(r, false))
        .unwrap_or(false);
        if is_unmute {
            return finish_done(
                out,
                vec![json!({ "do": "volume", "op": "unmute" })],
                "Sound on".into(),
                &back,
            );
        }
        let is_mute = matches!(
            t.as_str(),
            "mute"
                | "silence"
                | "sound off"
                | "turn sound off"
                | "turn the sound off"
                | "turn volume off"
                | "turn the volume off"
                | "turn audio off"
                | "turn the audio off"
        ) || strip_any_prefix(&t, &["mute", "silence"])
            .map(|r| strip_opt_snd(r, true))
            .unwrap_or(false);
        if is_mute {
            return finish_done(
                out,
                vec![json!({ "do": "volume", "op": "mute" })],
                "Muted".into(),
                &back,
            );
        }

        let is_set_bare = t.strip_prefix("set ").map(|r| {
            let r = r.strip_prefix("it ").unwrap_or(r);
            let r = r.strip_prefix("to ").unwrap_or(r);
            let r = r.strip_suffix(" percent").unwrap_or(r);
            let rw: Vec<&str> = r.split_whitespace().collect();
            is_exact_num(&rw).is_some()
        }).unwrap_or(false);
        let has_snd_word = has_word(&t, "sound") || has_word(&t, "volume") || has_word(&t, "audio");
        let has_rel_word = has_word(&t, "up")
            || has_word(&t, "down")
            || has_word(&t, "louder")
            || has_word(&t, "quieter")
            || has_word(&t, "by");
        if (has_snd_word || is_set_bare) && !has_rel_word {
            if let Some(n) = parse_number(&t) {
                return finish_done(
                    out,
                    vec![json!({ "do": "volume", "op": "set", "value": n })],
                    format!("Volume {n}%"),
                    &back,
                );
            }
        }
        // max volume
        let is_max_vol = {
            let words_v: Vec<&str> = t.split_whitespace().collect();
            let is_snd = |w: &str| matches!(w, "sound" | "volume" | "audio" | "speaker" | "speakers" | "music");
            match words_v.as_slice() {
                [a, b] if matches!(*a, "max" | "maximum" | "full") && is_snd(b) => true,
                [a, "the", b] if matches!(*a, "max" | "maximum" | "full") && is_snd(b) => true,
                [a, b] if is_snd(a) && matches!(*b, "max" | "maximum" | "full") => true,
                _ => false,
            }
        };
        if is_max_vol {
            return finish_done(
                out,
                vec![json!({ "do": "volume", "op": "set", "value": 100 })],
                "Volume 100%".into(),
                &back,
            );
        }
        if let Some((op, word, step)) = match_volume_step(&t) {
            return finish_done(
                out,
                vec![json!({ "do": "volume", "op": op, "by": step })],
                format!("Volume {word} {step}%"),
                &back,
            );
        }
    }

    // Active window operations
    {
        let is_this_tail = |rest: &str| -> bool {
            let r = rest.trim();
            if r.is_empty() {
                return true;
            }
            let r = r
                .strip_prefix("this")
                .or_else(|| r.strip_prefix("the"))
                .or_else(|| r.strip_prefix("current"))
                .or_else(|| r.strip_prefix("active"))
                .or_else(|| r.strip_prefix("that"))
                .or_else(|| r.strip_prefix("it"))
                .map(str::trim)
                .unwrap_or(r);
            matches!(r, "" | "window" | "app" | "program" | "one")
        };
        if matches!(t.as_str(), "close it" | "close this" | "close that")
            || t.strip_prefix("close")
                .or_else(|| t.strip_prefix("quit"))
                .or_else(|| t.strip_prefix("exit"))
                .map(|r| (r.is_empty() || r.starts_with(' ')) && is_this_tail(r))
                .unwrap_or(false)
        {
            return finish_done(
                out,
                vec![json!({ "do": "window", "op": "close" })],
                "Closing the window".into(),
                &back,
            );
        }
        if t.strip_prefix("minimize")
            .or_else(|| t.strip_prefix("minimise"))
            .or_else(|| t.strip_prefix("hide"))
            .map(|r| (r.is_empty() || r.starts_with(' ')) && is_this_tail(r))
            .unwrap_or(false)
        {
            return finish_done(
                out,
                vec![json!({ "do": "window", "op": "minimize" })],
                "Minimizing".into(),
                &back,
            );
        }
        if t.strip_prefix("maximize")
            .or_else(|| t.strip_prefix("maximise"))
            .or_else(|| t.strip_prefix("fullscreen"))
            .or_else(|| t.strip_prefix("full screen"))
            .or_else(|| t.strip_prefix("make it big"))
            .or_else(|| t.strip_prefix("make it bigger"))
            .or_else(|| t.strip_prefix("make it fullscreen"))
            .or_else(|| t.strip_prefix("make it full screen"))
            .map(|r| (r.is_empty() || r.starts_with(' ')) && is_this_tail(r))
            .unwrap_or(false)
        {
            return finish_done(
                out,
                vec![json!({ "do": "window", "op": "maximize" })],
                "Maximizing".into(),
                &back,
            );
        }
        if t.strip_prefix("restore")
            .or_else(|| t.strip_prefix("unmaximize"))
            .or_else(|| t.strip_prefix("un maximize"))
            .or_else(|| t.strip_prefix("unmaximise"))
            .or_else(|| t.strip_prefix("un maximise"))
            .or_else(|| t.strip_prefix("make it smaller"))
            .map(|r| (r.is_empty() || r.starts_with(' ')) && is_this_tail(r))
            .unwrap_or(false)
        {
            return finish_done(
                out,
                vec![json!({ "do": "window", "op": "restore" })],
                "Restoring the window".into(),
                &back,
            );
        }
        if matches!(
            t.as_str(),
            "minimize all"
                | "minimise all"
                | "minimize all windows"
                | "minimise all windows"
                | "minimize everything"
                | "minimise everything"
                | "minimize everything windows"
                | "hide all"
                | "hide all windows"
                | "hide everything"
                | "hide everything windows"
                | "show desktop"
                | "show the desktop"
                | "show me desktop"
                | "show me the desktop"
                | "go to desktop"
                | "go to the desktop"
        ) {
            return finish_done(
                out,
                vec![json!({ "do": "window", "op": "show_desktop" })],
                "Showing the desktop".into(),
                &back,
            );
        }
    }

    // Search
    if let Some(s) = plan_search(&t) {
        let say = if s.get("do").and_then(Value::as_str) == Some("file_search") {
            format!(
                "Searching files for \"{}\"",
                s.get("query").and_then(Value::as_str).unwrap_or("")
            )
        } else {
            format!(
                "Searching {} for \"{}\"",
                title_case(s.get("name").and_then(Value::as_str).unwrap_or("google")),
                s.get("query").and_then(Value::as_str).unwrap_or("")
            )
        };
        return finish_done(out, vec![s], say, &back);
    }

    // Close / Minimize / Focus app
    if let Some(rest) = strip_any_prefix(&t, CLOSE_VERBS) {
        let stripped = strip_target(rest);
        let (whole, score) = cat.find(&stripped, 80);
        let targets = split_targets(rest);
        let mut acts = Vec::new();
        if let Some(app) = whole {
            if score >= 95 || targets.len() == 1 {
                acts.push(json!({ "do": "close", "app": app.id, "name": app.label() }));
            }
        }
        if acts.is_empty() {
            for target in &targets {
                let (app, _) = cat.find(target, 80);
                let Some(app) = app else {
                    return finish_fail(
                        out,
                        format!("No app called \"{target}\""),
                        FailCtx { near: true, offer, t: &t, cat, now, context },
                    );
                };
                acts.push(json!({ "do": "close", "app": app.id, "name": app.label() }));
            }
        }
        acts = unique_actions(acts);
        if !acts.is_empty() {
            let names: Vec<String> = acts
                .iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str).map(String::from))
                .collect();
            return finish_done(out, acts, format!("Closing {}", say_join(&names)), &back);
        }
    }

    if let Some(rest) = strip_any_prefix(&t, &["minimize", "minimise", "hide"]) {
        let target = strip_target(rest);
        let (app, _) = cat.find(&target, 80);
        let Some(app) = app else {
            return finish_fail(
                out,
                format!("No app called \"{target}\""),
                FailCtx { near: true, offer, t: &t, cat, now, context },
            );
        };
        let label = app.label();
        return finish_done(
            out,
            vec![json!({ "do": "minimize", "app": app.id, "name": label })],
            format!("Minimizing {label}"),
            &back,
        );
    }

    if let Some(rest) = strip_any_prefix(&t, FOCUS_VERBS) {
        let target = strip_target(rest);
        let (app, score) = cat.find(&target, 80);
        if let Some(app) = app {
            if score >= 95 || site_url(&target).is_none() {
                let label = app.label();
                return finish_done(
                    out,
                    vec![json!({ "do": "focus", "app": app.id, "name": label })],
                    format!("Switching to {label}"),
                    &back,
                );
            }
        }
        if let Some(act) = resolve_open(&target, cat) {
            let name = act
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            return finish_done(out, vec![act], format!("Opening {name}"), &back);
        }
        return finish_fail(
            out,
            format!("No app called \"{target}\""),
            FailCtx { near: true, offer, t: &t, cat, now, context },
        );
    }

    // Open / Launch / Start / Run / Play
    if let Some(rest) = strip_any_prefix(&t, OPEN_VERBS) {
        let stripped = strip_target(rest);
        let whole = resolve_open(&stripped, cat);
        let targets = split_targets(rest);
        let exact = whole.as_ref().map(|w| {
            w.get("do").and_then(Value::as_str) != Some("launch") || cat.find(&stripped, 80).1 >= 95
        }).unwrap_or(false);
        let mut acts = if targets.len() > 1 && !exact {
            let resolved: Vec<Option<Value>> =
                targets.iter().map(|x| resolve_open(x, cat)).collect();
            if resolved.iter().all(Option::is_some) {
                resolved.into_iter().flatten().collect()
            } else {
                whole.into_iter().collect()
            }
        } else {
            whole.into_iter().collect()
        };
        acts = unique_actions(acts);
        if acts.is_empty() {
            return finish_fail(
                out,
                format!("No app called \"{stripped}\""),
                FailCtx { near: true, offer, t: &t, cat, now, context },
            );
        }
        let names: Vec<String> = acts
            .iter()
            .filter_map(|a| a.get("name").and_then(Value::as_str).map(String::from))
            .collect();
        return finish_done(out, acts, format!("Opening {}", say_join(&names)), &back);
    }

    // Bare exact name: "Chrome" -> open it
    let bare_t = strip_target(&t);
    if let Some(act) = resolve_open(&bare_t, cat) {
        if act.get("do").and_then(Value::as_str) != Some("launch") || cat.find(&bare_t, 80).1 >= 95 {
            let name = act
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            return finish_done(out, vec![act], format!("Opening {name}"), &back);
        }
    }

    finish_fail(
        out,
        format!("Not a command: \"{t}\""),
        FailCtx { near: true, offer, t: &t, cat, now, context },
    )
}
