//! `nfua-import-rs` — Import photos and videos (NFUA OS).
//!
//! 1:1 drop-in native Rust implementation of `nfua-import`.

mod devices;
mod gioio;
mod icons;
mod importer;
mod keytext;
mod listing;
mod media;
mod options_dlg;
mod plan;
mod safety;
mod scan;
mod settings;
mod sha256;
mod state;
mod thumbs;
mod ui;
mod widgets;

use nfua_common_rs::cli;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const HELP_TEXT: &str = "\
Import photos and videos (NFUA OS): new photos and videos from a phone, camera or
memory card into Pictures and Videos, grouped by date, without duplicates.

    nfua-import                          open the window (picks the device, or asks)
    nfua-import --device URI|ID|PATH     open the window on that device (mtp://..., afc://...,
                                         gphoto2://..., an id from --list, a mounted card's folder)
    nfua-import --standalone             open a standalone window without single-instance hand-over
    nfua-import --list --json            connected devices, what was imported before, settings
    nfua-import --plan [--device X] [--all]
                                         what an import would do now (dry run, JSON): groups,
                                         new items, target folders. --all: old items selected too
    nfua-import --import [--device X] [--all] [--group N]... [--delete | --keep] --yes
                                         import without the window (JSON result); --group: only
                                         these groups of --plan; --delete: delete from the device
                                         after a verified copy (default: the setting, off)
    nfua-import --forget ID --yes        forget what was imported from a device
    nfua-import --status | --get KEY | --set KEY=VALUE [...] | --keys
    nfua-import --quit | --version

Importing, deleting and forgetting are refused from an agent session (--list / --plan work).";

fn fail(text: &str, rc: i32) -> i32 {
    eprintln!("{}: {text}", settings::APP);
    rc
}

fn dump_json(v: &Value) {
    let s = serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into());
    println!("{s}");
}

fn opt_value(args: &[String], flag: &str) -> Result<Option<String>, i32> {
    if let Some(i) = args.iter().position(|a| a == flag) {
        if i + 1 >= args.len() {
            return Err(fail(&format!("{flag} needs a value"), 2));
        }
        return Ok(Some(args[i + 1].clone()));
    }
    Ok(None)
}

fn opt_values(args: &[String], flag: &str) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0..args.len().saturating_sub(1) {
        if args[i] == flag {
            out.push(args[i + 1].clone());
        }
    }
    out
}

fn run_cli_import(args: &[String]) -> i32 {
    if let Some(why) = safety::gate() {
        dump_json(&json!({"done": false, "why": why}));
        return 1;
    }
    if !args.iter().any(|a| a == "--yes") {
        dump_json(&json!({"done": false, "why": "nothing done: add --yes after checking --plan"}));
        return 1;
    }
    let dev_spec = match opt_value(args, "--device") {
        Ok(v) => v,
        Err(rc) => return rc,
    };
    let mut dev = match listing::pick(dev_spec.as_deref()) {
        Ok(d) => d,
        Err(why) => {
            dump_json(&json!({"done": false, "why": why}));
            return 1;
        }
    };
    let all_items = args.iter().any(|a| a == "--all");
    let s = settings::load();
    let mut p = match listing::make_plan(&mut dev, all_items, Some(&s)) {
        Ok(p) => p,
        Err(listing::MakePlanErr::Locked) => {
            dump_json(&json!({"done": false, "why": devices::LOCKED_TEXT, "locked": true}));
            return 1;
        }
        Err(listing::MakePlanErr::Message(why)) => {
            dump_json(&json!({"done": false, "why": why, "locked": false}));
            return 1;
        }
    };

    let group_args = opt_values(args, "--group");
    if !group_args.is_empty() {
        let mut only = HashSet::new();
        for g in group_args {
            match g.parse::<usize>() {
                Ok(n) => {
                    only.insert(n);
                }
                Err(_) => return fail("--group takes a number from --plan", 2),
            }
        }
        for grp in &mut p.groups {
            if !only.contains(&grp.index) {
                for b in &mut grp.bundles {
                    b.selected = false;
                }
            }
        }
    }

    let delete_override = if args.iter().any(|a| a == "--delete") {
        Some(true)
    } else if args.iter().any(|a| a == "--keep") {
        Some(false)
    } else {
        None
    };

    if plan::selected_count(&p) == 0 {
        dump_json(&json!({"done": true, "imported": 0, "why": "nothing new to import"}));
        return 0;
    }

    match importer::run(&dev, &p, &s, None::<fn(importer::ImportProgress)>, None, None, delete_override) {
        Ok(res) => {
            if s.notify {
                let title = if res.done {
                    i18n::tr("Import finished")
                } else {
                    i18n::tr("Import stopped")
                };
                importer::notify_send(title, &importer::result_text_ui(&res), false);
            }
            dump_json(&res.to_json());
            if res.done { 0 } else { 1 }
        }
        Err(why) => {
            dump_json(&json!({"done": false, "why": why}));
            1
        }
    }
}

