//! Packages that ask the user to accept a publisher's licence while they are set up.
//!
//! A `Run` request with `"debconf": true` makes the root helper hand every question a package asks to
//! App Installer as a `Question` signal and wait for an `Answer`. The confirm dialog shows a tick for the
//! licence; a ticked licence is answered `true`, anything else `false` (the helper then removes what the
//! job added). Every other question is left out of the answer, so the package keeps its own default.

use crate::aptplan::PlanRequest;
use serde_json::{Map, Value};

/// Debian packages known to ask for a licence (a debconf `boolean` question) while they are set up.
pub const LICENCE_PACKAGES: &[&str] = &["ttf-mscorefonts-installer"];

/// Tick text when the licence is the only thing to confirm (the text is shown above it).
pub const TICK_TEXT: &str = "I have read and accept the End-User License Agreement above";
/// Tick text when packages are also removed or downgraded.
pub const TICK_TEXT_WITH_RED: &str =
    "I understand the removals above, and I have read and accept the End-User License Agreement above";
/// Tick text while the licence text is still being read (the tick cannot be set yet).
pub const TICK_TEXT_LOADING: &str = "Reading the End-User License Agreement...";
/// Tick text when the licence text could not be read before set-up.
pub const TICK_TEXT_ASK_LIVE: &str =
    "Show me the End-User License Agreement when the package presents it, and let me accept or decline it then";

/// `name:arch` or `name=version` to `name`.
fn base(name: &str) -> &str {
    name.split([':', '=']).next().unwrap_or(name)
}

/// The licence packages among `names`, sorted, each once.
pub fn licence_packages<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut v: Vec<String> = names
        .into_iter()
        .map(base)
        .filter(|n| LICENCE_PACKAGES.contains(n))
        .map(str::to_string)
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Operations that set packages up (and may therefore ask questions).
fn sets_up(op: &str) -> bool {
    !matches!(op, "remove" | "purge" | "autoremove" | "refresh")
}

/// Should the helper route the packages' questions to App Installer for this request?
pub fn wants_debconf(req: &PlanRequest) -> bool {
    sets_up(&req.op)
        && (req.licence_accepted
            || req.licence_ask_live
            || !licence_packages(req.packages.iter().map(String::as_str)).is_empty())
}

/// The answers to one `Question` signal (`questions` = the helper's JSON list) and the licence questions
/// in it. Unreadable questions get an empty answer: the defaults stay, so a licence is not accepted.
pub fn answers(questions: &str, accepted: bool) -> (Map<String, Value>, Vec<String>) {
    let list: Vec<Value> = serde_json::from_str(questions).unwrap_or_default();
    let mut out = Map::new();
    let mut names = Vec::new();
    for q in &list {
        let Some(name) = q.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
        if q.get("licence").and_then(Value::as_bool) == Some(true) {
            out.insert(name.to_string(), Value::String(if accepted { "true" } else { "false" }.into()));
            names.push(name.to_string());
        }
    }
    (out, names)
}

// ------------------------------------------------------------------------------------------------
// The licence text itself. It is never bundled: it is read from the package's own debconf template
// (so it is always the publisher's current, complete wording), from wherever a copy is on this PC, or
// from the package file fetched for the purpose. When none can be read before set-up, the package
// shows it while it is set up (its licence note), and App Installer asks the user then.

/// The licence text of a package, ready to be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EulaDoc {
    pub package: String,
    /// The template's short description (a title line).
    pub title: String,
    /// The extended description: debconf text (blank line = new paragraph, a leading space = keep the line).
    pub text: String,
    /// Where it was read from (shown under the text).
    pub source: String,
}

/// One debconf template (`Template:` / `Name:` stanza).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Template {
    pub name: String,
    pub kind: String,
    pub description: String,
    pub extended: String,
}

/// The debconf question namespace of a licence package (`templates.dat` holds every package's).
pub fn question_prefix(package: &str) -> Option<&'static str> {
    match base(package) {
        "ttf-mscorefonts-installer" => Some("msttcorefonts/"),
        _ => None,
    }
}

