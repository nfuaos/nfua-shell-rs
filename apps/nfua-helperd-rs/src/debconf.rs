//! Questions a package asks while it is set up (a licence, a choice), handed to the user.
//!
//! The package tools talk to a socket only root can reach: one line per command, one answer each.
//! Nothing is answered for the user: without an answer the package keeps its own default, which for a
//! licence means it is not accepted.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const MAX_LINE: u64 = 1 << 20;

pub type Answers = HashMap<String, String>;
/// Sends the questions (number, JSON list) to the user.
pub type Ask = Box<dyn Fn(&str, &str) + Send + Sync>;
/// Is the user's program still there to answer?
pub type Here = Box<dyn Fn() -> bool + Send + Sync>;

#[derive(Default, Clone)]
struct Question {
    fields: HashMap<String, String>,
    words: BTreeMap<String, String>,
}

impl Question {
    fn get(&self, key: &str) -> &str {
        self.fields.get(key).map(String::as_str).unwrap_or("")
    }
    fn text(&self, key: &str) -> String {
        self.words.iter().fold(self.get(key).to_string(), |t, (k, v)| t.replace(&format!("${{{k}}}"), v))
    }
    fn licence(&self, name: &str) -> bool {
        let t = format!("{name} {}", self.get("description")).to_lowercase();
        self.get("type") == "boolean" && ["eula", "license", "licence", "accept"].iter().any(|w| t.contains(w))
    }
    fn public(&self, name: &str) -> Value {
        let kind = if self.get("type").is_empty() { "note" } else { self.get("type") };
        let choices: Vec<&str> = self.get("choices").split(',').map(str::trim).filter(|c| !c.is_empty()).collect();
        // Never expose existing/default values of password questions over the system bus.
        let default_val = if kind == "password" { "" } else { self.get("value") };
        json!({
            "name": name, "type": kind, "description": self.text("description"),
            "extended": self.text("extended_description"), "choices": choices, "default": default_val,
            "licence": self.licence(name),
        })
    }
}

/// A question that was asked, and what came of it.
#[derive(Debug, Clone)]
pub struct Asked {
    pub name: String,
    pub kind: String,
    pub licence: bool,
    pub answer: String,
    pub answered: bool,
}

#[derive(Default)]
struct State {
    count: u32,
    /// The open questions, and their answers once they are there.
    open: Option<(String, Option<Answers>)>,
    asked: Vec<Asked>,
}

pub struct Debconf {
    pub path: PathBuf,
    state: Mutex<State>,
    changed: Condvar,
    stopped: AtomicBool,
    /// The user wants no more questions.
    cancelled: AtomicBool,
    ask: Ask,
    here: Here,
    wait: Duration,
}