fn handle_custom_set(args: &[String], sock: &std::path::Path) -> i32 {
    let rest = &args[1..];
    if rest.is_empty() {
        return fail("usage: nfua-import --set KEY VALUE | KEY=VALUE [...]", 2);
    }
    let mut pairs: Map<String, Value> = Map::new();
    if rest.iter().all(|a| a.contains('=')) {
        for a in rest {
            let Some((k, v)) = a.split_once('=') else {
                return fail("usage: nfua-import --set KEY=VALUE", 2);
            };
            pairs.insert(k.to_string(), Value::String(v.to_string()));
        }
    } else if rest.len() == 2 {
        pairs.insert(rest[0].clone(), Value::String(rest[1].clone()));
    } else {
        return fail("usage: nfua-import --set KEY VALUE | KEY=VALUE [...]", 2);
    }

    let mut validated = Map::new();
    for (k, v) in &pairs {
        match settings::parse_key(k, v) {
            Ok(parsed) => {
                validated.insert(k.clone(), parsed);
            }
            Err(e) => return fail(&e, 1),
        }
    }

    // If running daemon answers, forward via SETMANY
    let wire = format!(
        "SETMANY {}",
        serde_json::to_string(&Value::Object(validated.clone())).unwrap_or_else(|_| "{}".into())
    );
    match ipc::ask(sock, &wire, Duration::from_secs(3)) {
        AskResult::Reply(r) => {
            if let Some(ok_json) = r.strip_prefix("OK ") {
                println!("{ok_json}");
                return 0;
            }
            return fail(r.strip_prefix("ERR ").unwrap_or(&r), 1);
        }
        AskResult::NoReply => {
            return fail("the running nfua-import instance did not answer", 1);
        }
        AskResult::NoServer => {}
    }

    match settings::save(&validated) {
        Ok(saved) => {
            if saved.len() == 1 {
                let v = saved.values().next().unwrap();
                println!("{}", serde_json::to_string(v).unwrap_or_else(|_| "null".into()));
            } else {
                println!(
                    "{}",
                    serde_json::to_string(&Value::Object(saved)).unwrap_or_else(|_| "{}".into())
                );
            }
            0
        }
        Err(e) => fail(&e, 1),
    }
}

