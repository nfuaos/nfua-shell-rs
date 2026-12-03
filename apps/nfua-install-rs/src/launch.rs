//! Starting an installed application: from a package name to the command its `.desktop` file names.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::paths::{self, XdgKind};

use crate::dpkg;

/// Program and its arguments.
pub type Argv = Vec<String>;

/// Where `.desktop` files and the package file lists are looked up.
#[derive(Debug, Clone)]
pub struct Places {
    /// `applications` folders, the user's own first.
    pub applications: Vec<PathBuf>,
    /// dpkg's `<package>.list` files (what `dpkg -L` prints).
    pub dpkg_info: PathBuf,
    /// Prepended to the absolute paths in those lists.
    pub root: PathBuf,
}

impl Places {
    pub fn system() -> Self {
        Self {
            applications: vec![
                paths::xdg_base(XdgKind::Data).join("applications"),
                dpkg::root_path("/usr/local/share/applications"),
                dpkg::root_path("/usr/share/applications"),
            ],
            dpkg_info: dpkg::root_path("/var/lib/dpkg/info"),
            root: dpkg::root_path("/"),
        }
    }
}

/// What is needed of a `[Desktop Entry]` group.
#[derive(Debug, Default, PartialEq, Eq)]
struct Entry {
    exec: Argv,
    /// `NoDisplay` or `Hidden`: a handler, not something to start from a menu.
    hidden: bool,
}

/// `None` without a usable `Exec=`.
fn parse_entry(text: &str) -> Option<Entry> {
    let mut e = Entry::default();
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| inside) else { continue };
        match (key.trim_end(), value.trim_start()) {
            ("Exec", v) => e.exec = parse_exec(v),
            ("NoDisplay" | "Hidden", "true") => e.hidden = true,
            ("Type", v) if v != "Application" => return None,
            _ => {}
        }
    }
    (!e.exec.is_empty()).then_some(e)
}

/// Split an `Exec=` value and drop its field codes (`%u`, `%U`, `%f`, `%F`, ...); there is no file or
/// address to fill in. Empty when a quote is left open.
pub fn parse_exec(value: &str) -> Argv {
    // First the escapes every string value has, then the quoting of Exec itself.
    let mut s = String::with_capacity(value.len());
    let mut it = value.chars();
    while let Some(c) = it.next() {
        match (c, if c == '\\' { it.next() } else { None }) {
            ('\\', Some('s')) => s.push(' '),
            ('\\', Some('n')) => s.push('\n'),
            ('\\', Some('t')) => s.push('\t'),
            ('\\', Some('r')) => s.push('\r'),
            ('\\', Some('\\')) | ('\\', None) => s.push('\\'),
            ('\\', Some(o)) => s.extend(['\\', o]),
            _ => s.push(c),
        }
    }
    let mut out = Argv::new();
    // The argument being built; `Some` but empty for `""`.
    let mut arg: Option<String> = None;
    let mut quote = None;
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match (c, quote) {
            (q, Some(open)) if q == open => quote = None,
            ('"' | '\'', None) => {
                quote = Some(c);
                arg.get_or_insert_default();
            }
            ('\\', None | Some('"')) => arg.get_or_insert_default().extend(it.next()),
            ('%', _) => {
                // `%%` is a percent sign. Anything else is a field code and names nothing here.
                if it.next() == Some('%') {
                    arg.get_or_insert_default().push('%');
                }
            }
            (c, None) if c.is_whitespace() => out.extend(arg.take()),
            (c, _) => arg.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Argv::new();
    }
    out.extend(arg);
    if out.first().is_some_and(String::is_empty) {
        return Argv::new();
    }
    out
}

fn read_entry(path: &Path) -> Option<Entry> {
    parse_entry(&fs::read_to_string(path).ok()?)
}

/// The main `.desktop` file a package installed: visible ones only, the one named most like the package.
fn from_file_list(pkg: &str, places: &Places) -> Option<Argv> {
    // Multi-arch packages carry the architecture in the file name.
    let list = [pkg.to_string(), format!("{pkg}:amd64"), format!("{pkg}:arm64"), format!("{pkg}:i386")]
        .iter()
        .find_map(|n| fs::read_to_string(places.dpkg_info.join(format!("{n}.list"))).ok())?;
    let mut found: Vec<(bool, usize, &str, Argv)> = list
        .lines()
        .filter_map(|l| {
            let (dir, file) = l.rsplit_once('/')?;
            let stem = file.strip_suffix(".desktop").filter(|_| dir.ends_with("/share/applications"))?;
            let e = read_entry(&places.root.join(l.trim_start_matches('/'))).filter(|e| !e.hidden)?;
            let common = stem.bytes().zip(pkg.bytes()).take_while(|(a, b)| a == b).count();
            // Sorted ascending: related names first, then the plainest one.
            Some((common < 3, stem.len(), stem, e.exec))
        })
        .collect();
    found.sort();
    found.into_iter().next().map(|f| f.3)
}