/// Parse debconf templates (a package's `templates` file or debconf's `templates.dat`). Localised
/// fields (`Description-de.UTF-8`) are left out.
pub fn parse_templates(raw: &str) -> Vec<Template> {
    let mut out = Vec::new();
    let mut cur = Template::default();
    // Which multi-line field continuation lines belong to: 1 = Description, 2 = Extended_description.
    let mut field = 0u8;
    let mut ext_lines: Vec<String> = Vec::new();
    let flush = |cur: &mut Template, ext_lines: &mut Vec<String>, out: &mut Vec<Template>| {
        if !ext_lines.is_empty() {
            let joined = ext_lines.join("\n");
            cur.extended = if cur.extended.is_empty() { joined } else { format!("{}\n{joined}", cur.extended) };
            ext_lines.clear();
        }
        cur.extended = cur.extended.trim_matches('\n').to_string();
        if !cur.name.is_empty() {
            out.push(std::mem::take(cur));
        } else {
            *cur = Template::default();
        }
    };
    for line in raw.lines() {
        if line.trim().is_empty() {
            flush(&mut cur, &mut ext_lines, &mut out);
            field = 0;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if field != 0 {
                let l = &line[1..];
                ext_lines.push(if l.trim() == "." { String::new() } else { l.trim_end().to_string() });
            }
            continue;
        }
        let Some((key, val)) = line.split_once(':') else { continue };
        let val = val.trim();
        field = 0;
        match key.to_ascii_lowercase().as_str() {
            "template" | "name" => cur.name = val.to_string(),
            "type" => cur.kind = val.to_string(),
            "description" => {
                cur.description = val.to_string();
                field = 1;
            }
            "extended_description" => {
                if !val.is_empty() {
                    ext_lines.push(val.to_string());
                }
                field = 2;
            }
            _ => {}
        }
    }
    flush(&mut cur, &mut ext_lines, &mut out);
    out
}

fn is_licence_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l.contains("eula") || l.contains("licen")
}

/// Pick the licence text among `(name, type, description, extended)`: the licence note (the one that
/// presents the text) first, then the longest licence text.
fn pick<'a>(items: impl Iterator<Item = (&'a str, &'a str, &'a str, &'a str)>) -> Option<(String, String)> {
    let mut best: Option<(bool, usize, String, String)> = None;
    for (name, kind, desc, ext) in items {
        if ext.trim().is_empty() || !is_licence_name(name) {
            continue;
        }
        let key = (kind == "note", ext.len());
        if best.as_ref().is_none_or(|b| (b.0, b.1) < key) {
            best = Some((key.0, key.1, desc.trim().to_string(), ext.to_string()));
        }
    }
    best.map(|b| (b.2, b.3))
}

/// The licence text in a package's templates (`prefix` limits it to that package's questions).
pub fn eula_from_templates(package: &str, raw: &str, prefix: Option<&str>, source: &str) -> Option<EulaDoc> {
    let ts = parse_templates(raw);
    let (title, text) = pick(
        ts.iter()
            .filter(|t| prefix.is_none_or(|p| t.name.starts_with(p)))
            .map(|t| (t.name.as_str(), t.kind.as_str(), t.description.as_str(), t.extended.as_str())),
    )?;
    Some(EulaDoc { package: package.to_string(), title, text, source: source.to_string() })
}

/// The licence text a package shows while it is set up (a helper `Question` signal's JSON list).
pub fn eula_from_questions(package: &str, questions: &str) -> Option<EulaDoc> {
    let list: Vec<Value> = serde_json::from_str(questions).ok()?;
    let s = |q: &Value, k: &str| q.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let items: Vec<(String, String, String, String)> =
        list.iter().map(|q| (s(q, "name"), s(q, "type"), s(q, "description"), s(q, "extended"))).collect();
    let (title, text) = pick(items.iter().map(|(a, b, c, d)| (a.as_str(), b.as_str(), c.as_str(), d.as_str())))?;
    Some(EulaDoc {
        package: package.to_string(),
        title,
        text,
        source: "shown by the package while it is set up".to_string(),
    })
}

