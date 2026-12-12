//! Comprehensive, strictly fenced unit & integration tests for `nfua-shell-rs`.
//! Every filesystem / process / slot test uses a private temp directory cleaned
//! up on exit; live desktop daemons are NEVER touched or restarted.

use crate::brand::{check_slots_manifest, parse_rules, scan_paths};
use crate::doctor::{canon_hotkey, programs_of, sudo_change_findings};
use crate::env_paths::{
    fnmatch, is_interpreter, shlex_join, shlex_split, AppSpec, PackagedSpec, RestartSpec,
    ShellContext, TestSpec,
};
use crate::licences::{
    classify, dep5, detect_spdx, notice_of, release_problems, root_licence_file, shipped,
    source_holders, CODE,
};
use crate::parse_cli;
use crate::proc_scan::{display_key, on_real_display};
use crate::regex_lite::Regex;
use crate::restart::{restart_plan, unit_command};
use crate::sha256::sha256_hex;
use crate::status::{pretty_json_1, read_json, theme_of};
use crate::test_runner::{
    claim_slot, conflict_keys, drop_tickets, failing_lines, job_order, output_problems,
    parse_counts, run_suite, slot_holders, strip_ansi,
};
use crate::toml_lite;
use crate::units::{is_old, leftover_scope, shown_cmd, unit_state, UnitSpec};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "nfua-rust-lab-shell-test-{}-{}-{}",
            tag,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mock_ctx(base: &Path) -> ShellContext {
    let here = base.join("nfua-shell");
    let cache = base.join("cache");
    let home = base.join("home");
    let _ = fs::create_dir_all(&here);
    let _ = fs::create_dir_all(&cache);
    let _ = fs::create_dir_all(&home);
    ShellContext {
        here,
        root: base.to_path_buf(),
        home: home.clone(),
        cache,
        autostart_dir: home.join(".config/autostart"),
        packaged_root: base.join("pkg"),
        system_bin: vec![base.join("sysbin")],
        legacy: BTreeMap::new(),
        agent_prefixes: vec!["AGENT_MARKER_".into()],
        keep_displays: BTreeSet::from([":99".into()]),
        packaged_dirs: BTreeMap::new(),
        packaged_commands: BTreeMap::new(),
        packaged_launchers: BTreeMap::new(),
        packaged_autostart: BTreeMap::new(),
        test_slots: Some(4),
        test_slots_light: Some(6),
        apps: Vec::new(),
    }
}

fn mock_app(id: &str, dir: &str, kind: &str, order: i64, base: &Path) -> AppSpec {
    AppSpec {
        id: id.into(),
        name: id.to_uppercase(),
        dir: dir.into(),
        new_dir: dir.into(),
        old_dirs: Vec::new(),
        path: base.join(dir),
        kind: kind.into(),
        launcher: None,
        hotkeys: Vec::new(),
        autostart: Vec::new(),
        startup_items: Vec::new(),
        unit: None,
        order,
        procs: Vec::new(),
        status: None,
        status_kind: "json".into(),
        status_limit: None,
        status_needs: None,
        restart: None,
        switched_on_when: None,
        theme: None,
        theme_scaled: Vec::new(),
        x_events: None,
        shares: None,
        distro: true,
        not_shipped: Vec::new(),
        packaged: PackagedSpec::default(),
        derived_licence: BTreeMap::new(),
        root_licence: None,
        copyright: None,
        no_test: None,
        tests: Vec::new(),
        not_run: Vec::new(),
    }
}

#[test]
fn test_sha256_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn test_toml_lite_nested_tables_and_arrays() {
    let sample = r#"
# Top comment
test_slots = 6
test_slots_light = 8

[[app]]
id = "demo"
name = "Demo App"
dir = "nfua-demo"
kind = "resident"
order = 10
procs = [
  { script = "nfua-demo/run.py", args = ["--daemon"], role = "main" },
]
restart = { how = "own", cmd = ["/usr/bin/true"], default = false, why = "busy" }

[[app.test]]
name = "unit"
cmd = "bash tests/unit.sh"
timeout = 120
light = true
"#;
    let tbl = toml_lite::parse(sample).unwrap();
    assert_eq!(tbl.get("test_slots").and_then(|v| v.as_i64()), Some(6));
    assert_eq!(tbl.get("test_slots_light").and_then(|v| v.as_i64()), Some(8));
    let apps = tbl.get("app").and_then(|v| v.as_array()).unwrap();
    assert_eq!(apps.len(), 1);
    let a = &apps[0];
    assert_eq!(a.get("id").and_then(|v| v.as_str()), Some("demo"));
    let tests = a.get("test").and_then(|v| v.as_array()).unwrap();
    assert_eq!(tests.len(), 1);
    assert_eq!(tests[0].get("light").and_then(|v| v.as_bool()), Some(true));
}