impl Debconf {
    pub fn start(dir: &Path, token: &str, wait: Duration, ask: Ask, here: Here) -> io::Result<Arc<Self>> {
        if !dir.exists() {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Err(io::Error::other("the socket folder is not a real folder"));
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let path = dir.join(format!("q-{}.sock", &token[..token.len().min(16)]));
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        let me = Arc::new(Self {
            path,
            state: Mutex::default(),
            changed: Condvar::new(),
            stopped: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            ask,
            here,
            wait,
        });
        let m = me.clone();
        std::thread::spawn(move || {
            while !m.stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    // On an error the package tools read the end of the line and go on with defaults.
                    Ok((s, _)) => drop(s.set_nonblocking(false).and_then(|()| m.serve(s))),
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        });
        Ok(me)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn serve(&self, s: UnixStream) -> io::Result<()> {
        let mut out = s.try_clone()?;
        let mut from = BufReader::new(s);
        let mut all: HashMap<String, Question> = HashMap::new();
        let mut wanted: Vec<String> = Vec::new();
        loop {
            let mut raw = Vec::new();
            let n = io::Read::take(&mut from, MAX_LINE).read_until(b'\n', &mut raw)?;
            if n == 0 || (n as u64 == MAX_LINE && !raw.ends_with(b"\n")) {
                return Ok(());
            }
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches('\n');
            let cut = |s: &str| {
                let (a, b) = s.split_once(' ').unwrap_or((s, ""));
                (a.to_string(), b.to_string())
            };
            let (command, rest) = cut(line);
            let mut reply = "0".to_string();
            match command.as_str() {
                "DATA" => {
                    let (name, rest) = cut(&rest);
                    let (field, value) = cut(&rest);
                    all.entry(name).or_default().fields.insert(field, value.replace("\\n", "\n"));
                }
                "SET" => {
                    let (name, value) = cut(&rest);
                    all.entry(name).or_default().fields.insert("value".into(), value);
                }
                "SUBST" => {
                    let (name, rest) = cut(&rest);
                    let (word, value) = cut(&rest);
                    all.entry(name).or_default().words.insert(word, value);
                }
                "INPUT" => wanted.push(cut(&rest).1),
                "GO" => {
                    let names: Vec<String> = std::mem::take(&mut wanted).into_iter().filter(|n| all.contains_key(n)).collect();
                    if !names.is_empty() {
                        let list: Vec<Value> = names.iter().map(|n| all[n].public(n)).collect();
                        let answers = self.ask_user(&Value::Array(list).to_string());
                        for n in names {
                            let Some(q) = all.get_mut(&n) else { continue };
                            let answer = answers.get(&n).cloned();
                            let answered = answer.is_some();
                            q.fields.extend(answer.map(|a| ("value".to_string(), a)));
                            let kind = q.get("type");
                            // Never record secret answers in completed job question history.
                            let recorded_answer = if kind == "password" { String::new() } else { q.get("value").into() };
                            self.state().asked.push(Asked {
                                kind: kind.into(),
                                licence: q.licence(&n),
                                answer: recorded_answer,
                                name: n,
                                answered,
                            });
                        }
                    }
                }
                "GET" => reply = format!("0 {}", all.get(&rest).map(|q| q.get("value")).unwrap_or("")),
                _ => {}
            }
            out.write_all(format!("{reply}\n").as_bytes())?;
        }
    }

    /// The user's answers, or none (the defaults stay).
    fn ask_user(&self, questions: &str) -> Answers {
        let qid = {
            let mut s = self.state();
            s.count += 1;
            let qid = s.count.to_string();
            s.open = Some((qid.clone(), None));
            qid
        };
        (self.ask)(&qid, questions);
        let end = Instant::now() + self.wait;
        let off = || self.stopped.load(Ordering::Relaxed) || self.cancelled.load(Ordering::Relaxed);
        let mut s = self.state();
        while s.open.as_ref().is_some_and(|o| o.1.is_none()) && !off() && Instant::now() < end {
            s = self.changed.wait_timeout(s, Duration::from_millis(500)).unwrap_or_else(PoisonError::into_inner).0;
            drop(s);
            let gone = !(self.here)();
            s = self.state();
            if gone {
                break;
            }
        }
        let got = s.open.take().and_then(|o| o.1).unwrap_or_default();
        if self.cancelled.load(Ordering::Relaxed) { Answers::new() } else { got }
    }

    pub fn waiting(&self) -> bool {
        self.state().open.is_some()
    }

    /// `false` when these questions are not open (any more).
    pub fn take(&self, qid: &str, answers: Answers) -> bool {
        let mut s = self.state();
        match s.open.as_mut().filter(|o| o.0 == qid && o.1.is_none()) {
            Some(o) if !self.cancelled.load(Ordering::Relaxed) => {
                o.1 = Some(answers);
                self.changed.notify_all();
                true
            }
            _ => false,
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.changed.notify_all();
    }

    pub fn asked(&self) -> Vec<Asked> {
        self.state().asked.clone()
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.changed.notify_all();
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::testing::temp_root;

    /// What the package tools say for one licence question; the answer they read back.
    pub fn talk(path: &Path) -> String {
        let s = UnixStream::connect(path).unwrap();
        let (mut out, mut from) = (s.try_clone().unwrap(), BufReader::new(s));
        let mut last = String::new();
        for l in [
            "CAPB backup", "DATA x/accept-eula type boolean", "DATA x/accept-eula description Accept ${WHAT}?",
            "DATA x/accept-eula extended_description a\\nb", "SUBST x/accept-eula WHAT this", "SET x/accept-eula false",
            "INPUT high x/accept-eula", "GO", "GET x/accept-eula",
        ] {
            out.write_all(format!("{l}\n").as_bytes()).unwrap();
            last.clear();
            from.read_line(&mut last).unwrap();
            assert!(last.starts_with('0'), "{l}");
        }
        last.trim().into()
    }

    type SeenQuestions = Arc<Mutex<Vec<(String, String)>>>;

    fn server(dir: &Path, wait: u64, here: bool) -> (Arc<Debconf>, SeenQuestions) {
        let seen: SeenQuestions = Arc::default();
        let s = seen.clone();
        let ask: Ask = Box::new(move |q, t| s.lock().unwrap().push((q.into(), t.into())));
        let d = Debconf::start(dir, "0123456789abcdef0", Duration::from_secs(wait), ask, Box::new(move || here)).unwrap();
        (d, seen)
    }

    #[test]
    fn a_question_reaches_the_user_and_its_answer_the_package() {
        let r = temp_root("dc");
        let (d, seen) = server(&r.path("/run"), 30, true);
        assert_eq!(fs::metadata(r.path("/run")).unwrap().permissions().mode() & 0o777, 0o700);
        let (path, me) = (d.path.clone(), d.clone());
        let t = std::thread::spawn(move || talk(&path));
        while !me.waiting() || seen.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (qid, text) = seen.lock().unwrap()[0].clone();
        let q: Value = serde_json::from_str(&text).unwrap();
        assert_eq!((&q[0]["description"], &q[0]["extended"], &q[0]["licence"]), (&json!("Accept this?"), &json!("a\nb"), &json!(true)));
        assert!(!d.take("99", Answers::new()));
        assert!(d.take(&qid, Answers::from([("x/accept-eula".into(), "true".into())])));
        assert_eq!(t.join().unwrap(), "0 true");
        assert!(d.asked()[0].answered && !d.take(&qid, Answers::new()));
        d.stop();
        assert!(!d.path.exists());
    }

    #[test]
    fn nothing_is_answered_for_the_user() {
        // Nobody answers in time, the user's program is gone, the user wants no questions.
        for (wait, here, cancel) in [(0, true, false), (60, false, false), (60, true, true)] {
            let r = temp_root("dc-none");
            let (d, _) = server(&r.path("/run"), wait, here);
            if cancel {
                d.cancel();
            }
            assert_eq!(talk(&d.path), "0 false");
            let a = &d.asked()[0];
            assert!(a.licence && !a.answered && a.answer == "false");
            d.stop();
        }
    }

    #[test]
    fn password_defaults_and_answers_are_redacted_while_still_delivered_to_package() {
        let r = temp_root("dc-pw");
        let (d, seen) = server(&r.path("/run"), 30, true);
        let (path, me) = (d.path.clone(), d.clone());
        let t = std::thread::spawn(move || {
            let s = UnixStream::connect(&path).unwrap();
            let (mut out, mut from) = (s.try_clone().unwrap(), BufReader::new(s));
            let mut last = String::new();
            for l in [
                "DATA pkg/secret type password",
                "DATA pkg/secret description Enter passphrase",
                "SET pkg/secret prefilled-secret",
                "INPUT high pkg/secret",
                "GO",
                "GET pkg/secret",
            ] {
                out.write_all(format!("{l}\n").as_bytes()).unwrap();
                last.clear();
                from.read_line(&mut last).unwrap();
                assert!(last.starts_with('0'), "{l}");
            }
            last.trim().to_string()
        });
        while !me.waiting() || seen.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (qid, text) = seen.lock().unwrap()[0].clone();
        let q: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(q[0]["type"], "password");
        assert_eq!(q[0]["default"], "");
        assert!(!text.contains("prefilled-secret"));
        assert!(d.take(&qid, Answers::from([("pkg/secret".into(), "user-secret".into())])));
        // Package still receives the real answer via GET.
        assert_eq!(t.join().unwrap(), "0 user-secret");
        // Recorded history redacts the password answer.
        let asked = d.asked();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].answered);
        assert_eq!(asked[0].answer, "");
        d.stop();
    }
}