/// Debconf text to display paragraphs: lines of one paragraph are joined; a blank line starts a new
/// paragraph (`""` between them); a line that starts with a space is kept as it is.
pub fn display_paragraphs(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut para = String::new();
    let end = |para: &mut String, out: &mut Vec<String>| {
        if !para.is_empty() {
            out.push(std::mem::take(para));
        }
    };
    for line in text.lines() {
        if line.trim().is_empty() {
            end(&mut para, &mut out);
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push(String::new());
            }
        } else if line.starts_with(' ') || line.starts_with('\t') {
            end(&mut para, &mut out);
            out.push(line.trim_end().to_string());
        } else {
            if !para.is_empty() {
                para.push(' ');
            }
            para.push_str(line.trim());
        }
    }
    end(&mut para, &mut out);
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

/// Where the licence text is looked for (tests point `root` at a folder and switch the download off).
#[derive(Debug, Clone)]
pub struct EulaSources {
    pub root: std::path::PathBuf,
    /// Fetch the package file (`apt-get download`, as the user, into a private temporary folder).
    pub download: bool,
}

impl EulaSources {
    pub fn live() -> Self {
        // Never from a test build or a test harness: no network in tests.
        Self { root: std::path::PathBuf::from("/"), download: !cfg!(test) && !nfua_common_rs::paths::in_test() }
    }
}

/// The `templates` member of a package file (`dpkg-deb --info`, read only).
fn deb_templates(deb: &std::path::Path) -> Option<String> {
    let o = std::process::Command::new("dpkg-deb")
        .arg("--info")
        .arg(deb)
        .arg("templates")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    (o.status.success() && !o.stdout.is_empty()).then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Package files of `package` in a folder (`name_version_arch.deb`), newest name last.
fn debs_in(dir: &std::path::Path, package: &str) -> Vec<std::path::PathBuf> {
    let want = format!("{package}_");
    let mut v: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(&want) && n.ends_with(".deb"))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// `apt-get download PACKAGE` into a fresh private folder (no root, nothing installed); stopped
/// after `secs`. Returns the folder (the caller removes it) and the package file.
fn download_deb(package: &str, secs: u64) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    use std::os::unix::fs::DirBuilderExt;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("nfua-install-licence-{}-{nanos}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
    let child = std::process::Command::new("apt-get")
        .args(["-q", "download", package])
        .current_dir(&dir)
        .env("LC_ALL", "C.UTF-8")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let ok = match child {
        Ok(mut c) => {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            loop {
                match c.try_wait() {
                    Ok(Some(st)) => break st.success(),
                    Ok(None) if std::time::Instant::now() < end => {
                        std::thread::sleep(std::time::Duration::from_millis(100))
                    }
                    _ => {
                        // Our own child, by its handle.
                        let _ = c.kill();
                        let _ = c.wait();
                        break false;
                    }
                }
            }
        }
        Err(_) => false,
    };
    match debs_in(&dir, package).pop() {
        Some(deb) if ok => Some((dir, deb)),
        _ => {
            let _ = std::fs::remove_dir_all(&dir);
            None
        }
    }
}

/// Read the licence text of `package` before it is set up: its installed templates, debconf's
/// template store, a package file in apt's cache, then (if allowed) a freshly fetched package file.
pub fn load_eula(package: &str, src: &EulaSources) -> Result<EulaDoc, String> {
    let pkg = base(package);
    let prefix = question_prefix(pkg);
    let at = |p: &str| src.root.join(p.trim_start_matches('/'));
    // 1. Set up before (or half set up): dpkg keeps its templates.
    let info = at("/var/lib/dpkg/info");
    let mut cands = vec![info.join(format!("{pkg}.templates"))];
    if let Ok(rd) = std::fs::read_dir(&info) {
        let mut multi: Vec<_> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&format!("{pkg}:")) && n.ends_with(".templates"))
            })
            .collect();
        multi.sort();
        cands.extend(multi);
    }
    for c in cands {
        if let Some(d) = std::fs::read_to_string(&c)
            .ok()
            .and_then(|raw| eula_from_templates(pkg, &raw, prefix, "the package's licence template on this PC"))
        {
            return Ok(d);
        }
    }
    // 2. Debconf's store of every template it has seen.
    if let Some(p) = prefix {
        if let Some(d) = std::fs::read_to_string(at("/var/cache/debconf/templates.dat"))
            .ok()
            .and_then(|raw| eula_from_templates(pkg, &raw, Some(p), "the licence template debconf keeps"))
        {
            return Ok(d);
        }
    }
    // 3. A package file apt fetched earlier.
    for deb in debs_in(&at("/var/cache/apt/archives"), pkg).into_iter().rev() {
        if let Some(d) = deb_templates(&deb)
            .and_then(|raw| eula_from_templates(pkg, &raw, prefix, "the package file in apt's cache"))
        {
            return Ok(d);
        }
    }
    // 4. Fetch the package file (a few dozen kB) just to read its licence.
    if src.download {
        if let Some((dir, deb)) = download_deb(pkg, 60) {
            let d = deb_templates(&deb)
                .and_then(|raw| eula_from_templates(pkg, &raw, prefix, "the package file from the package source"));
            let _ = std::fs::remove_dir_all(&dir);
            if let Some(d) = d {
                return Ok(d);
            }
        }
    }
    Err(format!(
        "The licence text of {pkg} could not be read before it is set up (its package source may not be \
         switched on yet)."
    ))
}