/// Programs known to be named unlike their package.
pub(crate) fn known_binary(pkg: &str) -> Option<&'static str> {
    Some(match pkg {
        "epic-games-launcher" => "EpicGamesLauncher",
        "steam-installer" => "steam",
        "google-chrome-stable" => "google-chrome",
        "obs-studio" => "obs",
        _ => return None,
    })
}

/// Collect candidate executable paths and command names owned by `pkg` before removal,
/// so orphaned desktop shortcuts pointing to those removed binaries can be cleaned up safely.
pub(crate) fn package_binaries(pkg: &str, places: &Places) -> Vec<String> {
    let mut bins: Vec<String> = Vec::new();
    let mut push_unique = |s: String| {
        if !s.is_empty() && !bins.iter().any(|x| x == &s) {
            bins.push(s);
        }
    };

    if let Some(kb) = known_binary(pkg) {
        push_unique(kb.to_string());
    }

    let resolved = resolve(pkg, places);
    if let Some(cmd) = resolved.first() {
        push_unique(cmd.clone());
    }

    let list = [pkg.to_string(), format!("{pkg}:amd64"), format!("{pkg}:arm64"), format!("{pkg}:i386")]
        .iter()
        .find_map(|n| fs::read_to_string(places.dpkg_info.join(format!("{n}.list"))).ok());
    if let Some(text) = list {
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with("/usr/bin/")
                || line.starts_with("/bin/")
                || line.starts_with("/usr/games/")
                || line.starts_with("/usr/local/bin/")
            {
                if line.len() > 1 && !line.ends_with('/') {
                    push_unique(line.to_string());
                }
            } else if line.ends_with(".desktop") && line.contains("/share/applications/") {
                if let Some(e) = read_entry(&places.root.join(line.trim_start_matches('/'))) {
                    if let Some(cmd) = e.exec.first() {
                        push_unique(cmd.clone());
                    }
                }
            }
        }
    }

    bins
}

/// The command that starts the application of package `pkg`.
pub fn resolve(pkg: &str, places: &Places) -> Argv {
    let named = || {
        let file = format!("{pkg}.desktop");
        places.applications.iter().find_map(|d| read_entry(&d.join(&file))).map(|e| e.exec)
    };
    named()
        .or_else(|| from_file_list(pkg, places))
        .unwrap_or_else(|| vec![known_binary(pkg).unwrap_or(pkg).to_string()])
}

/// Start `argv` on its own. `Err` is a readable reason.
pub fn start(argv: &[String]) -> Result<(), String> {
    let (program, args) = argv.split_first().ok_or("there is no command to run")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("the program \u{201c}{program}\u{201d} was not found"),
            _ => format!("\u{201c}{program}\u{201d}: {e}"),
        })?;
    // Collect the exit status, so no zombie stays behind while this window is open.
    std::thread::spawn(move || child.wait());
    nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(program));
    Ok(())
}