fn dispatch(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return 0;
    }
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("{} {}", settings::APP, settings::VERSION);
        return 0;
    }

    let sock = ipc::socket_path(settings::APP, false);
    let cfg = settings::settings_path();
    let keys = settings::key_table();

    if args.first().map(String::as_str) == Some("--keys") {
        if args.get(1).map(String::as_str) == Some("--json") {
            dump_json(&keys.keys_json());
        } else {
            println!("{}", settings::markdown_keys_table());
        }
        return 0;
    }
    if args.first().map(String::as_str) == Some("--set") {
        return handle_custom_set(args, &sock);
    }
    if let Some(first) = args.first() {
        if cli::HOOKS.contains(&first.as_str()) {
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            if let Some(rc) = cli::run_hooks(
                args,
                settings::APP,
                &keys,
                Some(&sock),
                &cfg,
                true,
                ui::stopped_status_map,
                || ipc::lock_pid(settings::APP),
                &mut out,
                &mut err,
            ) {
                let _ = out.flush();
                let _ = err.flush();
                return rc;
            }
        }
    }

    if args.iter().any(|a| a == "--list") {
        if !args.iter().any(|a| a == "--json") {
            return fail("--list needs --json (the only output form)", 2);
        }
        dump_json(&listing::everything());
        return 0;
    }

    if args.first().map(String::as_str) == Some("--plan") {
        let dev_spec = match opt_value(args, "--device") {
            Ok(v) => v,
            Err(rc) => return rc,
        };
        let all_items = args.iter().any(|a| a == "--all");
        let r = listing::plan_json(dev_spec.as_deref(), all_items);
        dump_json(&r);
        return if r.get("done").and_then(Value::as_bool).unwrap_or(false) {
            0
        } else {
            1
        };
    }

    if args.first().map(String::as_str) == Some("--import") {
        return run_cli_import(args);
    }

    if args.first().map(String::as_str) == Some("--forget") {
        if let Some(why) = safety::gate() {
            dump_json(&json!({"done": false, "why": why}));
            return 1;
        }
        if args.len() < 2 || !args.iter().any(|a| a == "--yes") {
            dump_json(&json!({"done": false, "why": "--forget ID --yes"}));
            return 1;
        }
        let target_id = &args[1];
        let mut st = state::State::load();
        st.forget(target_id);
        if let Err(why) = st.save() {
            dump_json(&json!({"done": false, "why": why}));
            return 1;
        }
        dump_json(&json!({"done": true, "forgot": target_id}));
        return 0;
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return 0;
    }

    let standalone = args.iter().any(|a| a == "--standalone");
    let shot_path = match opt_value(args, "--shot") {
        Ok(v) => v.map(PathBuf::from),
        Err(rc) => return rc,
    };
    let mut device = match opt_value(args, "--device") {
        Ok(v) => v.unwrap_or_default(),
        Err(rc) => return rc,
    };

    // Collect positional args
    let mut i = 0;
    let mut positional = Vec::new();
    while i < args.len() {
        let a = &args[i];
        if a == "--device" || a == "--shot" {
            i += 2;
            continue;
        }
        if a == "--standalone" {
            i += 1;
            continue;
        }
        if a.starts_with('-') {
            return fail(&format!("unknown argument {a} (see --help)"), 2);
        }
        positional.push(a.clone());
        i += 1;
    }
    if device.is_empty() && !positional.is_empty() {
        device = positional[0].clone();
    }

    if !standalone && shot_path.is_none() {
        let msg = if device.is_empty() {
            "SHOW".to_string()
        } else {
            format!("SHOW\t{device}")
        };
        match ipc::ask(&sock, &msg, Duration::from_secs(5)) {
            AskResult::Reply(_) => return 0,
            AskResult::NoReply => {
                return fail(&format!("the open {} window does not answer", settings::APP), 1);
            }
            AskResult::NoServer => {}
        }
    }

    ui::run_gui(device, standalone || shot_path.is_some(), shot_path)
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    i18n::reload_active_locale();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rc = dispatch(&args);
    ExitCode::from(rc as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn mk_sandbox(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "nfua-rust-lab-import-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn test_gio_mount_parser_and_device_merge() {
        let sample = "\
Drive(0): SD Reader
  is_removable=1
  Volume(0): CARD
    Type: GProxyVolume (GProxyVolumeMonitorUDisks2)
    ids:
     uuid: 'ABCD-1234'
     unix-device: '/dev/sdb1'
    Mount(0): CARD -> file:///tmp/nonexistent-card-for-parse-test
Volume(1): Pixel 7
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  activation_root=mtp://Google_Pixel_7_ABC/
  can_mount=1
Volume(2): Documents on Alice's Phone
  Type: GProxyVolume (GProxyVolumeMonitorAfc)
  activation_root=afc://00008110-0011223344556677:3/
  can_mount=1
Volume(3): iPhone
  Type: GProxyVolume (GProxyVolumeMonitorGPhoto2)
  activation_root=gphoto2://Apple_Inc._iPhone_000081100011223344556677/
  can_mount=1
Volume(4): Canon EOS R6
  Type: GProxyVolume (GProxyVolumeMonitorGPhoto2)
  activation_root=gphoto2://Canon_EOS_R6/
  can_mount=1
";
        let mounts = gioio::parse_mounts(sample);
        assert_eq!(mounts.len(), 5);
        assert!(mounts[0].removable);
        assert_eq!(mounts[0].uuid, "ABCD-1234");
        assert_eq!(mounts[1].monitor, "MTP");

        let d_mtp = devices::from_entry(&mounts[1]).unwrap();
        assert_eq!(d_mtp.id, "mtp:Google_Pixel_7_ABC");
        assert_eq!(d_mtp.kind, "phone");

        let d_afc = devices::from_entry(&mounts[2]).unwrap();
        assert_eq!(d_afc.id, "afc:00008110-0011223344556677");
        assert_eq!(d_afc.name, "Alice's Phone");
        assert_eq!(d_afc.activation_root, "afc://00008110-0011223344556677/");

        let d_ptp = devices::from_entry(&mounts[3]).unwrap();
        assert_eq!(d_ptp.id, "afc:00008110-0011223344556677");
        assert!(d_ptp.fallback.is_some());

        let d_cam = devices::from_entry(&mounts[4]).unwrap();
        assert_eq!(d_cam.id, "gphoto2:Canon_EOS_R6");
        assert_eq!(d_cam.kind, "camera");
    }

    #[test]
    fn test_end_to_end_local_folder_plan_import_dedup_and_delete() {
        let _g = ENV_LOCK.lock().unwrap();
        let root = mk_sandbox("e2e");
        let home = root.join("home");
        let cfg = root.join("cfg");
        let state_dir = root.join("state");
        let src = root.join("card");
        let dcim = src.join("DCIM/100PHOTO");
        let pic_dst = root.join("Pictures");
        let vid_dst = root.join("Videos");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&dcim).unwrap();
        fs::create_dir_all(&pic_dst).unwrap();
        fs::create_dir_all(&vid_dst).unwrap();

        // Create photos, Live Photo pair, video, and an orphan sidecar
        fs::write(dcim.join("PXL_20261101_101500123.jpg"), b"JPEG_DATA_ONE_123456").unwrap();
        fs::write(dcim.join("IMG_20261101_102000.HEIC"), b"HEIC_LIVE_PHOTO_BODY").unwrap();
        fs::write(dcim.join("IMG_20261101_102000.MOV"), b"MOV_LIVE_VIDEO_BODY").unwrap();
        fs::write(dcim.join("PXL_20261105_180000.mp4"), b"MP4_STANDALONE_VIDEO").unwrap();
        fs::write(dcim.join("IMG_O999.AAE"), b"ORPHAN_SIDECAR").unwrap();

        // Save/restore env vars carefully inside sandbox
        let saved_vars: Vec<(&str, Option<String>)> = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "NFUA_IMPORT_TEST",
            "NFUA_IMPORT_FENCE",
            "NFUA_AUTOMATION",
            "CLAUDE_CODE",
            "ANTIGRAVITY_AGENT",
            "AGY_SESSION",
        ]
        .iter()
        .map(|&k| (k, std::env::var(k).ok()))
        .collect();

        // Clear any agent markers for this fenced engine test
        let extra_agent: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| nfua_common_rs::agent_gate::is_agent_env_key(k.as_bytes()) || k == nfua_common_rs::agent_gate::READONLY_VAR)
            .collect();
        for (k, _) in &extra_agent {
            std::env::remove_var(k);
        }
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", &cfg);
        std::env::set_var("XDG_STATE_HOME", &state_dir);
        std::env::set_var("NFUA_IMPORT_TEST", "1");
        std::env::set_var("NFUA_IMPORT_FENCE", &root);
        std::env::remove_var("NFUA_AUTOMATION");

        let sett = settings::Settings {
            pictures: pic_dst.to_string_lossy().into_owned(),
            videos: vid_dst.to_string_lossy().into_owned(),
            notify: false,
            ..Default::default()
        };

        let dev = devices::folder_device(&src);
        let files = scan::scan(&dev, None::<fn(usize, &str) -> bool>).unwrap();
        assert_eq!(files.len(), 5);

        let st = state::State::load();
        let p = plan::build(dev.clone(), &files, &sett, &st, false);
        assert_eq!(plan::total_items(&p), 3); // 1 jpg + 1 live pair + 1 mp4 (orphan AAE skipped)
        assert_eq!(p.groups.len(), 2); // Nov 5 (newest) and Nov 1

        // Run import #1 (keep on device)
        let res1 = importer::run(&dev, &p, &sett, None::<fn(importer::ImportProgress)>, None, None, Some(false)).unwrap();
        assert!(res1.done);
        assert_eq!(res1.imported, 3);
        assert_eq!(res1.duplicates, 0);
        assert_eq!(res1.files, 4); // jpg + heic + live mov + mp4
        assert!(pic_dst.join("2026-11-01/PXL_20261101_101500123.jpg").is_file());
        assert!(pic_dst.join("2026-11-01/IMG_20261101_102000.HEIC").is_file());
        assert!(pic_dst.join("2026-11-01/IMG_20261101_102000.MOV").is_file()); // Live MOV stays with photo in Pictures!
        assert!(vid_dst.join("2026-11-05/PXL_20261105_180000.mp4").is_file());

        // Plan #2: nothing new
        let st2 = state::State::load();
        let p2 = plan::build(dev.clone(), &files, &sett, &st2, false);
        assert_eq!(plan::total_new(&p2), 0);
        assert_eq!(plan::selected_count(&p2), 0);

        // Plan #3 with --all: duplicates only, plus delete_after verified removal
        let p3 = plan::build(dev.clone(), &files, &sett, &st2, true);
        assert_eq!(plan::selected_count(&p3), 3);
        let res3 = importer::run(&dev, &p3, &sett, None::<fn(importer::ImportProgress)>, None, None, Some(true)).unwrap();
        assert!(res3.done);
        assert_eq!(res3.imported, 0);
        assert_eq!(res3.duplicates, 3);
        assert_eq!(res3.deleted, 3);
        assert_eq!(res3.kept_on_device, 0);
        assert!(!dcim.join("PXL_20261101_101500123.jpg").exists());
        assert!(!dcim.join("IMG_20261101_102000.HEIC").exists());
        assert!(!dcim.join("IMG_20261101_102000.MOV").exists());
        assert!(dcim.join("IMG_O999.AAE").exists()); // orphan sidecar untouched!

        // Test fence enforcement: writing outside root must fail
        assert!(safety::check_write(&std::path::PathBuf::from("/tmp/outside-fence-check")).is_err());

        // Test automation gate enforcement
        std::env::set_var("NFUA_AUTOMATION", "1");
        assert!(safety::gate().is_some());
        assert!(importer::run(&dev, &p3, &sett, None::<fn(importer::ImportProgress)>, None, None, Some(false)).is_err());

        // Restore env
        for (k, v) in saved_vars {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        for (k, v) in extra_agent {
            std::env::set_var(k, v);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_all_duplicate_group_leaves_no_empty_folder() {
        let _g = ENV_LOCK.lock().unwrap();
        let root = mk_sandbox("emptydir");
        let src = root.join("card");
        let dcim = src.join("DCIM/100PHOTO");
        let pic_dst = root.join("Pictures");
        let vid_dst = root.join("Videos");
        for d in [&dcim, &pic_dst, &vid_dst, &root.join("cfg"), &root.join("state")] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(dcim.join("IMG_20261120_100000.jpg"), b"PHOTO_ONE_BODY").unwrap();
        fs::write(dcim.join("IMG_20261120_110000.jpg"), b"PHOTO_TWO_BODY").unwrap();

        let keys = ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "NFUA_IMPORT_TEST", "NFUA_IMPORT_FENCE", "NFUA_AUTOMATION"];
        let saved: Vec<(&str, Option<String>)> = keys.iter().map(|&k| (k, std::env::var(k).ok())).collect();
        let agent: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| nfua_common_rs::agent_gate::is_agent_env_key(k.as_bytes()) || k == nfua_common_rs::agent_gate::READONLY_VAR)
            .collect();
        for (k, _) in &agent {
            std::env::remove_var(k);
        }
        std::env::set_var("XDG_CONFIG_HOME", root.join("cfg"));
        std::env::set_var("XDG_STATE_HOME", root.join("state"));
        std::env::set_var("NFUA_IMPORT_TEST", "1");
        std::env::set_var("NFUA_IMPORT_FENCE", &root);
        std::env::remove_var("NFUA_AUTOMATION");

        let sett = settings::Settings {
            pictures: pic_dst.to_string_lossy().into_owned(),
            videos: vid_dst.to_string_lossy().into_owned(),
            notify: false,
            ..Default::default()
        };
        let dev = devices::folder_device(&src);
        let files = scan::scan(&dev, None::<fn(usize, &str) -> bool>).unwrap();

        // 1st import into a named folder.
        let mut p1 = plan::build(dev.clone(), &files, &sett, &state::State::load(), false);
        p1.groups[0].name = "Trip".into();
        let r1 = importer::run(&dev, &p1, &sett, None::<fn(importer::ImportProgress)>, None, None, Some(false)).unwrap();
        assert_eq!(r1.imported, 2);
        assert!(pic_dst.join("2026-11-20 Trip").is_dir());

        // 2nd import of the same items with no name: all duplicates, so the plain
        // dated folder must not be left behind empty.
        let p2 = plan::build(dev.clone(), &files, &sett, &state::State::load(), true);
        let r2 = importer::run(&dev, &p2, &sett, None::<fn(importer::ImportProgress)>, None, None, Some(false)).unwrap();
        assert_eq!(r2.duplicates, 2);
        assert_eq!(r2.imported, 0);
        assert!(!pic_dst.join("2026-11-20").exists(), "empty target folder left behind");
        // A folder that already existed (and holds the imports) is untouched.
        assert!(pic_dst.join("2026-11-20 Trip/IMG_20261120_100000.jpg").is_file());

        for (k, v) in saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        for (k, v) in agent {
            std::env::set_var(k, v);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_free_names_bundle_numbering() {
        let dir = mk_sandbox("freenames");
        fs::write(dir.join("IMG_1.JPG"), b"a").unwrap();
        fs::write(dir.join("IMG_1 (2).MOV"), b"b").unwrap();
        let names = importer::free_names(&dir, &["IMG_1.JPG".into(), "IMG_1.MOV".into()]);
        assert_eq!(names, vec!["IMG_1 (3).JPG", "IMG_1 (3).MOV"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_card_source_never_deletes_self_duplicates() {
        let _g = ENV_LOCK.lock().unwrap();
        let root = mk_sandbox("card_self");
        let cfg = root.join("cfg");
        let state_dir = root.join("state");
        let card = root.join("card_drive");
        let dcim = card.join("DCIM/100PHOTO");
        let pic_dst = card.join("Pictures");
        let vid_dst = root.join("Videos");
        for d in [&cfg, &state_dir, &dcim, &pic_dst, &vid_dst] {
            fs::create_dir_all(d).unwrap();
        }
        let photo = dcim.join("IMG_20261201_120000.jpg");
        fs::write(&photo, b"PRECIOUS_CARD_PHOTO_DATA").unwrap();

        let keys = [
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "NFUA_IMPORT_TEST",
            "NFUA_IMPORT_FENCE",
            "NFUA_AUTOMATION",
        ];
        let saved: Vec<(&str, Option<String>)> =
            keys.iter().map(|&k| (k, std::env::var(k).ok())).collect();
        let agent: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| {
                nfua_common_rs::agent_gate::is_agent_env_key(k.as_bytes()) || k == nfua_common_rs::agent_gate::READONLY_VAR
            })
            .collect();
        for (k, _) in &agent {
            std::env::remove_var(k);
        }
        std::env::set_var("XDG_CONFIG_HOME", &cfg);
        std::env::set_var("XDG_STATE_HOME", &state_dir);
        std::env::set_var("NFUA_IMPORT_TEST", "1");
        std::env::set_var("NFUA_IMPORT_FENCE", &root);
        std::env::remove_var("NFUA_AUTOMATION");

        let sett = settings::Settings {
            pictures: pic_dst.to_string_lossy().into_owned(),
            videos: vid_dst.to_string_lossy().into_owned(),
            notify: false,
            ..Default::default()
        };

        // Construct a "card" device whose root holds both DCIM and Pictures (dest inside card)
        let mut dev = devices::folder_device(&card);
        dev.kind = "card".into();
        let existing = pic_dst.join("2026-12-01/IMG_20261201_120500_KEEP.jpg");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, b"EXISTING_LIBRARY_PHOTO_UNIQUE").unwrap();

        let files2 = scan::scan(&dev, None::<fn(usize, &str) -> bool>).unwrap();
        assert_eq!(files2.len(), 2);

        let p = plan::build(dev.clone(), &files2, &sett, &state::State::load(), true);
        let res = importer::run(
            &dev,
            &p,
            &sett,
            None::<fn(importer::ImportProgress)>,
            None,
            None,
            Some(true),
        )
        .unwrap();
        assert!(res.done);
        // Before the fix, `existing` matched itself in SizeIndex (because `skip` was only
        // populated for kind=="folder") and `verify_before_delete` deleted it without any copy!
        let preserved = pic_dst.join("2026-12-01").read_dir().unwrap().flatten().any(|e| {
            fs::read(e.path()).ok().as_deref() == Some(b"EXISTING_LIBRARY_PHOTO_UNIQUE")
        });
        assert!(
            preserved,
            "existing photo on card sharing Pictures library must NEVER be deleted without a copy"
        );
        assert!(pic_dst.join("2026-12-01/IMG_20261201_120000.jpg").is_file());

        for (k, v) in saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        for (k, v) in agent {
            std::env::set_var(k, v);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_mp4_time_caps_chunk_reads_at_1024() {
        let dir = mk_sandbox("mp4_cap");
        let p = dir.join("many_free.mp4");
        let mut buf = Vec::with_capacity(1100 * 8 + 32);
        for _ in 0..1030 {
            buf.extend_from_slice(&8u32.to_be_bytes());
            buf.extend_from_slice(b"free");
        }
        // Put a valid-looking moov box after 1030 free boxes: must stop at 1024.
        buf.extend_from_slice(&20u32.to_be_bytes());
        buf.extend_from_slice(b"moov");
        buf.extend_from_slice(&12u32.to_be_bytes());
        buf.extend_from_slice(b"mvhd");
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&3_800_000_000u32.to_be_bytes());
        fs::write(&p, &buf).unwrap();
        assert!(media::mp4_time(&p).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_slot_icons_render_and_tint() {
        let mut cache = icons::SlotIcons::new();
        for slot in [
            "import.app",
            "import.phone",
            "import.iphone",
            "import.camera",
            "import.card",
            "import.folder",
            "import.photo",
            "import.video",
            "import.locked",
            "import.done",
        ] {
            let pix = cache.get(slot, 48, (0x00, 0x78, 0xd7)).expect(slot);
            assert_eq!(pix.w, 48);
            assert_eq!(pix.h, 48);
            assert!(pix.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0));
        }
    }
}