/// Where the confirm dialog's licence text stands when the user ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickState {
    /// Still being read: the tick cannot be set.
    Loading,
    /// Shown in full above the tick: ticking accepts it.
    Read,
    /// Could not be read in advance: ticking means "ask me when the package shows it".
    AskLive,
}

/// Carry the confirm dialog's licence choice into the request (only called once the tick is set).
pub fn apply_tick(req: &mut PlanRequest, state: TickState) {
    match state {
        TickState::Read => {
            req.licence_accepted = true;
            req.licence_ask_live = false;
        }
        TickState::AskLive => {
            req.licence_accepted = false;
            req.licence_ask_live = true;
        }
        TickState::Loading => {
            req.licence_accepted = false;
            req.licence_ask_live = false;
        }
    }
}

/// How the licence question of a running job is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LicenceMode {
    /// The user read the text in the confirm dialog and ticked it.
    Accepted,
    /// No licence was accepted: every licence question is declined.
    Declined,
    /// The text could not be read in advance: show it when the package presents it and ask then.
    AskWhenShown,
}

impl LicenceMode {
    pub fn of(req: &PlanRequest) -> Self {
        if req.licence_ask_live {
            Self::AskWhenShown
        } else if req.licence_accepted {
            Self::Accepted
        } else {
            Self::Declined
        }
    }
}

/// What to do with one `Question` signal.
#[derive(Debug, Clone, PartialEq)]
pub enum QuestionStep {
    /// Send these answers (and log the licence questions in it).
    Answer(Map<String, Value>, Vec<String>),
    /// Show this licence text and ask; then answer with [`answers`] and the user's choice.
    AskUser(EulaDoc),
}