/// Status line after trying to start `title`.
pub fn note(title: &str, result: &Result<(), String>) -> String {
    match result {
        Ok(()) => format!("Started {title}."),
        Err(why) => format!("Could not start {title}: {why}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(v: &[&str]) -> Argv {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// A private root with a user and a system `applications` folder.
    struct Root(PathBuf);

    impl Root {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nfua-launch-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            for d in ["user", "usr/share/applications", "info"] {
                fs::create_dir_all(dir.join(d)).unwrap();
            }
            Self(dir)
        }

        fn places(&self) -> Places {
            Places {
                applications: vec![self.0.join("user"), self.0.join("usr/share/applications")],
                dpkg_info: self.0.join("info"),
                root: self.0.clone(),
            }
        }

        fn write(&self, path: &str, text: &str) {
            fs::write(self.0.join(path), text).unwrap();
        }

        fn app(&self, name: &str, body: &str) {
            let text = format!("[Desktop Entry]\nType=Application\n{body}\n");
            self.write(&format!("usr/share/applications/{name}.desktop"), &text);
        }

        fn list(&self, pkg: &str, apps: &[&str]) {
            let files: Vec<_> = apps.iter().map(|a| format!("/usr/share/applications/{a}.desktop\n")).collect();
            self.write(&format!("info/{pkg}.list"), &format!("/.\n/usr\n{}", files.concat()));
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn exec_field_codes_are_dropped() {
        assert_eq!(parse_exec("EpicGamesLauncher %u"), argv(&["EpicGamesLauncher"]));
        for code in ["%u", "%U", "%f", "%F", "%i", "%c", "%k"] {
            assert_eq!(parse_exec(&format!("app --new {code}")), argv(&["app", "--new"]), "{code}");
        }
        assert_eq!(parse_exec("app %U --last"), argv(&["app", "--last"]));
        assert_eq!(parse_exec("app --url=%u"), argv(&["app", "--url="]));
        assert_eq!(parse_exec("app 100%% %"), argv(&["app", "100%"]));
    }

    #[test]
    fn exec_quoting_and_escapes() {
        assert_eq!(parse_exec(r#""/opt/My App/run" --name "a \\"b\\"" "" x"#), argv(&["/opt/My App/run", "--name", "a \"b\"", "", "x"]));
        assert_eq!(parse_exec(r"env A='1 2' tool\\ x  y"), argv(&["env", "A=1 2", "tool x", "y"]));
        assert_eq!(parse_exec(r"a\sb"), argv(&["a", "b"]));
        for bad in ["", "   ", "%u", "\"open", "\"\" x"] {
            assert_eq!(parse_exec(bad), Argv::new(), "{bad:?}");
        }
    }

    #[test]
    fn only_the_main_group_counts() {
        let e = parse_entry("# x\n[Desktop Action new]\nExec=wrong\n[Desktop Entry]\nExec = right %U\n[Other]\nExec=wrong\n");
        assert_eq!(e.unwrap().exec, argv(&["right"]));
        assert_eq!(parse_entry("[Desktop Entry]\nType=Link\nExec=x\n"), None);
        assert_eq!(parse_entry("[Desktop Entry]\nTryExec=x\nName=No command\n"), None);
        assert!(parse_entry("[Desktop Entry]\nExec=x\nNoDisplay=true\n").unwrap().hidden);
    }

    #[test]
    fn a_desktop_file_named_like_the_package_wins_the_users_own_first() {
        let r = Root::new("named");
        r.app("epic-games-launcher", "Exec=EpicGamesLauncher %u");
        assert_eq!(resolve("epic-games-launcher", &r.places()), argv(&["EpicGamesLauncher"]));
        r.write("user/epic-games-launcher.desktop", "[Desktop Entry]\nExec=env X=1 EpicGamesLauncher %u\n");
        assert_eq!(resolve("epic-games-launcher", &r.places()), argv(&["env", "X=1", "EpicGamesLauncher"]));
        r.write("user/epic-games-launcher.desktop", "[Desktop Entry]\nName=broken\n");
        assert_eq!(resolve("epic-games-launcher", &r.places()), argv(&["EpicGamesLauncher"]), "no Exec: the next one");
    }

    #[test]
    fn the_package_file_list_finds_differently_named_desktop_files() {
        let r = Root::new("list");
        r.app("org.example.Studio", "Exec=studio-bin %F");
        r.list("example-studio", &["org.example.Studio"]);
        assert_eq!(resolve("example-studio", &r.places()), argv(&["studio-bin"]));
        // Handlers are skipped, the related name beats the others.
        r.app("a", "Exec=other");
        r.app("suite-url", "Exec=handler %u\nNoDisplay=true");
        r.app("suite", "Exec=suite-main %U");
        r.list("suite-stable:amd64", &["a", "suite-url", "suite"]);
        assert_eq!(resolve("suite-stable", &r.places()), argv(&["suite-main"]));
        // Listed but not on the disk.
        r.list("gone", &["missing"]);
        assert_eq!(resolve("gone", &r.places()), argv(&["gone"]));
    }

    #[test]
    fn without_desktop_files_known_names_then_the_package_name() {
        let r = Root::new("known");
        for (pkg, bin) in [
            ("epic-games-launcher", "EpicGamesLauncher"), ("steam-installer", "steam"),
            ("google-chrome-stable", "google-chrome"), ("obs-studio", "obs"), ("vlc", "vlc"),
        ] {
            assert_eq!(resolve(pkg, &r.places()), argv(&[bin]));
        }
    }

    #[test]
    fn a_failed_start_is_reported_as_one() {
        let res = start(&argv(&["/nonexistent/nfua-no-such-program"]));
        let text = note("Demo", &res);
        assert!(text.starts_with("Could not start Demo: ") && text.contains("was not found"), "{text}");
        assert!(start(&[]).is_err());
        assert_eq!(note("Demo", &start(&argv(&["/bin/true"]))), "Started Demo.");
    }
}
