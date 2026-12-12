//! Isolated integration tests for `nfua-searchd-rs`.
//!
//! Uses only private `/tmp/nfua-rust-lab-search-it-*` sandboxes (cleaned in `Drop`),
//! `prlimit --core=1:1`, and isolated `HOME` / `XDG_*` / `NFUA_SEARCH_*` env vars.
//! Never touches real `~`, `/run/user/1000`, or `:0`.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(1);

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nfua-searchd-rs"))
}

struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    cfg_dir: PathBuf,
    cache_dir: PathBuf,
    data_dir: PathBuf,
    runtime_dir: PathBuf,
    apps_dir: PathBuf,
    files_dir: PathBuf,
    socket: PathBuf,
    status_file: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-search-it-{}-{}-{}",
            tag,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg_dir = root.join("config");
        let cache_dir = root.join("cache");
        let data_dir = root.join("data");
        let runtime_dir = root.join("runtime");
        let apps_dir = data_dir.join("xdg_share/applications");
        let files_dir = root.join("indexed_files");

        for d in [
            &home,
            &cfg_dir,
            &cache_dir,
            &data_dir,
            &runtime_dir,
            &apps_dir,
            &files_dir,
        ] {
            fs::create_dir_all(d).expect("mkdir sandbox");
        }
        let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o755));
        let _ = fs::set_permissions(&files_dir, fs::Permissions::from_mode(0o755));
        let _ = fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700));

        let socket = runtime_dir.join("test-search.sock");
        // Matches SearchPaths::resolve() status file naming:
        // runtime_dir / format!("nfua-search-{uid}.status.json")
        let uid = unsafe { libc::getuid() };
        let status_file = runtime_dir.join(format!("nfua-search-{uid}.status.json"));

        // Write clean config pointing ONLY at files_dir
        let cfg = json!({
            "version": 1,
            "locations": [files_dir.to_string_lossy()],
            "exclude_names": [".git", "node_modules", "__pycache__"],
            "exclude_paths": [],
            "content": {
                "enabled": true,
                "skip_private": false,
                "max_text_mb": 2,
                "max_words_kb": 64
            },
            "watch": {
                "enabled": true,
                "max_watches": 4096
            }
        });
        fs::write(
            cfg_dir.join("config.json"),
            serde_json::to_string_pretty(&cfg).unwrap(),
        )
        .unwrap();

        Self {
            root,
            home,
            cfg_dir,
            cache_dir,
            data_dir,
            runtime_dir,
            apps_dir,
            files_dir,
            socket,
            status_file,
        }
    }

    fn base_cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("prlimit");
        cmd.args(["--core=1:1", "--"]);
        cmd.arg(bin_path());
        cmd.args(args);
        cmd.env_clear();
        cmd.env("PATH", "/usr/bin:/bin");
        cmd.env("HOME", &self.home);
        cmd.env("XDG_CONFIG_HOME", self.root.join("xdg_cfg"));
        cmd.env("XDG_CACHE_HOME", &self.cache_dir);
        cmd.env("XDG_DATA_HOME", self.data_dir.join("xdg_share"));
        cmd.env("XDG_DATA_DIRS", self.data_dir.join("xdg_share"));
        cmd.env("XDG_RUNTIME_DIR", &self.runtime_dir);
        cmd.env("NFUA_SEARCH_CONFIG_DIR", &self.cfg_dir);
        cmd.env("NFUA_SEARCH_CACHE_DIR", &self.cache_dir);
        cmd.env("NFUA_SEARCH_DATA_DIR", &self.data_dir);
        cmd.env("NFUA_SEARCH_RUNTIME_DIR", &self.runtime_dir);
        cmd.env("NFUA_SEARCH_SOCKET", &self.socket);
        cmd
    }

    fn spawn_daemon(&self) -> DaemonGuard {
        let mut cmd = self.base_cmd(&["--daemon"]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let child = cmd.spawn().expect("spawn nfua-searchd-rs");
        DaemonGuard {
            child,
            socket: self.socket.clone(),
        }
    }

    fn call(&self, req: Value) -> Option<Value> {
        let mut stream = UnixStream::connect(&self.socket).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).ok()?;
        let mut reader = BufReader::new(stream);
        let mut resp = String::new();
        reader.read_line(&mut resp).ok()?;
        serde_json::from_str(&resp).ok()
    }

    fn call_stream(&self, req: Value) -> Vec<Value> {
        let mut stream = UnixStream::connect(&self.socket).expect("connect stream");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).unwrap();
        let mut reader = BufReader::new(stream);
        let mut out = Vec::new();
        loop {
            let mut resp = String::new();
            let n = reader.read_line(&mut resp).unwrap();
            if n == 0 {
                break;
            }
            let v: Value = serde_json::from_str(&resp).unwrap();
            let done = v.get("done").and_then(|x| x.as_bool()).unwrap_or(false)
                || !v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true);
            out.push(v);
            if done {
                break;
            }
        }
        out
    }

    fn wait_idle(&self) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(st) = self.call(json!({"op": "status", "id": 1})) {
                if st.get("ok").and_then(|v| v.as_bool()) == Some(true)
                    && st
                        .pointer("/indexer/state")
                        .and_then(|v| v.as_str())
                        == Some("idle")
                {
                    return st;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("timed out waiting for nfua-searchd-rs to reach idle");
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct DaemonGuard {
    child: Child,
    socket: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = UnixStream::connect(&self.socket) {
            let _ = s.write_all(b"{\"op\":\"quit\",\"id\":999}\n");
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_desktop(dir: &Path, fname: &str, name: &str, exec: &str, extra: &str) {
    let body = format!(
        "[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\nIcon=utilities-terminal\n{extra}\n"
    );
    fs::write(dir.join(fname), body).unwrap();
}

/// Collect all returned items across `best`, `groups[*].items`, and `items` (matching flyout/client).
fn collect_items(resp: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    if let Some(b) = resp.get("best").filter(|v| v.is_object()) {
        out.push(b);
    }
    if let Some(arr) = resp.get("items").and_then(|v| v.as_array()) {
        out.extend(arr.iter());
    }
    if let Some(groups) = resp.get("groups").and_then(|v| v.as_array()) {
        for g in groups {
            if let Some(arr) = g.get("items").and_then(|v| v.as_array()) {
                out.extend(arr.iter());
            }
        }
    }
    out
}

#[test]
fn test_full_daemon_search_cyrillic_content_inotify_usage_and_streaming() {
    let sb = Sandbox::new("full");

    // Seed fixture files (Latin, Ukrainian/Cyrillic, nested folders, content, secrets)
    fs::create_dir_all(sb.files_dir.join("projects/alpha")).unwrap();
    fs::create_dir_all(sb.files_dir.join("photos/kyiv")).unwrap();
    fs::write(
        sb.files_dir.join("projects/alpha/quarterly_report.txt"),
        "Quarterly metrics and zephyr calibration notes for team review.\nSecond line with target.\n",
    )
    .unwrap();
    fs::write(
        sb.files_dir.join("projects/alpha/.env"),
        "SUPER_SECRET_TOKEN=never_index_this_phrase\n",
    )
    .unwrap();
    fs::write(
        sb.files_dir.join("photos/kyiv/Привіт_фото_2026.png"),
        b"\x89PNG\r\n\x1a\n",
    )
    .unwrap();
    fs::write(
        sb.files_dir.join("projects/alpha/notes_ua.md"),
        "Привіт світ! Унікальне слово: Соняшник.\n",
    )
    .unwrap();

    // Seed mock .desktop apps
    write_desktop(
        &sb.apps_dir,
        "nfua-sample-editor.desktop",
        "Sample Text Studio",
        "/usr/bin/true %U",
        "Keywords=editor;code;notes;",
    );
    write_desktop(
        &sb.apps_dir,
        "hidden-app.desktop",
        "Hidden Utility",
        "/usr/bin/true",
        "NoDisplay=true",
    );

    let mut daemon = sb.spawn_daemon();
    let st = sb.wait_idle();

    // 1. Check status JSON contract & status.json file
    assert_eq!(st["ok"], true);
    assert_eq!(st["indexer"]["state"], "idle");
    assert!(st["stats"]["entries"].as_u64().unwrap() >= 6);
    assert!(st["apps"].as_u64().unwrap() >= 1);
    assert!(st["settings"].as_u64().unwrap() >= 1);
    assert!(sb.status_file.exists(), "status.json must be written");

    // Plain PING -> PONG compatibility
    {
        let mut s = UnixStream::connect(&sb.socket).unwrap();
        s.write_all(b"PING\n").unwrap();
        let mut reader = BufReader::new(s);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "PONG");
    }

    // JSON ping
    let ping = sb.call(json!({"op": "ping", "id": 2})).unwrap();
    assert_eq!(ping["ok"], true);
    assert!(ping.get("theme").is_some());

    // 2. App search + NoDisplay exclusion + Settings search
    let r_app = sb
        .call(json!({"op": "search", "id": 3, "q": "Sample Text"}))
        .unwrap();
    assert_eq!(r_app["ok"], true);
    assert_eq!(r_app["best"]["type"], "app");
    assert_eq!(r_app["best"]["name"], "Sample Text Studio");

    let r_hidden = sb
        .call(json!({"op": "search", "id": 4, "q": "apps:Hidden Utility"}))
        .unwrap();
    assert!(
        r_hidden["items"].as_array().unwrap().is_empty(),
        "NoDisplay=true app must not appear"
    );

    let r_set = sb
        .call(json!({"op": "search", "id": 5, "q": "settings:Display"}))
        .unwrap();
    assert!(r_set["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["type"] == "setting"));

    // 3. Ukrainian/Cyrillic search + wrong keyboard layout ("ghbdsn" -> "привіт")
    let r_ua = sb
        .call(json!({"op": "search", "id": 6, "q": "Привіт"}))
        .unwrap();
    assert!(
        collect_items(&r_ua)
            .iter()
            .any(|x| x["name"].as_str().unwrap_or("").contains("Привіт_фото_2026.png")),
        "Cyrillic query must match Cyrillic filename: {r_ua}"
    );

    let r_layout = sb
        .call(json!({"op": "search", "id": 7, "q": "ghbdsn"}))
        .unwrap();
    assert!(
        collect_items(&r_layout)
            .iter()
            .any(|x| x["name"].as_str().unwrap_or("").contains("Привіт_фото_2026.png")),
        "Wrong-layout US->UA query must match Cyrillic filename: {r_layout}"
    );

    // 4. Content indexing + snippet + secret exclusion
    let r_content = sb
        .call(json!({"op": "search", "id": 8, "q": "zephyr calibration"}))
        .unwrap();
    let hit = collect_items(&r_content)
        .into_iter()
        .find(|x| x["name"] == "quarterly_report.txt")
        .expect("content search should find quarterly_report.txt");
    let hit_path = hit["path"].as_str().unwrap();

    let r_snip = sb
        .call(json!({"op": "snippet", "id": 9, "path": hit_path, "q": "zephyr"}))
        .unwrap();
    assert!(
        !r_snip["lines"].as_array().unwrap().is_empty(),
        "snippet must return matching excerpt"
    );

    let r_secret = sb
        .call(json!({"op": "search", "id": 10, "q": "never_index_this_phrase"}))
        .unwrap();
    assert!(
        !collect_items(&r_secret)
            .iter()
            .any(|x| x["name"] == ".env"),
        ".env secret content must never be indexed"
    );

    // 5. Calculator & URL instant answers
    let r_calc = sb
        .call(json!({"op": "search", "id": 11, "q": "(12 + 8) * 3"}))
        .unwrap();
    assert_eq!(r_calc["best"]["type"], "calc");
    assert_eq!(r_calc["best"]["name"], "= 60");

    // 6. Live inotify: newly created file + newly created nested subdir + file removal + new .desktop app
    let live_dir = sb.files_dir.join("live_sub");
    fs::create_dir_all(&live_dir).unwrap();
    let live_file = live_dir.join("instant_dragonfly_99.txt");
    fs::write(&live_file, "dragonfly live pickup test\n").unwrap();

    let mut found_live = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let r = sb
            .call(json!({"op": "search", "id": 12, "q": "instant_dragonfly_99"}))
            .unwrap();
        if collect_items(&r)
            .iter()
            .any(|x| x["name"] == "instant_dragonfly_99.txt")
        {
            found_live = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(found_live, "inotify must pick up newly created file");

    // Remove the file and ensure it disappears
    fs::remove_file(&live_file).unwrap();
    let mut removed_live = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let r = sb
            .call(json!({"op": "search", "id": 13, "q": "instant_dragonfly_99"}))
            .unwrap();
        if !collect_items(&r)
            .iter()
            .any(|x| x["name"] == "instant_dragonfly_99.txt")
        {
            removed_live = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(removed_live, "inotify must remove deleted file from index");

    // Live .desktop app installation
    write_desktop(
        &sb.apps_dir,
        "nfua-live-synth.desktop",
        "Nova Synth Studio",
        "/usr/bin/true",
        "Keywords=audio;music;",
    );
    let mut found_app = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let r = sb
            .call(json!({"op": "search", "id": 14, "q": "Nova Synth"}))
            .unwrap();
        if collect_items(&r)
            .iter()
            .any(|x| x["type"] == "app" && x["name"] == "Nova Synth Studio")
        {
            found_app = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(found_app, "inotify must pick up newly installed .desktop app");

    // 7. Usage tracking (opened -> home -> forget -> clear_history)
    let _ = sb
        .call(json!({
            "op": "opened",
            "id": 15,
            "key": format!("file:{hit_path}"),
            "name": "quarterly_report.txt",
            "q": "quarterly"
        }))
        .unwrap();
    let r_home = sb.call(json!({"op": "home", "id": 16})).unwrap();
    assert_eq!(r_home["ok"], true);
    assert!(r_home["searches"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s == "quarterly"));

    let _ = sb
        .call(json!({"op": "clear_history", "id": 17}))
        .unwrap();
    let r_home2 = sb.call(json!({"op": "home", "id": 18})).unwrap();
    assert!(r_home2["searches"].as_array().unwrap().is_empty());

    // 8. covers & streaming find
    let cov = sb
        .call(json!({"op": "covers", "id": 19, "path": sb.files_dir.to_string_lossy()}))
        .unwrap();
    assert_eq!(cov["covered"], true);

    let batches = sb.call_stream(json!({
        "op": "find",
        "id": 20,
        "q": "quarterly",
        "base": sb.files_dir.to_string_lossy(),
        "contents": true
    }));
    assert!(batches.iter().any(|b| b.get("done") == Some(&json!(true))));
    let total_found: usize = batches
        .iter()
        .filter_map(|b| b.get("batch").and_then(|a| a.as_array()).map(|a| a.len()))
        .sum();
    assert!(total_found >= 1);

    // 9. pause / resume / rescan / rebuild / reload / quit
    let _ = sb.call(json!({"op": "pause", "id": 21, "on": true})).unwrap();
    thread::sleep(Duration::from_millis(50));
    let st_paused = sb.call(json!({"op": "status", "id": 22})).unwrap();
    assert_eq!(st_paused["indexer"]["state"], "paused");

    let _ = sb.call(json!({"op": "pause", "id": 23, "on": false})).unwrap();
    let _ = sb.call(json!({"op": "rescan", "id": 24})).unwrap();
    let _ = sb.call(json!({"op": "reload", "id": 25})).unwrap();
    let _ = sb.wait_idle();

    let _ = sb.call(json!({"op": "quit", "id": 26})).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.child.try_wait() {
            assert!(code.success(), "daemon must exit 0 on quit");
            exited = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(exited, "daemon did not exit after quit");
    assert!(
        !sb.socket.exists(),
        "socket must be cleaned up on graceful quit"
    );
}

#[test]
fn test_cli_once_and_offline_hooks() {
    let sb = Sandbox::new("cli");
    fs::write(sb.files_dir.join("hello_once.txt"), "hello once mode").unwrap();

    // --once builds index, writes status.json, and exits 0
    let out = sb.base_cmd(&["--once"]).output().expect("run --once");
    assert!(
        out.status.success(),
        "--once failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(sb.status_file.exists());
    let st: Value = serde_json::from_str(&fs::read_to_string(&sb.status_file).unwrap()).unwrap();
    assert_eq!(st["state"], "idle");
    assert!(st["entries"].as_u64().unwrap() >= 2);

    // --keys --json / --get / --set / --status hooks
    let out_keys = sb
        .base_cmd(&["--keys", "--json"])
        .output()
        .expect("run --keys");
    assert!(out_keys.status.success());
    let keys_json: Value = serde_json::from_slice(&out_keys.stdout).unwrap();
    assert!(keys_json.get("memory_cap").is_some());

    let out_set = sb
        .base_cmd(&["--set", "memory_cap=on"])
        .output()
        .expect("run --set");
    assert!(out_set.status.success());

    let out_get = sb
        .base_cmd(&["--get", "memory_cap"])
        .output()
        .expect("run --get");
    assert!(out_get.status.success());
    let got: Value = serde_json::from_slice(&out_get.stdout).unwrap();
    assert_eq!(got, json!("on"));

    let out_status = sb
        .base_cmd(&["--status"])
        .output()
        .expect("run --status");
    assert!(out_status.status.success());
    let st_json: Value = serde_json::from_slice(&out_status.stdout).unwrap();
    assert_eq!(st_json["settings"]["memory_cap"], "on");
    assert_eq!(st_json["memory_cap_on"], true);
}

#[test]
fn test_plaintext_protocol_calc_units_desktop_features_and_ranking() {
    let sb = Sandbox::new("parity");

    // Seed ranking hierarchy files
    fs::create_dir_all(sb.files_dir.join("docs/nested")).unwrap();
    fs::write(sb.files_dir.join("docs/alpha.txt"), "exact alpha").unwrap();
    fs::write(sb.files_dir.join("docs/alpha_report.txt"), "prefix alpha").unwrap();
    fs::write(sb.files_dir.join("docs/my_alpha_notes.txt"), "word alpha").unwrap();
    fs::write(sb.files_dir.join("docs/prealpha_suffix.txt"), "infix alpha").unwrap();
    fs::write(
        sb.files_dir.join("docs/nested/quarterly_budget.txt"),
        "Budget overview\npassword = topsecret_99999\nghp_1234567890abcdef1234567890abcdef1234\nPublic revenue line.\n",
    )
    .unwrap();

    // Seed Flatpak export .desktop, localized Name[uk], Desktop Actions, X-NFUA-Search, and broken Exec
    let flatpak_apps = sb
        .data_dir
        .join("xdg_share/flatpak/exports/share/applications");
    fs::create_dir_all(&flatpak_apps).unwrap();
    fs::write(
        flatpak_apps.join("org.example.FlatPad.desktop"),
        "[Desktop Entry]\nType=Application\nName=FlatPad Notes\nName[uk]=ФлетНотатник\n\
         Exec=/usr/bin/true %U\nIcon=accessories-text-editor\nActions=new-win;\n\n\
         [Desktop Action new-win]\nName=New Window\nExec=/usr/bin/true --new-window\nIcon=window-new\n",
    )
    .unwrap();
    write_desktop(
        &sb.apps_dir,
        "searchable-hidden.desktop",
        "Hidden Searchable Tool",
        "/usr/bin/true",
        "NoDisplay=true\nX-NFUA-Search=true",
    );
    write_desktop(
        &sb.apps_dir,
        "broken-exec.desktop",
        "Broken Missing Binary",
        "/nonexistent/missing_binary_xyz_999",
        "",
    );

    // Seed GTK recently-used.xbel pointing at docs/alpha.txt
    let alpha_path = sb.files_dir.join("docs/alpha.txt");
    let xbel_path = sb.data_dir.join("xdg_share/recently-used.xbel");
    fs::write(
        &xbel_path,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<xbel version=\"1.0\">\n\
             <bookmark href=\"file://{}\" added=\"2026-12-01T10:00:00Z\" modified=\"2026-12-01T12:00:00Z\" visited=\"2026-12-01T12:00:00Z\"/>\n\
             </xbel>\n",
            alpha_path.display()
        ),
    )
    .unwrap();

    let mut daemon = sb.spawn_daemon();
    let _ = sb.wait_idle();

    // 1. Plain-text wire commands: STATUS, QUERY, REINDEX
    let send_raw = |line: &str| -> String {
        let mut s = UnixStream::connect(&sb.socket).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        s.write_all(line.as_bytes()).unwrap();
        let mut r = BufReader::new(s);
        let mut resp = String::new();
        r.read_line(&mut resp).unwrap();
        resp
    };

    let st_raw: Value = serde_json::from_str(&send_raw("STATUS\n")).unwrap();
    assert_eq!(st_raw["ok"], true);
    assert!(st_raw["stats"]["entries"].as_u64().unwrap() >= 5);

    let q_raw: Value = serde_json::from_str(&send_raw("QUERY FlatPad\n")).unwrap();
    assert_eq!(q_raw["ok"], true);
    assert_eq!(q_raw["best"]["type"], "app");
    assert_eq!(q_raw["best"]["name"], "FlatPad Notes");
    assert_eq!(q_raw["best"]["actions"][0]["name"], "New Window");

    let reidx_raw: Value = serde_json::from_str(&send_raw(&format!(
        "REINDEX {}\n",
        sb.files_dir.join("docs").display()
    )))
    .unwrap();
    assert_eq!(reidx_raw["ok"], true);
    assert_eq!(reidx_raw["sent"], true);

    // 2. cmd/scope alias compatibility (used by nfua-search-ui-rs)
    let r_cmd = sb
        .call(json!({"cmd": "search", "q": "quarterly_budget", "scope": "documents", "limit": 5}))
        .unwrap();
    assert_eq!(r_cmd["ok"], true);
    assert!(collect_items(&r_cmd)
        .iter()
        .any(|x| x["name"] == "quarterly_budget.txt"));

    // 3. Localized Ukrainian app name, X-NFUA-Search=true, broken Exec excluded
    let r_uk = sb
        .call(json!({"op": "search", "id": 31, "q": "ФлетНотатник"}))
        .unwrap();
    assert!(collect_items(&r_uk)
        .iter()
        .any(|x| x["name"] == "FlatPad Notes"));

    let r_sh = sb
        .call(json!({"op": "search", "id": 32, "q": "Hidden Searchable Tool"}))
        .unwrap();
    assert!(collect_items(&r_sh)
        .iter()
        .any(|x| x["name"] == "Hidden Searchable Tool"));

    let r_broken = sb
        .call(json!({"op": "search", "id": 33, "q": "apps:Broken Missing Binary"}))
        .unwrap();
    assert!(r_broken["items"].as_array().unwrap().is_empty());

    // 4. Calc / base / unit / currency / DoS rejection / date rejection
    for (q, expect_name) in [
        ("15% від 200", "= 30"),
        ("sqrt(144) + 2^3", "= 20"),
        ("255 to hex", "= 0xff"),
        ("100 C to F", "= 212 °F"),
    ] {
        let r = sb.call(json!({"op": "search", "id": 34, "q": q})).unwrap();
        assert_eq!(r["best"]["type"], "calc", "query {q}: {r}");
        assert_eq!(r["best"]["name"], expect_name, "query {q}: {r}");
    }
    let r_cur = sb
        .call(json!({"op": "search", "id": 35, "q": "$100 to UAH"}))
        .unwrap();
    assert_eq!(r_cur["best"]["type"], "calc");
    assert_eq!(r_cur["best"]["unit"], "UAH");

    let r_dos = sb
        .call(json!({"op": "search", "id": 36, "q": "9**9**9"}))
        .unwrap();
    assert_ne!(r_dos["best"]["type"], "calc");

    let r_date = sb
        .call(json!({"op": "search", "id": 37, "q": "2026-12-02"}))
        .unwrap();
    assert_ne!(r_date["best"]["type"], "calc");

    // 5. Ranking order: exact > prefix > word boundary > infix + MRU boost
    let r_rank = sb
        .call(json!({"op": "search", "id": 38, "q": "docs:alpha", "flat": true}))
        .unwrap();
    let names: Vec<&str> = r_rank["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["name"].as_str())
        .collect();
    assert_eq!(names.first().copied(), Some("alpha.txt"), "got {names:?}");
    let pos_prefix = names.iter().position(|&n| n == "alpha_report.txt").unwrap();
    let pos_word = names.iter().position(|&n| n == "my_alpha_notes.txt").unwrap();
    assert!(pos_prefix < pos_word, "prefix must outrank word boundary: {names:?}");

    // Fuzzy typo search ("quartrely" -> "quarterly_budget.txt")
    let r_fuzzy = sb
        .call(json!({"op": "search", "id": 39, "q": "quartrely"}))
        .unwrap();
    assert!(
        collect_items(&r_fuzzy)
            .iter()
            .any(|x| x["name"] == "quarterly_budget.txt"),
        "fuzzy typo query should match quarterly_budget.txt: {r_fuzzy}"
    );

    // MRU pick boost promotes alpha_report.txt above alpha.txt for query "alp"
    let report_path = sb.files_dir.join("docs/alpha_report.txt");
    for _ in 0..3 {
        let _ = sb
            .call(json!({
                "op": "opened",
                "id": 40,
                "key": format!("file:{}", report_path.display()),
                "name": "alpha_report.txt",
                "q": "alp"
            }))
            .unwrap();
    }
    let r_mru = sb
        .call(json!({"op": "search", "id": 41, "q": "docs:alp", "flat": true}))
        .unwrap();
    assert_eq!(
        r_mru["items"][0]["name"], "alpha_report.txt",
        "MRU pick boost must promote picked file to #1: {r_mru}"
    );

    // 6. Secret scrubbing in content search & snippets
    let r_pub = sb
        .call(json!({"op": "search", "id": 42, "q": "Public revenue"}))
        .unwrap();
    assert!(collect_items(&r_pub)
        .iter()
        .any(|x| x["name"] == "quarterly_budget.txt"));

    let r_sec = sb
        .call(json!({"op": "search", "id": 43, "q": "topsecret_99999"}))
        .unwrap();
    assert!(
        !collect_items(&r_sec)
            .iter()
            .any(|x| x["name"] == "quarterly_budget.txt"),
        "scrubbed password must not be searchable"
    );

    let budget_path = sb.files_dir.join("docs/nested/quarterly_budget.txt");
    let r_sn = sb
        .call(json!({
            "op": "snippet",
            "id": 44,
            "path": budget_path.to_string_lossy(),
            "q": "revenue"
        }))
        .unwrap();
    let sn_joined = r_sn["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(sn_joined.contains("revenue"));
    assert!(!sn_joined.contains("topsecret_99999"));
    assert!(!sn_joined.contains("ghp_123456"));

    // 7. Direct path completion
    let r_path = sb
        .call(json!({"op": "search", "id": 45, "q": format!("{}/doc", sb.files_dir.display())}))
        .unwrap();
    assert!(
        collect_items(&r_path).iter().any(|x| x["name"] == "docs"),
        "path prefix completion must suggest docs: {r_path}"
    );

    // 8. recently-used.xbel surfaces in home.recent
    let r_home = sb.call(json!({"op": "home", "id": 46})).unwrap();
    assert!(
        r_home["recent"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == "alpha.txt"),
        "xbel recent file should appear in home.recent: {r_home}"
    );

    // 9. Plain-text QUIT shuts down cleanly
    let q_ack = send_raw("QUIT\n");
    assert_eq!(q_ack.trim(), "OK");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.child.try_wait() {
            assert!(code.success());
            exited = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(exited, "daemon did not exit on plain-text QUIT");
}

#[test]
fn test_resilience_corrupt_files_and_live_startup_memcap_switch() {
    let sb = Sandbox::new("resilience");
    fs::write(sb.files_dir.join("steady_file.txt"), "steady content").unwrap();

    // Pre-create startup config dir + corrupt usage.json to verify recovery & FileWatcher
    let startup_dir = sb.root.join("xdg_cfg/nfua/startup");
    fs::create_dir_all(&startup_dir).unwrap();
    fs::write(startup_dir.join("config.json"), r#"{"profile":"full"}"#).unwrap();
    fs::write(sb.data_dir.join("usage.json"), "{corrupt usage!!!").unwrap();

    let _daemon = sb.spawn_daemon();
    let st1 = sb.wait_idle();
    assert_eq!(st1["memory_cap"]["on"], false);
    assert!(
        sb.data_dir.join("usage.json.broken").exists(),
        "corrupt usage.json must be preserved as .broken"
    );

    // Switch NFUA Startup profile to low-ram -> FileWatcher must pick it up live!
    let tmp = startup_dir.join(".config.tmp");
    fs::write(&tmp, r#"{"profile":"low-ram"}"#).unwrap();
    fs::rename(&tmp, startup_dir.join("config.json")).unwrap();

    let mut cap_flipped = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(st) = sb.call(json!({"op": "status", "id": 50})) {
            if st["memory_cap"]["on"] == json!(true)
                && st["memory_cap"]["profile"] == json!("low-ram")
            {
                cap_flipped = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(cap_flipped, "FileWatcher must detect low-ram startup profile live");

    // Corrupt config.json -> lastgood stays in force, config_error reported
    fs::write(sb.cfg_dir.join("config.json"), "{ invalid json").unwrap();
    let r_rel = sb.call(json!({"op": "reload", "id": 51})).unwrap();
    assert!(
        r_rel["config_error"].is_string(),
        "corrupt config.json must report config_error: {r_rel}"
    );
    let r_still = sb
        .call(json!({"op": "search", "id": 52, "q": "steady_file"}))
        .unwrap();
    assert!(collect_items(&r_still)
        .iter()
        .any(|x| x["name"] == "steady_file.txt"));
}

#[test]
fn test_power_command_palette_daemon_protocol_and_safety_guards() {
    let sb = Sandbox::new("power-palette");
    let _daemon = sb.spawn_daemon();
    let _ = sb.wait_idle();

    // 1. Instant Unit & Data Converters
    for (q, expected_val) in [
        ("64 gb to mib", "61035.15625 MiB"),
        ("2 tb to gib", "1862.645149 GiB"),
        ("512 mb to kb", "512000 KB"),
        ("1000 mbps to mb/s", "125 MB/s"),
        ("100 km to mi", "62.13711922 mi"),
        ("72 f to c", "22.22222222 °C"),
        ("32 c to f", "89.6 °F"),
        ("10 kg to lb", "22.04622622 lb"),
        ("180 cm to ft", "5.905511811 ft"),
        ("240 mph to kmh", "386.24256 km/h"),
    ] {
        let r = sb.call(json!({"op": "search", "id": 60, "q": q})).unwrap();
        assert_eq!(r["best"]["type"], "calc", "{q}: {r}");
        assert_eq!(r["best"]["value"], expected_val, "{q}: {r}");
        assert!(!r["best"]["badge"].as_str().unwrap_or("").is_empty(), "{q}");
    }

    // 2. Live #HEX / rgb(...) Color Swatch Inspector
    for (q, expected_hex, expected_rgb) in [
        ("#0078D7", "#0078D7", json!([0, 120, 215])),
        ("#FAF5EB", "#FAF5EB", json!([250, 245, 235])),
        ("rgb(0, 120, 215)", "#0078D7", json!([0, 120, 215])),
    ] {
        let r = sb.call(json!({"op": "search", "id": 61, "q": q})).unwrap();
        assert_eq!(r["best"]["type"], "color", "{q}: {r}");
        assert_eq!(r["best"]["name"], expected_hex, "{q}: {r}");
        assert_eq!(r["best"]["color_rgb"], expected_rgb, "{q}: {r}");
        let sub = r["best"]["sub"].as_str().unwrap_or("");
        assert!(sub.contains("rgb(") && sub.contains("hsl("), "{q}: {sub}");
    }

    // 3. 1-line OS commands: theme / lang / wallpaper (+ zero Russian)
    for (q, kind, target) in [
        ("theme warm cream", "theme", "warm-cream"),
        ("theme obsidian", "theme", "nfua-obsidian"),
        ("theme midnight neon", "theme", "midnight-neon"),
        ("theme sakura", "theme", "sakura-pastel"),
        ("theme esports", "theme", "esports-stealth"),
        ("theme classic", "theme", "classic-sharp"),
        ("lang uk", "lang", "uk"),
        ("lang en", "lang", "en"),
        ("lang de", "lang", "de"),
        ("lang ja", "lang", "ja"),
        ("wallpaper borealis", "wallpaper", "borealis"),
        ("wallpaper comets", "wallpaper", "comets"),
        ("wallpaper rain", "wallpaper", "rain"),
        ("wallpaper sakura", "wallpaper", "sakura"),
        ("wallpaper embers", "wallpaper", "embers"),
        ("wallpaper synthwave", "wallpaper", "synthwave"),
        ("wallpaper chevron", "wallpaper", "chevron"),
    ] {
        let r = sb.call(json!({"op": "search", "id": 62, "q": q})).unwrap();
        assert_eq!(r["best"]["type"], "command", "{q}: {r}");
        assert_eq!(r["best"]["cmd_kind"], kind, "{q}: {r}");
        assert_eq!(r["best"]["cmd_target"], target, "{q}: {r}");
    }

    let r_ru = sb
        .call(json!({"op": "search", "id": 63, "q": "lang ru"}))
        .unwrap();
    assert!(
        !collect_items(&r_ru).iter().any(|it| it["type"] == "command"),
        "Russian locale must never appear: {r_ru}"
    );

    // 4. power_exec writes cleanly into sandboxed /tmp XDG_CONFIG_HOME (never real ~/.config)
    let r_exec = sb
        .call(json!({"op": "power_exec", "id": 64, "kind": "theme", "target": "warm-cream"}))
        .unwrap();
    assert_eq!(r_exec["ok"], true);
    assert_eq!(r_exec["applied"], true);
    let theme_path = sb.root.join("xdg_cfg/nfua/shell/theme.json");
    let theme_val: Value =
        serde_json::from_str(&fs::read_to_string(&theme_path).unwrap()).unwrap();
    assert_eq!(theme_val["active_preset"], "warm-cream");
}

fn search_has(sb: &Sandbox, q: &str, name: &str) -> bool {
    sb.call(json!({"op": "search", "id": 70, "q": q}))
        .map(|r| collect_items(&r).iter().any(|x| x["name"] == name))
        .unwrap_or(false)
}

fn wait_for(what: &str, secs: u64, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

fn write_gamemode(sb: &Sandbox, on: bool) {
    let dir = sb.runtime_dir.join("nfua/gamemode");
    fs::create_dir_all(&dir).unwrap();
    let tmp = dir.join(".sched.tmp");
    fs::write(&tmp, format!("{{\"on\": {on}}}")).unwrap();
    fs::rename(&tmp, dir.join("sched.json")).unwrap();
}

#[test]
fn test_game_mode_and_manual_pause_hold_live_changes_until_resume() {
    let sb = Sandbox::new("gamemode-pause");
    fs::write(sb.files_dir.join("steady_anchor.txt"), "anchor").unwrap();
    let _daemon = sb.spawn_daemon();
    let _ = sb.wait_idle();
    assert!(search_has(&sb, "steady_anchor", "steady_anchor.txt"));

    // Game Mode on: the indexer stops completely (no live events, no saves).
    write_gamemode(&sb, true);
    wait_for("Game Mode pause", 5, || {
        sb.call(json!({"op": "status", "id": 71}))
            .is_some_and(|st| st["indexer"]["paused"] == "fullscreen" && st["indexer"]["state"] == "paused")
    });
    let snap = sb.cache_dir.join("index.db");
    let snap_mtime = fs::metadata(&snap).and_then(|m| m.modified()).ok();
    fs::write(sb.files_dir.join("held_back_mayfly.txt"), "x").unwrap();
    thread::sleep(Duration::from_millis(700));
    assert!(
        !search_has(&sb, "held_back_mayfly", "held_back_mayfly.txt"),
        "live changes must wait while Game Mode is on"
    );
    assert_eq!(fs::metadata(&snap).and_then(|m| m.modified()).ok(), snap_mtime);

    // Game Mode off: the held-back change is applied without any other trigger.
    write_gamemode(&sb, false);
    wait_for("held-back change after Game Mode", 5, || {
        search_has(&sb, "held_back_mayfly", "held_back_mayfly.txt")
    });

    // Manual pause behaves the same way.
    let _ = sb.call(json!({"op": "pause", "id": 72, "on": true})).unwrap();
    wait_for("manual pause", 3, || {
        sb.call(json!({"op": "status", "id": 73}))
            .is_some_and(|st| st["indexer"]["paused"] == "manual")
    });
    fs::write(sb.files_dir.join("manual_hold_cicada.txt"), "x").unwrap();
    thread::sleep(Duration::from_millis(500));
    assert!(!search_has(&sb, "manual_hold_cicada", "manual_hold_cicada.txt"));
    let _ = sb.call(json!({"op": "pause", "id": 74, "on": false})).unwrap();
    wait_for("held-back change after resume", 5, || {
        search_has(&sb, "manual_hold_cicada", "manual_hold_cicada.txt")
    });
    let st = sb.wait_idle();
    assert_eq!(st["indexer"]["deferred"], 0);
    assert_eq!(st["indexer"]["reconcile_pending"], false);
    assert_eq!(st["indexer"]["save_failures"], 0);

    // `find` clamps a huge caller limit and reports whether a ceiling was hit.
    let batches = sb.call_stream(json!({
        "op": "find",
        "id": 75,
        "q": "",
        "base": sb.files_dir.to_string_lossy(),
        "limit": 1_000_000_000_000u64
    }));
    let done = batches.iter().find(|b| b.get("done") == Some(&json!(true))).expect("done line");
    assert!(done["count"].as_u64().unwrap() >= 3);
    assert!(done.get("truncated").is_some());
}