#[test]
fn test_regex_lite_lookaround_and_blanking() {
    let rx = Regex::new(r"(?<![A-Za-z0-9])alpha(?![A-Za-z0-9])").unwrap();
    assert!(rx.is_match("hello alpha world"));
    assert!(!rx.is_match("hello alpha1 world"));
    assert_eq!(rx.blank_matches("x alpha y"), "x       y");

    let rx_ic = Regex::new_icase(r"^(?:license|licence)\s*:\s*MIT$").unwrap();
    assert!(rx_ic.is_match("Licence: mit"));
    assert!(!rx_ic.is_match("Other: mit"));

    let rx_lb = Regex::new(r#"(?<=["'])token(?=["'])"#).unwrap();
    assert!(rx_lb.is_match(r#"val = "token""#));
    assert!(!rx_lb.is_match("val = token"));
}

#[test]
fn test_cli_parsing_parity() {
    let args: Vec<String> = vec!["--status", "--json", "search"]
        .into_iter()
        .map(String::from)
        .collect();
    let cli = parse_cli(&args, true).unwrap();
    assert_eq!(cli.mode.as_deref(), Some("--status"));
    assert!(cli.json);
    assert_eq!(cli.names, vec!["search"]);
    assert_eq!(cli.wait_min, 0);

    // Non-TTY defaults to 90-minute wait.
    let cli_bg = parse_cli(&["--test".into(), "shell".into()], false).unwrap();
    assert_eq!(cli_bg.wait_min, 90);

    // Explicit --no-wait overrides non-TTY default.
    let cli_nw = parse_cli(&["--test".into(), "--no-wait".into()], false).unwrap();
    assert_eq!(cli_nw.wait_min, 0);

    // --wait=15 and repeatable --tree and --jobs=4.
    let cli_complex = parse_cli(
        &[
            "--test".into(),
            "--wait=15".into(),
            "--jobs=4".into(),
            "--tree".into(),
            "/tmp/a".into(),
            "--tree=/tmp/b".into(),
            "--no-static-gate".into(),
        ],
        true,
    )
    .unwrap();
    assert_eq!(cli_complex.wait_min, 15);
    assert_eq!(cli_complex.jobs, Some(4));
    assert_eq!(cli_complex.trees, vec!["/tmp/a", "/tmp/b"]);
    assert!(cli_complex.no_static_gate);

    // Multiple modes refused.
    assert!(parse_cli(&["--status".into(), "--doctor".into()], true).is_err());
    // Unknown flag refused.
    assert!(parse_cli(&["--bogus-flag".into()], true).is_err());
    // Invalid profile refused.
    assert!(parse_cli(&["--test".into(), "--profile".into(), "toaster".into()], true).is_err());
}

#[test]
fn test_shlex_fnmatch_and_env_filters() {
    let words = shlex_split(r#"sh -c 'exec "$HOME/.local/bin/demo" --flag' # comment"#, true).unwrap();
    assert_eq!(words, vec!["sh", "-c", r#"exec "$HOME/.local/bin/demo" --flag"#]);
    assert_eq!(
        shlex_join(&["echo".into(), "hello world".into(), "plain".into()]),
        "echo 'hello world' plain"
    );
    assert!(fnmatch("assets/icon_16.png", "assets/*.png"));
    assert!(!fnmatch("assets/icon_16.svg", "assets/*.png"));
    assert!(is_interpreter("python3.12"));
    assert!(is_interpreter("bash"));
    assert!(!is_interpreter("nfua-osd"));

    let tmp = TempDir::new("env");
    let ctx = mock_ctx(tmp.path());
    assert!(ctx.keep_env("__NV_PRIME_RENDER_OFFLOAD", &[]));
    assert!(ctx.keep_env("DISPLAY", &[]));
    assert!(!ctx.keep_env("AGENT_MARKER_FOO", &[]));
    assert!(!ctx.keep_env("INVOCATION_ID", &[]));
    assert!(!ctx.keep_env("MEMORY_PRESSURE_WATCH", &[]));
    assert!(!ctx.keep_env("_", &[]));
}

#[test]
fn test_display_key_and_real_displays() {
    assert_eq!(display_key(Some(":0")).as_deref(), Some(":0"));
    assert_eq!(display_key(Some(":0.0")).as_deref(), Some(":0"));
    assert_eq!(display_key(Some("unix:12")).as_deref(), Some(":12"));
    assert_eq!(display_key(Some("")).as_deref(), Some(""));
    assert_eq!(display_key(Some("remotehost:10")), None);

    let real = vec![":0".to_string()];
    let mut env_ok = BTreeMap::new();
    env_ok.insert("DISPLAY".into(), ":0.0".into());
    assert!(on_real_display(&env_ok, &real));

    let mut env_test = BTreeMap::new();
    env_test.insert("DISPLAY".into(), ":125".into());
    assert!(!on_real_display(&env_test, &real));
}

#[test]
fn test_status_json_and_theme_of() {
    let raw = "banner line\n{\"running\": true, \"theme\": \"dark\", \"theme_which\": \"shell\"}";
    let parsed = read_json(raw).unwrap();
    let th = theme_of(Some(&parsed), ("dark", "dark")).unwrap();
    assert_eq!(th.follows, Some(true));
    assert_eq!(th.text, "dark (shell), follows");

    let mismatch = theme_of(Some(&parsed), ("light", "light")).unwrap();
    assert_eq!(mismatch.follows, Some(false));
    assert_eq!(mismatch.text, "dark (shell), file says light");

    let pinned = json!({"theme": "light", "theme_which": "apps", "theme_setting": "light"});
    let pth = theme_of(Some(&pinned), ("dark", "dark")).unwrap();
    assert_eq!(pth.follows, Some(false));
    assert_eq!(pth.text, "light (apps), pinned light");

    let always = json!({"theme": "dark"});
    let ath = theme_of(Some(&always), ("light", "light")).unwrap();
    assert_eq!(ath.follows, None);
    assert_eq!(ath.text, "dark, always dark");

    assert!(pretty_json_1(&json!({"a": 1})).contains("\n \"a\": 1\n"));
}

#[test]
fn test_units_matching_and_plan() {
    let u = UnitSpec {
        name: "nfua-explorer".into(),
        app: "explorer".into(),
        description: "File Explorer (background)".into(),
        exec: vec!["/usr/bin/true".into()],
        old: vec!["legacy-explorer".into(), "nfua-explorer-*".into()],
        main: true,
        restart: None,
    };
    assert!(!is_old("nfua-explorer", &u));
    assert!(is_old("nfua-explorer-1795119022", &u));
    assert!(!is_old("nfua-explorer-helper", &u));
    assert!(is_old("legacy-explorer", &u));

    let mut tbl = BTreeMap::new();
    tbl.insert(
        "nfua-explorer".into(),
        ("active".into(), "running".into(), "File Explorer (background)".into()),
    );
    tbl.insert(
        "nfua-explorer-999".into(),
        ("failed".into(), "failed".into(), "old".into()),
    );
    let st = unit_state(&u, &tbl);
    assert_eq!(st.state, "active");
    assert_eq!(st.old, vec![("nfua-explorer-999".into(), "failed".into())]);

    let cmd = vec![
        "systemd-run".into(),
        "-E".into(),
        "A=1".into(),
        "-E".into(),
        "B=2".into(),
        "/bin/true".into(),
    ];
    let (shown, n) = shown_cmd(&cmd);
    assert_eq!(shown, vec!["systemd-run", "/bin/true"]);
    assert_eq!(n, 2);

    let sc = leftover_scope("nfua-explorer", Some(1_700_000_000), 1);
    assert!(sc.starts_with("nfua-explorer-leftovers-"));
    assert!(sc.ends_with("-1.scope"));
}

#[test]
fn test_restart_plan_and_unit_command_fenced() {
    let tmp = TempDir::new("restart");
    let mut ctx = mock_ctx(tmp.path());

    let mut exp = mock_app("explorer", "nfua-explorer", "resident", 40, tmp.path());
    exp.restart = Some(RestartSpec {
        how: "systemd-run".into(),
        cmd: Vec::new(),
        exec: vec!["/bin/true".into()],
        quit: Vec::new(),
        unit: Some("nfua-explorer".into()),
        doc: "doc".into(),
        default_restart: false,
        why: "closes windows".into(),
        also: vec!["desktop".into()],
        busy_key: None,
        busy_keys: Vec::new(),
        drop_env: vec!["SECRET_".into()],
    });
    let mut desk = mock_app("desktop", "nfua-desktop", "resident", 60, tmp.path());
    desk.restart = Some(RestartSpec {
        how: "own".into(),
        cmd: vec!["/bin/true".into()],
        exec: Vec::new(),
        quit: Vec::new(),
        unit: None,
        doc: "doc".into(),
        default_restart: true,
        why: String::new(),
        also: Vec::new(),
        busy_key: None,
        busy_keys: Vec::new(),
        drop_env: Vec::new(),
    });
    let calc = mock_app("calc", "nfua-calc", "ondemand", 200, tmp.path());
    ctx.apps = vec![exp.clone(), desk, calc];

    // Bare --restart skips explorer (default=false), includes desktop, skips calc.
    let bare = restart_plan(&ctx, &[], &[]).unwrap();
    assert_eq!(bare.len(), 2);
    assert_eq!(bare[0].0.id, "explorer");
    assert!(bare[0].1.as_deref().unwrap().contains("left out"));
    assert_eq!(bare[1].0.id, "desktop");
    assert!(bare[1].1.is_none());

    // Naming explorer pulls desktop via `also`, in order 40 -> 60.
    let named = restart_plan(&ctx, &[], &["explorer".into()]).unwrap();
    assert_eq!(named.len(), 2);
    assert_eq!(named[0].0.id, "explorer");
    assert!(named[0].1.is_none());
    assert_eq!(named[1].0.id, "desktop");
    assert!(named[1].1.is_none());

    let mut env = BTreeMap::new();
    env.insert("DISPLAY".into(), ":120".into());
    env.insert("SECRET_KEY".into(), "dropme".into());
    env.insert("AGENT_MARKER_1".into(), "dropme".into());
    let (uname, cmd) = unit_command(&exp, &env, 12345, &ctx);
    assert_eq!(uname, "nfua-explorer");
    assert!(cmd.iter().any(|w| w == "DISPLAY=:120"));
    assert!(!cmd.iter().any(|w| w.contains("SECRET_KEY")));
    assert!(!cmd.iter().any(|w| w.contains("AGENT_MARKER_1")));
}

#[test]
fn test_licences_classify_and_dep5() {
    let tmp = TempDir::new("lic");
    let repo = tmp.path().join("nfua-demo");
    fs::create_dir_all(repo.join("assets")).unwrap();
    fs::create_dir_all(repo.join("third/libx")).unwrap();
    fs::write(
        repo.join("LICENSE"),
        "This is free and unencumbered software released into the public domain.\n",
    )
    .unwrap();
    fs::write(repo.join("main.py"), "print('hi')\n").unwrap();
    fs::write(repo.join("assets/logo.svg"), "<svg/>").unwrap();
    fs::write(
        repo.join("third/libx/LICENSE"),
        "Copyright 2025 Upstream Author\nPermission is hereby granted, free of charge\n",
    )
    .unwrap();
    fs::write(repo.join("third/libx/helper.c"), "int x;\n").unwrap();

    assert_eq!(
        detect_spdx("Permission is hereby granted, free of charge").as_deref(),
        Some("MIT")
    );
    assert_eq!(
        notice_of("Copyright (c) 2025 Example Org\n").as_deref(),
        Some("2025 Example Org")
    );
    assert_eq!(
        source_holders("Copyright 2020-2025 Foo Bar: icons of foo").as_deref(),
        Some("2020-2025 Foo Bar")
    );

    let lf = root_licence_file(&repo, None);
    assert!(lf.present);
    assert!(lf.unlicense);

    let files = vec![
        "LICENSE".into(),
        "assets/logo.svg".into(),
        "main.py".into(),
        "tests/t.py".into(),
        "third/libx/LICENSE".into(),
        "third/libx/helper.c".into(),
    ];
    let sh = shipped(&files, &[]);
    assert!(sh.contains(&"main.py".to_string()));
    assert!(!sh.contains(&"tests/t.py".to_string()));
    assert!(!sh.contains(&"LICENSE".to_string()));

    let cls = classify(&repo, Some(&files[..3]));
    assert_eq!(cls.root_licence.as_deref(), Some(CODE));
    assert_eq!(cls.art, vec!["assets/logo.svg"]);
    assert!(release_problems(&cls, CODE).is_empty());

    let text = dep5(
        "nfua-demo",
        &cls,
        &[],
        &BTreeMap::new(),
        None,
        None,
        "2026 NFUA OS Contributors",
        None,
    );
    assert!(text.starts_with("Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\n"));
    assert!(text.contains("License: Unlicense"));
    assert!(text.contains("License: CC0-1.0"));
}

#[test]
fn test_brand_rules_scanner_and_slots() {
    let tmp = TempDir::new("brand");
    let repo = tmp.path().join("demo");
    fs::create_dir_all(repo.join("assets")).unwrap();
    fs::write(repo.join("ok.txt"), "clean NFUA content\n").unwrap();
    fs::write(
        repo.join("hit.txt"),
        "forbidden_brand_term here\nallowed_context\nsecret@example.org\n",
    )
    .unwrap();
    fs::write(
        repo.join("assets/slots.json"),
        r#"{"format": 1, "app": "demo", "root": "..", "slots": [
            {"id": "demo.icon", "where": "bar", "sizes": [16], "current": null,
             "origin": "free", "source": null, "fallback": "fluent:home", "tint": true}
        ]}"#,
    )
    .unwrap();

    let mail_hash = sha256_hex(b"secret@example.org");
    let rules_text = format!(
        "[banned]\nforbidden\n[allow]\nallowed_context\n[personal]\nemail {}\n[bogus-sec]\nfoo\n",
        mail_hash
    );
    let rules = parse_rules(&rules_text, "data");
    assert_eq!(rules.problems.len(), 1);

    let rep = scan_paths(
        &repo,
        &["ok.txt".into(), "hit.txt".into()],
        &rules,
    );
    assert_eq!(rep.files, 2);
    assert!(!rep.clean);
    assert_eq!(rep.counts.get("forbidden"), Some(&1));
    assert!(!rep.personal_clean);
    assert_eq!(rep.personal_counts.get("email"), Some(&1));
    assert_eq!(rep.personal[0].text, "<e-mail>");

    let slots = check_slots_manifest(&repo.join("assets/slots.json"), &rules.sha256);
    assert!(slots.problems.is_empty());
    assert_eq!(slots.counts.get("slots"), Some(&1));
    assert_eq!(slots.counts.get("free"), Some(&1));
}

#[test]
fn test_doctor_helpers_programs_hotkeys_and_sudo_scan() {
    let tmp = TempDir::new("doc");
    let home = tmp.path();
    let progs = programs_of("env FOO=1 sh -c 'exec /bin/true --arg'", home);
    assert!(progs.iter().any(|(p, ok)| p == "/bin/true" && *ok));

    let miss = programs_of("/nonexistent/program/xyz --flag", home);
    assert_eq!(miss, vec![("/nonexistent/program/xyz".into(), false)]);

    assert_eq!(canon_hotkey("<Control><Alt>L"), "<Primary><Alt>l");
    assert_eq!(canon_hotkey("<Super><Shift>S"), "<Shift><Super>s");

    // Verify sudo_change_findings catches mutating `sudo -n` but allows read-only probes.
    let repo = tmp.path().join("nfua-fake");
    fs::create_dir_all(&repo).unwrap();
    // Initialize a temp git repo so tracked_files finds our files.
    let _ = crate::env_paths::run_cmd(
        &["git".into(), "init".into(), "-q".into(), repo.to_string_lossy().into_owned()],
        10.0,
        None,
        None,
    );
    fs::write(
        repo.join("app.py"),
        "a = [\"sudo\", \"-n\", \"smartctl\", \"-H\"]\nb = [\"sudo\", \"-n\", \"apt\", \"install\"]\n",
    )
    .unwrap();
    let _ = crate::env_paths::run_cmd(
        &[
            "git".into(),
            "-C".into(),
            repo.to_string_lossy().into_owned(),
            "add".into(),
            "app.py".into(),
        ],
        10.0,
        None,
        None,
    );
    let ctx = mock_ctx(tmp.path());
    let app = mock_app("fake", "nfua-fake", "ondemand", 10, tmp.path());
    let (bad, _listed, probes, scanned) = sudo_change_findings(&ctx, &[&app], None);
    assert_eq!(scanned, 1);
    assert_eq!(probes, 1);
    assert_eq!(bad.len(), 1);
    assert!(bad[0].contains("apt install"));
}

#[test]
fn test_runner_counts_slots_and_mock_suite() {
    assert_eq!(strip_ansi("\x1b[32m10 passed, 0 failed\x1b[0m"), "10 passed, 0 failed");
    assert_eq!(parse_counts("42 checks, 2 failed"), (40, 2, true));
    assert_eq!(parse_counts("15 passed, 0 failed"), (15, 0, true));
    assert_eq!(parse_counts("9 / 10 checks passed"), (9, 1, true));
    assert_eq!(parse_counts("176 checks (120 engine), errors 0 -> ALL OK"), (176, 0, true));
    assert_eq!(parse_counts("PASS a\nPASS b\nFAIL c\n"), (2, 1, true));

    let fails = failing_lines("ok a\nFAIL bad check\nAssertionError: boom\n");
    assert_eq!(fails.len(), 2);

    let probs = output_problems("Traceback (most recent call last):\nboom\n", Some(1), false, true);
    assert!(probs.len() >= 2);

    let tmp = TempDir::new("runner");
    let ctx = mock_ctx(tmp.path());
    let mut app = mock_app("explorer", "nfua-explorer", "resident", 10, tmp.path());
    fs::create_dir_all(&app.path).unwrap();
    let t_pass = TestSpec {
        name: "pass".into(),
        cmd: "echo '5 passed, 0 failed'".into(),
        timeout: 15,
        slow: false,
        exclusive: false,
        light: true,
        note: String::new(),
        shares: None,
        locks: vec!["lockA".into()],
        reads: Vec::new(),
        root: Vec::new(),
        root_refused_ok: Vec::new(),
        summary: None,
        snapshots: false,
        expected_crashes: Vec::new(),
    };
    let t_excl = TestSpec {
        name: "excl".into(),
        cmd: "echo '1 passed, 0 failed'".into(),
        timeout: 15,
        slow: false,
        exclusive: true,
        light: false,
        note: String::new(),
        shares: None,
        locks: Vec::new(),
        reads: Vec::new(),
        root: Vec::new(),
        root_refused_ok: Vec::new(),
        summary: None,
        snapshots: false,
        expected_crashes: Vec::new(),
    };
    app.tests = vec![t_excl.clone(), t_pass.clone()];

    assert_eq!(
        conflict_keys(&app, Some(&t_pass)),
        vec!["explorer+desktop", "lockA"]
    );
    let ordered = job_order(&[(&app, &t_excl), (&app, &t_pass)], 4);
    assert_eq!(ordered[0].1.name, "pass");
    assert_eq!(ordered[1].1.name, "excl");

    // Slot claiming & conflict check in isolated temp cache dir.
    let s1 = claim_slot(
        &ctx,
        &["demo".into()],
        false,
        "demo:unit",
        false,
        Some("t1"),
        Some(std::process::id() as i32),
    )
    .unwrap();
    assert_eq!(slot_holders(&ctx).len(), 1);
    let clash = claim_slot(
        &ctx,
        &["demo".into()],
        false,
        "demo:other",
        false,
        Some("t2"),
        Some(std::process::id() as i32),
    );
    assert!(clash.is_err());
    drop(s1);
    drop_tickets(&ctx, std::process::id() as i32);
    assert!(slot_holders(&ctx).is_empty());

    // Execute a mock passing suite in temp dir.
    let log_dir = tmp.path().join("logs");
    fs::create_dir_all(&log_dir).unwrap();
    let res = run_suite(&ctx, &app, &t_pass, &log_dir, None, None);
    assert!(res.ok);
    assert_eq!(res.passed, Some(5));
    assert_eq!(res.failed, 0);
}

#[test]
fn test_pick_by_id_dir_and_legacy_alias() {
    let tmp = TempDir::new("pick");
    let mut ctx = mock_ctx(tmp.path());
    let mut app = mock_app("calc", "nfua-calc", "ondemand", 100, tmp.path());
    app.old_dirs = vec!["legacy-calc".into()];
    ctx.apps = vec![app];

    assert_eq!(ctx.pick(&["calc".into()], "--status").unwrap().len(), 1);
    assert_eq!(ctx.pick(&["nfua-calc".into()], "--status").unwrap().len(), 1);
    assert_eq!(ctx.pick(&["legacy-calc".into()], "--status").unwrap().len(), 1);
    // Deduplicated when given twice under different aliases.
    assert_eq!(
        ctx.pick(&["calc".into(), "legacy-calc".into()], "--status")
            .unwrap()
            .len(),
        1
    );
    assert!(ctx.pick(&["nonexistent".into()], "--status").is_err());
}

#[test]
fn test_sudo_scan_skips_docstrings_and_multiline_prints() {
    let tmp = TempDir::new("sudodoc");
    let repo = tmp.path().join("nfua-demo");
    fs::create_dir_all(&repo).unwrap();
    let _ = crate::env_paths::run_cmd(
        &["git".into(), "init".into(), "-q".into(), repo.to_string_lossy().into_owned()],
        10.0,
        None,
        None,
    );
    fs::write(
        repo.join("helper_doc.py"),
        "\"\"\"Docs: sudo -n python3 install.py\"\"\"\nprint(\"run manually: \"\n      \"sudo -n python3 install.py --undo\")\n",
    )
    .unwrap();
    let _ = crate::env_paths::run_cmd(
        &[
            "git".into(),
            "-C".into(),
            repo.to_string_lossy().into_owned(),
            "add".into(),
            "helper_doc.py".into(),
        ],
        10.0,
        None,
        None,
    );
    let ctx = mock_ctx(tmp.path());
    let app = mock_app("demo", "nfua-demo", "ondemand", 10, tmp.path());
    let (bad, _listed, _probes, _scanned) = sudo_change_findings(&ctx, &[&app], None);
    assert!(bad.is_empty(), "unexpected hits: {:?}", bad);
}

#[test]
fn test_mock_unit_restart_dry_and_standin() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("unitmock");
    let ctx = mock_ctx(tmp.path());
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let sc = bin.join("fake-systemctl");
    fs::write(
        &sc,
        "#!/bin/sh\nif [ \"$1\" = \"list-units\" ]; then echo 'nfua-demo.service loaded active running Demo'; exit 0; fi\nif [ \"$1\" = \"is-active\" ]; then echo 'active'; exit 0; fi\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&sc, fs::Permissions::from_mode(0o755)).unwrap();
    let sr = bin.join("fake-systemd-run");
    fs::write(&sr, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&sr, fs::Permissions::from_mode(0o755)).unwrap();

    let u = UnitSpec {
        name: "nfua-demo".into(),
        app: "demo".into(),
        description: "Demo service".into(),
        exec: vec!["/bin/true".into()],
        old: vec!["nfua-demo-*".into()],
        main: true,
        restart: None,
    };
    let sc_v = vec![sc.to_string_lossy().into_owned()];
    let sr_v = vec![sr.to_string_lossy().into_owned()];
    let env = BTreeMap::from([("DISPLAY".into(), ":120".into())]);
    // Dry run returns true without running anything.
    assert!(crate::units::restart_unit(
        &u,
        &env,
        &ctx,
        true,
        None,
        Some("Demo"),
        Some(&sc_v),
        Some(&sr_v),
        None
    ));
    // Stand-in real path uses fake-systemctl / fake-systemd-run (never real systemd!).
    assert!(crate::units::restart_unit(
        &u,
        &env,
        &ctx,
        false,
        None,
        Some("Demo"),
        Some(&sc_v),
        Some(&sr_v),
        None
    ));
}

fn applet(argv: &[&str]) -> crate::proc_scan::ProcEntry {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let exe = Path::new("/opt/x/libexec/nfua/nfua-shell-bin");
    crate::proc_scan::ProcEntry {
        pid: 1,
        ppid: 1,
        name: "x".into(),
        // What the link of every applet resolves to.
        files: [exe.to_path_buf()].into(),
        applet: crate::proc_scan::applet_of(exe, &argv),
        argv,
        rss: 0,
        started: 0.0,
    }
}

#[test]
fn test_multi_call_applets_are_told_apart_by_their_command_line() {
    use crate::env_paths::ProcSpec;
    use crate::proc_scan::{applet_of, is_proc_of, SESSION_PROGRAMS};
    let tmp = TempDir::new("applets");
    let name = |exe: &str, argv: &[&str]| {
        applet_of(Path::new(exe), &argv.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    };
    assert_eq!(name("/x/nfua-shell-bin", &["nfua-osd", "--daemon"]).as_deref(), Some("nfua-osd"));
    assert_eq!(name("/x/nfua-shell-bin (deleted)", &["/b/nfua-osd"]).as_deref(), Some("nfua-osd"));
    assert_eq!(name("/x/nfua-shell-bin", &["/x/nfua-shell-bin", "nfua-cad"]).as_deref(), Some("nfua-cad"));
    assert_eq!(name("/x/nfua-wm", &["nfua-wm"]).as_deref(), Some("nfua-wm"));
    assert_eq!(name("", &["nfua-polkit-agent", "--daemon"]).as_deref(), Some("nfua-polkit-agent"), "guarded");
    assert_eq!(name("", &["sshd"]), None);
    assert_eq!(name("/usr/bin/python3.12", &["python3", "/a/nfua-osd/run.py"]), None);

    let spec = |script: &str, args: &[&str], role: &str| ProcSpec {
        script: script.into(),
        packaged_script: None,
        args: args.iter().map(|s| s.to_string()).collect(),
        role: role.into(),
        optional: false,
    };
    let app = |dir: &str| mock_app(dir, dir, "resident", 1, tmp.path());
    let shared = [PathBuf::from("/opt/x/libexec/nfua/nfua-shell-bin")].into();
    let is = |argv: &[&str], dir: &str, s: &ProcSpec| is_proc_of(&applet(argv), &app(dir), s, &shared);

    let osd = spec("nfua-osd/run.py", &["--daemon"], "main");
    assert!(is(&["nfua-osd", "--daemon"], "nfua-osd", &osd));
    assert!(!is(&["nfua-osd", "volume", "up"], "nfua-osd", &osd));
    assert!(!is(&["/b/nfua-cad", "--daemon"], "nfua-osd", &osd));
    // Started through a link that resolves to the shared file: still only its own app.
    let tm = spec("~/.local/bin/nfua-taskmgr", &[], "main");
    assert!(is(&["/b/nfua-taskmgr", "--hidden"], "nfua-taskmgr", &tm));
    assert!(!is(&["/b/nfua-snip", "--daemon"], "nfua-taskmgr", &tm));
    assert!(!is(&["/b/nfua-taskmgr", "--status"], "nfua-taskmgr", &tm), "a question is no daemon");
    for (argv, dir, script, args, role) in [
        (&["nfua-alttab", "--daemon"][..], "nfua-alttab", "nfua-alttab/nfua_alttab.py", &["--daemon"][..], "main"),
        (&["nfua-desktop"], "nfua-desktop", "nfua-desktop/desktop.py", &[], "main"),
        (&["nfua-searchd"], "nfua-search", "nfua-search/searchd.py", &[], "main"),
        (&["nfua-search-ui", "--daemon"], "nfua-search", "nfua-search/run.py", &["--daemon"], "flyout"),
        (&["nfua-evtwatch"], "nfua-eventviewer", "nfua-eventviewer/watcher.py", &[], "main"),
        (&["nfua-fmproxy"], "nfua-explorer", "nfua-explorer/fmproxy.py", &[], "fmproxy"),
        (&["nfua-steamwatch"], "nfua-games", "nfua-games/run.py", &["--steam-watch"], "steam watcher"),
        (&["nfua-network-agent"], "nfua-network", "nfua-network/run.py", &["--agent"], "main"),
        (&["nfua-powerd"], "nfua-power", "nfua-power/run.py", &["--daemon"], "main"),
        (&["nfua-power", "--daemon"], "nfua-power", "nfua-power/run.py", &["--daemon"], "main"),
        (&["nfua-snip", "--daemon"], "snip", "snip/snip.py", &["--daemon"], "main"),
    ] {
        assert!(is(argv, dir, &spec(script, args, role)), "{argv:?}");
    }
    assert!(!is(&["nfua-power"], "nfua-power", &spec("nfua-power/run.py", &["--daemon"], "main")));
    assert!(!is(&["nfua-power", "--status"], "nfua-power", &spec("nfua-power/run.py", &["--daemon"], "main")));
    let window = spec("nfua-eventviewer/eventviewer.py", &[], "main");
    assert!(!is(&["nfua-evtwatch"], "nfua-eventviewer", &window), "the watcher is not the window");
    assert_eq!(SESSION_PROGRAMS[..2], ["nfua-sessiond", "nfua-wm"]);

    // Non-dumpable (`PR_SET_DUMPABLE=0`) nfua-polkit-agent with active launcher/files must not
    // cause `resident_env_leaks` or `is_guarded_non_dumpable` failures when `/proc/<pid>/environ` is root-only.
    let mut pa = mock_app("polkit-agent", "nfua-polkit-agent", "resident", 1, tmp.path());
    pa.launcher = Some("nfua-polkit-agent".into());
    pa.procs = vec![spec("nfua-polkit-agent/run.py", &["--daemon"], "main")];
    let live_pa = crate::proc_scan::LiveProc {
        pid: -1,
        role: "main".into(),
        rss: 1024,
        started: 1.0,
        files: [PathBuf::from("/usr/bin/nfua-polkit-agent")].into(),
        env_known: false,
        applet: Some("nfua-polkit-agent".into()),
    };
    let ctx_pa = mock_ctx(tmp.path());
    assert!(crate::proc_scan::is_guarded_non_dumpable(&live_pa, None, &ctx_pa));
    assert!(crate::proc_scan::proc_agent_leaks(-1, &ctx_pa).is_none());
    assert!(!crate::proc_scan::is_guarded_non_dumpable(
        &crate::proc_scan::LiveProc {
            applet: Some("nfua-osd".into()),
            ..live_pa
        },
        None,
        &ctx_pa,
    ));
    let mut pa_entry = applet(&["nfua-polkit-agent", "--daemon"]);
    pa_entry.pid = i32::MAX; // non-existent /proc/<pid>/environ, only matched if pid_exists=true
    let _ = pa;
}

#[test]
fn test_doctor_pure_rust_skips_legacy_python_catalog_and_nfua_common() {
    let tmp = TempDir::new("doctor-pure-rust");
    let mut ctx = mock_ctx(tmp.path());
    let startup_dir = tmp.path().join("nfua-startup");
    fs::create_dir_all(&startup_dir).unwrap();
    // Explicitly no `catalog.py` and no `nfua_common/__init__.py` (Pure-Rust mode).
    let checks = crate::doctor::doctor_checks(&ctx, true);
    let cat = checks
        .iter()
        .find(|c| c.check == "every resident app is in the Autoruns Tuner catalog")
        .expect("catalog check");
    assert!(cat.ok, "Pure-Rust catalog check must pass: {cat:?}");
    let lib = checks
        .iter()
        .find(|c| c.check == "the shared library folder is committed and every module of it imports")
        .expect("library check");
    assert!(lib.ok, "Pure-Rust library check must pass: {lib:?}");
    let _ = &mut ctx;
}

#[test]
fn test_apps_toml_is_found_from_a_libexec_binary() {
    let tmp = TempDir::new("here");
    let (home, pkg) = (tmp.path().join("home"), tmp.path().join("pkg"));
    let find = || crate::env_paths::installed_here(&pkg);
    let put = |d: PathBuf| {
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("apps.toml"), "").unwrap();
        fs::canonicalize(d).unwrap()
    };
    let packaged = put(pkg.join("nfua-shell"));
    assert_eq!(find(), Some(packaged.clone()));
    // A copy somewhere in the home folder is not guessed at: only the package (or the overrides).
    put(home.join("projects/nfua-shell"));
    assert_eq!(find(), Some(packaged));
}

#[test]
fn test_session_hotkeys_read_like_the_old_shortcut_channel() {
    use crate::doctor::{hotkey_lines, shortcut_at};
    let lines = hotkey_lines(
        r#"[{"accel":"<Alt>k","command":"prog --x 1"},{"accel":"<Alt>j","command":"y","enabled":false}]"#,
    )
    .unwrap();
    assert_eq!(shortcut_at(&lines, "/commands/custom/<Alt>k"), Some("prog --x 1"));
    assert_eq!(shortcut_at(&lines, "/commands/custom/<Alt>j"), None);
    assert_eq!(shortcut_at(&lines, "/commands/custom/override"), Some("true"));
    assert_eq!(hotkey_lines("{"), None);
}

/// Chaos: every parser that reads untrusted text (apps.toml, test logs, status
/// answers, brand rules, Python sources, hotkey JSON) must never panic on
/// random, truncated or multi-byte input.
#[test]
fn test_chaos_parsers_never_panic_on_random_input() {
    use crate::doctor::{hotkey_lines, strip_py_comments_and_docstrings};
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    const ATOMS: &[&str] = &[
        "\"", "'", "\"\"\"", "'''", "\\", "\n", "\r\n", "[", "]", "[[", "]]", "{", "}", "=", ".", ",",
        "#", " ", "\t", "a", "key", "1", "-", "+", "\u{1b}[", "31m", "é", "ї", "€", "😀", "\\u", "\\U",
        "00e9", "(", ")", "?", "*", "+", "|", "^", "$", "(?=", "(?!", "(?<=", "\\b", "\\d", "\\s",
        "<Alt>", "<Primary>", ">", "<", "passed", "failed", " checks,", "/", "ALL OK", "Traceback",
        "true", "false", "null", ":", "0x", "\u{0}",
    ];
    for _ in 0..4000 {
        let n = (next() % 24) as usize;
        let mut s = String::new();
        for _ in 0..n {
            s.push_str(ATOMS[(next() % ATOMS.len() as u64) as usize]);
        }
        let _ = toml_lite::parse(&s);
        let _ = strip_ansi(&s);
        let _ = parse_counts(&s);
        let _ = failing_lines(&s);
        let _ = output_problems(&s, Some(1), false, true);
        let _ = read_json(&s);
        let _ = shlex_split(&s, true);
        let _ = shlex_split(&s, false);
        let _ = fnmatch(&s, &s);
        let _ = fnmatch("abc", &s);
        let _ = canon_hotkey(&s);
        let _ = hotkey_lines(&s);
        let _ = parse_rules(&s, "fuzz");
        let _ = display_key(Some(&s));
        let lines = strip_py_comments_and_docstrings(&s);
        assert!(lines.len() <= s.lines().count(), "no extra lines for {:?}", s);
        if let Ok(rx) = Regex::new(&s) {
            let _ = rx.find_all("aé ї 😀 passed 3 failed\n");
            let _ = rx.blank_matches("x\u{1b}[31mé");
        }
    }
}

/// A background program that keeps the command's stdout open (a daemon from an
/// app's own `--restart`) must not hang `run_cmd`: it returns the output read so
/// far after a short grace, and a timeout returns at once too.
#[test]
fn test_run_cmd_does_not_hang_on_inherited_pipes() {
    use crate::env_paths::run_cmd;
    use std::time::{Duration, Instant};
    let dir = std::env::temp_dir().join(format!("nfua-shell-runcmd-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let pidf = dir.join("bg.pid");
    let kill_bg = |pidf: &Path| {
        if let Ok(t) = fs::read_to_string(pidf) {
            if let Ok(pid) = t.trim().parse::<i32>() {
                if pid > 1 {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }
    };
    let script = format!("echo hello; sleep 30 & echo $! > '{}'", pidf.display());
    let t0 = Instant::now();
    let (rc, out, _) = run_cmd(&["sh".into(), "-c".into(), script], 20.0, None, None);
    let took = t0.elapsed();
    kill_bg(&pidf);
    assert_eq!(rc, Some(0));
    assert_eq!(out.trim(), "hello");
    assert!(took < Duration::from_secs(5), "returned after {:?}", took);

    let _ = fs::remove_file(&pidf);
    let script = format!("sleep 30 & echo $! > '{}'; exec sleep 30", pidf.display());
    let t0 = Instant::now();
    let (rc, _, err) = run_cmd(&["sh".into(), "-c".into(), script], 0.5, None, None);
    let took = t0.elapsed();
    kill_bg(&pidf);
    assert_eq!(rc, None);
    assert!(err.contains("timed out"), "{}", err);
    assert!(took < Duration::from_secs(5), "timeout returned after {:?}", took);

    let (rc, _, err) = run_cmd(&[], 1.0, None, None);
    assert_eq!(rc, None);
    assert!(!err.is_empty());
    let (rc, _, _) = run_cmd(&["/nonexistent/nfua-no-such-tool".into()], 1.0, None, None);
    assert_eq!(rc, None);
    let _ = fs::remove_dir_all(&dir);
}