/// Decide one `Question`: the licence note (the text) is remembered in `seen` and keeps its default;
/// the licence question itself is answered from `mode`, or handed to the user with the text.
pub fn question_step(questions: &str, package: &str, mode: LicenceMode, seen: &mut Option<EulaDoc>) -> QuestionStep {
    if let Some(doc) = eula_from_questions(package, questions) {
        if seen.as_ref().is_none_or(|s| s.text.len() <= doc.text.len()) {
            *seen = Some(doc);
        }
    }
    let (_, names) = answers(questions, false);
    if names.is_empty() {
        return QuestionStep::Answer(Map::new(), Vec::new());
    }
    match mode {
        LicenceMode::Accepted => {
            let (a, n) = answers(questions, true);
            QuestionStep::Answer(a, n)
        }
        LicenceMode::Declined => {
            let (a, n) = answers(questions, false);
            QuestionStep::Answer(a, n)
        }
        LicenceMode::AskWhenShown => {
            let doc = seen.clone().unwrap_or_else(|| {
                // No licence note came first: show what the question itself says.
                let list: Vec<Value> = serde_json::from_str(questions).unwrap_or_default();
                let q = list.iter().find(|q| q.get("licence").and_then(Value::as_bool) == Some(true));
                let s = |k: &str| q.and_then(|q| q.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
                EulaDoc {
                    package: package.to_string(),
                    title: s("description"),
                    text: s("extended"),
                    source: "shown by the package while it is set up".to_string(),
                }
            });
            QuestionStep::AskUser(doc)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(op: &str, packages: &[&str], accepted: bool) -> PlanRequest {
        PlanRequest {
            op: op.into(),
            packages: packages.iter().map(|p| p.to_string()).collect(),
            licence_accepted: accepted,
            ..Default::default()
        }
    }

    #[test]
    fn licence_packages_are_found_by_their_base_name() {
        let names = ["vlc", "ttf-mscorefonts-installer:all", "ttf-mscorefonts-installer=3.8", "fonts-x"];
        assert_eq!(licence_packages(names), vec!["ttf-mscorefonts-installer".to_string()]);
        assert!(licence_packages(["vlc", "gimp"]).is_empty());
    }

    #[test]
    fn questions_are_routed_only_for_setups_of_licence_packages() {
        assert!(wants_debconf(&req("install", &["ttf-mscorefonts-installer"], false)));
        assert!(wants_debconf(&req("install", &["ttf-mscorefonts-installer"], true)));
        assert!(wants_debconf(&req("change", &[], true)));
        assert!(!wants_debconf(&req("install", &["vlc"], false)));
        assert!(!wants_debconf(&req("remove", &["ttf-mscorefonts-installer"], true)));
        assert!(!wants_debconf(&req("purge", &["ttf-mscorefonts-installer"], false)));
        assert!(!wants_debconf(&req("update-all", &[], false)));
    }

    #[test]
    fn a_ticked_licence_is_accepted_and_an_unticked_one_declined() {
        let q = json!([
            {"name": "msttcorefonts/accepted-mscorefonts-eula", "type": "boolean", "licence": true, "default": "false"},
            {"name": "msttcorefonts/present-mscorefonts-eula", "type": "note", "licence": false},
            {"name": "other/choice", "type": "select", "licence": false, "default": "a"},
        ])
        .to_string();
        let (yes, names) = answers(&q, true);
        assert_eq!(Value::Object(yes), json!({"msttcorefonts/accepted-mscorefonts-eula": "true"}));
        assert_eq!(names, vec!["msttcorefonts/accepted-mscorefonts-eula".to_string()]);
        let (no, _) = answers(&q, false);
        assert_eq!(Value::Object(no), json!({"msttcorefonts/accepted-mscorefonts-eula": "false"}));
        // Unreadable or empty: an empty answer keeps the defaults (licence not accepted).
        assert!(answers("not json", true).0.is_empty());
        assert!(answers("[{\"licence\": true}]", true).0.is_empty());
    }

    /// Templates in the package's form (generic wording; the real file is read at run time).
    const TEMPLATES: &str = "\
Template: msttcorefonts/dldir
Type: string
Description: Folder with the font files:
 Leave it empty to download them.

Template: msttcorefonts/present-mscorefonts-eula
Type: note
Description: EXAMPLE FONTS END-USER LICENSE AGREEMENT
 IMPORTANT - READ CAREFULLY: This agreement is a legal agreement
 between you and the publisher.
 .
 1. GRANT OF LICENSE. You may install and use any number of copies.
 .
   * kept as it is
Description-de.UTF-8: LIZENZ
 Ubersetzt.

Template: msttcorefonts/accepted-mscorefonts-eula
Type: boolean
Default: false
Description: Do you accept the EULA license terms?
 In order to install this package, you must accept the license terms.
";

    #[test]
    fn templates_are_parsed_and_the_licence_note_is_picked() {
        let ts = parse_templates(TEMPLATES);
        assert_eq!(ts.len(), 3);
        let note = &ts[1];
        assert_eq!((note.name.as_str(), note.kind.as_str()), ("msttcorefonts/present-mscorefonts-eula", "note"));
        assert_eq!(note.description, "EXAMPLE FONTS END-USER LICENSE AGREEMENT", "localised fields are left out");
        assert_eq!(
            note.extended,
            "IMPORTANT - READ CAREFULLY: This agreement is a legal agreement\nbetween you and the publisher.\n\n\
             1. GRANT OF LICENSE. You may install and use any number of copies.\n\n  * kept as it is"
        );
        let d = eula_from_templates("ttf-mscorefonts-installer", TEMPLATES, Some("msttcorefonts/"), "x").unwrap();
        assert_eq!(d.title, "EXAMPLE FONTS END-USER LICENSE AGREEMENT", "the note beats the (shorter) boolean");
        assert!(d.text.contains("GRANT OF LICENSE"));
        assert!(eula_from_templates("p", TEMPLATES, Some("other/"), "x").is_none(), "other packages' questions");
        assert!(eula_from_templates("p", "Template: a/b\nType: note\nDescription: hi\n", None, "x").is_none());
        // debconf's own store writes the long text as its own field.
        let dat = "Name: msttcorefonts/present-mscorefonts-eula\nType: note\nDescription: TITLE\n\
                   Extended_description: First line\n second line\n .\n third\n\nName: x/y\nType: note\n";
        let d = eula_from_templates("p", dat, Some("msttcorefonts/"), "x").unwrap();
        assert_eq!((d.title.as_str(), d.text.as_str()), ("TITLE", "First line\nsecond line\n\nthird"));
    }

    #[test]
    fn debconf_text_becomes_paragraphs() {
        let p = display_paragraphs("one\ntwo\n\nthree\n  * keep\n  * keep2\nfour\n\n\n");
        assert_eq!(p, vec!["one two", "", "three", "  * keep", "  * keep2", "four"]);
        assert!(display_paragraphs("").is_empty());
    }

    fn fake_root(tag: &str) -> std::path::PathBuf {
        let r = std::env::temp_dir().join(format!("nfua-install-licence-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&r);
        std::fs::create_dir_all(&r).unwrap();
        r
    }

    #[test]
    fn the_licence_is_read_from_this_pc_in_order_and_never_downloaded_in_tests() {
        let pkg = "ttf-mscorefonts-installer";
        let src = |root: &std::path::Path| EulaSources { root: root.to_path_buf(), download: false };
        assert!(!EulaSources::live().download, "no network from a test build");

        // Nothing on this PC: a clear reason, no text.
        let r = fake_root("none");
        let err = load_eula(pkg, &src(&r)).unwrap_err();
        assert!(err.contains(pkg) && err.contains("could not be read"), "{err}");

        // dpkg's copy (also `name:arch.templates`).
        let info = r.join("var/lib/dpkg/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join(format!("{pkg}:all.templates")), TEMPLATES).unwrap();
        let d = load_eula(pkg, &src(&r)).unwrap();
        assert!(d.text.contains("GRANT OF LICENSE") && d.source.contains("on this PC"));
        let _ = std::fs::remove_dir_all(&r);

        // debconf's template store, limited to the package's own questions.
        let r = fake_root("dat");
        let dc = r.join("var/cache/debconf");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(
            dc.join("templates.dat"),
            "Name: other/licence-note\nType: note\nDescription: OTHER\nExtended_description: other text\n\n\
             Name: msttcorefonts/present-mscorefonts-eula\nType: note\nDescription: THE LICENCE\n\
             Extended_description: Real text\n more\n",
        )
        .unwrap();
        let d = load_eula(pkg, &src(&r)).unwrap();
        assert_eq!((d.title.as_str(), d.text.as_str()), ("THE LICENCE", "Real text\nmore"));
        let _ = std::fs::remove_dir_all(&r);

        // A package file in apt's cache (built here with dpkg-deb, read with dpkg-deb --info).
        let r = fake_root("deb");
        let build = r.join("build");
        std::fs::create_dir_all(build.join("DEBIAN")).unwrap();
        std::fs::write(
            build.join("DEBIAN/control"),
            format!("Package: {pkg}\nVersion: 3.8\nArchitecture: all\nMaintainer: Test <test@example.invalid>\nDescription: test\n"),
        )
        .unwrap();
        std::fs::write(build.join("DEBIAN/templates"), TEMPLATES).unwrap();
        let arch = r.join("var/cache/apt/archives");
        std::fs::create_dir_all(&arch).unwrap();
        let deb = arch.join(format!("{pkg}_3.8_all.deb"));
        let built = std::process::Command::new("dpkg-deb")
            .args(["--root-owner-group", "-Zgzip", "--build"])
            .arg(&build)
            .arg(&deb)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if built {
            let d = load_eula(pkg, &src(&r)).unwrap();
            assert!(d.text.contains("GRANT OF LICENSE") && d.source.contains("apt's cache"), "{d:?}");
        }
        let _ = std::fs::remove_dir_all(&r);
    }

    fn signal(items: &[Value]) -> String {
        Value::Array(items.to_vec()).to_string()
    }

    #[test]
    fn the_licence_question_follows_the_users_choice_and_never_accepts_unseen() {
        let pkg = "ttf-mscorefonts-installer";
        let note = signal(&[json!({"name": "msttcorefonts/present-mscorefonts-eula", "type": "note",
            "description": "EXAMPLE EULA", "extended": "Full text\n\nSecond paragraph", "licence": false})]);
        let ask = signal(&[json!({"name": "msttcorefonts/accepted-mscorefonts-eula", "type": "boolean",
            "description": "Do you accept the EULA license terms?", "extended": "You must accept.", "licence": true})]);

        // The note (the text) keeps its default in every mode and is remembered.
        for mode in [LicenceMode::Accepted, LicenceMode::Declined, LicenceMode::AskWhenShown] {
            let mut seen = None;
            assert_eq!(question_step(&note, pkg, mode, &mut seen), QuestionStep::Answer(Map::new(), Vec::new()));
            assert_eq!(seen.as_ref().unwrap().text, "Full text\n\nSecond paragraph");
            let step = question_step(&ask, pkg, mode, &mut seen);
            let name = "msttcorefonts/accepted-mscorefonts-eula".to_string();
            match mode {
                LicenceMode::Accepted => assert_eq!(
                    step,
                    QuestionStep::Answer(json!({name.clone(): "true"}).as_object().unwrap().clone(), vec![name])
                ),
                LicenceMode::Declined => assert_eq!(
                    step,
                    QuestionStep::Answer(json!({name.clone(): "false"}).as_object().unwrap().clone(), vec![name])
                ),
                LicenceMode::AskWhenShown => {
                    let QuestionStep::AskUser(doc) = step else { panic!("must ask") };
                    assert_eq!((doc.title.as_str(), doc.text.as_str()), ("EXAMPLE EULA", "Full text\n\nSecond paragraph"));
                }
            }
        }
        // No note first: the question's own words are shown.
        let mut seen = None;
        let QuestionStep::AskUser(doc) = question_step(&ask, pkg, LicenceMode::AskWhenShown, &mut seen) else {
            panic!("must ask")
        };
        assert_eq!(doc.text, "You must accept.");
        // Both in one signal.
        let both = signal(&[
            serde_json::from_str::<Vec<Value>>(&note).unwrap()[0].clone(),
            serde_json::from_str::<Vec<Value>>(&ask).unwrap()[0].clone(),
        ]);
        let mut seen = None;
        let QuestionStep::AskUser(doc) = question_step(&both, pkg, LicenceMode::AskWhenShown, &mut seen) else {
            panic!("must ask")
        };
        assert_eq!(doc.title, "EXAMPLE EULA");
    }

    #[test]
    fn the_tick_sets_the_licence_mode() {
        let mut r = req("install", &["ttf-mscorefonts-installer"], true);
        apply_tick(&mut r, TickState::Read);
        assert_eq!(LicenceMode::of(&r), LicenceMode::Accepted);
        apply_tick(&mut r, TickState::AskLive);
        assert_eq!(LicenceMode::of(&r), LicenceMode::AskWhenShown);
        assert!(wants_debconf(&r));
        apply_tick(&mut r, TickState::Loading);
        assert_eq!(LicenceMode::of(&r), LicenceMode::Declined);
        assert_eq!(LicenceMode::of(&req("install", &["vlc"], false)), LicenceMode::Declined);
    }
}
